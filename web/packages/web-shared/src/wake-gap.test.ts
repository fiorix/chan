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

  test("a wall clock set backwards is treated as not recent and does not suppress wakes", () => {
    let clock = 50_000;
    const onWake = vi.fn();
    const dispose = installResumeWakeListeners(onWake, { now: () => clock });

    window.dispatchEvent(new Event("online"));
    expect(onWake).toHaveBeenCalledTimes(1);

    // Wall clock jumps backwards by 30 seconds: must not suppress the next wake.
    clock -= 30_000;
    window.dispatchEvent(new Event("online"));
    expect(onWake).toHaveBeenCalledTimes(2);
    dispose();
  });

  test("default-option subscribers share one interval and release it when the last unsubscribes", () => {
    const setIntervalSpy = vi.spyOn(globalThis, "setInterval");
    const clearIntervalSpy = vi.spyOn(globalThis, "clearInterval");
    const a = vi.fn();
    const b = vi.fn();
    const c = vi.fn();

    const d1 = installResumeWakeListeners(a);
    const d2 = installResumeWakeListeners(b);
    const d3 = installResumeWakeListeners(c);
    expect(setIntervalSpy).toHaveBeenCalledTimes(1);

    window.dispatchEvent(new Event("online"));
    expect(a).toHaveBeenCalledTimes(1);
    expect(b).toHaveBeenCalledTimes(1);
    expect(c).toHaveBeenCalledTimes(1);

    d1();
    d2();
    expect(clearIntervalSpy).not.toHaveBeenCalled();
    d3();
    expect(clearIntervalSpy).toHaveBeenCalledTimes(1);
    setIntervalSpy.mockRestore();
    clearIntervalSpy.mockRestore();
  });

  test("shared detector skips a subscriber disposed by an earlier subscriber during delivery", () => {
    let disposeB: (() => void) | null = null;
    const b = vi.fn();
    const a = vi.fn(() => {
      disposeB?.();
    });

    const disposeA = installResumeWakeListeners(a);
    disposeB = installResumeWakeListeners(b);
    try {
      window.dispatchEvent(new Event("online"));
      expect(a).toHaveBeenCalledTimes(1);
      expect(b).not.toHaveBeenCalled();
    } finally {
      disposeA();
      disposeB?.();
    }
  });

  test("shared detector tears down cleanly when delivery disposes every subscriber and restarts for a later subscriber", () => {
    const setIntervalSpy = vi.spyOn(globalThis, "setInterval");
    const clearIntervalSpy = vi.spyOn(globalThis, "clearInterval");
    let disposeA: (() => void) | null = null;
    let disposeB: (() => void) | null = null;
    let disposeC: (() => void) | null = null;
    const b = vi.fn();
    const a = vi.fn(() => {
      disposeA?.();
      disposeB?.();
    });

    disposeA = installResumeWakeListeners(a);
    disposeB = installResumeWakeListeners(b);
    try {
      expect(setIntervalSpy).toHaveBeenCalledTimes(1);

      window.dispatchEvent(new Event("online"));
      expect(a).toHaveBeenCalledTimes(1);
      expect(b).not.toHaveBeenCalled();
      expect(clearIntervalSpy).toHaveBeenCalledTimes(1);

      // Installing a new subscriber after teardown starts a fresh detector.
      vi.setSystemTime(Date.now() + 1_000);
      const c = vi.fn();
      disposeC = installResumeWakeListeners(c);
      expect(setIntervalSpy).toHaveBeenCalledTimes(2);
      window.dispatchEvent(new Event("online"));
      expect(c).toHaveBeenCalledTimes(1);
      disposeC();
      disposeC = null;
      expect(clearIntervalSpy).toHaveBeenCalledTimes(2);
    } finally {
      disposeA?.();
      disposeB?.();
      disposeC?.();
      setIntervalSpy.mockRestore();
      clearIntervalSpy.mockRestore();
    }
  });

  test("a throwing subscriber on the shared detector does not stop subsequent subscribers", () => {
    const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const bad = vi.fn(() => {
      throw new Error("listener boom");
    });
    const good = vi.fn();

    const d1 = installResumeWakeListeners(bad);
    const d2 = installResumeWakeListeners(good);
    try {
      window.dispatchEvent(new Event("online"));
      expect(bad).toHaveBeenCalledTimes(1);
      expect(good).toHaveBeenCalledTimes(1);
      expect(errSpy).toHaveBeenCalledTimes(1);
    } finally {
      d1();
      d2();
      errSpy.mockRestore();
    }
  });
});
