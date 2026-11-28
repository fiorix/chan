import { describe, expect, test, vi } from "vitest";
import {
  consumeLatchMode,
  cycleLatchMode,
  encodeLatchedTextInput,
  encodeMobileBarKey,
  installMobileLatchCapture,
  installVisualViewportInset,
  isMobileTouchHost,
  type LatchMode,
  type VisualViewportDocument,
  type VisualViewportLike,
  type VisualViewportWindow,
} from "./mobileKeyboard";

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
  });

  test("returns false on desktop platforms and default jsdom", () => {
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
  function makeViewportHarness(opts?: { mobile?: boolean; innerHeight?: number; height?: number; offsetTop?: number }) {
    const vvListeners = new Map<string, Set<() => void>>();
    const winListeners = new Map<string, Set<() => void>>();
    const vars = new Map<string, string>();
    const scrollTo = vi.fn<(x: number, y: number) => void>();

    const state = {
      innerHeight: opts?.innerHeight ?? 844,
      height: opts?.height ?? 844,
      offsetTop: opts?.offsetTop ?? 0,
    };

    const vv: VisualViewportLike = {
      get height() {
        return state.height;
      },
      get offsetTop() {
        return state.offsetTop;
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
      visualViewport: vv,
      navigator: opts?.mobile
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
});
