// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { installResumeWakeListeners, WAKE_GAP_MS, WAKE_PROBE_MS } from "./wake-gap";

let visibility: DocumentVisibilityState = "visible";

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function dispatchPersistedPageshow(): void {
  const ev = new Event("pageshow") as Event & { persisted: boolean };
  Object.defineProperty(ev, "persisted", { value: true });
  window.dispatchEvent(ev);
}

beforeEach(() => {
  vi.useFakeTimers();
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
});

afterEach(() => {
  vi.useRealTimers();
});

describe("installResumeWakeListeners coalescing and gap reset", () => {
  test("visibility hidden-to-visible resets the gap detector sample so the next tick does not double-fire", () => {
    let clock = 1_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    setVisibility("hidden");
    // Simulate a sleep well past WAKE_GAP_MS while hidden.
    clock += WAKE_GAP_MS + 10_000;
    setVisibility("visible");
    expect(onWake).toHaveBeenCalledTimes(1);

    // The delayed interval tick runs shortly after resume: sample was reset, so
    // it must not fire a second wake even past the burst coalesce window.
    clock += WAKE_PROBE_MS;
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    expect(onWake).toHaveBeenCalledTimes(1);
    dispose();
  });

  test("burst of visibilitychange, persisted pageshow, and online fires onWake once", () => {
    let clock = 5_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    setVisibility("hidden");
    clock += WAKE_GAP_MS + 5_000;
    setVisibility("visible");
    clock += 10;
    dispatchPersistedPageshow();
    clock += 20;
    window.dispatchEvent(new Event("online"));
    clock += WAKE_PROBE_MS;
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(onWake).toHaveBeenCalledTimes(1);

    // After the coalesce window passes, a genuinely new wake fires again.
    clock += 1_000;
    window.dispatchEvent(new Event("online"));
    expect(onWake).toHaveBeenCalledTimes(2);
    dispose();
  });
});
