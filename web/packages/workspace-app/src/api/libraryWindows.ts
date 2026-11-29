// The command deck's library-window actions, branched for chan-desktop.
//
// A browser manages its browser-origin windows itself: open a popup, point it
// at the launch path, focus it. chan-desktop cannot. `window.open` returns
// null in every chan webview, and the scoped HTTP action mints a
// browser-origin record whose native twin the desktop's window watcher
// deliberately never opens, so a desktop branch that only skipped the popup
// would create records with no window behind them.
//
// Desktop mints and raises through the native host. A browser can show a
// native-origin record, but only an explicit Open acquires a browser page for
// it. This module owns that split so it can be driven without the deck UI.

import { pageHoldsWindow, readWindowHolder } from "@chan/web-shared/window-holder";
import {
  isBlankWindow,
  isUnmarkedBlankWindow,
  navigateWindowWhenReady,
  type WindowConnection,
  type WindowPageCheck,
} from "@chan/web-shared/window-page";
import { clearClonedSessionDeckDrafts } from "@chan/web-shared/command-deck";
import { clientHolder } from "./clientSession";
import {
  blockedWindowMessage,
  createNativeLibraryWindow,
  focusNativeLibraryWindow,
  isTauriDesktop,
  returnMobileToComputersIfSupported,
} from "./desktop";
import { sessionWindowId } from "./client";
import { errorText } from "./errors";
import { hostVocabulary, isAclRefusal } from "./nativeVocabulary";
import {
  type ScopedLibraryAction,
  type ScopedLibraryActionResult,
  type ScopedLibrarySnapshot,
  type ScopedLibraryWindow,
} from "./libraryCommand";

/// The two actions that bring a new library window into being.
export type CreateLibraryWindowAction =
  | { action: "new_terminal" }
  | { action: "new_workspace_window"; workspace_id: string };

/// What the deck can do to a library window that exists.
export type LibraryWindowAction = "focus" | "show" | "hide" | "open" | "close";

/// What these functions need from the surface that hosts them. Injected rather
/// than imported so the deck keeps ownership of its capability lifecycle and
/// its snapshot state, and so the branch is testable without mounting the deck.
export interface LibraryWindowBridge {
  /// Ask for a launch page through this surface's transport and refusal reader.
  checkPage: WindowPageCheck;
  /// POST a scoped action to the library that serves this window.
  runAction: (action: ScopedLibraryAction) => Promise<ScopedLibraryActionResult | undefined>;
  /// Re-read the scoped snapshot after a mutation.
  refresh: () => Promise<void>;
  /// Read a snapshot for one repair, after its page answers. It joins no
  /// display poll and is not shown.
  readSnapshot: (signal: AbortSignal) => Promise<ScopedLibrarySnapshot>;
  /// This window's own library window id, so a self-targeting action reuses
  /// this window instead of asking for a second handle on it.
  currentWindowId: () => string;
}

