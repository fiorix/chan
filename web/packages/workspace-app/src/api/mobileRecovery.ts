// Shared fan-out for native mobile recovery events indicating that a listener
// or WireGuard tunnel backing THIS page was actually replaced. Keeps one Tauri
// event listener regardless of how many doc, scene, and root watches are open,
// with no static import edge from `api/transport.ts` back to `api/desktop.ts`.

import { isWindowDiscarded } from "./windowDiscard";

export interface MobileRecoveryStatePayload {
  phase?: "connecting" | "retrying" | "listeners-ready" | "ready" | string;
  sequence?: number;
  affectsCurrentPage?: boolean;
  gatewayId?: string | null;
  error?: string | null;
  replaced?: boolean;
}

type RecoveryEventBridge = (
  handler: (payload: MobileRecoveryStatePayload) => void,
) => Promise<() => void>;

const listeners = new Set<() => void>();
let bridge: RecoveryEventBridge | null = null;
let unlisten: (() => void) | null = null;
let listenEpoch = 0;
let lastPageSequence = Number.NEGATIVE_INFINITY;

function dispatch(payload: MobileRecoveryStatePayload): void {
  if (isWindowDiscarded()) return;
  if (payload?.affectsCurrentPage !== true) return;
  if (typeof payload.sequence === "number" && Number.isFinite(payload.sequence)) {
    if (payload.sequence <= lastPageSequence) return;
    lastPageSequence = payload.sequence;
  }
  if (payload.phase === "ready" && payload.replaced === true) {
    for (const cb of [...listeners]) {
      try {
        cb();
      } catch (err) {
        console.error("[chan] mobile transport replacement listener failed", err);
      }
    }
  }
}

function stopListening(): void {
  listenEpoch += 1;
  lastPageSequence = Number.NEGATIVE_INFINITY;
  const dispose = unlisten;
  unlisten = null;
  dispose?.();
}

function attachWithBridge(useBridge: RecoveryEventBridge, epoch: number): void {
  void useBridge(dispatch)
    .then((fn) => {
      if (epoch !== listenEpoch || listeners.size === 0) {
        fn();
      } else {
        unlisten = fn;
      }
    })
    .catch((err) => {
      console.warn("[chan] mobile recovery event listener failed", err);
    });
}

function ensureListening(): void {
  if (unlisten !== null || listeners.size === 0) return;
  const epoch = ++listenEpoch;
  if (bridge !== null) {
    attachWithBridge(bridge, epoch);
    return;
  }
  void import("./desktop")
    .then(({ onTauriEvent }) => {
      if (epoch !== listenEpoch || listeners.size === 0) return;
      const resolved: RecoveryEventBridge = (handler) =>
        onTauriEvent<MobileRecoveryStatePayload>("mobile-recovery-state", handler);
      bridge ??= resolved;
      attachWithBridge(bridge, epoch);
    })
    .catch((err) => {
      console.warn("[chan] failed to load mobile recovery event bridge", err);
    });
}

/** Register the desktop/mobile Tauri event bridge synchronously when
 *  `api/desktop.ts` loads. */
export function setMobileRecoveryEventBridge(next: RecoveryEventBridge): void {
  bridge = next;
  if (listeners.size > 0 && unlisten === null) {
    ensureListening();
  }
}

/** Subscribe to native mobile recovery completions that actually replaced a
 *  listener or tunnel backing the current page. */
export function onMobileTransportReplaced(cb: () => void): () => void {
  listeners.add(cb);
  ensureListening();
  return () => {
    listeners.delete(cb);
    if (listeners.size === 0) stopListening();
  };
}
