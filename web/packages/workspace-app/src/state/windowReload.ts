// Register the synchronous pre-reload editor and layout flush hook once on
// import, so reload entry points opt in without pulling store modules into
// `api/desktop.ts`.

import { registerBeforeReloadHook } from "../api/reloadHooks";
import { persistLayoutToHash } from "./store.svelte";
import { flushEditsToRecovery } from "./tabs.svelte";

registerBeforeReloadHook(() => {
  flushEditsToRecovery();
  persistLayoutToHash({ exiting: true });
});
