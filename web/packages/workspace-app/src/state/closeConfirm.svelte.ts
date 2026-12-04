// Managed desktop closes prepare a native decision before any discard. The
// page supplies occupancy; native code supplies actual visibility, identity
// and process-owned sessions. Older hosts keep the Hide / Close / Cancel flow.

import {
  closeWindowRefusal,
  prepareNativeWindowClose,
  isManagedNativeCloseSurface,
  answerNativeWindowClose,
  type NativeCloseDecision,
  type MovedNativeTerminal,
  hideWindowFromCloseConfirm,
  isTauriDesktop,
  requestCloseWindow,
} from "../api/desktop";
import { discardWindowSessionLocal, retainNativeTerminalExit, recoverFailedWindowClose, setTransientStatus, ui } from "./store.svelte";
import { connectionHealth } from "./connectionHealth.svelte";
import { allPaneTabs, consumeLastMovedOutSession, flushEditsToRecovery, hasAnyTab, layout, peekLastMovedOutSession, terminalCloseIdentity } from "./tabs.svelte";

export type CloseConfirmChoice = "hide" | "close" | "cancel";

export const closeConfirmState = $state<{
  open: boolean;
  native: NativeCloseDecision | null;
  /// Exit and empty-close requests only offer Keep/Cancel or Close. Title-bar
  /// requests keep Hide and tmux Detach even when the window is empty.
  twoChoice: boolean;
  moved: MovedNativeTerminal | null;
  resolve: ((choice: CloseConfirmChoice) => void) | null;
  /// Why the desktop refused the choice just made, shown on the prompt
  /// until it closes; `null` while nothing was refused.
  refusal: string | null;
  /// The connection and cover seen when this decision was requested.
  outageEpochAtOpen: number;
  coveredAtOpen: boolean;
}>({
  open: false,
  native: null,
  twoChoice: false,
  moved: null,
  resolve: null,
  refusal: null,
  outageEpochAtOpen: 0,
  coveredAtOpen: false,
});

/// Open the close-confirm overlay and resolve when the user picks Hide / Close /
/// Cancel. A pending prompt from an earlier red-dot resolves as "cancel" first
/// so it never leaks its resolver (the window is still open, so cancel is the
/// truthful outcome for the superseded ask).
function openConfirm(native: NativeCloseDecision | null, moved: MovedNativeTerminal | null, twoChoice = false): Promise<CloseConfirmChoice> {
  return new Promise((resolve) => {
    closeConfirmState.resolve?.("cancel");
    closeConfirmState.resolve = resolve;
    closeConfirmState.native = native;
    closeConfirmState.twoChoice = twoChoice;
    closeConfirmState.moved = moved;
    closeConfirmState.refusal = null;
    closeConfirmState.outageEpochAtOpen = connectionHealth.outageEpoch;
    closeConfirmState.coveredAtOpen = ui.disconnectBlocking;
    closeConfirmState.open = true;
  });
}

/// Focus and titles do not change the answer's occupancy. A replacement tab,
/// shell generation, pane, outage or cover does, on both Keep and Close.
export function nativeCloseOccupancy(): string {
  return JSON.stringify({
    root: layout.rootId,
    panes: Object.values(layout.nodes).map((node) => node.kind === "leaf"
      ? [node.id, allPaneTabs(node).map((tab) => tab.kind === "terminal"
        ? [tab.id, tab.kind, ...terminalCloseIdentity(tab)]
        : [tab.id, tab.kind])]
      : [node.id, node.kind]),
    outage: connectionHealth.outageEpoch,
    covered: ui.disconnectBlocking,
  });
}

function movedTerminalForClose(moved: MovedNativeTerminal | null): MovedNativeTerminal | null {
  // An unnamed move protects an emptied source, never other tabs' live PTYs.
  return moved && (moved.session !== null || !hasAnyTab()) ? moved : null;
}

export async function uiCloseConfirm(): Promise<CloseConfirmChoice> {
  if (!isManagedNativeCloseSurface()) return openConfirm(null, null);
  try {
    const native = await prepareNativeWindowClose(nativeCloseOccupancy());
    const moved = movedTerminalForClose(peekLastMovedOutSession());
    return await openConfirm(native, native ? moved : null);
  } catch (error) {
    setTransientStatus(`close unavailable: ${String(error)}`);
    return "cancel";
  }
}

