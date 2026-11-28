import { evaluateKeyboardEvent, type KeyInput } from "./keyEncoding";
import { terminalMetaKeyBytes, type TerminalKeyboardProtocolState } from "./keymap";

export type NavigatorTouchHint = {
  userAgent?: string;
  platform?: string;
  maxTouchPoints?: number;
};

export type VisualViewportLike = {
  readonly height: number;
  readonly offsetTop: number;
  addEventListener(type: string, listener: () => void): void;
  removeEventListener(type: string, listener: () => void): void;
};

export type VisualViewportWindow = {
  readonly innerHeight: number;
  readonly visualViewport?: VisualViewportLike | null;
  readonly navigator?: NavigatorTouchHint;
  scrollTo(x: number, y: number): void;
  addEventListener(type: string, listener: () => void): void;
  removeEventListener(type: string, listener: () => void): void;
};

export type VisualViewportDocument = {
  readonly documentElement: {
    readonly style: {
      setProperty(property: string, value: string): void;
      removeProperty(property: string): string | void;
    };
  };
};

export type LatchMode = "off" | "oneshot" | "locked";

export type MobileBarKeyId =
  | "esc"
  | "tab"
  | "ctrl-c"
  | "ctrl-d"
  | "left"
  | "down"
  | "up"
  | "right";

export type EncodedTerminalInput = {
  data: string;
  interrupt: boolean;
  closeIfExited: boolean;
};

export type MobileBarKeyOptions = {
  ctrl?: boolean;
  alt?: boolean;
  applicationCursorMode?: boolean;
  protocol?: TerminalKeyboardProtocolState;
};

export type MobileLatchCaptureDeps = {
  getLatches(): { ctrl: boolean; alt: boolean };
  consumeOneshot(): void;
  onEncoded(encoded: EncodedTerminalInput): void;
};

const ARROW_KEYS: Record<
  "left" | "down" | "up" | "right",
  { key: string; code: string; keyCode: number }
> = {
  left: { key: "ArrowLeft", code: "ArrowLeft", keyCode: 37 },
  down: { key: "ArrowDown", code: "ArrowDown", keyCode: 40 },
  up: { key: "ArrowUp", code: "ArrowUp", keyCode: 38 },
  right: { key: "ArrowRight", code: "ArrowRight", keyCode: 39 },
};

/// Detect mobile touch hosts (iOS, iPadOS reporting desktop MacIntel with
/// multi-touch, and Android) while keeping desktop macOS/Windows/Linux and
/// default jsdom environments false.
export function isMobileTouchHost(
  nav: NavigatorTouchHint | undefined = typeof navigator === "undefined" ? undefined : navigator,
): boolean {
  if (!nav) return false;
  const ua = nav.userAgent ?? "";
  if (/iPhone|iPad|iPod|Android/i.test(ua)) return true;
  return nav.platform === "MacIntel" && (nav.maxTouchPoints ?? 0) > 1;
}

/// Sync `--vv-keyboard-inset` on the document root from `visualViewport` so
/// `#app` shrinks above the soft keyboard, and pin window scroll to (0, 0) on
/// mobile touch hosts when WebKit scrolls the layout viewport to reveal a
/// focused hidden input.
export function installVisualViewportInset(
  win: VisualViewportWindow | undefined = typeof window === "undefined" ? undefined : window,
  doc: VisualViewportDocument | undefined = typeof document === "undefined" ? undefined : document,
): () => void {
  const vv = win?.visualViewport;
  if (!win || !doc || !vv) return () => {};

  const sync = (): void => {
    const occluded = Math.max(0, Math.round(win.innerHeight - (vv.offsetTop + vv.height)));
    doc.documentElement.style.setProperty("--vv-keyboard-inset", `${occluded}px`);
    if (isMobileTouchHost(win.navigator) && vv.offsetTop > 0) {
      win.scrollTo(0, 0);
    }
  };

  sync();
  vv.addEventListener("resize", sync);
  vv.addEventListener("scroll", sync);
  win.addEventListener("resize", sync);

  return () => {
    vv.removeEventListener("resize", sync);
    vv.removeEventListener("scroll", sync);
    win.removeEventListener("resize", sync);
    doc.documentElement.style.removeProperty("--vv-keyboard-inset");
  };
}

/// Advance a sticky modifier button through off -> oneshot -> locked -> off.
export function cycleLatchMode(mode: LatchMode): LatchMode {
  if (mode === "off") return "oneshot";
  if (mode === "oneshot") return "locked";
  return "off";
}

/// Clear a one-shot latch once a modified key is sent; a locked latch stays on.
export function consumeLatchMode(mode: LatchMode): LatchMode {
  return mode === "oneshot" ? "off" : mode;
}

function makeArrowKeyEvent(
  arrow: "left" | "down" | "up" | "right",
  ctrlKey: boolean,
  altKey: boolean,
): KeyboardEvent & KeyInput {
  const { key, code, keyCode } = ARROW_KEYS[arrow];
  if (typeof KeyboardEvent === "function") {
    const ev = new KeyboardEvent("keydown", {
      key,
      code,
      ctrlKey,
      altKey,
      shiftKey: false,
      metaKey: false,
      bubbles: true,
      cancelable: true,
    });
    Object.defineProperty(ev, "keyCode", { value: keyCode });
    return ev;
  }
  return {
    type: "keydown",
    key,
    code,
    keyCode,
    ctrlKey,
    altKey,
    shiftKey: false,
    metaKey: false,
  } as KeyboardEvent & KeyInput;
}

