// The "closed / hidden by the leader" state for THIS window.
//
// The session leader can discard, hide, or show a follower's window. The server
// pushes window_discarded, window_hidden, and window_shown commands to that
// window's /ws socket. The SPA raises a cover on discard or hide and removes a
// hidden cover only on show for this window; a discard stays terminal. A native
// desktop window follows the watcher instead and never reaches this path.

export type WindowEndedKind = "discarded" | "closed" | "hidden";

export const windowLifecycle = $state<{ ended: WindowEndedKind | null }>({ ended: null });
let selfClosePending = false;

/** This window was discarded by the leader (its record is gone server-side).
 * A self-initiated close keeps its own `"closed"` mark. */
export function markWindowDiscarded(): void {
  if (selfClosePending || windowLifecycle.ended === "closed") return;
  windowLifecycle.ended = "discarded";
}

/** Retain the self-close reason while discard requests are pending without
 * raising the ended cover before those requests settle. */
export function markWindowClosePending(): void {
  if (windowLifecycle.ended !== "discarded") selfClosePending = true;
}

/** This window closed itself (last pane closed on the web). Terminal like a
 * leader discard, with its own wording on the cover if `window.close()` is
 * ignored by a non-script-opened tab. */
export function markWindowClosed(): void {
  selfClosePending = false;
  if (windowLifecycle.ended === "discarded") return;
  windowLifecycle.ended = "closed";
}

/** This window was hidden by the leader (its record persists, hidden). A discard
 * or self-close is terminal, so never downgrade it to hidden. */
export function markWindowHidden(): void {
  if (selfClosePending || windowLifecycle.ended === "discarded" || windowLifecycle.ended === "closed") return;
  windowLifecycle.ended = "hidden";
}

/** A shown record removes only the hidden cover; a discard stays terminal. */
export function clearWindowHidden(): void {
  if (windowLifecycle.ended === "hidden") windowLifecycle.ended = null;
}

/** Whether a leader-teardown overlay is showing. The instance-change auto-reload
 * reads this to avoid rebooting a torn-down window into an empty layout. */
export function isWindowEnded(): boolean {
  return windowLifecycle.ended !== null;
}

/** Test reset. */
export function __resetWindowLifecycle(): void {
  selfClosePending = false;
  windowLifecycle.ended = null;
}