/// Invoke a native library-window command, and describe a withheld one in
/// terms of the app instead of Tauri's vocabulary.
///
/// Running inside a Tauri webview does not mean this app grants this command.
/// A gateway-served window is delivered by the remote devserver while the ACL
/// gating its invokes belongs to the chan-desktop installed on this machine,
/// so the page and the ACL are independently versioned and the page can call a
/// command the app has never heard of. A local window cannot skew that way,
/// because chan-desktop embeds the bundle it serves.
///
/// There is no fallback to route to: `window.open` returns null in every chan
/// webview, which is the reason the native path exists at all. So what the
/// user is told is the entire remedy.
///
/// What can be said depends on what the app can say. An app that advertises
/// its vocabulary (`hostVocabulary`) turns a missing command into a definite
/// version statement before any invoke, and turns a refusal of a command it
/// DOES advertise into an authorization statement, because those call for
/// different actions. An app that cannot say leaves only the thrown refusal,
/// and a release build collapses every rejection shape into one string, so
/// that message has to hold for the whole class: a command the app has never
/// heard of, and one it grants but not for this window. Version skew is named
/// as the likely cause rather than the certain one for that reason. What is
/// certain, and worth saying because the deck offers a retry, is that
/// repeating the action cannot change the answer.
async function invokeNative(
  command: string,
  attempt: string,
  invoke: () => Promise<void>,
): Promise<void> {
  const vocabulary = await hostVocabulary();
  if (vocabulary && !vocabulary.has(command)) {
    console.error(`[chan-desktop] ${command} absent from the app's advertised vocabulary`);
    throw new Error(
      `chan-desktop cannot ${attempt}: the installed app does not have this action. ` +
        "The app and the page it is showing are different builds; update chan-desktop. " +
        "Retrying will not help.",
    );
  }
  try {
    await invoke();
  } catch (error) {
    const message = errorText(error);
    if (!isAclRefusal(command, message)) {
      throw new Error(`chan-desktop could not ${attempt}: ${message}`);
    }
    // Which command was withheld is the first thing a report of this needs and
    // the last thing the user has any use for, so it goes to the console.
    console.error(`[chan-desktop] ${command} withheld by the app ACL`, message);
    if (vocabulary?.has(command)) {
      throw new Error(
        `chan-desktop cannot ${attempt}: the installed app grants this action but refused ` +
          "it for this window. That is an authorization problem, not a version " +
          "difference; updating chan-desktop will not change the answer, and neither " +
          "will retrying.",
      );
    }
    throw new Error(
      `chan-desktop cannot ${attempt}: the installed app refused this action. ` +
        "A window served over the gateway is driven by the chan-desktop installed on this " +
        "machine, which can be older than the page it is showing; if it is, update " +
        "chan-desktop. Retrying will not help.",
    );
  }
}

/// Whether the page a popup shows is on the window a record describes. A
/// window's `connected` is true for any socket on its id, so a record that
/// lists holders is asked for the popup's own tag instead; one that does not
/// leaves `connected`. The tag is read from the popup at each call, since its
/// page can change while a check is out.
function popupHolds(window: ScopedLibraryWindow, popup: Window): boolean {
  return pageHoldsWindow(window, readWindowHolder(popup));
}

function snapshotConnection(
  snapshot: ScopedLibrarySnapshot,
  windowId: string,
  popup: Window,
): WindowConnection {
  const current = snapshot.windows.find((w) => w.window_id === windowId);
  if (!current) return "gone";
  return popupHolds(current, popup) ? "connected" : "disconnected";
}

/// Where a window is sent to reach its page: its launch path with this
/// client's holder. The launch route copies the holder into the tenant URL,
/// and the page presents it on its socket for the window's record.
function launchUrl(window: ScopedLibraryWindow): string {
  const sep = window.launch_path.includes("?") ? "&" : "?";
  return `${window.launch_path}${sep}h=${clientHolder()}`;
}

function popupFor(window: ScopedLibraryWindow, bridge: LibraryWindowBridge): Window {
  if (window.window_id === bridge.currentWindowId()) return globalThis.window;
  const popup = globalThis.window.open("", window.window_id);
  if (!popup) throw new Error(blockedWindowMessage("The browser blocked the Chan window"));
  return popup;
}

/// The actions this surface can carry out on a library window, in the order
/// the deck offers them. The first is what choosing the window itself does.
///
/// A browser can focus its own popup. A native or unknown-origin record has
/// only a visibility action and an explicit browser Open from this surface.
/// A hidden window shows rather than focuses: Show unhides and raises in one
/// step wherever Focus could run, so offering both would be the same action
/// twice. A control terminal is neither hidden nor closed from here, since
/// the capability route refuses both.
///
/// A window this host's registry does not hold (`managed: false`) is offered
/// only what can be carried out on it. Hide, Close and the un-hide behind
/// Show act on that registry, so it is offered none of them. A visible one
/// keeps Focus in chan-desktop, where the window watcher opens it under the
/// label the native focus command targets. A browser is offered nothing: the
/// launch route redirects to the record's own page, which this host may not
/// serve.
export function libraryWindowActions(window: ScopedLibraryWindow): LibraryWindowAction[] {
  if (window.managed === false) return !window.hidden && isTauriDesktop() ? ["focus"] : [];
  const manageable = !window.control;
  const browserOnly = !isTauriDesktop() && window.origin !== "browser";
  const actions: LibraryWindowAction[] = browserOnly
    ? window.hidden ? ["show", "open"] : ["open"]
    : [window.hidden ? "show" : "focus"];
  if (manageable && !window.hidden) actions.push("hide");
  if (manageable) actions.push("close");
  return actions;
}

