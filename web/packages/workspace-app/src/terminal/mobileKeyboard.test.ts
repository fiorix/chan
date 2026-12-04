import { readFileSync } from "node:fs";
import { Terminal } from "@chan/ghostty-web-ng";
import { GhosttyVt } from "@chan/ghostty-web-ng/vt";
import { afterEach, beforeAll, describe, expect, test, vi } from "vitest";
import { SoftwareCanvasContext } from "../__tests__/softwareCanvas";
import { installGhosttyKeyParity } from "./ghosttyKeys";
import {
  consumeLatchMode,
  cycleLatchMode,
  encodeLatchedTextInput,
  encodeMobileBarKey,
  installMobileLatchCapture,
  installVisualViewportInset,
  isMobileTouchHost,
  resetMobileComposition,
  onSoftKeyboard,
  SOFT_KEYBOARD_MIN_PX,
  startSoftKeyboardWatch,
  watchSoftKeyboard,
  type LatchMode,
  type VisualViewportDocument,
  type VisualViewportLike,
  type VisualViewportWindow,
} from "./mobileKeyboard";

const VENDORED = "../ghostty-web-ng/vendor/ghostty-vt/ghostty-vt.wasm";
let vendored: WebAssembly.Module;
const openedTerminals: Terminal[] = [];

beforeAll(async () => {
  vendored = await WebAssembly.compile(readFileSync(VENDORED));
});

