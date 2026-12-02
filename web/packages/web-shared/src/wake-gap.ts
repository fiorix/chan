// Wall-clock-gap sleep/wake detector and shared resume-wake listener bundle.
//
// Desktop WKWebView can hold a window "visible" across a sleep (so only a
// wall-clock gap catches it), while mobile iOS/Android WebViews fire
// `visibilitychange` (`hidden` -> `visible`), persisted `pageshow`, or
// `online` on short background/resume cycles well below `WAKE_GAP_MS`.

export interface WakeGapOptions {
  /** How often to sample the wall clock. */
  probeMs?: number;
  /** A gap beyond this (several missed ticks) is a wake. */
  gapMs?: number;
  /** Coalesce burst signals belonging to one wake within this window. */
  coalesceMs?: number;
  /** Wall-clock source. Defaults to `Date.now`; injectable for tests. */
  now?: () => number;
}

export const WAKE_PROBE_MS = 2000;
export const WAKE_GAP_MS = 6000;
export const WAKE_COALESCE_MS = 250;

/** Call `onWake()` once per detected wall-clock jump greater than `gapMs`. */
export function installWakeGapDetector(
  onWake: () => void,
  options: WakeGapOptions = {},
): () => void {
  const probeMs = options.probeMs ?? WAKE_PROBE_MS;
  const gapMs = options.gapMs ?? WAKE_GAP_MS;
  const now = options.now ?? (() => Date.now());

  let last = now();
  const timer = setInterval(() => {
    const t = now();
    const gap = t - last;
    last = t;
    if (gap > gapMs) onWake();
  }, probeMs);

  return () => clearInterval(timer);
}

function createResumeWakeDetector(
  onWake: () => void,
  options: WakeGapOptions,
): () => void {
  const probeMs = options.probeMs ?? WAKE_PROBE_MS;
  const gapMs = options.gapMs ?? WAKE_GAP_MS;
  const coalesceMs = options.coalesceMs ?? WAKE_COALESCE_MS;
  const now = options.now ?? (() => Date.now());

  let lastSample = now();
  let lastWakeAt = Number.NEGATIVE_INFINITY;

  const triggerWake = (resetSample: boolean): void => {
    const t = now();
    if (resetSample) lastSample = t;
    const sinceLast = t - lastWakeAt;
    // A negative delta means the wall clock stepped backwards: treat as not recent.
    if (sinceLast >= 0 && sinceLast < coalesceMs) return;
    lastWakeAt = t;
    onWake();
  };

  const timer = setInterval(() => {
    const t = now();
    const gap = t - lastSample;
    lastSample = t;
    if (gap > gapMs) triggerWake(false);
  }, probeMs);

  const disposeTimer = (): void => clearInterval(timer);
  if (typeof document === "undefined" || typeof window === "undefined") {
    return disposeTimer;
  }

  let wasHidden = document.visibilityState === "hidden";
  const onVisibility = (): void => {
    if (document.visibilityState === "hidden") {
      wasHidden = true;
      return;
    }
    if (document.visibilityState === "visible" && wasHidden) {
      wasHidden = false;
      triggerWake(true);
    }
  };
  const onPageshow = (event: Event): void => {
    if ((event as PageTransitionEvent).persisted) triggerWake(true);
  };
  const onOnline = (): void => {
    triggerWake(true);
  };

  document.addEventListener("visibilitychange", onVisibility);
  window.addEventListener("pageshow", onPageshow);
  window.addEventListener("online", onOnline);
  return () => {
    disposeTimer();
    document.removeEventListener("visibilitychange", onVisibility);
    window.removeEventListener("pageshow", onPageshow);
    window.removeEventListener("online", onOnline);
  };
}

// Shared detector for default-option callers (doc/scene/root/launcher watches)
// so many mounted sessions share one 2 s interval and one set of DOM listeners.
const sharedResumeListeners = new Set<() => void>();
let disposeSharedResume: (() => void) | null = null;

function notifySharedResume(): void {
  for (const cb of [...sharedResumeListeners]) {
    if (sharedResumeListeners.has(cb)) {
      try {
        cb();
      } catch (err) {
        console.error("[chan] resume wake listener failed", err);
      }
    }
  }
}

/** Call `onWake()` once per resume of a suspended or backgrounded WebView:
 *  a wall-clock jump, a `hidden` -> `visible` transition, a persisted
 *  `pageshow`, or the browser returning `online`. Plain focus changes while
 *  already visible do not trigger it. Burst signals belonging to one wake are
 *  coalesced, and event-driven resume resets the wall-clock gap sample so the
 *  delayed interval tick does not fire a second time. Default-option callers
 *  share a single underlying detector and timer. */
export function installResumeWakeListeners(
  onWake: () => void,
  options: WakeGapOptions = {},
): () => void {
  const usesDefaults =
    options.probeMs === undefined &&
    options.gapMs === undefined &&
    options.coalesceMs === undefined &&
    options.now === undefined;
  if (!usesDefaults) {
    return createResumeWakeDetector(onWake, options);
  }
  sharedResumeListeners.add(onWake);
  if (disposeSharedResume === null) {
    disposeSharedResume = createResumeWakeDetector(notifySharedResume, {});
  }
  return () => {
    sharedResumeListeners.delete(onWake);
    if (!sharedResumeListeners.size && disposeSharedResume) {
      const dispose = disposeSharedResume;
      disposeSharedResume = null;
      dispose();
    }
  };
}
