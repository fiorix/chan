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
      cancelable: true,
    });
    input.dispatchEvent(biComp);
    expect(biComp.defaultPrevented).toBe(true);
    expect(ctrl).toBe("off");
    expect(received).toEqual([{ data: "\x12", interrupt: false, closeIfExited: false }]);

    // Chromium writes "r" despite preventDefault on insertCompositionText and fires input + keyup.
    input.value = "r";
    input.dispatchEvent(new InputEvent("input", { inputType: "insertCompositionText", data: "r", bubbles: true }));
    expect(input.value).toBe("");
    const ku = new KeyboardEvent("keyup", { key: "Unidentified", bubbles: true });
    Object.defineProperty(ku, "keyCode", { value: 229 });
    input.dispatchEvent(ku);

    // Trailing compositionend("r") must not emit "r", while emitting an empty
    // compositionend so downstream composing flags reset cleanly.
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

    // Arm Ctrl: resets the in-flight composition without blurring the textarea.
    expect(resetMobileComposition(document.activeElement)).toBe(true);
    expect(blurSpy).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(textarea);
    expect(selectionSpy).toHaveBeenCalledWith(0, 0);
    expect(textarea.value).toBe("");
    ctrl = "oneshot";

    // Simulate Chromium delivering the finished pre-latch word compositionend("hel")
    // after Ctrl armed: "hel" commits to Ghostty without consuming the armed Ctrl latch.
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