/// Handle an explicit/empty close or the owning host's terminal exit. True
/// means the native protocol handled the request, including a safe refusal.
/// An older host returns false and keeps its existing close flow.
export async function requestNativeWindowClose(options: {
  terminalExit?: boolean;
  moved?: MovedNativeTerminal | null;
} = {}): Promise<boolean> {
  if (!isManagedNativeCloseSurface()) return false;
  if (closeConfirmState.open && closeConfirmState.native) return true;
  try {
    const native = await prepareNativeWindowClose(nativeCloseOccupancy(), options.terminalExit);
    if (!native) return false;
    const moved = movedTerminalForClose(options.moved ?? peekLastMovedOutSession());
    if (options.terminalExit) retainNativeTerminalExit();
    const hasOtherContent = Object.values(layout.nodes).some((node) =>
      node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.kind !== "terminal"));
    if (options.terminalExit && hasOtherContent) {
      await answerNativeWindowClose(native.id, nativeCloseOccupancy(), false);
    } else if (native.last_shown) {
      await openConfirm(native, moved, !!options.terminalExit || !hasAnyTab());
    } else {
      flushEditsToRecovery();
      const answer = await answerNativeWindowClose(native.id, nativeCloseOccupancy(), true, moved);
      if (answer === "closed") {
        consumeLastMovedOutSession();
        discardWindowSessionLocal();
      }
      else if (answer === "stale") setTransientStatus("Window changed; close it again to confirm.");
    }
    return true;
  } catch (error) {
    recoverFailedWindowClose(String(error));
    return true;
  }
}

/// The modal consumes its prepared decision once. A stale answer closes the
/// question without discarding; another gesture or exit feed asks afresh.
export async function answerCloseConfirm(close: boolean): Promise<boolean> {
  const native = closeConfirmState.native;
  if (!native) return false;
  const prompt = closeConfirmState.resolve;
  if (close) flushEditsToRecovery();
  try {
    const answer = await answerNativeWindowClose(native.id, nativeCloseOccupancy(), close, closeConfirmState.moved);
    if (answer === "closed") {
      consumeLastMovedOutSession();
      discardWindowSessionLocal();
    }
    if (closeConfirmState.resolve !== prompt) return true;
    resolveCloseConfirm(answer === "closed" ? "close" : "cancel");
    if (answer === "stale") setTransientStatus("Window changed; close it again to confirm.");
  } catch (error) {
    if (closeConfirmState.resolve === prompt) resolveCloseConfirm("cancel");
    recoverFailedWindowClose(String(error));
  }
  return true;
}

/// Close the overlay and resolve the pending prompt with the chosen action.
/// Idempotent: a second call with no pending resolver is a no-op.
export function resolveCloseConfirm(choice: CloseConfirmChoice): void {
  const r = closeConfirmState.resolve;
  closeConfirmState.resolve = null;
  closeConfirmState.open = false;
  closeConfirmState.native = null;
  closeConfirmState.twoChoice = false;
  closeConfirmState.moved = null;
  closeConfirmState.refusal = null;
  r?.(choice);
}

/// Cancel any pending close prompt at an outage edge or when its cover appears.
/// Idempotent when both conditions arrive together.
export function cancelCloseConfirmForConnectionChange(): void {
  resolveCloseConfirm("cancel");
}

/// Write every tab's unsaved input to its recovery buffer, then ask the
/// desktop to bury this window. The prompt's Hide, the hide chord, the host's
/// hide command and the command deck's row all hide through here. The bury
/// closes a workspace window's webview, and the page cannot count on an
/// unload event then; a control terminal's window is hidden in place, where
/// the write costs nothing. Off the desktop only the write happens. Resolves
/// with why the desktop kept the window shown, which also goes to the status
/// bar so a hide from the chord or the command deck reads it, or with `null`.
export async function flushAndHideWindow(): Promise<string | null> {
  flushEditsToRecovery();
  const refusal = await hideWindowFromCloseConfirm();
  if (refusal) setTransientStatus(refusal);
  return refusal;
}

/// Save unsaved input and ask native admission before discarding. Older hosts
/// keep the existing refusal check and caller-owned discard. A cancelled or
/// superseded legacy prompt leaves the window alone; native answers recheck
/// the page's occupancy and the host's current consequence themselves.
export async function flushAndCloseWindow(options?: {
  /// The caller's discard of the window's session (`discardWindowSession`
  /// with its options), run only once the desktop has not refused.
  discard: () => void;
  stillWanted?: () => boolean;
}): Promise<string | null> {
  flushEditsToRecovery();
  if (isManagedNativeCloseSurface() && await requestNativeWindowClose()) return null;
  if (options) {
    const refusal = await closeWindowRefusal();
    if (options.stillWanted && !options.stillWanted()) return null;
    if (refusal) {
      setTransientStatus(refusal);
      return refusal;
    }
    options.discard();
  }
  if (isTauriDesktop()) {
    const result = await requestCloseWindow();
    if (!result.ok) recoverFailedWindowClose(result.reason);
  }
  return null;
}