/// Carry one of those actions out. The call reaches `window.open` before its
/// first await, so a keyboard activation keeps the browser's popup grant.
export function runLibraryWindowAction(
  bridge: LibraryWindowBridge,
  window: ScopedLibraryWindow,
  action: LibraryWindowAction,
): Promise<void> {
  switch (action) {
    case "focus":
      return focusLibraryWindow(bridge, window);
    case "show":
      return showLibraryWindow(bridge, window);
    case "open":
      return openLibraryWindow(bridge, window);
    case "hide":
      return buryLibraryWindow(bridge, window, false);
    case "close":
      return buryLibraryWindow(bridge, window, true);
  }
}

/// Create a terminal or workspace window in this window's library.
export async function createLibraryWindow(
  bridge: LibraryWindowBridge,
  action: CreateLibraryWindowAction,
): Promise<void> {
  if (isTauriDesktop()) {
    // The native mint is the whole action: it produces a native-origin record
    // and the window watcher opens the OS window from it. Running the scoped
    // HTTP action as well would mint a second, browser-origin record that
    // nothing ever opens.
    await invokeNative(
      "create_library_window",
      action.action === "new_terminal"
        ? "open a new terminal window"
        : "open a new workspace window",
      () =>
        createNativeLibraryWindow(
          action.action === "new_terminal" ? "terminal" : "workspace",
          action.action === "new_terminal" ? null : action.workspace_id,
        ),
    );
    await bridge.refresh();
    return;
  }
  // Must happen before the first await so keyboard activation retains the
  // browser's popup grant.
  const popup = globalThis.window.open("", "_blank");
  if (!popup) throw new Error(blockedWindowMessage("The browser blocked the new Chan window"));
  clearClonedSessionDeckDrafts(popup);
  // The record minted for this popup, until its page opens. A create that ends
  // before then discards it, since no window will ever show it.
  let unshown: string | undefined;
  try {
    const result = await bridge.runAction(action);
    if (!result?.window) throw new Error("Chan did not return the new window");
    const created = result.window.window_id;
    // A popup its user closed before the answer cancels the create. One whose
    // location reads anything but blank, or cannot be read, is a page its
    // user went to, and nothing here names, marks, navigates or closes it.
    if (popup.closed) {
      discardCreated(bridge, created);
      return;
    }
    if (!isBlankWindow(popup)) throw await movedPopupError(bridge, created);
    unshown = created;
    popup.name = created;
    if (!(await navigateWindowWhenReady(popup, launchUrl(result.window), bridge.checkPage))) {
      discardCreated(bridge, unshown);
      return;
    }
    unshown = undefined;
    popup.focus();
    await bridge.refresh();
  } catch (error) {
    // Only the blank this gesture opened closes: its user may have taken the
    // popup elsewhere during the wait, and a popup whose navigation was
    // assigned carries that wait's mark.
    if (isUnmarkedBlankWindow(popup)) popup.close();
    if (unshown) discardCreated(bridge, unshown);
    throw error;
  }
}

// The discard is awaited so that the sentence says whether the record went.
async function movedPopupError(bridge: LibraryWindowBridge, windowId: string): Promise<Error> {
  try {
    await bridge.runAction({ action: "close_window", window_id: windowId });
    return new Error("The new window was not opened because its tab was taken to another page.");
  } catch {
    return new Error(
      "The new window was not opened because its tab was taken to another page, and its record could not be removed; close it from the list of windows.",
    );
  }
}

// The deck reports why the create ended, not whether its cleanup reached the
// server, so the discard runs in the background and a refused one leaves the
// record listed for a Close.
function discardCreated(bridge: LibraryWindowBridge, windowId: string): void {
  void bridge.runAction({ action: "close_window", window_id: windowId }).catch(() => {});
}