afterEach(() => {
  for (const term of openedTerminals.splice(0)) term.dispose();
  document.body.innerHTML = "";
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("isMobileTouchHost", () => {
  test("matches iOS, iPadOS desktop-class UA, and Android", () => {
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Mobile/15E148",
        platform: "iPhone",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (iPad; CPU OS 17_4 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.4 Mobile/15E148 Safari/604.1",
        platform: "iPad",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
        platform: "MacIntel",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
    expect(
      isMobileTouchHost({
        userAgent: "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 Chrome/124.0 Mobile Safari/537.36",
        platform: "Linux armv81",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (Linux; Android 15; Pixel Tablet) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.6778.200 Safari/537.36",
        platform: "Linux aarch64",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (Linux; Android 14; SM-S928B) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/25.0 Chrome/121.0.0.0 Mobile Safari/537.36",
        platform: "Linux armv81",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (Linux; Android 15; Pixel 8 Build/AP3A.241005.015; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/131.0.6778.200 Mobile Safari/537.36",
        platform: "Linux armv81",
        maxTouchPoints: 5,
      }),
    ).toBe(true);
  });

  test("returns false on desktop platforms and default jsdom", () => {
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (X11; CrOS x86_64 14541.0.0) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        platform: "Linux x86_64",
        maxTouchPoints: 10,
      }),
    ).toBe(false);
    expect(
      isMobileTouchHost({
        userAgent:
          "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko)",
        platform: "MacIntel",
        maxTouchPoints: 0,
      }),
    ).toBe(false);
    expect(
      isMobileTouchHost({
        userAgent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
        platform: "Win32",
        maxTouchPoints: 10,
      }),
    ).toBe(false);
    expect(
      isMobileTouchHost({
        userAgent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36",
        platform: "Linux x86_64",
        maxTouchPoints: 0,
      }),
    ).toBe(false);
    expect(isMobileTouchHost()).toBe(false);
    expect(isMobileTouchHost(undefined)).toBe(false);
  });
});

describe("installVisualViewportInset", () => {
  function makeViewportHarness(opts?: {
    mobile?: boolean;
    innerHeight?: number;
    innerWidth?: number;
    height?: number;
    offsetTop?: number;
    android?: boolean;
  }) {
    const vvListeners = new Map<string, Set<() => void>>();
    const winListeners = new Map<string, Set<() => void>>();
    const vars = new Map<string, string>();
    const scrollTo = vi.fn<(x: number, y: number) => void>();

    const state = {
      innerHeight: opts?.innerHeight ?? 844,
      innerWidth: opts?.innerWidth ?? 390,
      height: opts?.height ?? 844,
      offsetTop: opts?.offsetTop ?? 0,
      scale: 1,
    };

    const vv: VisualViewportLike = {
      get height() {
        return state.height;
      },
      get offsetTop() {
        return state.offsetTop;
      },
      get scale() {
        return state.scale;
      },
      addEventListener(type, listener) {
        if (!vvListeners.has(type)) vvListeners.set(type, new Set());
        vvListeners.get(type)!.add(listener);
      },
      removeEventListener(type, listener) {
        vvListeners.get(type)?.delete(listener);
      },
    };

    const win: VisualViewportWindow = {
      get innerHeight() {
        return state.innerHeight;
      },
      get innerWidth() {
        return state.innerWidth;
      },
      visualViewport: vv,
      navigator: opts?.android
        ? { userAgent: "Mozilla/5.0 (Linux; Android 15; Pixel 9) Chrome/131.0 Mobile", platform: "Linux aarch64", maxTouchPoints: 5 }
        : opts?.mobile
        ? { userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X)", platform: "iPhone", maxTouchPoints: 5 }
        : { userAgent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)", platform: "MacIntel", maxTouchPoints: 0 },
      scrollTo,
      addEventListener(type, listener) {
        if (!winListeners.has(type)) winListeners.set(type, new Set());
        winListeners.get(type)!.add(listener);
      },
      removeEventListener(type, listener) {
        winListeners.get(type)?.delete(listener);
      },
    };

    const doc: VisualViewportDocument = {
      documentElement: {
        style: {
          setProperty(name, value) {
            vars.set(name, value);
          },
          removeProperty(name) {
            vars.delete(name);
          },
        },
      },
    };

    return {
      state,
      vars,
      scrollTo,
      vvListeners,
      winListeners,
      win,
      doc,
      emitVv(type: "resize" | "scroll") {
        for (const fn of vvListeners.get(type) ?? []) fn();
      },
      emitWinResize() {
        for (const fn of winListeners.get("resize") ?? []) fn();
      },
    };
  }

  test("is a safe no-op when visualViewport is absent", () => {
    const vars = new Map<string, string>();
    const stop = installVisualViewportInset(
      {
        innerHeight: 800,
        visualViewport: null,
        scrollTo: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
      },
      {
        documentElement: {
          style: {
            setProperty: (k, v) => vars.set(k, v),
            removeProperty: (k) => {
              vars.delete(k);
            },
          },
        },
      },
    );
    expect(vars.has("--vv-keyboard-inset")).toBe(false);
    expect(() => stop()).not.toThrow();
  });

  test("computes --vv-keyboard-inset, resets mobile scroll on positive offsetTop, and cleans up", () => {
    const h = makeViewportHarness({ mobile: true, innerHeight: 844, height: 844, offsetTop: 0 });
    const stop = installVisualViewportInset(h.win, h.doc);

    expect(h.vars.get("--vv-keyboard-inset")).toBe("0px");
    expect(h.scrollTo).not.toHaveBeenCalled();

    // Soft keyboard rises to 336px height occlusion.
    h.state.height = 508;
    h.emitVv("resize");
    expect(h.vars.get("--vv-keyboard-inset")).toBe("336px");
    expect(h.scrollTo).not.toHaveBeenCalled();

    // WKWebView scrolls layout viewport upward by 42px to reveal hidden input.
    h.state.offsetTop = 42;
    h.emitVv("scroll");
    expect(h.vars.get("--vv-keyboard-inset")).toBe("294px");
    expect(h.scrollTo).toHaveBeenCalledWith(0, 0);

    // Orientation or window resize updates inset and clamps negative values to 0px.
    h.state.offsetTop = 0;
    h.state.innerHeight = 390;
    h.state.height = 400;
    h.emitWinResize();
    expect(h.vars.get("--vv-keyboard-inset")).toBe("0px");

    stop();
    expect(h.vars.has("--vv-keyboard-inset")).toBe(false);
    expect(h.vvListeners.get("resize")?.size ?? 0).toBe(0);
    expect(h.vvListeners.get("scroll")?.size ?? 0).toBe(0);
    expect(h.winListeners.get("resize")?.size ?? 0).toBe(0);
  });

  test("does not call scrollTo on desktop hosts when visualViewport has an offsetTop", () => {
    const h = makeViewportHarness({ mobile: false, innerHeight: 900, height: 600, offsetTop: 50 });
    const stop = installVisualViewportInset(h.win, h.doc);
    expect(h.vars.get("--vv-keyboard-inset")).toBe("250px");
    expect(h.scrollTo).not.toHaveBeenCalled();
    stop();
  });

  describe("watchSoftKeyboard", () => {
    test("follows a soft keyboard over the visual viewport, as on iOS, wherever the page scrolls", () => {
      const h = makeViewportHarness({ mobile: true, innerHeight: 844, height: 844 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      expect(seen).toEqual([false]);

      h.state.height = 508;
      h.emitVv("resize");
      expect(seen).toEqual([false, true]);

      // The layout viewport scrolled to reveal the caret: still up.
      h.state.offsetTop = 336;
      h.emitVv("resize");
      expect(seen).toEqual([false, true]);

      h.state.offsetTop = 0;
      h.state.height = 844;
      h.emitVv("resize");
      expect(seen).toEqual([false, true, false]);
      stop();
    });

    test("sees an iOS keyboard already up when it starts", () => {
      const h = makeViewportHarness({ mobile: true, innerHeight: 844, height: 508 });
      const seen: boolean[] = [];
      watchSoftKeyboard((up) => seen.push(up), h.win)();
      expect(seen).toEqual([true]);
    });

    test("reads no keyboard on iOS when the window itself shrinks or the page is zoomed", () => {
      const h = makeViewportHarness({ mobile: true, innerHeight: 1180, height: 1180 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      // Stage Manager: the window, and with it both viewports, gets shorter.
      h.state.innerHeight = 700;
      h.state.height = 700;
      h.emitWinResize();
      h.emitVv("resize");
      // A pinch zoom: the window's inner height and the visual viewport's
      // both count the zoomed page's pixels, half as many as at scale 1.
      h.state.scale = 2;
      h.state.innerHeight = 350;
      h.state.height = 350;
      h.state.offsetTop = 200;
      h.emitWinResize();
      h.emitVv("resize");
      expect(seen).toEqual([false]);
      // A keyboard while zoomed: 200 px of the screen, 100 zoomed pixels.
      h.state.height = 250;
      h.emitVv("resize");
      expect(seen).toEqual([false, true]);
      stop();
    });

    test("follows an IME that shrinks the whole page, as the Android app's padding does", () => {
      const h = makeViewportHarness({ android: true, innerHeight: 800, height: 800 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      h.state.innerHeight = 470;
      h.state.height = 470;
      h.emitWinResize();
      h.emitVv("resize");
      expect(seen).toEqual([false, true]);
      h.state.innerHeight = 800;
      h.state.height = 800;
      h.emitWinResize();
      expect(seen).toEqual([false, true, false]);
      stop();
    });

    test("reads a pinch zoom on Android as no keyboard, where the window keeps its height", () => {
      // Blink keeps the window's inner height at the layout's under a zoom.
      const h = makeViewportHarness({ android: true, innerHeight: 800, height: 800 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      h.state.scale = 1.25;
      h.state.height = 640;
      h.emitVv("resize");
      expect(seen).toEqual([false]);
      // The IME shrinks the page while zoomed.
      h.state.innerHeight = 470;
      h.state.height = 376;
      h.emitWinResize();
      h.emitVv("resize");
      expect(seen).toEqual([false, true]);
      stop();
    });

    test("does not count the bar iPadOS shows over a hardware keyboard", () => {
      const h = makeViewportHarness({ mobile: true, innerHeight: 1180, height: 1180 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      h.state.height = 1180 - (SOFT_KEYBOARD_MIN_PX - 1);
      h.emitVv("resize");
      expect(seen).toEqual([false]);
      h.state.height = 1180 - SOFT_KEYBOARD_MIN_PX;
      h.emitVv("resize");
      expect(seen).toEqual([false, true]);
      stop();
    });

    test("keeps each width's full height on Android, so a rotation with the IME up still reads it", () => {
      const h = makeViewportHarness({ android: true, innerHeight: 800, innerWidth: 400, height: 800 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      const turn = (width: number, height: number): void => {
        h.state.innerWidth = width;
        h.state.innerHeight = height;
        h.state.height = height;
        h.emitWinResize();
      };

      // Landscape and back with no keyboard: both full heights are known.
      turn(800, 400);
      turn(400, 800);
      expect(seen).toEqual([false]);

      // Up in portrait, then turned with it up: the landscape height is no
      // baseline for itself.
      turn(400, 470);
      expect(seen).toEqual([false, true]);
      turn(800, 180);
      expect(seen).toEqual([false, true]);
      turn(800, 400);
      expect(seen).toEqual([false, true, false]);
      stop();
    });

    test("keeps the keyboard up through a rotation into a width not seen yet, until the IME goes", () => {
      const h = makeViewportHarness({ android: true, innerHeight: 800, innerWidth: 400, height: 800 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      // A device turning fires both the window's resize and the viewport's.
      const turn = (width: number, height: number): void => {
        h.state.innerWidth = width;
        h.state.innerHeight = height;
        h.state.height = height;
        h.emitWinResize();
        h.emitVv("resize");
      };
      turn(400, 470);
      expect(seen).toEqual([false, true]);
      // Turned with the IME up into a width never seen without it, through
      // a height partway into the turn.
      turn(800, 300);
      turn(800, 160);
      expect(seen).toEqual([false, true]);
      // The IME goes: its height rises, and becomes the width's full height.
      turn(800, 400);
      expect(seen).toEqual([false, true, false]);
      turn(800, 180);
      expect(seen).toEqual([false, true, false, true]);
      stop();
    });

    test("sees the next keyboard at a width whose carry outlived the turn back", () => {
      const h = makeViewportHarness({ android: true, innerHeight: 800, innerWidth: 400, height: 800 });
      const seen: boolean[] = [];
      const stop = watchSoftKeyboard((up) => seen.push(up), h.win);
      const turn = (width: number, height: number): void => {
        h.state.innerWidth = width;
        h.state.innerHeight = height;
        h.state.height = height;
        h.emitWinResize();
        h.emitVv("resize");
      };
      turn(400, 470);
      // Turned with the IME up into a width never seen, the IME going during
      // the turn, then back with no keyboard.
      turn(800, 400);
      turn(400, 800);
      expect(seen.at(-1)).toBe(false);
      const before = seen.length;
      // Turned again with no keyboard, then the IME comes up there.
      turn(800, 400);
      turn(800, 180);
      expect(seen.slice(before)).toEqual([true]);
      stop();
    });

    test("answers no keyboard without a visual viewport, and removes its listeners", () => {
      const seen: boolean[] = [];
      const none = watchSoftKeyboard((up) => seen.push(up), {
        innerHeight: 800,
        visualViewport: null,
        scrollTo: () => {},
        addEventListener: () => {},
        removeEventListener: () => {},
      });
      expect(seen).toEqual([false]);
      none();

      const h = makeViewportHarness({ mobile: true });
      const stop = watchSoftKeyboard(() => {}, h.win);
      stop();
      expect(h.vvListeners.get("resize")?.size ?? 0).toBe(0);
      expect(h.winListeners.get("resize")?.size ?? 0).toBe(0);
    });

    test("a stop tells the followers that a keyboard that was up is down", () => {
      const h = makeViewportHarness({ android: true, innerHeight: 800, height: 800 });
      const stopShared = startSoftKeyboardWatch(h.win);
      const heard: boolean[] = [];
      const unfollow = onSoftKeyboard((up) => heard.push(up));
      h.state.innerHeight = 470;
      h.state.height = 470;
      h.emitWinResize();
      expect(heard).toEqual([false, true]);
      stopShared();
      expect(heard).toEqual([false, true, false]);
      unfollow();
    });

    test("the app starts the shared watcher at boot on a touch host", () => {
      const app = readFileSync("src/App.svelte", "utf8");
      expect(app).toContain("if (isMobileTouchHost()) stopTrackers.push(startSoftKeyboardWatch());");
    });

    test("one shared watcher, started at boot, answers every follower from the heights it saw first", () => {
      const h = makeViewportHarness({ android: true, innerHeight: 800, height: 800 });
      const stopShared = startSoftKeyboardWatch(h.win);
      try {
        h.state.innerHeight = 470;
        h.state.height = 470;
        h.emitWinResize();
        // A follower that arrives with the IME already up hears it at once.
        const late: boolean[] = [];
        const stopLate = onSoftKeyboard((up) => late.push(up));
        expect(late).toEqual([true]);
        h.state.innerHeight = 800;
        h.state.height = 800;
        h.emitWinResize();
        expect(late).toEqual([true, false]);
        stopLate();
        h.state.innerHeight = 470;
        h.state.height = 470;
        h.emitWinResize();
        expect(late, "an unfollowed listener hears nothing").toEqual([true, false]);
      } finally {
        stopShared();
      }
      expect(h.winListeners.get("resize")?.size ?? 0).toBe(0);
    });
  });
});

describe("modifier latch state machine", () => {
  test("cycles off -> oneshot -> locked -> off and consumes only oneshot", () => {
    let mode: LatchMode = "off";
    mode = cycleLatchMode(mode);
    expect(mode).toBe("oneshot");
    expect(consumeLatchMode(mode)).toBe("off");

    // Second tap while oneshot locks it; consuming keys keeps it locked until third tap.
    mode = cycleLatchMode(mode);
    expect(mode).toBe("locked");
    expect(consumeLatchMode(mode)).toBe("locked");

    mode = cycleLatchMode(mode);
    expect(mode).toBe("off");
    expect(consumeLatchMode(mode)).toBe("off");
  });
});

describe("encodeMobileBarKey", () => {
  test("encodes Esc, Tab, ^C interrupt, and ^D closeIfExited", () => {
    expect(encodeMobileBarKey("esc")).toEqual({ data: "\x1b", interrupt: false, closeIfExited: false });
    expect(encodeMobileBarKey("esc", { alt: true })).toEqual({
      data: "\x1b\x1b",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeMobileBarKey("tab")).toEqual({ data: "\t", interrupt: false, closeIfExited: false });
    expect(encodeMobileBarKey("tab", { alt: true })).toEqual({
      data: "\x1b\t",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeMobileBarKey("ctrl-c")).toEqual({
      data: "\x03",
      interrupt: true,
      closeIfExited: false,
    });
    expect(encodeMobileBarKey("ctrl-d")).toEqual({
      data: "\x04",
      interrupt: false,
      closeIfExited: true,
    });
  });

  test("encodes arrows across DECCKM normal/application modes, Alt word motion, and Ctrl", () => {
    expect(encodeMobileBarKey("up", { applicationCursorMode: false }).data).toBe("\x1b[A");
    expect(encodeMobileBarKey("down", { applicationCursorMode: false }).data).toBe("\x1b[B");
    expect(encodeMobileBarKey("right", { applicationCursorMode: false }).data).toBe("\x1b[C");
    expect(encodeMobileBarKey("left", { applicationCursorMode: false }).data).toBe("\x1b[D");

    expect(encodeMobileBarKey("up", { applicationCursorMode: true }).data).toBe("\x1bOA");
    expect(encodeMobileBarKey("down", { applicationCursorMode: true }).data).toBe("\x1bOB");
    expect(encodeMobileBarKey("right", { applicationCursorMode: true }).data).toBe("\x1bOC");
    expect(encodeMobileBarKey("left", { applicationCursorMode: true }).data).toBe("\x1bOD");

    expect(encodeMobileBarKey("left", { alt: true }).data).toBe("\x1bb");
    expect(encodeMobileBarKey("right", { alt: true }).data).toBe("\x1bf");

    expect(encodeMobileBarKey("up", { ctrl: true }).data).toBe("\x1b[1;5A");
    expect(encodeMobileBarKey("down", { ctrl: true }).data).toBe("\x1b[1;5B");
    expect(encodeMobileBarKey("right", { ctrl: true }).data).toBe("\x1b[1;5C");
    expect(encodeMobileBarKey("left", { ctrl: true }).data).toBe("\x1b[1;5D");
  });
});

describe("encodeLatchedTextInput", () => {
  test("encodes latched Ctrl and Alt soft-keyboard characters", () => {
    expect(encodeLatchedTextInput("c", { ctrl: true, alt: false })).toEqual({
      data: "\x03",
      interrupt: true,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("z", { ctrl: true, alt: false })).toEqual({
      data: "\x1a",
      interrupt: true,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("d", { ctrl: true, alt: false })).toEqual({
      data: "\x04",
      interrupt: false,
      closeIfExited: true,
    });
    expect(encodeLatchedTextInput("d", { ctrl: true, alt: true })).toEqual({
      data: "\x1b\x04",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("r", { ctrl: true, alt: false })).toEqual({
      data: "\x12",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("[", { ctrl: true, alt: false })).toEqual({
      data: "\x1b",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("\\", { ctrl: true, alt: false })).toEqual({
      data: "\x1c",
      interrupt: true,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("]", { ctrl: true, alt: false })).toEqual({
      data: "\x1d",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("^", { ctrl: true, alt: false })?.data).toBe("\x1e");
    expect(encodeLatchedTextInput("6", { ctrl: true, alt: false })?.data).toBe("\x1e");
    expect(encodeLatchedTextInput("/", { ctrl: true, alt: false })?.data).toBe("\x1f");
    expect(encodeLatchedTextInput("_", { ctrl: true, alt: false })?.data).toBe("\x1f");
    expect(encodeLatchedTextInput("@", { ctrl: true, alt: false })?.data).toBe("\x00");
    expect(encodeLatchedTextInput(" ", { ctrl: true, alt: false })?.data).toBe("\x00");
    expect(encodeLatchedTextInput("f", { ctrl: false, alt: true })).toEqual({
      data: "\x1bf",
      interrupt: false,
      closeIfExited: false,
    });
    expect(encodeLatchedTextInput("c", { ctrl: false, alt: false })).toBeNull();
    expect(encodeLatchedTextInput("hello", { ctrl: false, alt: true })).toBeNull();
  });
});

describe("installMobileLatchCapture", () => {
  test("captures soft-keyboard beforeinput and suppresses duplicate beforeinput after keydown", () => {
    const host = document.createElement("div");
    const input = document.createElement("textarea");
    host.appendChild(input);

    let ctrl: LatchMode = "oneshot";
    let alt: LatchMode = "off";
    const received: Array<{ data: string; interrupt: boolean; closeIfExited: boolean }> = [];
    const downstream: string[] = [];

    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: alt !== "off" }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
        alt = consumeLatchMode(alt);
      },
      onEncoded: (encoded) => received.push(encoded),
    });

    host.addEventListener("beforeinput", () => downstream.push("beforeinput"), true);
    host.addEventListener("keydown", () => downstream.push("keydown"), true);

    // 1. iOS soft-keyboard flow: keydown 229 followed by insertText beforeinput.
    const kd229 = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(kd229, "keyCode", { value: 229 });
    input.dispatchEvent(kd229);
    const biSoft = new InputEvent("beforeinput", {
      inputType: "insertText",
      data: "c",
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biSoft);

    expect(biSoft.defaultPrevented).toBe(true);
    expect(ctrl).toBe("off");
    expect(received).toEqual([{ data: "\x03", interrupt: true, closeIfExited: false }]);
    expect(downstream).toEqual(["keydown"]);

    // 2. Keydown with printable key + matching follow-up beforeinput: encoded once, beforeinput suppressed.
    ctrl = "oneshot";
    const kdR = new KeyboardEvent("keydown", { key: "r", code: "KeyR", bubbles: true, cancelable: true });
    Object.defineProperty(kdR, "keyCode", { value: 82 });
    input.dispatchEvent(kdR);
    expect(kdR.defaultPrevented).toBe(true);
    expect(ctrl).toBe("off");
    expect(received).toHaveLength(2);
    expect(received[1]?.data).toBe("\x12");

    const biDuplicate = new InputEvent("beforeinput", {
      inputType: "insertText",
      data: "r",
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biDuplicate);
    expect(biDuplicate.defaultPrevented).toBe(true);
    expect(received).toHaveLength(2);
    expect(downstream).toEqual(["keydown"]);

    cleanup();
  });

  test("handles Gboard non-composing insertText under Ctrl and Alt latches", () => {
    const host = document.createElement("div");
    const input = document.createElement("textarea");
    host.appendChild(input);

    let ctrl: LatchMode = "oneshot";
    let alt: LatchMode = "off";
    const received: Array<{ data: string; interrupt: boolean; closeIfExited: boolean }> = [];
    const downstreamBeforeInput: string[] = [];

    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: alt !== "off" }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
        alt = consumeLatchMode(alt);
      },
      onEncoded: (encoded) => received.push(encoded),
    });
    host.addEventListener("beforeinput", (e) => downstreamBeforeInput.push(e.data ?? ""), true);

    const kdCtrl = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(kdCtrl, "keyCode", { value: 229 });
    input.dispatchEvent(kdCtrl);
    const biCtrl = new InputEvent("beforeinput", {
      inputType: "insertText",
      data: "r",
      isComposing: false,
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biCtrl);

    expect(biCtrl.defaultPrevented).toBe(true);
    expect(ctrl).toBe("off");
    expect(received).toEqual([{ data: "\x12", interrupt: false, closeIfExited: false }]);
    expect(downstreamBeforeInput).toEqual([]);

    alt = "oneshot";
    const kdAlt = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(kdAlt, "keyCode", { value: 229 });
    input.dispatchEvent(kdAlt);
    const biAlt = new InputEvent("beforeinput", {
      inputType: "insertText",
      data: "f",
      isComposing: false,
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biAlt);

    expect(biAlt.defaultPrevented).toBe(true);
    expect(alt).toBe("off");
    expect(received.at(-1)).toEqual({ data: "\x1bf", interrupt: false, closeIfExited: false });
    expect(downstreamBeforeInput).toEqual([]);

    cleanup();
  });

  test("intercepts Gboard composing insertCompositionText once and suppresses trailing compositionend text", () => {
    const host = document.createElement("div");
    const input = document.createElement("textarea");
    host.appendChild(input);
    document.body.appendChild(host);

    let ctrl: LatchMode = "oneshot";
    let alt: LatchMode = "off";
    const received: Array<{ data: string; interrupt: boolean; closeIfExited: boolean }> = [];
    const downstreamCompositionEnds: string[] = [];
    const downstreamBeforeInputs: string[] = [];

    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: alt !== "off" }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
        alt = consumeLatchMode(alt);
      },
      onEncoded: (encoded) => received.push(encoded),
    });
    host.addEventListener("compositionend", (e) => downstreamCompositionEnds.push(e.data));
    host.addEventListener("beforeinput", (e) => downstreamBeforeInputs.push(`${e.inputType}:${e.data ?? ""}`));

    // Full Gboard composing sequence for Ctrl+r:
    // keydown(229) -> compositionstart -> beforeinput(insertCompositionText) -> input -> keyup(229) -> compositionend
    const kd = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(kd, "keyCode", { value: 229 });
    input.dispatchEvent(kd);
    input.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));

    const biComp = new InputEvent("beforeinput", {
      inputType: "insertCompositionText",
      data: "r",
      isComposing: true,
      bubbles: true,
      cancelable: false,
    });
    input.dispatchEvent(biComp);
    expect(ctrl).toBe("off");
    expect(received).toEqual([{ data: "\x12", interrupt: false, closeIfExited: false }]);

    // Chromium writes "r" into the textarea and fires input; the capture clears
    // it and ends downstream composing immediately without waiting for compositionend.
    input.value = "r";
    input.dispatchEvent(new InputEvent("input", { inputType: "insertCompositionText", data: "r", bubbles: true }));
    expect(input.value).toBe("");
    expect(downstreamCompositionEnds).toEqual([""]);
    const ku = new KeyboardEvent("keyup", { key: "Unidentified", bubbles: true });
    Object.defineProperty(ku, "keyCode", { value: 229 });
    input.dispatchEvent(ku);

    // If the engine still fires a trailing compositionend("r"), it is swallowed
    // without emitting "r" or a second empty compositionend.
    const compEnd = new CompositionEvent("compositionend", { data: "r", bubbles: true, cancelable: true });
    input.dispatchEvent(compEnd);
    expect(compEnd.defaultPrevented).toBe(true);
    expect(downstreamCompositionEnds).toEqual([""]);

    // A duplicate post-composition insertFromComposition / insertText for "r" is also suppressed.
    const biDup = new InputEvent("beforeinput", {
      inputType: "insertFromComposition",
      data: "r",
      isComposing: false,
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biDup);
    expect(biDup.defaultPrevented).toBe(true);
    expect(downstreamBeforeInputs).toEqual([]);

    // Locked Alt across two composing keys + duplicate insertCompositionText update: each emits once.
    alt = "locked";
    for (const [ch, expected] of [["f", "\x1bf"], ["b", "\x1bb"]] as const) {
      const k = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
      Object.defineProperty(k, "keyCode", { value: 229 });
      input.dispatchEvent(k);
      input.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
      input.dispatchEvent(
        new InputEvent("beforeinput", {
          inputType: "insertCompositionText",
          data: ch,
          isComposing: true,
          bubbles: true,
          cancelable: true,
        }),
      );
      // Duplicate composition update for the same character must not double-send under a locked latch.
      input.dispatchEvent(
        new InputEvent("beforeinput", {
          inputType: "insertCompositionText",
          data: ch,
          isComposing: true,
          bubbles: true,
          cancelable: true,
        }),
      );
      input.dispatchEvent(new CompositionEvent("compositionend", { data: ch, bubbles: true, cancelable: true }));
      expect(received.at(-1)?.data).toBe(expected);
    }
    expect(alt).toBe("locked");
    expect(received.map((r) => r.data)).toEqual(["\x12", "\x1bf", "\x1bb"]);
    expect(downstreamCompositionEnds).toEqual(["", "", ""]);

    cleanup();
  });

  test("leaves multi-character, unencodable, and unlatched compositions untouched", () => {
    const host = document.createElement("div");
    const input = document.createElement("textarea");
    host.appendChild(input);

    let ctrl: LatchMode = "oneshot";
    const received: string[] = [];
    const committed: string[] = [];

    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: false }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
      },
      onEncoded: (encoded) => received.push(encoded.data),
    });
    host.addEventListener("compositionend", (e) => {
      if (e.data) committed.push(e.data);
    });

    // Multi-character suggestion chip under armed Ctrl is not intercepted.
    input.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    const biWord = new InputEvent("beforeinput", {
      inputType: "insertCompositionText",
      data: "hello",
      isComposing: true,
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biWord);
    input.dispatchEvent(new CompositionEvent("compositionend", { data: "hello", bubbles: true }));
    expect(biWord.defaultPrevented).toBe(false);
    expect(ctrl).toBe("oneshot");
    expect(received).toEqual([]);
    expect(committed).toEqual(["hello"]);

    // Unencodable single digit under Ctrl is not intercepted.
    input.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    const biDigit = new InputEvent("beforeinput", {
      inputType: "insertCompositionText",
      data: "1",
      isComposing: true,
      bubbles: true,
      cancelable: true,
    });
    input.dispatchEvent(biDigit);
    input.dispatchEvent(new CompositionEvent("compositionend", { data: "1", bubbles: true }));
    expect(biDigit.defaultPrevented).toBe(false);
    expect(ctrl).toBe("oneshot");
    expect(committed).toEqual(["hello", "1"]);

    // Normal unlatched IME composition commits directly.
    ctrl = "off";
    input.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    input.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "r",
        isComposing: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    input.dispatchEvent(new CompositionEvent("compositionend", { data: "r", bubbles: true }));
    expect(received).toEqual([]);
    expect(committed).toEqual(["hello", "1", "r"]);

    cleanup();
  });

  test("resets an already-composing word before Ctrl tap without dropping focus, then encodes Ctrl+r cleanly against real Ghostty", async () => {
    vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(function (this: HTMLCanvasElement) {
      return new SoftwareCanvasContext(this, 8) as unknown as CanvasRenderingContext2D;
    } as unknown as typeof HTMLCanvasElement.prototype.getContext);
    vi.stubGlobal("requestAnimationFrame", () => 0);
    vi.stubGlobal("cancelAnimationFrame", () => {});

    const vt = new GhosttyVt(await WebAssembly.instantiate(vendored, {}));
    const term = new Terminal({ cols: 40, rows: 6, ghostty: vt, cursorBlink: false, smoothScrollDuration: 0 });
    openedTerminals.push(term);

    const host = document.createElement("div");
    document.body.appendChild(host);
    term.open(host);
    const textarea = host.querySelector<HTMLTextAreaElement>("textarea")!;
    expect(textarea.getAttribute("autocomplete")).toBe("off");
    expect(textarea.getAttribute("enterkeyhint")).toBe("enter");

    const sent: string[] = [];
    term.onData((data) => sent.push(data));

    let ctrl: LatchMode = "off";
    let alt: LatchMode = "off";
    const latchCleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: alt !== "off" }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
        alt = consumeLatchMode(alt);
      },
      onEncoded: (encoded) => sent.push(encoded.data),
    });
    const parityCleanup = installGhosttyKeyParity(host, {
      terminal: term,
      platform: () => ({ isMac: false, isWindows: false }),
      claimed: () => false,
      chanBytes: () => null,
      send: (data) => sent.push(data),
    });

    // Focus the hidden textarea and start composing a word "hel" before tapping Ctrl.
    textarea.focus();
    const blurSpy = vi.spyOn(textarea, "blur");
    const selectionSpy = vi.spyOn(textarea, "setSelectionRange");

    const kdWord = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(kdWord, "keyCode", { value: 229 });
    textarea.dispatchEvent(kdWord);
    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "hel",
        isComposing: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    textarea.value = "hel";
    textarea.setSelectionRange(3, 3);
    selectionSpy.mockClear();

    // Arm Ctrl: flushes the in-flight word and resets the textarea without blurring.
    expect(resetMobileComposition(document.activeElement)).toBe(true);
    expect(blurSpy).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(textarea);
    expect(selectionSpy).toHaveBeenCalledWith(0, 0);
    expect(textarea.value).toBe("");
    expect(sent).toEqual(["hel"]);
    ctrl = "oneshot";

    // If an engine also delivers a trailing compositionend("hel") after the
    // arm-time flush, it is swallowed without double-sending or consuming Ctrl.
    textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "hel", bubbles: true }));
    expect(sent).toEqual(["hel"]);
    expect(ctrl).toBe("oneshot");

    // Now type "r" as a composing Gboard gesture: sends \x12 once and never leaks "r".
    const kdR = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(kdR, "keyCode", { value: 229 });
    textarea.dispatchEvent(kdR);
    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "r",
        isComposing: true,
        bubbles: true,
        cancelable: true,
      }),
    );
    textarea.value = "r";
    textarea.dispatchEvent(new InputEvent("input", { inputType: "insertCompositionText", data: "r", bubbles: true }));
    expect(textarea.value).toBe("");
    textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "r", bubbles: true, cancelable: true }));

    expect(ctrl).toBe("off");
    expect(sent).toEqual(["hel", "\x12"]);

    // Verify Ghostty's InputHandler and installGhosttyKeyParity both exited composing
    // mode cleanly: subsequent normal keydown and beforeinput keys both flow to the PTY.
    const kdX = new KeyboardEvent("keydown", { key: "x", code: "KeyX", bubbles: true, cancelable: true });
    Object.defineProperty(kdX, "keyCode", { value: 88 });
    textarea.dispatchEvent(kdX);
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertText",
        data: "y",
        isComposing: false,
        bubbles: true,
        cancelable: true,
      }),
    );
    expect(sent).toEqual(["hel", "\x12", "x", "y"]);

    // Resetting an empty active composition toggles the input without blurring;
    // when idle and empty, resetMobileComposition is a no-op returning false.
    expect(resetMobileComposition(textarea)).toBe(false);
    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    expect(resetMobileComposition(textarea)).toBe(true);
    expect(textarea.value).toBe("");
    expect(blurSpy).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(textarea);
    expect(resetMobileComposition(textarea)).toBe(false);

    parityCleanup();
    latchCleanup();
  });
});

