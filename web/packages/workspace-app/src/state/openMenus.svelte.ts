// Tracks open popup menus (such as HamburgerMenu popovers) so background
// surfaces like EmptyPaneWelcome can pause decorative canvas work while a menu
// is open without altering keyboard-owner semantics.

import { untrack } from "svelte";

let openMenuCount = $state(0);

/// True while at least one popup menu registered itself as open.
export function anyMenuOpen(): boolean {
  return openMenuCount > 0;
}

/// Register one open menu and return an idempotent release callback.
/// Uses `untrack` on the counter read-modify-write so calling this inside a
/// component's `$effect` does not subscribe that effect to `openMenuCount`.
export function registerOpenMenu(): () => void {
  untrack(() => {
    openMenuCount += 1;
  });
  let released = false;
  return () => {
    if (released) return;
    released = true;
    untrack(() => {
      openMenuCount = Math.max(0, openMenuCount - 1);
    });
  };
}
