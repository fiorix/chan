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
  /** Wall-clock source. Defaults to `Date.now`; injectable for tests. */
  now?: () => number;
}

export const WAKE_PROBE_MS = 2000;
export const WAKE_GAP_MS = 6000;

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

/** Call `onWake()` whenever a suspended or backgrounded WebView resumes:
 *  a wall-clock jump, a `hidden` -> `visible` transition, a persisted
 *  `pageshow`, or the browser returning `online`. Plain focus changes while
 *  already visible do not trigger it. */
export function installResumeWakeListeners(
  onWake: () => void,
  options: WakeGapOptions = {},
): () => void {
  const disposeWakeGap = installWakeGapDetector(onWake, options);
  if (typeof document === "undefined" || typeof window === "undefined") {
    return disposeWakeGap;
  }
  let wasHidden = document.visibilityState === "hidden";
  const onVisibility = (): void => {
    if (document.visibilityState === "hidden") {
      wasHidden = true;
      return;
    }
    if (document.visibilityState === "visible" && wasHidden) {
      wasHidden = false;
      onWake();
    }
  };
  const onPageshow = (event: Event): void => {
    if ((event as PageTransitionEvent).persisted) onWake();
  };
  const onOnline = (): void => {
    onWake();
  };
  document.addEventListener("visibilitychange", onVisibility);
  window.addEventListener("pageshow", onPageshow);
  window.addEventListener("online", onOnline);
  return () => {
    disposeWakeGap();
    document.removeEventListener("visibilitychange", onVisibility);
    window.removeEventListener("pageshow", onPageshow);
    window.removeEventListener("online", onOnline);
  };
}
