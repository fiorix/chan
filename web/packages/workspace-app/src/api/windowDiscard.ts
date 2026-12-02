// Read-only bridge so `api/` transports, mobile recovery fan-out, and
// `reloadWindow()` can check `isWindowDiscardedByLibrary()` from
// `state/store.svelte.ts` without introducing an `api/ -> state/` import edge.
// Registered at module load by `state/windowReload.ts` and
// `state/docSync.svelte.ts` (which `store.svelte.ts` statically imports).

let reader: (() => boolean) | null = null;

export function setWindowDiscardedReader(fn: () => boolean): void {
  reader = fn;
}

export function isWindowDiscarded(): boolean {
  return reader?.() === true;
}
