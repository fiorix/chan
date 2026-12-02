// @vitest-environment jsdom

import { flushSync, mount, tick, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";
import { recordingContext2d, type CanvasOp } from "../__tests__/canvas";
import EmptyPaneWelcome from "./EmptyPaneWelcome.svelte";
import HamburgerMenu from "./HamburgerMenu.svelte";
import { LAUNCHER_SHOWN_ATTR } from "../state/keyboardOwner.svelte";
import { confirmState } from "../state/confirm.svelte";
import { anyMenuOpen, registerOpenMenu } from "../state/openMenus.svelte";
import {
  COVER_ROOT_ATTR,
  FULL_WINDOW_COVERS,
  overlayStack,
  setCoverBlocking,
} from "../state/store.svelte";
import type { EmptyPaneAnimationId } from "./emptyPaneAnimations";

const START_DELAY_MS = 2000;
const SAVED_ANIMATION_KEY = "chan.empty-pane-animation";

let mounted: Record<string, unknown> | null = null;

afterEach(() => {
  if (mounted) unmount(mounted);
  mounted = null;
  for (const cover of FULL_WINDOW_COVERS) setCoverBlocking(cover, false);
  overlayStack.ids = [];
  confirmState.open = false;
  document.body.innerHTML = "";
  window.sessionStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("EmptyPaneWelcome animation names", () => {
  test("handles animation keys only on its focused empty-pane surface", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
    const target = document.createElement("div");
    document.body.append(target);
    mounted = mount(EmptyPaneWelcome, {
      target,
      props: { animation: "sixfold-vortex" },
    });
    await tick();

    const welcome = target.querySelector<HTMLElement>(".welcome");
    expect(welcome).not.toBeNull();
    expect(document.activeElement).toBe(welcome);
    vi.advanceTimersByTime(START_DELAY_MS);
    flushSync();

    window.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "ArrowRight",
        cancelable: true,
      }),
    );
    await tick();
    expect(target.querySelector(".animation-name-flash")).toBeNull();
    expect(window.sessionStorage.getItem("chan.empty-pane-animation")).toBeNull();

    welcome?.focus();
    const appShortcut = new KeyboardEvent("keydown", {
      key: "k",
      code: "KeyK",
      ctrlKey: true,
      altKey: true,
      bubbles: true,
      cancelable: true,
    });
    welcome?.dispatchEvent(appShortcut);
    expect(appShortcut.defaultPrevented).toBe(false);

    expect(
      target.querySelector(".welcome-mark"),
      "mark while the field runs",
    ).toBeNull();
    welcome?.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "ArrowRight",
        bubbles: true,
        cancelable: true,
      }),
    );
    await tick();

    const flash = target.querySelector<HTMLElement>(
      ".animation-name-flash",
    );
    expect(flash?.textContent?.trim()).toBe("Radial Ribbons");
    expect(window.sessionStorage.getItem("chan.empty-pane-animation")).toBe(
      "radial-ribbons",
    );
    expect(
      target.querySelector(".welcome-mark"),
      "mark after a switch",
    ).toBeNull();

    welcome?.dispatchEvent(
      new KeyboardEvent("keydown", {
        key: "ArrowUp",
        bubbles: true,
        cancelable: true,
      }),
    );
    await tick();
    expect(
      target
        .querySelector<HTMLElement>(".animation-name-flash")
        ?.textContent?.trim(),
    ).toBe("Speed 1.4x");
    expect(welcome?.getAttribute("style")).toContain(
      "--canvas-animation-speed: 1.4",
    );
    expect(window.sessionStorage.getItem("chan.empty-pane-animation")).toBe(
      "radial-ribbons",
    );

    const end = new Event("animationend") as AnimationEvent;
    Object.defineProperty(end, "animationName", {
      configurable: true,
      value: "svelte-test-empty-pane-animation-name-flash",
    });
    flash?.dispatchEvent(end);
    await tick();

    expect(target.querySelector(".animation-name-flash")).toBeNull();
  });
});