/// Encode a button press from the mobile terminal accessory bar.
export function encodeMobileBarKey(
  key: MobileBarKeyId,
  opts: MobileBarKeyOptions = {},
): EncodedTerminalInput {
  const ctrl = Boolean(opts.ctrl);
  const alt = Boolean(opts.alt);
  const applicationCursorMode = Boolean(opts.applicationCursorMode);

  switch (key) {
    case "esc":
      return {
        data: alt ? "\x1b\x1b" : "\x1b",
        interrupt: false,
        closeIfExited: false,
      };
    case "tab":
      return {
        data: alt ? "\x1b\t" : "\t",
        interrupt: false,
        closeIfExited: false,
      };
    case "ctrl-c":
      return {
        data: "\x03",
        interrupt: true,
        closeIfExited: false,
      };
    case "ctrl-d":
      return {
        data: "\x04",
        interrupt: false,
        closeIfExited: true,
      };
    case "left":
    case "down":
    case "up":
    case "right": {
      const ev = makeArrowKeyEvent(key, ctrl, alt);
      const data =
        terminalMetaKeyBytes(ev, opts.protocol) ??
        evaluateKeyboardEvent(ev, applicationCursorMode, true, true).key ??
        "";
      return {
        data,
        interrupt: false,
        closeIfExited: false,
      };
    }
  }
}

function encodeAsciiControlChar(
  ch: string,
): { byte: string; interrupt: boolean; closeIfExited: boolean } | null {
  const code = ch.charCodeAt(0);
  if ((code >= 0x41 && code <= 0x5a) || (code >= 0x61 && code <= 0x7a)) {
    const lower = ch.toLowerCase();
    return {
      byte: String.fromCharCode(code & 0x1f),
      interrupt: lower === "c" || lower === "z",
      closeIfExited: lower === "d",
    };
  }
  switch (ch) {
    case "[":
      return { byte: "\x1b", interrupt: false, closeIfExited: false };
    case "\\":
      return { byte: "\x1c", interrupt: true, closeIfExited: false };
    case "]":
      return { byte: "\x1d", interrupt: false, closeIfExited: false };
    case "^":
    case "6":
      return { byte: "\x1e", interrupt: false, closeIfExited: false };
    case "_":
    case "/":
      return { byte: "\x1f", interrupt: false, closeIfExited: false };
    case "@":
    case " ":
      return { byte: "\x00", interrupt: false, closeIfExited: false };
    default:
      return null;
  }
}

/// Encode a single character typed on the soft keyboard while `Ctrl` or `Alt`
/// is latched on the mobile accessory bar. Returns null when neither modifier
/// is active or the character has no control encoding.
export function encodeLatchedTextInput(
  ch: string,
  modifiers: { ctrl: boolean; alt: boolean },
): EncodedTerminalInput | null {
  const { ctrl, alt } = modifiers;
  if ((!ctrl && !alt) || ch.length !== 1) return null;
  if (ctrl) {
    const control = encodeAsciiControlChar(ch);
    if (!control) return null;
    return {
      data: alt ? `\x1b${control.byte}` : control.byte,
      interrupt: control.interrupt,
      closeIfExited: !alt && control.closeIfExited,
    };
  }
  return {
    data: `\x1b${ch}`,
    interrupt: false,
    closeIfExited: false,
  };
}

/// Intercept soft-keyboard `beforeinput` and single-character `keydown` events
/// on the terminal host ahead of `installGhosttyKeyParity` while a mobile
/// modifier latch is active.
export function installMobileLatchCapture(
  host: HTMLElement,
  deps: MobileLatchCaptureDeps,
): () => void {
  let suppressedInsertText: string | null = null;

  const onKeydown = (e: KeyboardEvent): void => {
    suppressedInsertText = null;
    const latches = deps.getLatches();
    if (!latches.ctrl && !latches.alt) return;
    if (e.ctrlKey || e.metaKey || e.isComposing || e.keyCode === 229 || e.key.length !== 1) {
      return;
    }
    const encoded = encodeLatchedTextInput(e.key, latches);
    if (!encoded) return;
    suppressedInsertText = e.key;
    deps.consumeOneshot();
    deps.onEncoded(encoded);
    e.preventDefault();
    e.stopImmediatePropagation();
  };

  const onBeforeInput = (e: InputEvent): void => {
    if (suppressedInsertText !== null) {
      const expected = suppressedInsertText;
      suppressedInsertText = null;
      if (!e.isComposing && e.inputType === "insertText" && e.data === expected) {
        e.preventDefault();
        e.stopImmediatePropagation();
        return;
      }
    }
    const latches = deps.getLatches();
    if (!latches.ctrl && !latches.alt) return;
    if (e.defaultPrevented || e.isComposing || e.inputType !== "insertText" || !e.data) {
      return;
    }
    const encoded = encodeLatchedTextInput(e.data, latches);
    if (!encoded) return;
    deps.consumeOneshot();
    deps.onEncoded(encoded);
    e.preventDefault();
    e.stopImmediatePropagation();
  };

  const clearSuppressed = (): void => {
    suppressedInsertText = null;
  };

  host.addEventListener("keydown", onKeydown, true);
  host.addEventListener("beforeinput", onBeforeInput, true);
  host.addEventListener("keyup", clearSuppressed, true);
  host.addEventListener("focusout", clearSuppressed, true);
  host.addEventListener("compositionstart", clearSuppressed, true);

  return () => {
    host.removeEventListener("keydown", onKeydown, true);
    host.removeEventListener("beforeinput", onBeforeInput, true);
    host.removeEventListener("keyup", clearSuppressed, true);
    host.removeEventListener("focusout", clearSuppressed, true);
    host.removeEventListener("compositionstart", clearSuppressed, true);
  };
}