// Chromium InputMethodController event-order harness: a page write to
// textarea.value replaces the inner editor's children (SetInnerEditorValue),
// collapsing the composition range so HasComposition() turns false and no
// compositionend is dispatched.
const textareaValueDesc = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!;

class BlinkIme {
  comp: { start: number; text: string } | null = null;
  syncEnd: "confirm" | "cancel" | null = null;
  #engineWrite = false;
  log: string[] = [];

  constructor(readonly el: HTMLTextAreaElement) {
    const self = this;
    Object.defineProperty(el, "value", {
      configurable: true,
      get() {
        return textareaValueDesc.get!.call(el);
      },
      set(v: string) {
        const before = textareaValueDesc.get!.call(el);
        textareaValueDesc.set!.call(el, v);
        if (!self.#engineWrite && v !== before && self.comp) {
          const text = self.comp.text;
          self.comp = null;
          self.log.push("page-write-dropped-composition");
          if (self.syncEnd) {
            el.dispatchEvent(
              new CompositionEvent("compositionend", {
                data: self.syncEnd === "confirm" ? text : "",
                bubbles: true,
              }),
            );
          }
        }
      },
    });
    for (const type of ["compositionstart", "compositionend"]) {
      el.addEventListener(type, (e) => {
        this.log.push(`${type}:${(e as CompositionEvent).data}`);
      });
    }
  }