interface Stage {
  target: HTMLElement;
  ops: CanvasOp[];
  getContext: ReturnType<typeof vi.spyOn>;
  requestFrame: ReturnType<typeof vi.fn>;
  cancelFrame: ReturnType<typeof vi.fn>;
  /// Run the frame callback requested last, at `timeMs`.
  runFrame(timeMs: number): void;
  intersect(isIntersecting: boolean): void;
  setHidden(hidden: boolean): void;
}

// A page the real runner can draw on: a controlled clock for timers, a
// recorded 2D context, and frame, intersection and visibility under the
// test's hand. No WebGL context exists here.
function stage(): Stage {
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  const { ctx, ops } = recordingContext2d();
  const getContext = vi
    .spyOn(HTMLCanvasElement.prototype, "getContext")
    .mockImplementation(((kind: string) =>
      kind === "2d" ? ctx : null) as never);
  vi.stubGlobal(
    "ResizeObserver",
    class {
      observe = vi.fn();
      disconnect = vi.fn();
    },
  );
  let onIntersection: (entries: { isIntersecting: boolean }[]) => void =
    () => {};
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      constructor(callback: typeof onIntersection) {
        onIntersection = callback;
      }
      observe = vi.fn();
      disconnect = vi.fn();
    },
  );
  const frames: FrameRequestCallback[] = [];
  const requestFrame = vi.fn((callback: FrameRequestCallback) =>
    frames.push(callback),
  );
  const cancelFrame = vi.fn();
  vi.stubGlobal("requestAnimationFrame", requestFrame);
  vi.stubGlobal("cancelAnimationFrame", cancelFrame);
  const setHidden = (hidden: boolean): void => {
    Object.defineProperty(document, "hidden", {
      configurable: true,
      value: hidden,
    });
  };
  setHidden(false);
  const target = document.createElement("div");
  document.body.append(target);
  return {
    target,
    ops,
    getContext,
    requestFrame,
    cancelFrame,
    runFrame: (timeMs) => frames.at(-1)?.(timeMs),
    intersect: (isIntersecting) => onIntersection([{ isIntersecting }]),
    setHidden,
  };
}

function show(
  target: HTMLElement,
  animation?: EmptyPaneAnimationId,
  startDelayMs?: number,
): void {
  mounted = mount(EmptyPaneWelcome, {
    target,
    props: {
      ...(animation ? { animation } : {}),
      ...(startDelayMs === undefined ? {} : { startDelayMs }),
    },
  });
  flushSync();
}

function wait(ms: number): void {
  vi.advanceTimersByTime(ms);
  flushSync();
}

