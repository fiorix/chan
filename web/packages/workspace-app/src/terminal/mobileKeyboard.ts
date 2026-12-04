import { isMobileUserAgent } from "../state/shortcuts";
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
  readonly scale?: number;
  addEventListener(type: string, listener: () => void): void;
  removeEventListener(type: string, listener: () => void): void;
};

export type VisualViewportWindow = {
  readonly innerHeight: number;
  readonly innerWidth?: number;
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
  return isMobileUserAgent(nav.userAgent, nav.platform, nav.maxTouchPoints);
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

/// The least the visible height must drop to count as a soft keyboard: more
/// than the bar iPadOS shows over a hardware keyboard, well under any phone's
/// soft keyboard.
export const SOFT_KEYBOARD_MIN_PX = 120;

export type SoftKeyboardOptions = {
  /// The IME shrinks the layout viewport too, as in the Android app, which
  /// pads its content above the IME. Defaults to an Android user agent.
  imeResizesLayout?: boolean;
};

/// Report whether a soft keyboard is up, calling `onChange` with the answer
/// at once and whenever it changes. iOS shrinks only the visual viewport over
/// the keyboard, so the drop is the window's inner height less the visual
/// viewport's; WebKit measures both in the zoomed page's pixels under a pinch
/// zoom, so the drop is scaled back by the zoom. A window resize, as in Stage
/// Manager, moves both and reads as no keyboard. Where the IME shrinks the
/// layout viewport too, as in the Android app, Blink keeps the window's inner
/// height at the layout's under a zoom, so the drop is the inner height less
/// the visual height scaled back, and also the fall from the tallest visual
/// height seen at the current width, each width keeping its own, so a
/// rotation and back keeps both orientations' heights. A width first seen
/// with a keyboard up, as after a rotation with the IME up, has no full
/// height yet: it keeps the keyboard up until its height rises by
/// [`SOFT_KEYBOARD_MIN_PX`], which then becomes its full height. A width
/// met again with no keyboard up drops what it carried.
export function watchSoftKeyboard(
  onChange: (up: boolean) => void,
  win: VisualViewportWindow | undefined = typeof window === "undefined" ? undefined : window,
  options: SoftKeyboardOptions = {},
): () => void {
  const vv = win?.visualViewport;
  if (!win || !vv) {
    onChange(false);
    return () => {};
  }
  const resizes = options.imeResizesLayout ?? /Android/i.test(win.navigator?.userAgent ?? "");
  const tallest = new Map<number, number>();
  // Widths first seen with a keyboard up, each with the lowest height seen.
  const lowestUp = new Map<number, number>();
  let up: boolean | null = null;
  const sync = (): void => {
    const scale = vv.scale ?? 1;
    const visible = vv.height * scale;
    let drop = resizes ? win.innerHeight - visible : (win.innerHeight - vv.height) * scale;
    if (resizes) {
      const width = win.innerWidth ?? 0;
      if (up !== true) lowestUp.delete(width);
      const lowest = lowestUp.get(width);
      if (lowest !== undefined) {
        if (visible - lowest < SOFT_KEYBOARD_MIN_PX) {
          lowestUp.set(width, Math.min(lowest, visible));
          return;
        }
        lowestUp.delete(width);
      } else if (!tallest.has(width) && up === true) {
        lowestUp.set(width, visible);
        return;
      }
      const top = Math.max(tallest.get(width) ?? 0, visible);
      tallest.set(width, top);
      drop = Math.max(drop, top - visible);
    }
    const next = drop >= SOFT_KEYBOARD_MIN_PX;
    if (next !== up) {
      up = next;
      onChange(next);
    }
  };
  sync();
  vv.addEventListener("resize", sync);
  win.addEventListener("resize", sync);
  return () => {
    vv.removeEventListener("resize", sync);
    win.removeEventListener("resize", sync);
  };
}

const softKeyboardListeners = new Set<(up: boolean) => void>();
let softKeyboardUp = false;
let stopSharedWatch: (() => void) | undefined;

/// Start the app's one soft-keyboard watcher, at boot, so the heights it
/// measures from predate any keyboard: a watcher started with an IME already
/// up in the Android app would take the shrunk height for the full one.
/// Starting again replaces the watcher. Returns the stop, which tells the
/// followers of a keyboard that was up that it no longer is.
export function startSoftKeyboardWatch(
  win: VisualViewportWindow | undefined = typeof window === "undefined" ? undefined : window,
  options: SoftKeyboardOptions = {},
): () => void {
  stopSharedWatch?.();
  const stop = watchSoftKeyboard(
    (up) => {
      softKeyboardUp = up;
      for (const listener of softKeyboardListeners) listener(up);
    },
    win,
    options,
  );
  const stopThis = (): void => {
    stop();
    if (stopSharedWatch !== stopThis) return;
    stopSharedWatch = undefined;
    if (!softKeyboardUp) return;
    softKeyboardUp = false;
    for (const listener of softKeyboardListeners) listener(false);
  };
  stopSharedWatch = stopThis;
  return stopThis;
}

/// Follow the app's soft-keyboard watcher: `onChange` hears the answer at
/// once and on every change. Starts the watcher if boot did not.
export function onSoftKeyboard(onChange: (up: boolean) => void): () => void {
  if (!stopSharedWatch) startSoftKeyboardWatch();
  softKeyboardListeners.add(onChange);
  onChange(softKeyboardUp);
  return () => {
    softKeyboardListeners.delete(onChange);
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

type MobileLatchController = {
  readonly host: HTMLElement;
  resetComposition(target: EventTarget, clearElement?: () => void): boolean;
};

const latchControllers = new WeakMap<HTMLElement, MobileLatchController>();

function findLatchController(el: Element): MobileLatchController | undefined {
  let cur: HTMLElement | null = el instanceof HTMLElement ? el : el.parentElement;
  while (cur) {
    const controller = latchControllers.get(cur);
    if (controller) return controller;
    cur = cur.parentElement;
  }
  return undefined;
}

function safeSetSelectionRange(
  input: HTMLTextAreaElement | HTMLInputElement,
  start: number,
  end: number,
): void {
  try {
    input.setSelectionRange(start, end);
  } catch {
    // Some input types do not support selection ranges.
  }
}

/// Reset any in-flight IME composition on a terminal input registered with
/// `installMobileLatchCapture` without blurring it, so Android and iOS soft
/// keyboards stay open while arming Ctrl or Alt latches. Returns false for
/// controls outside a registered latch host and for idle controls.
export function resetMobileComposition(target: Element | null | undefined): boolean {
  if (!target) return false;
  const controller = findLatchController(target);
  if (!controller) return false;

  const host = controller.host;
  if (target === host) {
    const textarea = host.querySelector<HTMLTextAreaElement>("textarea");
    const flushed = controller.resetComposition(host);
    if (textarea) {
      // Move focus from the contenteditable host onto the hidden textarea so
      // Blink finishes any host composition and routes subsequent IME input
      // through the textarea.
      textarea.focus({ preventScroll: true });
      return true;
    }
    return flushed;
  }

  if (!(target instanceof HTMLTextAreaElement || target instanceof HTMLInputElement)) {
    return false;
  }

  return controller.resetComposition(target, () => {
    // In Chromium, HTMLTextAreaElement::SetValueCommon calls
    // SetInnerEditorValue, which replaces the inner editor's children and drops
    // the composition range without emitting compositionend. When the buffer is
    // already empty, toggling through a space forces that value transition.
    if (target.value.length > 0) {
      target.value = "";
    } else {
      target.value = " ";
      target.value = "";
    }
    safeSetSelectionRange(target, 0, 0);
  });
}

/// Intercept soft-keyboard `beforeinput` (both plain `insertText` and Android
/// IME `insertCompositionText`) and single-character `keydown` events on the
/// terminal host ahead of `installGhosttyKeyParity` while a mobile modifier
/// latch is active.
export function installMobileLatchCapture(
  host: HTMLElement,
  deps: MobileLatchCaptureDeps,
): () => void {
  let suppressedInsertText: string | null = null;
  let suppressedCompositionText: string | null = null;
  let syntheticEndSentFor: string | null = null;
  let composingText = "";
  let isComposing = false;
  let dispatchingSyntheticCompositionEnd = false;

  const dispatchEmptyCompositionEnd = (target: EventTarget): void => {
    const endEvent =
      typeof CompositionEvent === "function"
        ? new CompositionEvent("compositionend", { data: "", bubbles: true, cancelable: false })
        : new Event("compositionend", { bubbles: true });
    dispatchingSyntheticCompositionEnd = true;
    try {
      target.dispatchEvent(endEvent);
    } finally {
      dispatchingSyntheticCompositionEnd = false;
    }
  };

  latchControllers.set(host, {
    host,
    resetComposition: (target, clearElement) => {
      if (!isComposing) return false;
      const pendingWord = composingText;
      suppressedInsertText = null;
      suppressedCompositionText = null;
      composingText = "";
      isComposing = false;
      // Send tracked composing text before clearing because Chromium drops the
      // composition range on value assignment without firing compositionend.
      if (pendingWord.length > 0) {
        deps.onEncoded({ data: pendingWord, interrupt: false, closeIfExited: false });
      }
      // Record the flushed word before clearing so an engine that confirms
      // synchronously inside the value write is swallowed without doubling.
      syntheticEndSentFor = pendingWord.length > 0 ? pendingWord : null;
      clearElement?.();
      dispatchEmptyCompositionEnd(target);
      return true;
    },
  });

  const onKeydown = (e: KeyboardEvent): void => {
    suppressedInsertText = null;
    if (!e.isComposing && e.keyCode !== 229) {
      syntheticEndSentFor = null;
    }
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
      if (
        !e.isComposing &&
        (e.inputType === "insertText" || e.inputType === "insertFromComposition") &&
        e.data === expected
      ) {
        e.preventDefault();
        e.stopImmediatePropagation();
        return;
      }
    }
    if (
      e.inputType === "insertCompositionText" &&
      ((suppressedCompositionText !== null && e.data === suppressedCompositionText) ||
        (syntheticEndSentFor !== null && e.data === syntheticEndSentFor))
    ) {
      e.preventDefault();
      e.stopImmediatePropagation();
      return;
    }

    const isPlainInsert = !e.isComposing && e.inputType === "insertText";
    const isCompositionInsert = e.inputType === "insertCompositionText";
    const prevComposingText = composingText;
    if (isCompositionInsert) {
      isComposing = true;
      composingText = e.data ?? "";
    }

    const latches = deps.getLatches();
    if (!latches.ctrl && !latches.alt) return;
    if (e.defaultPrevented || (!isPlainInsert && !isCompositionInsert) || !e.data) {
      return;
    }
    // Only treat a composition update as a latched key when it opens the
    // composition (previous composing text empty), so Backspace shrinking a
    // multi-character word down to one character never fires Ctrl/Alt.
    if (isCompositionInsert && prevComposingText.length > 0) {
      return;
    }

    const encoded = encodeLatchedTextInput(e.data, latches);
    if (!encoded) return;
    if (isCompositionInsert) {
      suppressedCompositionText = e.data;
      composingText = "";
    }
    deps.consumeOneshot();
    deps.onEncoded(encoded);
    e.preventDefault();
    e.stopImmediatePropagation();
  };

  const onInput = (e: Event): void => {
    if (suppressedCompositionText === null) return;
    const target = e.target;
    if (target instanceof HTMLTextAreaElement || target instanceof HTMLInputElement) {
      const expected = suppressedCompositionText;
      suppressedCompositionText = null;
      // Mark the consumed text before clearing so both a synchronous
      // compositionend inside the value write and a later real end are swallowed.
      isComposing = false;
      composingText = "";
      syntheticEndSentFor = expected;
      if (target.value.length > 0) {
        // Clear the non-cancelable insertCompositionText write so Chromium's
        // SetInnerEditorValue drops the consumed span before the next key.
        target.value = "";
        safeSetSelectionRange(target, 0, 0);
      }
      // Dispatch the empty compositionend immediately so downstream handlers
      // exit composing state even when Chromium emits no real compositionend.
      dispatchEmptyCompositionEnd(target);
      return;
    }
    if (target === host) {
      const textarea = host.querySelector<HTMLTextAreaElement>("textarea");
      if (!textarea) return;
      const expected = suppressedCompositionText;
      suppressedCompositionText = null;
      isComposing = false;
      composingText = "";
      syntheticEndSentFor = expected;
      // Move focus from the contenteditable host onto the hidden textarea so a
      // locked latch's next character opens a fresh composition there.
      textarea.focus({ preventScroll: true });
      dispatchEmptyCompositionEnd(host);
    }
  };

  const onCompositionStart = (): void => {
    isComposing = true;
    composingText = "";
    suppressedInsertText = null;
    suppressedCompositionText = null;
    syntheticEndSentFor = null;
  };

  const onCompositionEnd = (e: CompositionEvent): void => {
    if (dispatchingSyntheticCompositionEnd) return;
    isComposing = false;
    composingText = "";

    if (syntheticEndSentFor !== null) {
      const expected = syntheticEndSentFor;
      syntheticEndSentFor = null;
      if (e.data && e.data.startsWith(expected)) {
        const remainder = e.data.slice(expected.length);
        suppressedInsertText = e.data;
        if (
          (e.target instanceof HTMLTextAreaElement || e.target instanceof HTMLInputElement) &&
          e.target.value === e.data
        ) {
          e.target.value = "";
          safeSetSelectionRange(e.target, 0, 0);
        }
        e.preventDefault();
        e.stopImmediatePropagation();
        if (remainder.length > 0) {
          deps.onEncoded({ data: remainder, interrupt: false, closeIfExited: false });
        }
      }
      return;
    }

    if (suppressedCompositionText === null) return;
    const expected = suppressedCompositionText;
    suppressedCompositionText = null;
    if (!e.data) return;

    const isInputTarget =
      e.target instanceof HTMLTextAreaElement || e.target instanceof HTMLInputElement;
    if (e.data !== expected) {
      // On a contenteditable host that could not be cleared via .value, a
      // continued composition commits as "<consumed><rest>"; strip the consumed
      // prefix and emit only the remaining text.
      if (isInputTarget || !e.data.startsWith(expected)) return;
      const remainder = e.data.slice(expected.length);
      suppressedInsertText = e.data;
      e.preventDefault();
      e.stopImmediatePropagation();
      if (remainder.length > 0) {
        deps.onEncoded({ data: remainder, interrupt: false, closeIfExited: false });
      }
      const dispatchTarget = e.target instanceof EventTarget ? e.target : host;
      dispatchEmptyCompositionEnd(dispatchTarget);
      return;
    }

    suppressedInsertText = expected;
    if (isInputTarget && e.target.value === expected) {
      e.target.value = "";
      safeSetSelectionRange(e.target, 0, 0);
    }
    e.preventDefault();
    e.stopImmediatePropagation();

    const dispatchTarget = e.target instanceof EventTarget ? e.target : host;
    dispatchEmptyCompositionEnd(dispatchTarget);
  };

  const clearSuppressedInsert = (): void => {
    suppressedInsertText = null;
  };

  const onFocusout = (e: FocusEvent): void => {
    if (e.relatedTarget instanceof Node && host.contains(e.relatedTarget)) {
      return;
    }
    suppressedInsertText = null;
    suppressedCompositionText = null;
    syntheticEndSentFor = null;
    composingText = "";
    isComposing = false;
  };

  host.addEventListener("keydown", onKeydown, true);
  host.addEventListener("beforeinput", onBeforeInput, true);
  host.addEventListener("input", onInput, true);
  host.addEventListener("keyup", clearSuppressedInsert, true);
  host.addEventListener("focusout", onFocusout, true);
  host.addEventListener("compositionstart", onCompositionStart, true);
  host.addEventListener("compositionend", onCompositionEnd, true);

  return () => {
    latchControllers.delete(host);
    host.removeEventListener("keydown", onKeydown, true);
    host.removeEventListener("beforeinput", onBeforeInput, true);
    host.removeEventListener("input", onInput, true);
    host.removeEventListener("keyup", clearSuppressedInsert, true);
    host.removeEventListener("focusout", onFocusout, true);
    host.removeEventListener("compositionstart", onCompositionStart, true);
    host.removeEventListener("compositionend", onCompositionEnd, true);
  };
}
