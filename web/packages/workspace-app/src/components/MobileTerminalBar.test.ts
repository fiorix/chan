// @vitest-environment jsdom

import { flushSync, mount, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";
import MobileTerminalBar from "./MobileTerminalBar.svelte";
import type { LatchMode, MobileBarKeyId } from "../terminal/mobileKeyboard";

const mounted: Array<ReturnType<typeof mount>> = [];

afterEach(() => {
  vi.useRealTimers();
  for (const instance of mounted.splice(0)) unmount(instance);
  document.body.innerHTML = "";
});

function renderBar(overrides: {
  ctrlMode?: LatchMode;
  altMode?: LatchMode;
  onToggleCtrl?: () => void;
  onToggleAlt?: () => void;
  onKey?: (key: MobileBarKeyId) => void;
  onHideKeyboard?: () => void;
} = {}) {
  const target = document.createElement("div");
  document.body.appendChild(target);
  const onToggleCtrl = overrides.onToggleCtrl ?? vi.fn();
  const onToggleAlt = overrides.onToggleAlt ?? vi.fn();
  const onKey = overrides.onKey ?? vi.fn<(key: MobileBarKeyId) => void>();
  const onHideKeyboard = overrides.onHideKeyboard ?? vi.fn();
  const instance = mount(MobileTerminalBar, {
    target,
    props: {
      ctrlMode: overrides.ctrlMode ?? "off",
      altMode: overrides.altMode ?? "off",
      onToggleCtrl,
      onToggleAlt,
      onKey,
      onHideKeyboard,
    },
  });
  mounted.push(instance);
  flushSync();
  return { target, instance, onToggleCtrl, onToggleAlt, onKey, onHideKeyboard };
}

describe("MobileTerminalBar", () => {
  test("renders buttons in order and dispatches direct keys and Hide keyboard", () => {
    const { target, onKey, onHideKeyboard } = renderBar();
    const buttons = [...target.querySelectorAll<HTMLButtonElement>("button")];
    expect(buttons.map((b) => b.dataset.mobileKey)).toEqual([
      "esc",
      "tab",
      "ctrl",
      "alt",
      "ctrl-c",
      "ctrl-d",
      "left",
      "down",
      "up",
      "right",
      "hide-keyboard",
    ]);
    expect(buttons.every((b) => b.tabIndex === -1)).toBe(true);

    target.querySelector<HTMLButtonElement>('[data-mobile-key="esc"]')!.click();
    target.querySelector<HTMLButtonElement>('[data-mobile-key="tab"]')!.click();
    target.querySelector<HTMLButtonElement>('[data-mobile-key="ctrl-c"]')!.click();
    target.querySelector<HTMLButtonElement>('[data-mobile-key="ctrl-d"]')!.click();
    expect(onKey).toHaveBeenCalledTimes(4);
    expect(vi.mocked(onKey).mock.calls.map(([k]) => k)).toEqual(["esc", "tab", "ctrl-c", "ctrl-d"]);

    target.querySelector<HTMLButtonElement>('[data-mobile-key="hide-keyboard"]')!.click();
    expect(onHideKeyboard).toHaveBeenCalledTimes(1);
  });

  test("reflects off, oneshot, and locked states on Ctrl and Alt buttons", () => {
    const off = renderBar({ ctrlMode: "off", altMode: "off" });
    const ctrlOff = off.target.querySelector<HTMLButtonElement>('[data-mobile-key="ctrl"]')!;
    const altOff = off.target.querySelector<HTMLButtonElement>('[data-mobile-key="alt"]')!;
    expect(ctrlOff.getAttribute("aria-pressed")).toBe("false");
    expect(altOff.getAttribute("aria-pressed")).toBe("false");
    expect(ctrlOff.classList.contains("active")).toBe(false);

    ctrlOff.click();
    altOff.click();
    expect(off.onToggleCtrl).toHaveBeenCalledTimes(1);
    expect(off.onToggleAlt).toHaveBeenCalledTimes(1);

    const oneshot = renderBar({ ctrlMode: "oneshot", altMode: "locked" });
    const ctrlOneshot = oneshot.target.querySelector<HTMLButtonElement>('[data-mobile-key="ctrl"]')!;
    const altLocked = oneshot.target.querySelector<HTMLButtonElement>('[data-mobile-key="alt"]')!;
    expect(ctrlOneshot.getAttribute("aria-pressed")).toBe("true");
    expect(ctrlOneshot.dataset.latchMode).toBe("oneshot");
    expect(ctrlOneshot.classList.contains("active")).toBe(true);
    expect(ctrlOneshot.classList.contains("locked")).toBe(false);

    expect(altLocked.getAttribute("aria-pressed")).toBe("true");
    expect(altLocked.dataset.latchMode).toBe("locked");
    expect(altLocked.classList.contains("active")).toBe(true);
    expect(altLocked.classList.contains("locked")).toBe(true);
  });

  test("auto-repeats arrow buttons on press-and-hold, suppresses duplicate click, and cleans up on pointerup and unmount", () => {
    vi.useFakeTimers();
    const { target, instance, onKey } = renderBar();
    const leftBtn = target.querySelector<HTMLButtonElement>('[data-mobile-key="left"]')!;
    const upBtn = target.querySelector<HTMLButtonElement>('[data-mobile-key="up"]')!;

    const downEvent = new MouseEvent("pointerdown", { bubbles: true, cancelable: true, button: 0 });
    leftBtn.dispatchEvent(downEvent);
    expect(downEvent.defaultPrevented).toBe(true);
    expect(onKey).toHaveBeenCalledTimes(1);
    expect(onKey).toHaveBeenLastCalledWith("left");

    vi.advanceTimersByTime(349);
    expect(onKey).toHaveBeenCalledTimes(1);

    vi.advanceTimersByTime(1);
    expect(onKey).toHaveBeenCalledTimes(2);

    vi.advanceTimersByTime(65 * 3);
    expect(onKey).toHaveBeenCalledTimes(5);

    leftBtn.dispatchEvent(new MouseEvent("pointerup", { bubbles: true, cancelable: true, button: 0 }));
    // Synthesized click at end of tap must not double-send the arrow.
    leftBtn.click();
    expect(onKey).toHaveBeenCalledTimes(5);

    vi.advanceTimersByTime(500);
    expect(onKey).toHaveBeenCalledTimes(5);

    // Unmounting while held cancels pending timers cleanly.
    upBtn.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, cancelable: true, button: 0 }));
    expect(onKey).toHaveBeenCalledTimes(6);
    unmount(instance);
    mounted.pop();
    vi.advanceTimersByTime(1000);
    expect(onKey).toHaveBeenCalledTimes(6);
  });

  test("prevents mousedown and pointerdown default on every button so focused input stays focused", () => {
    const focusedInput = document.createElement("textarea");
    document.body.appendChild(focusedInput);
    focusedInput.focus();
    expect(document.activeElement).toBe(focusedInput);

    const { target } = renderBar();
    const buttons = [...target.querySelectorAll<HTMLButtonElement>("button")];
    expect(buttons.length).toBe(11);

    for (const button of buttons) {
      const mousedown = new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0 });
      button.dispatchEvent(mousedown);
      expect(mousedown.defaultPrevented).toBe(true);
      expect(document.activeElement).toBe(focusedInput);

      const pointerdown = new MouseEvent("pointerdown", { bubbles: true, cancelable: true, button: 0 });
      button.dispatchEvent(pointerdown);
      expect(pointerdown.defaultPrevented).toBe(true);
      button.dispatchEvent(new MouseEvent("pointerup", { bubbles: true, cancelable: true, button: 0 }));
      expect(document.activeElement).toBe(focusedInput);
    }
  });
});