  #write(v: string, caret: number): void {
    this.#engineWrite = true;
    try {
      this.el.value = v;
    } finally {
      this.#engineWrite = false;
    }
    this.el.setSelectionRange(caret, caret);
  }

  #key(type: "keydown" | "keyup", key: string, code: string, keyCode: number): KeyboardEvent {
    const ev = new KeyboardEvent(type, { key, code, bubbles: true, cancelable: true });
    Object.defineProperty(ev, "keyCode", { value: keyCode });
    this.el.dispatchEvent(ev);
    return ev;
  }

  setComposingText(text: string): void {
    this.#key("keydown", "Unidentified", "", 229);
    if (!this.comp) {
      this.el.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    }
    this.el.dispatchEvent(new CompositionEvent("compositionupdate", { data: text, bubbles: true }));
    this.el.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: text,
        isComposing: true,
        bubbles: true,
        cancelable: false,
      }),
    );
    const value = this.el.value;
    const start = this.comp ? this.comp.start : (this.el.selectionStart ?? value.length);
    const oldLen = this.comp ? this.comp.text.length : 0;
    this.#write(value.slice(0, start) + text + value.slice(start + oldLen), start + text.length);
    this.comp = text.length > 0 ? { start, text } : null;
    this.el.dispatchEvent(
      new InputEvent("input", { inputType: "insertCompositionText", data: text, isComposing: true, bubbles: true }),
    );
    this.#key("keyup", "Unidentified", "", 229);
  }

  commitText(text: string): void {
    this.#key("keydown", "Unidentified", "", 229);
    if (this.comp) {
      const { start, text: old } = this.comp;
      this.comp = null;
      this.el.dispatchEvent(new CompositionEvent("compositionupdate", { data: text, bubbles: true }));
      this.el.dispatchEvent(
        new InputEvent("beforeinput", {
          inputType: "insertCompositionText",
          data: text,
          isComposing: true,
          bubbles: true,
          cancelable: false,
        }),
      );
      const value = this.el.value;
      this.#write(value.slice(0, start) + text + value.slice(start + old.length), start + text.length);
      this.el.dispatchEvent(new CompositionEvent("compositionend", { data: text, bubbles: true }));
      this.el.dispatchEvent(
        new InputEvent("input", { inputType: "insertCompositionText", data: text, bubbles: true }),
      );
    } else {
      const bi = new InputEvent("beforeinput", {
        inputType: "insertText",
        data: text,
        isComposing: false,
        bubbles: true,
        cancelable: true,
      });
      this.el.dispatchEvent(bi);
      if (!bi.defaultPrevented) {
        const value = this.el.value;
        const at = this.el.selectionStart ?? value.length;
        this.#write(value.slice(0, at) + text + value.slice(at), at + text.length);
        this.el.dispatchEvent(new InputEvent("input", { inputType: "insertText", data: text, bubbles: true }));
      }
    }
    this.#key("keyup", "Unidentified", "", 229);
  }

  finishComposingText(): void {
    if (!this.comp) return;
    const { text } = this.comp;
    this.comp = null;
    this.el.dispatchEvent(new CompositionEvent("compositionend", { data: text, bubbles: true }));
  }

  sendKey(key: string, code: string, keyCode: number): void {
    const kd = this.#key("keydown", key, code, keyCode);
    if (!kd.defaultPrevented && key.length === 1) {
      const bi = new InputEvent("beforeinput", {
        inputType: "insertText",
        data: key,
        isComposing: false,
        bubbles: true,
        cancelable: true,
      });
      this.el.dispatchEvent(bi);
      if (!bi.defaultPrevented) {
        const value = this.el.value;
        this.#write(value + key, value.length + 1);
        this.el.dispatchEvent(new InputEvent("input", { inputType: "insertText", data: key, bubbles: true }));
      }
    }
    this.#key("keyup", key, code, keyCode);
  }
}

