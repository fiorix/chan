/// Wall-clock-gap sleep/wake detector.
///
/// Re-exports the shared implementation from `@chan/web-shared/wake-gap` with
/// local function bindings so module-namespace spies in existing tests continue
/// to intercept `installWakeGapDetector`.

import {
  installResumeWakeListeners as sharedInstallResumeWakeListeners,
  installWakeGapDetector as sharedInstallWakeGapDetector,
  WAKE_COALESCE_MS,
  WAKE_GAP_MS,
  WAKE_PROBE_MS,
  type WakeGapOptions,
} from "@chan/web-shared/wake-gap";

export { WAKE_COALESCE_MS, WAKE_GAP_MS, WAKE_PROBE_MS, type WakeGapOptions };

export function installWakeGapDetector(
  onWake: () => void,
  options: WakeGapOptions = {},
): () => void {
  return sharedInstallWakeGapDetector(onWake, options);
}

export function installResumeWakeListeners(
  onWake: () => void,
  options: WakeGapOptions = {},
): () => void {
  return sharedInstallResumeWakeListeners(onWake, options);
}
