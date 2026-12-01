// Register the synchronous pre-recovery editor flush and reload-boundary
// departure hooks once on import, so reload entry points opt in without
// pulling store modules into `api/desktop.ts`.

import {
  registerBeforeReloadHook,
  registerPreRecoveryFlushHook,
} from "../api/reloadHooks";
import { persistLayoutToHash } from "./store.svelte";
import { flushEditsToRecovery } from "./tabs.svelte";

registerPreRecoveryFlushHook(() => {
  flushEditsToRecovery();
});

registerBeforeReloadHook(() => {
  flushEditsToRecovery();
  persistLayoutToHash({ exiting: true });
});