async function openBlinkRig() {
  vi.spyOn(HTMLCanvasElement.prototype, "getContext").mockImplementation(function (this: HTMLCanvasElement) {
    return new SoftwareCanvasContext(this, 8) as unknown as CanvasRenderingContext2D;
  } as unknown as typeof HTMLCanvasElement.prototype.getContext);
  vi.stubGlobal("requestAnimationFrame", () => 0);
  vi.stubGlobal("cancelAnimationFrame", () => {});

  const vt = new GhosttyVt(await WebAssembly.instantiate(vendored, {}));
  const term = new Terminal({ cols: 40, rows: 6, ghostty: vt, cursorBlink: false, smoothScrollDuration: 0 });
  openedTerminals.push(term);

  const host = document.createElement("div");
  document.body.appendChild(host);
  term.open(host);
  const textarea = host.querySelector<HTMLTextAreaElement>("textarea")!;
  const sent: string[] = [];
  term.onData((data) => sent.push(data));

  const latch = { ctrl: "off" as LatchMode, alt: "off" as LatchMode };
  const latchCleanup = installMobileLatchCapture(host, {
    getLatches: () => ({ ctrl: latch.ctrl !== "off", alt: latch.alt !== "off" }),
    consumeOneshot: () => {
      latch.ctrl = consumeLatchMode(latch.ctrl);
      latch.alt = consumeLatchMode(latch.alt);
    },
    onEncoded: (encoded) => sent.push(encoded.data),
  });
  const parityCleanup = installGhosttyKeyParity(host, {
    terminal: term,
    platform: () => ({ isMac: false, isWindows: false }),
    claimed: () => false,
    chanBytes: () => null,
    send: (data) => sent.push(data),
  });

  textarea.focus();
  const ime = new BlinkIme(textarea);
  const tap = (which: "ctrl" | "alt") => {
    if (cycleLatchMode(latch[which]) !== "off") resetMobileComposition(document.activeElement);
    latch[which] = cycleLatchMode(latch[which]);
  };
  return {
    host,
    textarea,
    sent,
    latch,
    ime,
    tap,
    term,
    cleanup() {
      parityCleanup();
      latchCleanup();
    },
  };
}

