// The menus' Reload window. On the phone apps the window's reload runs the
// page's recovery first, which can take seconds, so the status bar says the
// reload is under way, and a refusal stays there with its reason until it is
// dismissed rather than passing as a moment's notice.

import { reloadWindow } from "../api/desktop";
import { setTransientStatus, ui } from "./store.svelte";

export const RELOADING_STATUS = "reloading the window...";

let pending = false;

/// Reload the window from a menu row. A press while a reload runs does
/// nothing.
export async function reloadWindowFromMenu(): Promise<void> {
  if (pending) return;
  pending = true;
  ui.status = RELOADING_STATUS;
  ui.statusKind = "persistent";
  ui.statusAction = null;
  try {
    await reloadWindow();
    // The page goes now; one that stays clears the line.
    setTransientStatus(RELOADING_STATUS);
  } catch (err) {
    ui.status = `reload failed: ${err instanceof Error ? err.message : String(err)}`;
    ui.statusKind = "persistent";
    ui.statusAction = null;
  } finally {
    pending = false;
  }
}
