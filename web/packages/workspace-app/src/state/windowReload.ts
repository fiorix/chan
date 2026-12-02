// Register the synchronous pre-recovery editor flush and reload-boundary
// departure hooks once on import, so reload entry points opt in without
// pulling store modules into `api/desktop.ts`.

import {
  registerBeforeReloadHook,
  registerPreRecoveryFlushHook,
} from "../api/reloadHooks";
import { flushSessionSaveOnExit, persistLayoutToHash } from "./store.svelte";
import { flushEditsToRecovery } from "./tabs.svelte";

registerPreRecoveryFlushHook(() => {
  flushEditsToRecovery();
});

// Registered separately in departure order so a throw in one step cannot skip
// the remaining steps or block reloadWindow().
registerBeforeReloadHook(() => {
  flushEditsToRecovery();
});

registerBeforeReloadHook(() => {
  persistLayoutToHash({ exiting: true });
});

registerBeforeReloadHook(() => {
  flushSessionSaveOnExit();
});