describe("Chromium-ordered IME latch walks and boundary guards", () => {
  test("O1 non-composing insertText under oneshot Ctrl", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.commitText("r");
      r.ime.commitText("x");
      expect(r.sent).toEqual(["\x12", "x"]);
    } finally {
      r.cleanup();
    }
  });

  test("O2 (F2) composing r under oneshot Ctrl exits composing immediately so digits and symbols survive", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.sendKey("1", "Digit1", 49);
      r.ime.commitText("%");
      r.ime.setComposingText("g");
      r.ime.finishComposingText();
      r.ime.sendKey("2", "Digit2", 50);
      expect(r.sent).toEqual(["\x12", "1", "%", "g", "2"]);
    } finally {
      r.cleanup();
    }
  });

  test("O3 (F3) word composing before Ctrl tap flushes before clear and encodes Ctrl+r", async () => {
    const r = await openBlinkRig();
    try {
      r.ime.setComposingText("h");
      r.ime.setComposingText("he");
      r.ime.setComposingText("hel");
      r.tap("ctrl");
      r.ime.finishComposingText();
      r.ime.setComposingText("r");
      expect(r.sent).toEqual(["hel", "\x12"]);
    } finally {
      r.cleanup();
    }
  });

  test("O4 Alt oneshot with composing f then Enter", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("alt");
      r.ime.setComposingText("f");
      r.ime.sendKey("Enter", "Enter", 13);
      expect(r.sent).toEqual(["\x1bf", "\r"]);
    } finally {
      r.cleanup();
    }
  });

  test("O5 (F2/F3) word composing at arm survives Ctrl cycled off without a key, followed by Enter and digit", async () => {
    const r = await openBlinkRig();
    try {
      r.ime.setComposingText("ls");
      r.tap("ctrl");
      r.tap("ctrl");
      r.tap("ctrl");
      r.ime.finishComposingText();
      r.ime.sendKey("Enter", "Enter", 13);
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.latch.ctrl).toBe("off");
      expect(r.sent).toEqual(["ls", "\r", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("O6 two characters in one composition update under oneshot Ctrl leaves latch armed", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.setComposingText("ab");
      r.ime.finishComposingText();
      expect(r.latch.ctrl).toBe("oneshot");
      expect(r.sent).toEqual(["ab"]);
    } finally {
      r.cleanup();
    }
  });

  test("O7 (F4) backspace shrinking a composition to one character does not trigger a latched key", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.setComposingText("hi");
      r.ime.setComposingText("h");
      r.ime.finishComposingText();
      expect(r.sent).not.toContain("\x08");
      expect(r.sent).toEqual(["h"]);
      expect(r.latch.ctrl).toBe("oneshot");
    } finally {
      r.cleanup();
    }
  });

  test("O8 hardware keyboard key under oneshot Ctrl", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.sendKey("r", "KeyR", 82);
      r.ime.sendKey("x", "KeyX", 88);
      expect(r.sent).toEqual(["\x12", "x"]);
    } finally {
      r.cleanup();
    }
  });

  test("O9 (F2) locked Ctrl across composing keys followed by unlocked digit", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.tap("ctrl");
      r.ime.setComposingText("a");
      r.ime.setComposingText("e");
      r.tap("ctrl");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["\x01", "\x05", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("O10 engine keeping composition alive and committing the latched char does not double-send", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.comp = { start: 0, text: "r" };
      r.ime.commitText("r");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["\x12", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("O11 (F5) host focus transfers to textarea at arm and host composition never doubles the latched char", async () => {
    const r = await openBlinkRig();
    try {
      r.host.focus();
      expect(document.activeElement).toBe(r.host);
      r.tap("ctrl");
      expect(document.activeElement).toBe(r.textarea);

      // Even if a composition continues directly on the contenteditable host,
      // the consumed prefix "r" is stripped from the committed "rg".
      const d = (ev: Event) => r.host.dispatchEvent(ev);
      const kd = new KeyboardEvent("keydown", { key: "Unidentified", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { value: 229 });
      d(kd);
      d(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
      d(new InputEvent("beforeinput", { inputType: "insertCompositionText", data: "r", isComposing: true, bubbles: true }));
      d(new InputEvent("input", { inputType: "insertCompositionText", data: "r", isComposing: true, bubbles: true }));
      d(new InputEvent("beforeinput", { inputType: "insertCompositionText", data: "rg", isComposing: true, bubbles: true }));
      d(new InputEvent("input", { inputType: "insertCompositionText", data: "rg", isComposing: true, bubbles: true }));
      d(new CompositionEvent("compositionend", { data: "rg", bubbles: true }));
      expect(r.sent).toEqual(["\x12", "g"]);
    } finally {
      r.cleanup();
    }
  });

  test("resetMobileComposition ignores controls outside a registered latch host and non-composing parked text", async () => {
    const outside = document.createElement("textarea");
    outside.value = "user draft";
    document.body.appendChild(outside);
    expect(resetMobileComposition(outside)).toBe(false);
    expect(outside.value).toBe("user draft");

    const r = await openBlinkRig();
    try {
      // SelectionManager parks copied text in the hidden textarea while not composing;
      // arming a latch must leave that non-composing parked text alone.
      r.textarea.value = "selected text";
      expect(resetMobileComposition(r.textarea)).toBe(false);
      expect(r.textarea.value).toBe("selected text");
    } finally {
      r.cleanup();
    }
  });

  test("empty-buffer active composition toggles space before clearing so Blink drops the span", async () => {
    const r = await openBlinkRig();
    try {
      const writes: string[] = [];
      const curDesc = Object.getOwnPropertyDescriptor(r.textarea, "value")!;
      Object.defineProperty(r.textarea, "value", {
        configurable: true,
        get() {
          return curDesc.get!.call(r.textarea);
        },
        set(v: string) {
          writes.push(v);
          curDesc.set!.call(r.textarea, v);
        },
      });
      r.textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
      r.ime.comp = { start: 0, text: "" };
      writes.length = 0;

      expect(resetMobileComposition(r.textarea)).toBe(true);
      expect(writes).toEqual([" ", ""]);
      expect(r.ime.comp).toBeNull();
    } finally {
      r.cleanup();
    }
  });

  test("focusout outside the host clears composing and suppression state", () => {
    const host = document.createElement("div");
    const textarea = document.createElement("textarea");
    const outside = document.createElement("button");
    host.appendChild(textarea);
    document.body.append(host, outside);

    let ctrl: LatchMode = "oneshot";
    const received: string[] = [];
    const committed: string[] = [];
    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: false }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
      },
      onEncoded: (encoded) => received.push(encoded.data),
    });
    host.addEventListener("compositionend", (e) => {
      if (e.data) committed.push(e.data);
    });

    // Leave suppressedCompositionText populated without ending composition, then blur out of host.
    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "r",
        isComposing: true,
        bubbles: true,
      }),
    );
    host.dispatchEvent(new FocusEvent("focusout", { bubbles: true, relatedTarget: outside }));
    expect(resetMobileComposition(textarea)).toBe(false);

    // A later compositionend("r") after focusout must not be swallowed as stale suppression.
    textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "r", bubbles: true }));
    expect(received).toEqual(["\x12"]);
    expect(committed).toEqual(["r"]);

    cleanup();
  });

  test("a fresh compositionstart clears stale suppression from an abandoned latched composition", () => {
    const host = document.createElement("div");
    const textarea = document.createElement("textarea");
    host.appendChild(textarea);

    let ctrl: LatchMode = "oneshot";
    const received: string[] = [];
    const committed: string[] = [];
    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: false }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
      },
      onEncoded: (encoded) => received.push(encoded.data),
    });
    host.addEventListener("compositionend", (e) => {
      if (e.data) committed.push(e.data);
    });

    // Abandoned latched composition (no compositionend arrived).
    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "r",
        isComposing: true,
        bubbles: true,
      }),
    );

    // Fresh unlatched composition for the same letter "r" must commit normally.
    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "r",
        isComposing: true,
        bubbles: true,
      }),
    );
    textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "r", bubbles: true }));
    expect(received).toEqual(["\x12"]);
    expect(committed).toEqual(["r"]);

    cleanup();
  });

  test("compositionend with unrelated text is not swallowed by prior latched suppression", () => {
    const host = document.createElement("div");
    const textarea = document.createElement("textarea");
    host.appendChild(textarea);

    let ctrl: LatchMode = "oneshot";
    const received: string[] = [];
    const committed: string[] = [];
    const cleanup = installMobileLatchCapture(host, {
      getLatches: () => ({ ctrl: ctrl !== "off", alt: false }),
      consumeOneshot: () => {
        ctrl = consumeLatchMode(ctrl);
      },
      onEncoded: (encoded) => received.push(encoded.data),
    });
    host.addEventListener("compositionend", (e) => {
      if (e.data) committed.push(e.data);
    });

    textarea.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    textarea.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: "r",
        isComposing: true,
        bubbles: true,
      }),
    );
    textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "xy", bubbles: true }));
    expect(received).toEqual(["\x12"]);
    expect(committed).toEqual(["xy"]);

    cleanup();
  });
});

