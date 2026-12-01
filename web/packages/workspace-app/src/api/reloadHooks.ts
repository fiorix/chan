/// Synchronous hooks run right before `reloadWindow()` leaves the page.
///
/// Native WebView reloads and navigations on mobile do not reliably fire
/// `beforeunload`, so callers register their synchronous recovery-buffer and
/// layout flushes here without pulling store modules into `api/desktop.ts`.

const beforeReloadHooks = new Set<() => void>();

export function registerBeforeReloadHook(hook: () => void): () => void {
  beforeReloadHooks.add(hook);
  return () => {
    beforeReloadHooks.delete(hook);
  };
}

export function runBeforeReloadHooks(): void {
  for (const hook of beforeReloadHooks) {
    try {
      hook();
    } catch (err) {
      console.error("[chan] pre-reload flush hook failed", err);
    }
  }
}