describe("EmptyPaneWelcome start delay", () => {
  test("shows only the mark before the start delay and only the field after it", () => {
    const page = stage();
    show(page.target, "radial-ribbons");

    const mark = page.target.querySelector(".welcome-mark");
    expect(mark, "mark at 0 ms").not.toBeNull();
    // The fades are CSS, timed by the surface: in at once, out ending as
    // the field starts.
    const style = page.target.querySelector(".welcome")?.getAttribute("style");
    expect(style, "fade length").toContain("--welcome-mark-fade: 250ms");
    expect(style, "fade-out start").toContain(
      `--welcome-mark-out-delay: ${START_DELAY_MS - 250}ms`,
    );
    for (const elapsed of [0, START_DELAY_MS - 1]) {
      if (elapsed > 0) wait(elapsed);
      expect(
        page.target.querySelector("canvas"),
        `canvas at ${elapsed} ms`,
      ).toBeNull();
      expect(
        page.target.querySelector(".welcome-mark"),
        `mark at ${elapsed} ms`,
      ).toBe(mark);
      expect(page.getContext, `context at ${elapsed} ms`).not.toHaveBeenCalled();
      expect(page.requestFrame, `frame at ${elapsed} ms`).not.toHaveBeenCalled();
      expect(page.ops.length, `drawing at ${elapsed} ms`).toBe(0);
    }
    expect(
      page.target.querySelector(".welcome"),
      "the surface before the start",
    ).not.toBeNull();

    wait(1);

    expect(
      page.target.querySelector("canvas"),
      "canvas at the start",
    ).not.toBeNull();
    expect(
      page.target.querySelector(".welcome-mark"),
      "mark at the start",
    ).toBeNull();
    expect(page.getContext, "context at the start").toHaveBeenCalledWith("2d");
    expect(page.ops.length, "drawing at the start").toBeGreaterThan(0);
    expect(page.requestFrame, "frame at the start").toHaveBeenCalledTimes(1);

    const drawnAtStart = page.ops.length;
    page.runFrame(1000);
    expect(page.ops.length, "drawing after one frame").toBeGreaterThan(
      drawnAtStart,
    );
    expect(page.requestFrame, "frame after one frame").toHaveBeenCalledTimes(2);
  });

  test("a zero start delay starts in the first render with no timer", () => {
    const page = stage();
    show(page.target, "radial-ribbons", 0);

    expect(
      page.target.querySelector("canvas"),
      "canvas in the first render",
    ).not.toBeNull();
    expect(page.getContext, "context in the first render").toHaveBeenCalledWith(
      "2d",
    );
    expect(vi.getTimerCount(), "timers set for a zero delay").toBe(0);
    expect(
      page.target.querySelector(".welcome-mark"),
      "mark with no delay",
    ).toBeNull();
  });

  test("a shorter start delay times the mark's fade-out to end at the start", () => {
    const page = stage();
    show(page.target, "radial-ribbons", 1000);

    expect(
      page.target.querySelector(".welcome")?.getAttribute("style"),
      "fade-out start",
    ).toContain("--welcome-mark-out-delay: 750ms");
    wait(999);
    expect(
      page.target.querySelector(".welcome-mark"),
      "mark before the start",
    ).not.toBeNull();
    wait(1);
    expect(
      page.target.querySelector(".welcome-mark"),
      "mark at the start",
    ).toBeNull();
    expect(
      page.target.querySelector("canvas"),
      "canvas at the start",
    ).not.toBeNull();
  });

  test("chooses and saves no animation before the start delay", () => {
    const page = stage();
    vi.spyOn(Math, "random").mockReturnValue(0);
    show(page.target);

    wait(START_DELAY_MS - 1);
    expect(
      window.sessionStorage.getItem(SAVED_ANIMATION_KEY),
      "saved choice before the start",
    ).toBeNull();
    expect(page.getContext, "context before the start").not.toHaveBeenCalled();

    wait(1);
    expect(
      window.sessionStorage.getItem(SAVED_ANIMATION_KEY),
      "saved choice at the start",
    ).not.toBeNull();
    expect(
      page.target.querySelector("canvas"),
      "canvas at the start",
    ).not.toBeNull();
  });

  test("a welcome removed within the start delay never draws", () => {
    const page = stage();
    vi.spyOn(Math, "random").mockReturnValue(0);
    show(page.target);
    wait(START_DELAY_MS / 2);

    if (mounted) unmount(mounted);
    mounted = null;
    flushSync();
    expect(vi.getTimerCount(), "timers left after removal").toBe(0);
    wait(START_DELAY_MS * 5);

    expect(page.getContext, "context after removal").not.toHaveBeenCalled();
    expect(page.requestFrame, "frame after removal").not.toHaveBeenCalled();
    expect(page.ops.length, "drawing after removal").toBe(0);
    expect(
      window.sessionStorage.getItem(SAVED_ANIMATION_KEY),
      "saved choice after removal",
    ).toBeNull();
  });

  test("resumes at once after being out of view or hidden", () => {
    const page = stage();
    show(page.target, "radial-ribbons");
    wait(START_DELAY_MS);
    expect(page.requestFrame, "frame at the start").toHaveBeenCalledTimes(1);

    page.intersect(false);
    expect(page.cancelFrame, "stop out of view").toHaveBeenCalledTimes(1);
    page.intersect(true);
    expect(page.requestFrame, "resume in view").toHaveBeenCalledTimes(2);

    page.setHidden(true);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(page.cancelFrame, "stop while hidden").toHaveBeenCalledTimes(2);
    page.setHidden(false);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(page.requestFrame, "resume when shown").toHaveBeenCalledTimes(3);

    flushSync();
    expect(
      page.target.querySelector("canvas"),
      "canvas after the resumes",
    ).not.toBeNull();
    expect(vi.getTimerCount(), "timers pending after the start").toBe(0);
  });

  test("under reduced motion the one still frame also waits for the start delay", () => {
    const page = stage();
    vi.stubGlobal(
      "matchMedia",
      vi.fn(() => ({
        matches: true,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    );
    show(page.target, "radial-ribbons");

    wait(START_DELAY_MS - 1);
    expect(page.ops.length, "still frame before the start").toBe(0);

    wait(1);
    expect(page.ops.length, "still frame at the start").toBeGreaterThan(0);
    expect(
      page.requestFrame,
      "frame loop under reduced motion",
    ).not.toHaveBeenCalled();
  });

  test("the animation keys do nothing before the start", async () => {
    const page = stage();
    show(page.target, "sixfold-vortex");
    const welcome = page.target.querySelector<HTMLElement>(".welcome");
    welcome?.focus();
    const press = async (key = "ArrowRight"): Promise<void> => {
      welcome?.dispatchEvent(
        new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }),
      );
      await tick();
      flushSync();
    };

    for (const [elapsed, key] of [
      [0, "ArrowRight"],
      [START_DELAY_MS / 2, "?"],
      [0, "ArrowLeft"],
      [0, "ArrowUp"],
    ] as const) {
      wait(elapsed);
      await press(key);
      expect(
        page.target.querySelector(".animation-name-flash"),
        `name flash for ${key} before the start`,
      ).toBeNull();
      expect(
        window.sessionStorage.getItem(SAVED_ANIMATION_KEY),
        `saved choice for ${key} before the start`,
      ).toBeNull();
      expect(
        page.target.querySelector("canvas"),
        `canvas for ${key} before the start`,
      ).toBeNull();
    }

    wait(START_DELAY_MS / 2);
    await press();
    expect(
      page.target
        .querySelector<HTMLElement>(".animation-name-flash")
        ?.textContent?.trim(),
      "name flash after the start",
    ).toBe("Radial Ribbons");
  });
});

describe("EmptyPaneWelcome and the keyboard's owner", () => {
  async function mountWelcome(): Promise<HTMLElement> {
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockReturnValue(null);
    const target = document.createElement("div");
    document.body.append(target);
    mounted = mount(EmptyPaneWelcome, { target, props: { animation: "sixfold-vortex" } });
    await tick();
    await Promise.resolve();
    return target.querySelector<HTMLElement>(".welcome")!;
  }

  test("takes no keyboard under the Computers launcher", async () => {
    document.documentElement.setAttribute(LAUNCHER_SHOWN_ATTR, "");
    try {
      const welcome = await mountWelcome();
      expect(document.activeElement, "the launcher keeps the window's first responder").not.toBe(welcome);
    } finally {
      document.documentElement.removeAttribute(LAUNCHER_SHOWN_ATTR);
    }
  });

  test("takes no keyboard under a cover over the window", async () => {
    const cover = document.body.appendChild(document.createElement("div"));
    cover.setAttribute(COVER_ROOT_ATTR, "reconnect");
    setCoverBlocking("reconnect", true);
    try {
      const welcome = await mountWelcome();
      expect(document.activeElement, "the cover holds the keyboard").not.toBe(welcome);
    } finally {
      setCoverBlocking("reconnect", false);
      cover.remove();
    }
  });
});

describe("EmptyPaneWelcome cover, deck, and menu pausing", () => {
  test("raising any full-window cover pauses a running animation on its frozen canvas and lowering resumes", () => {
    const page = stage();
    show(page.target, "radial-ribbons");
    wait(START_DELAY_MS);
    const canvasBefore = page.target.querySelector("canvas");
    expect(canvasBefore).not.toBeNull();
    expect(page.requestFrame).toHaveBeenCalledTimes(1);

    let expectedCancels = 0;
    let expectedRequests = 1;
    for (const cover of FULL_WINDOW_COVERS) {
      setCoverBlocking(cover, true);
      flushSync();
      expectedCancels += 1;
      expect(page.cancelFrame, `pause on ${cover}`).toHaveBeenCalledTimes(expectedCancels);
      expect(page.target.querySelector("canvas"), `frozen canvas kept on ${cover}`).toBe(canvasBefore);

      setCoverBlocking(cover, false);
      flushSync();
      expectedRequests += 1;
      expect(page.requestFrame, `resume after ${cover}`).toHaveBeenCalledTimes(expectedRequests);
      expect(page.target.querySelector("canvas"), `same canvas after ${cover}`).toBe(canvasBefore);
    }
    expect(vi.getTimerCount(), "no start timers left after pause/resume").toBe(0);
  });

  test("defers the start while a cover is up on mount or raised before the delay ends", () => {
    const page = stage();
    setCoverBlocking("reconnect", true);
    show(page.target);
    wait(START_DELAY_MS * 3);

    expect(page.target.querySelector("canvas"), "no canvas while covered on mount").toBeNull();
    expect(page.getContext, "no context while covered on mount").not.toHaveBeenCalled();
    expect(page.requestFrame, "no rAF while covered on mount").not.toHaveBeenCalled();
    expect(window.sessionStorage.getItem(SAVED_ANIMATION_KEY), "no choice saved while covered").toBeNull();
    expect(vi.getTimerCount(), "no start timer armed under cover").toBe(0);

    setCoverBlocking("reconnect", false);
    flushSync();
    wait(START_DELAY_MS - 1);
    expect(page.target.querySelector("canvas"), "still waits start delay after cover lowers").toBeNull();
    wait(1);
    expect(page.target.querySelector("canvas"), "starts after cover lowers").not.toBeNull();
    expect(page.requestFrame, "rAF starts after cover lowers").toHaveBeenCalledTimes(1);

    // Mid-delay cover cancels the pending start until the cover drops.
    if (mounted) unmount(mounted);
    mounted = null;
    page.target.innerHTML = "";
    page.getContext.mockClear();
    page.requestFrame.mockClear();
    window.sessionStorage.clear();

    show(page.target, "radial-ribbons");
    wait(START_DELAY_MS / 2);
    setCoverBlocking("reconnect", true);
    flushSync();
    wait(START_DELAY_MS * 3);
    expect(page.target.querySelector("canvas"), "no canvas when covered mid-delay").toBeNull();
    expect(page.getContext, "no context when covered mid-delay").not.toHaveBeenCalled();
    expect(page.requestFrame, "no rAF when covered mid-delay").not.toHaveBeenCalled();

    setCoverBlocking("reconnect", false);
    flushSync();
    wait(START_DELAY_MS);
    expect(page.target.querySelector("canvas"), "starts once mid-delay cover lowers").not.toBeNull();
    expect(page.requestFrame).toHaveBeenCalledTimes(1);
  });

  test("command deck, modal dialog, and HamburgerMenu pause a running animation and resume on close", () => {
    const page = stage();
    show(page.target, "radial-ribbons");
    wait(START_DELAY_MS);
    const canvasBefore = page.target.querySelector("canvas");
    expect(canvasBefore).not.toBeNull();
    expect(page.requestFrame).toHaveBeenCalledTimes(1);

    // Command deck overlay.
    overlayStack.ids = ["launcher"];
    flushSync();
    expect(page.cancelFrame, "deck pauses").toHaveBeenCalledTimes(1);
    expect(page.target.querySelector("canvas")).toBe(canvasBefore);
    overlayStack.ids = [];
    flushSync();
    expect(page.requestFrame, "closing deck resumes").toHaveBeenCalledTimes(2);

    // Modal dialog.
    confirmState.open = true;
    flushSync();
    expect(page.cancelFrame, "modal dialog pauses").toHaveBeenCalledTimes(2);
    confirmState.open = false;
    flushSync();
    expect(page.requestFrame, "closing dialog resumes").toHaveBeenCalledTimes(3);

    // Real HamburgerMenu popover.
    const menuHost = document.createElement("div");
    document.body.append(menuHost);
    const menu = mount(HamburgerMenu, { target: menuHost });
    flushSync();
    try {
      const trigger = menuHost.querySelector<HTMLButtonElement>(".hamburger-trigger");
      expect(trigger).not.toBeNull();
      trigger!.click();
      flushSync();
      expect(document.querySelector('[role="menu"]'), "menu opened").not.toBeNull();
      expect(page.cancelFrame, "opening menu pauses").toHaveBeenCalledTimes(3);
      expect(page.target.querySelector("canvas")).toBe(canvasBefore);

      // HamburgerMenu calls one-shot requestAnimationFrame to refine its own
      // popover position on open; record the count after open so the resume
      // checks isolate EmptyPaneWelcome's animation frames.
      const framesAfterMenuOpen = page.requestFrame.mock.calls.length;

      // Raising a cover while the menu is open keeps it paused after the menu closes.
      setCoverBlocking("reconnect", true);
      flushSync();
      trigger!.click();
      flushSync();
      expect(document.querySelector('[role="menu"]'), "menu closed").toBeNull();
      expect(page.requestFrame, "stays paused while cover remains up").toHaveBeenCalledTimes(framesAfterMenuOpen);

      setCoverBlocking("reconnect", false);
      flushSync();
      expect(page.requestFrame, "resumes once both menu and cover clear").toHaveBeenCalledTimes(framesAfterMenuOpen + 1);
    } finally {
      unmount(menu);
      menuHost.remove();
    }
  });

  test("reduced-motion and hidden-page paths stay unchanged across cover pause and resume", () => {
    const page = stage();
    show(page.target, "radial-ribbons");
    wait(START_DELAY_MS);
    expect(page.requestFrame).toHaveBeenCalledTimes(1);

    // Hidden page stays stopped even after a cover raises and lowers.
    page.setHidden(true);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(page.cancelFrame).toHaveBeenCalledTimes(1);
    setCoverBlocking("reconnect", true);
    flushSync();
    setCoverBlocking("reconnect", false);
    flushSync();
    expect(page.requestFrame, "hidden page does not resume on cover lower").toHaveBeenCalledTimes(1);
    page.setHidden(false);
    document.dispatchEvent(new Event("visibilitychange"));
    expect(page.requestFrame, "resumes when page becomes visible").toHaveBeenCalledTimes(2);

    // Reduced motion draws one still frame and never starts rAF after cover pause/resume.
    if (mounted) unmount(mounted);
    mounted = null;
    page.target.innerHTML = "";
    page.requestFrame.mockClear();
    page.ops.length = 0;
    vi.stubGlobal(
      "matchMedia",
      vi.fn(() => ({
        matches: true,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    );
    show(page.target, "radial-ribbons");
    wait(START_DELAY_MS);
    expect(page.ops.length).toBeGreaterThan(0);
    expect(page.requestFrame).not.toHaveBeenCalled();

    setCoverBlocking("reconnect", true);
    flushSync();
    setCoverBlocking("reconnect", false);
    flushSync();
    expect(page.requestFrame, "reduced motion never starts rAF").not.toHaveBeenCalled();
  });

  test("an open HamburgerMenu defers an unstarted welcome, and unmounting while covered clears pause state", () => {
    const page = stage();
    const menuHost = document.createElement("div");
    document.body.append(menuHost);
    const menu = mount(HamburgerMenu, { target: menuHost });
    flushSync();
    try {
      menuHost.querySelector<HTMLButtonElement>(".hamburger-trigger")!.click();
      flushSync();
      // Ignore HamburgerMenu's own one-shot popover-clamp rAF from open.
      page.requestFrame.mockClear();
      show(page.target, "radial-ribbons");
      wait(START_DELAY_MS * 2);
      expect(page.target.querySelector("canvas"), "menu defers start").toBeNull();
      expect(page.getContext, "no context while menu open before start").not.toHaveBeenCalled();
      expect(page.requestFrame, "no rAF while menu open before start").not.toHaveBeenCalled();

      // Unmounting an open menu releases its hold and lets the welcome start.
      unmount(menu);
      flushSync();
      wait(START_DELAY_MS);
      expect(page.target.querySelector("canvas"), "starts after menu unmounts").not.toBeNull();
      expect(page.requestFrame).toHaveBeenCalledTimes(1);
    } finally {
      menuHost.remove();
    }

    // Unmounting while a cover holds pause must not leave later welcomes stuck paused.
    setCoverBlocking("reconnect", true);
    flushSync();
    expect(page.cancelFrame).toHaveBeenCalledTimes(1);
    if (mounted) unmount(mounted);
    mounted = null;
    setCoverBlocking("reconnect", false);
    flushSync();

    page.target.innerHTML = "";
    page.requestFrame.mockClear();
    show(page.target, "radial-ribbons", 0);
    expect(page.requestFrame, "fresh welcome animates after prior covered unmount").toHaveBeenCalledTimes(1);
  });

  test("F1/P1: unmounting one of two covered empty panes keeps the surviving pane paused until the cover lowers", () => {
    const page = stage();
    const targetA = document.createElement("div");
    const targetB = document.createElement("div");
    document.body.append(targetA, targetB);
    const welcomeA = mount(EmptyPaneWelcome, { target: targetA, props: { animation: "radial-ribbons" } });
    const welcomeB = mount(EmptyPaneWelcome, { target: targetB, props: { animation: "radial-ribbons" } });
    flushSync();
    let mountedA = true;
    try {
      wait(START_DELAY_MS);
      expect(page.requestFrame, "both panes start").toHaveBeenCalledTimes(2);

      setCoverBlocking("reconnect", true);
      flushSync();
      expect(page.cancelFrame, "both panes pause under cover").toHaveBeenCalledTimes(2);

      const opsWhilePaused = page.ops.length;
      unmount(welcomeA);
      mountedA = false;
      flushSync();
      expect(page.requestFrame, "unmounting first pane does not resume surviving pane under cover").toHaveBeenCalledTimes(2);
      expect(page.ops.length, "surviving pane draws nothing under cover").toBe(opsWhilePaused);

      setCoverBlocking("reconnect", false);
      flushSync();
      expect(page.requestFrame, "surviving pane resumes once cover lowers").toHaveBeenCalledTimes(3);
      page.runFrame(1000);
      expect(page.ops.length, "surviving pane draws after cover lowers").toBeGreaterThan(opsWhilePaused);
    } finally {
      if (mountedA) unmount(welcomeA);
      unmount(welcomeB);
      targetA.remove();
      targetB.remove();
    }
  });

  test("F2/P2: defers the mark alongside a deferred start so the pane is never blank after a cover lowers", () => {
    const page = stage();
    // Case 1: mounted under a cover that outlasts the 2 s delay.
    setCoverBlocking("reconnect", true);
    show(page.target, "radial-ribbons");
    expect(page.target.querySelector(".welcome-mark"), "no mark burning its fade while covered at mount").toBeNull();
    wait(5000);
    expect(page.target.querySelector(".welcome-mark"), "still no mark after 5 s under cover").toBeNull();
    expect(page.target.querySelector("canvas"), "no canvas while covered").toBeNull();

    setCoverBlocking("reconnect", false);
    flushSync();
    const markAfterMountCover = page.target.querySelector(".welcome-mark");
    expect(markAfterMountCover, "fresh mark mounts when cover lowers").not.toBeNull();
    expect(page.target.querySelector(".welcome")?.getAttribute("style")).toContain(
      `--welcome-mark-out-delay: ${START_DELAY_MS - 250}ms`,
    );
    expect(page.target.querySelector("canvas"), "canvas waits for delay").toBeNull();

    wait(START_DELAY_MS - 100);
    expect(page.target.querySelector(".welcome-mark"), "fresh mark stays through 1.9 s").toBe(markAfterMountCover);
    expect(page.target.querySelector("canvas"), "no canvas at 1.9 s").toBeNull();

    wait(100);
    expect(page.target.querySelector(".welcome-mark"), "mark leaves as field starts").toBeNull();
    expect(page.target.querySelector("canvas"), "canvas starts at 2.0 s").not.toBeNull();

    // Case 2: mounted uncovered, then covered mid-delay for 5 s; lowering mounts a fresh mark node.
    if (mounted) unmount(mounted);
    mounted = null;
    page.target.innerHTML = "";
    page.requestFrame.mockClear();

    show(page.target, "radial-ribbons");
    const initialMark = page.target.querySelector(".welcome-mark");
    expect(initialMark, "initial mark before mid-delay cover").not.toBeNull();
    wait(START_DELAY_MS / 2);

    setCoverBlocking("reconnect", true);
    flushSync();
    expect(page.target.querySelector(".welcome-mark"), "mark unmounts while covered mid-delay").toBeNull();
    wait(5000);
    expect(page.target.querySelector("canvas"), "no canvas during mid-delay cover").toBeNull();

    setCoverBlocking("reconnect", false);
    flushSync();
    const restartedMark = page.target.querySelector(".welcome-mark");
    expect(restartedMark, "new mark mounts when mid-delay cover lowers").not.toBeNull();
    expect(restartedMark, "new mark DOM node restarts CSS fade in sync with timer").not.toBe(initialMark);

    wait(START_DELAY_MS - 100);
    expect(page.target.querySelector(".welcome-mark")).toBe(restartedMark);
    expect(page.target.querySelector("canvas")).toBeNull();

    wait(100);
    expect(page.target.querySelector(".welcome-mark")).toBeNull();
    expect(page.target.querySelector("canvas")).not.toBeNull();
  });

  test("zero-delay welcome defers start under a cover and menu release is idempotent", () => {
    const page = stage();
    setCoverBlocking("reconnect", true);
    show(page.target, "radial-ribbons", 0);
    expect(page.target.querySelector("canvas"), "zero-delay welcome stays unstarted under cover").toBeNull();
    expect(page.getContext).not.toHaveBeenCalled();
    expect(page.requestFrame).not.toHaveBeenCalled();

    setCoverBlocking("reconnect", false);
    flushSync();
    expect(page.target.querySelector("canvas"), "zero-delay welcome starts once cover lowers").not.toBeNull();
    expect(page.requestFrame).toHaveBeenCalledTimes(1);
    expect(vi.getTimerCount(), "no timers for zero-delay start").toBe(0);

    // Calling one menu's release twice must not drop another open menu's hold.
    const releaseFirst = registerOpenMenu();
    const releaseSecond = registerOpenMenu();
    try {
      releaseFirst();
      releaseFirst();
      expect(anyMenuOpen(), "second menu still holds after duplicate first release").toBe(true);
    } finally {
      releaseSecond();
    }
    expect(anyMenuOpen(), "cleared once both menus release").toBe(false);
  });
});