class HostIme {
  node: Text | null = null;
  text = "";

  constructor(readonly host: HTMLElement) {}

  alive(): boolean {
    return this.node !== null && this.node.isConnected;
  }

  #key(type: "keydown" | "keyup"): void {
    const ev = new KeyboardEvent(type, { key: "Unidentified", bubbles: true, cancelable: true });
    Object.defineProperty(ev, "keyCode", { value: 229 });
    this.host.dispatchEvent(ev);
  }

  setComposingText(text: string): void {
    this.#key("keydown");
    if (!this.alive()) {
      this.node = null;
      this.host.dispatchEvent(new CompositionEvent("compositionstart", { data: "", bubbles: true }));
    }
    this.host.dispatchEvent(new CompositionEvent("compositionupdate", { data: text, bubbles: true }));
    this.host.dispatchEvent(
      new InputEvent("beforeinput", {
        inputType: "insertCompositionText",
        data: text,
        isComposing: true,
        bubbles: true,
        cancelable: false,
      }),
    );
    if (!this.node) {
      this.node = document.createTextNode(text);
      this.host.appendChild(this.node);
    } else {
      this.node.data = text;
    }
    this.text = text;
    this.host.dispatchEvent(
      new InputEvent("input", { inputType: "insertCompositionText", data: text, isComposing: true, bubbles: true }),
    );
    this.#key("keyup");
  }

  finish(): void {
    if (!this.alive()) return;
    this.node = null;
    this.host.dispatchEvent(new CompositionEvent("compositionend", { data: this.text, bubbles: true }));
  }
}