/// Open or focus the named browser page while retaining the page-repair path.
/// The popup is acquired before the first await to keep the user gesture.
async function openBrowserLibraryWindow(
  bridge: LibraryWindowBridge,
  window: ScopedLibraryWindow,
  unhide: boolean,
): Promise<void> {
  const popup = popupFor(window, bridge);
  const blank = popup !== globalThis.window && isBlankWindow(popup);
  // A refusal closes only a blank this gesture opened, never one an earlier
  // wait left marked.
  const opened = popup !== globalThis.window && isUnmarkedBlankWindow(popup);
  if (popup !== globalThis.window && (blank || !popupHolds(window, popup))) {
    try {
      const ready = await navigateWindowWhenReady(popup, launchUrl(window), bridge.checkPage, {
        readConnection: async (signal) =>
          snapshotConnection(await bridge.readSnapshot(signal), window.window_id, popup),
      });
      if (!ready) return;
    } catch (error) {
      if (opened) popup.close();
      throw error;
    }
  }
  if (unhide && window.hidden) {
    await bridge.runAction({
      action: "set_window_visibility",
      window_id: window.window_id,
      hidden: false,
    });
  }
  popup.focus();
  await bridge.refresh();
}

/// Bring an addressable library window to the front, un-hiding it if needed.
export async function focusLibraryWindow(
  bridge: LibraryWindowBridge,
  window: ScopedLibraryWindow,
): Promise<void> {
  if (isTauriDesktop()) {
    // The native command persists the un-hide as part of raising, so this path
    // does not also send the scoped visibility action: one authority, not two
    // that can disagree.
    await invokeNative("focus_library_window", "bring that window to the front", () =>
      focusNativeLibraryWindow(window.window_id),
    );
    await bridge.refresh();
    return;
  }
  if (window.origin !== "browser") {
    throw new Error("Native focus is unavailable in this browser. Use Open window.");
  }
  await openBrowserLibraryWindow(bridge, window, true);
}

/// Show a hidden record. Only a browser-origin record has a browser page to repair.
export async function showLibraryWindow(
  bridge: LibraryWindowBridge,
  window: ScopedLibraryWindow,
): Promise<void> {
  if (isTauriDesktop() || window.origin === "browser") {
    await focusLibraryWindow(bridge, window);
    return;
  }
  if (window.hidden) {
    await bridge.runAction({
      action: "set_window_visibility",
      window_id: window.window_id,
      hidden: false,
    });
  }
  await bridge.refresh();
}

/// Explicitly acquire the named browser page without changing persisted visibility.
export async function openLibraryWindow(
  bridge: LibraryWindowBridge,
  window: ScopedLibraryWindow,
): Promise<void> {
  if (isTauriDesktop()) {
    await focusLibraryWindow(bridge, window);
    return;
  }
  await openBrowserLibraryWindow(bridge, window, false);
}

/// Hide a library window, or close it outright.
export async function buryLibraryWindow(
  bridge: LibraryWindowBridge,
  window: ScopedLibraryWindow,
  close: boolean,
): Promise<void> {
  const action: ScopedLibraryAction = close
    ? { action: "close_window", window_id: window.window_id }
    : { action: "set_window_visibility", window_id: window.window_id, hidden: true };
  if (isTauriDesktop()) {
    // On chan-desktop, both mutations make the record fail the watcher's show
    // test and reconcile closes the OS window; on chan-ios's single webview,
    // burying or closing the currently shown window returns to Computers.
    await bridge.runAction(action);
    if (window.window_id === sessionWindowId()) {
      if (await returnMobileToComputersIfSupported()) return;
    }
    await bridge.refresh();
    return;
  }
  // Acquiring the named context is also synchronous for keyboard popup rules.
  // If no such window exists the browser creates a blank one, which is closed
  // after the server mutation.
  const popup = popupFor(window, bridge);
  await bridge.runAction(action);
  popup.close();
  if (popup !== globalThis.window) await bridge.refresh();
}
