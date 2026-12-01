/// Synchronous hooks around `reloadWindow()`.
///
/// Pre-recovery hooks run before awaiting `mobile_recover_connection` and must
/// stay non-destructive (such as flushing unsaved editor recovery buffers to
/// localStorage so they survive if recovery hangs). Departure hooks run only at
/// the actual reload boundary once recovery has succeeded and the page is
/// leaving (never when recovery refuses), because native WebView reloads on
/// mobile do not reliably fire `beforeunload` or `pagehide`.

const preRecoveryFlushHooks = new Set<() => void>();
const beforeReloadHooks = new Set<() => void>();

export function registerPreRecoveryFlushHook(hook: () => void): () => void {
  preRecoveryFlushHooks.add(hook);
  return () => {
    preRecoveryFlushHooks.delete(hook);
  };
}

export function runPreRecoveryFlushHooks(): void {
  for (const hook of preRecoveryFlushHooks) {
    try {
      hook();
    } catch (err) {
      console.error("[chan] pre-recovery flush hook failed", err);
    }
  }
}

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
      console.error("[chan] pre-reload departure hook failed", err);
    }
  }
}