describe("Follow-up IME latch paths (host composition, repeated locked keys, and sync-end hardening)", () => {
  test("P1 locked Ctrl sends the same composing letter twice without stale marker suppression", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.tap("ctrl");
      r.ime.setComposingText("a");
      r.ime.setComposingText("a");
      expect(r.sent).toEqual(["\x01", "\x01"]);
    } finally {
      r.cleanup();
    }
  });

  test("P4 host composition in flight at arm flushes even when the focus move emits no compositionend", async () => {
    const r = await openBlinkRig();
    try {
      r.host.focus();
      const hostIme = new HostIme(r.host);
      hostIme.setComposingText("h");
      hostIme.setComposingText("he");
      hostIme.setComposingText("hel");
      r.tap("ctrl");
      expect(document.activeElement).toBe(r.textarea);
      expect(hostIme.alive()).toBe(false);
      r.ime.setComposingText("r");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["hel", "\x12", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("P4b host composition in flight at arm preserves suppression across intra-host focusout before compositionend", async () => {
    const r = await openBlinkRig();
    try {
      r.host.focus();
      const hostIme = new HostIme(r.host);
      hostIme.setComposingText("hel");
      const origFocus = r.textarea.focus.bind(r.textarea);
      r.textarea.focus = (options?: FocusOptions) => {
        // Real focus transfer fires focusout (relatedTarget inside host) before
        // any delayed host compositionend arrives.
        origFocus(options);
        r.host.dispatchEvent(new CompositionEvent("compositionend", { data: "hel", bubbles: true }));
      };
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["hel", "\x12", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("P5 locked Ctrl on the focused host moves focus to textarea so the second letter encodes as Ctrl+b", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.tap("ctrl");
      r.host.focus();
      const hostIme = new HostIme(r.host);
      hostIme.setComposingText("a");
      expect(document.activeElement).toBe(r.textarea);
      expect(hostIme.alive()).toBe(false);
      if (document.activeElement === r.textarea) {
        r.ime.setComposingText("b");
      } else {
        hostIme.setComposingText("ab");
        hostIme.finish();
      }
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["\x01", "\x02", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("P6 oneshot Ctrl on the focused host followed by Enter sends control byte and Enter", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.host.focus();
      const hostIme = new HostIme(r.host);
      hostIme.setComposingText("c");
      hostIme.finish();
      r.ime.sendKey("Enter", "Enter", 13);
      expect(r.sent).toEqual(["\x03", "\r"]);
    } finally {
      r.cleanup();
    }
  });

  test("P12 reset on an idle host moves focus to textarea without sending bytes", async () => {
    const r = await openBlinkRig();
    try {
      r.host.focus();
      expect(resetMobileComposition(document.activeElement)).toBe(true);
      expect(document.activeElement).toBe(r.textarea);
      expect(r.sent).toEqual([]);
    } finally {
      r.cleanup();
    }
  });

  test("locked Ctrl does not double-send when an engine keeps composition alive and commits the latched char", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.comp = { start: 0, text: "r" };
      r.ime.commitText("r");
      expect(r.sent).toEqual(["\x12"]);
    } finally {
      r.cleanup();
    }
  });

  test("a non-composing keydown clears the synthetic-end marker before later composition commits", async () => {
    const r = await openBlinkRig();
    try {
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.sendKey("x", "KeyX", 88);
      r.textarea.dispatchEvent(new CompositionEvent("compositionend", { data: "r", bubbles: true }));
      expect(r.sent).toEqual(["\x12", "x", "r"]);
    } finally {
      r.cleanup();
    }
  });

  test("P3 word flushed at arm then extended by an engine that kept composition emits only the suffix", async () => {
    const r = await openBlinkRig();
    try {
      r.ime.setComposingText("hel");
      r.tap("ctrl");
      r.tap("ctrl");
      r.tap("ctrl");
      r.ime.comp = { start: 0, text: "hel" };
      r.ime.setComposingText("help");
      r.ime.finishComposingText();
      expect(r.sent.join("")).toBe("help");
    } finally {
      r.cleanup();
    }
  });

  test("P7a synchronous confirm on value clear swallows the latched character", async () => {
    const r = await openBlinkRig();
    try {
      r.ime.syncEnd = "confirm";
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["\x12", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("P7b synchronous confirm on value clear swallows the arm-flushed word", async () => {
    const r = await openBlinkRig();
    try {
      r.ime.syncEnd = "confirm";
      r.ime.setComposingText("hel");
      r.tap("ctrl");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["hel", "1"]);
    } finally {
      r.cleanup();
    }
  });

  test("P7c synchronous cancel on value clear leaves both arm flush and latched key intact", async () => {
    const r = await openBlinkRig();
    try {
      r.ime.syncEnd = "cancel";
      r.ime.setComposingText("hel");
      r.tap("ctrl");
      r.ime.setComposingText("r");
      r.ime.sendKey("1", "Digit1", 49);
      expect(r.sent).toEqual(["hel", "\x12", "1"]);
    } finally {
      r.cleanup();
    }
  });
});
