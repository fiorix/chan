// @vitest-environment jsdom
//
// A one-finger drag over a terminal scrolls it the way the wheel does: the
// shell's history moves under the finger, and a program that owns the wheel
// gets one wheel report, or one arrow on the alternate screen, per row of
// travel. TerminalTab is mounted on the shared fixture's widget, whose core
// parses the program's output, so mouse tracking and the alternate screen
// are the program's own.

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import { terminalPreferences } from "../__tests__/standalone";
import { __testSetStandalonePreferences } from "../state/store.svelte";
import TerminalTab from "./TerminalTab.svelte";
import { ghosttyCellMetrics, ghosttyTextarea, mountGhosttyTerminal } from "../__tests__/ghosttyTab";
import {
  attach,
  installTerminalDom,
  output,
  receive,
  resetTerminals,
  resizeObservers,
  seatTerminals,
  sentFrames,
  terminalTab,
  TerminalSocket,
} from "../__tests__/terminalTab";

installTerminalDom();

afterEach(() => {
  resetTerminals();
  vi.restoreAllMocks();
  __testSetStandalonePreferences(null);
});

/// A mounted terminal of 220 by 24 cells, fitted, its canvas laid out at
/// the window's origin.
async function attached() {
  __testSetStandalonePreferences(terminalPreferences());
  const [tab] = seatTerminals([terminalTab()]);
  const { target, term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  await attach(socket, { id: "sess-1" });
  await receive(socket, { type: "ready", cols: 220, rows: 24 });
  const host = target.querySelector<HTMLElement>(".terminal-host")!;
  const cell = ghosttyCellMetrics(term);
  Object.defineProperty(host, "clientWidth", { configurable: true, value: 220 * cell.width });
  Object.defineProperty(host, "clientHeight", { configurable: true, value: 24 * cell.height });
  for (const observer of resizeObservers) observer.callback();
  await vi.waitFor(() => expect({ cols: term.cols, rows: term.rows }).toEqual({ cols: 220, rows: 24 }));
  const canvas = term.element!.querySelector("canvas")!;
  canvas.getBoundingClientRect = () => new DOMRect(0, 0, 220 * cell.width, 24 * cell.height);
  socket.sent.splice(0);
  return { term, socket, canvas, cell };
}

function inputs(socket: TerminalSocket): unknown[] {
  return sentFrames(socket)
    .filter((f) => f.type === "input")
    .map((f) => f.data);
}

/// A touch event on `target` at `y`, in the column at `x`.
function touch(target: EventTarget, type: string, x: number, y: number): Event {
  const event = new Event(type, { bubbles: true, cancelable: true });
  const point = [{ identifier: 0, clientX: x, clientY: y }];
  const ending = type === "touchend" || type === "touchcancel";
  Object.defineProperty(event, "touches", { value: ending ? [] : point });
  Object.defineProperty(event, "changedTouches", { value: point });
  target.dispatchEvent(event);
  return event;
}

/// A slow drag from `from` through `ys`: the first move claims the scroll,
/// then each later one scrolls by its travel. Released at the last `y`.
function drag(canvas: Element, x: number, from: number, ys: number[]): void {
  touch(canvas, "touchstart", x, from);
  for (const y of ys) touch(canvas, "touchmove", x, y);
  touch(canvas, "touchend", x, ys.at(-1)!);
}

describe("a touch drag over a terminal", () => {
  test("moves the shell's history under the finger and sends nothing", async () => {
    const { term, socket, canvas, cell } = await attached();
    await output(socket, Array.from({ length: 100 }, (_, i) => `line ${i}\r\n`).join(""));
    socket.sent.splice(0);

    drag(canvas, 100, 100, [100 + 2 * cell.height, 100 + 5 * cell.height]);
    expect(term.viewport.offset).toBeCloseTo(3);
    drag(canvas, 100, 300, [300 - cell.height, 300 - 2 * cell.height]);
    expect(term.viewport.offset).toBeCloseTo(2);
    expect(inputs(socket)).toEqual([]);
  });

  test("sends an SGR wheel report per row to a program tracking the mouse", async () => {
    const { socket, canvas, cell } = await attached();
    await output(socket, "\x1b[?1000h\x1b[?1006h");
    socket.sent.splice(0);
    const x = 150.5 * cell.width;

    // Claimed at 3.5 rows, then 3.25 rows down: older output, wheel up.
    touch(canvas, "touchstart", x, 2 * cell.height);
    touch(canvas, "touchmove", x, 3.5 * cell.height);
    touch(canvas, "touchmove", x, 6.75 * cell.height);
    // Back up 2.5 rows, the quarter row carried: wheel down, at the finger's row.
    touch(canvas, "touchmove", x, 4.25 * cell.height);
    touch(canvas, "touchend", x, 4.25 * cell.height);

    expect(inputs(socket)).toEqual([
      "\x1b[<64;151;7M",
      "\x1b[<64;151;7M",
      "\x1b[<64;151;7M",
      "\x1b[<65;151;5M",
      "\x1b[<65;151;5M",
    ]);
  });

  test("sends an arrow per row on the alternate screen without mouse tracking", async () => {
    const { socket, canvas, cell } = await attached();
    await output(socket, "\x1b[?1049h");
    socket.sent.splice(0);

    drag(canvas, 100, 100, [120, 120 + 2.75 * cell.height]);
    await output(socket, "\x1b[?1h");
    // A new drag starts without the last one's three quarters of a row.
    drag(canvas, 100, 300, [280, 280 - 1.5 * cell.height]);

    expect(inputs(socket)).toEqual(["\x1b[A", "\x1b[A", "\x1bOB"]);
  });

  test("keeps its release from raising the keyboard, which a tap still does", async () => {
    const { term, canvas, cell } = await attached();
    const textarea = ghosttyTextarea(term);
    textarea.blur();

    drag(canvas, 100, 100, [100 + cell.height, 100 + 3 * cell.height]);
    expect(document.activeElement).not.toBe(textarea);

    touch(canvas, "touchstart", 100, 100);
    touch(canvas, "touchend", 100, 100);
    expect(document.activeElement).toBe(textarea);
  });

  /// A flick from `from` toward `to`, 10 ms between moves, on a faked clock.
  function flick(canvas: Element, from: number, to: number): void {
    touch(canvas, "touchstart", 100, from);
    const step = (to - from) / 4;
    for (let i = 1; i <= 4; i += 1) {
      vi.advanceTimersByTime(10);
      touch(canvas, "touchmove", 100, from + i * step);
    }
    touch(canvas, "touchend", 100, to);
  }

  test("a flick against the end of history stops, so the next tap raises the keyboard", async () => {
    const { term, socket, canvas } = await attached();
    await output(socket, Array.from({ length: 100 }, (_, i) => `line ${i}\r\n`).join(""));
    const textarea = ghosttyTextarea(term);
    textarea.blur();
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      expect(term.viewport.offset).toBe(0);
      flick(canvas, 300, 220);
      vi.advanceTimersByTime(50);

      touch(canvas, "touchstart", 100, 100);
      touch(canvas, "touchend", 100, 100);
      expect(document.activeElement).toBe(textarea);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a flick into history keeps coasting past the finger's release", async () => {
    const { term, socket, canvas } = await attached();
    await output(socket, Array.from({ length: 100 }, (_, i) => `line ${i}\r\n`).join(""));
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      flick(canvas, 100, 180);
      const released = term.viewport.offset;
      vi.advanceTimersByTime(20);
      const firstFrame = term.viewport.offset;
      vi.advanceTimersByTime(50);
      expect(firstFrame).toBeGreaterThan(released);
      expect(term.viewport.offset).toBeGreaterThan(firstFrame);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a flick on the alternate screen stops sending arrows a second after the release", async () => {
    const { socket, canvas } = await attached();
    await output(socket, "\x1b[?1049h");
    socket.sent.splice(0);
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      flick(canvas, 100, 180);
      vi.advanceTimersByTime(500);
      const halfway = inputs(socket).length;
      vi.advanceTimersByTime(400);
      expect(inputs(socket).length, "still coasting at 0.9 s").toBeGreaterThan(halfway);
      vi.advanceTimersByTime(200);
      const stopped = inputs(socket).length;
      vi.advanceTimersByTime(2000);
      expect(inputs(socket).length, "no arrows after 1 s").toBe(stopped);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a history flick that a program's screen interrupts stops a second after the release", async () => {
    const { socket, canvas } = await attached();
    await output(socket, Array.from({ length: 1000 }, (_, i) => `line ${i}\r\n`).join(""));
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      flick(canvas, 100, 180);
      vi.advanceTimersByTime(200);
      socket.sent.splice(0);
      await output(socket, "\x1b[?1049h");
      vi.advanceTimersByTime(500);
      expect(inputs(socket).length, "arrows once the program has the screen").toBeGreaterThan(0);
      vi.advanceTimersByTime(400);
      const stopped = inputs(socket).length;
      vi.advanceTimersByTime(2000);
      expect(inputs(socket).length, "no arrows after 1 s").toBe(stopped);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a flick into history is not cut short at a second", async () => {
    const { term, socket, canvas } = await attached();
    await output(socket, Array.from({ length: 1000 }, (_, i) => `line ${i}\r\n`).join(""));
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      flick(canvas, 100, 180);
      vi.advanceTimersByTime(1100);
      const atLimit = term.viewport.offset;
      vi.advanceTimersByTime(600);
      expect(term.viewport.offset).toBeGreaterThan(atLimit);
    } finally {
      vi.useRealTimers();
    }
  });

  test("a flick on the alternate screen keeps sending arrows past the first frame", async () => {
    const { socket, canvas } = await attached();
    await output(socket, "\x1b[?1049h");
    socket.sent.splice(0);
    vi.useFakeTimers({ toFake: ["performance", "requestAnimationFrame", "cancelAnimationFrame"] });
    try {
      flick(canvas, 100, 180);
      const released = inputs(socket).length;
      vi.advanceTimersByTime(20);
      const firstFrame = inputs(socket).length;
      vi.advanceTimersByTime(50);
      expect(firstFrame).toBeGreaterThan(released);
      expect(inputs(socket).length).toBeGreaterThan(firstFrame);
      expect(new Set(inputs(socket))).toEqual(new Set(["\x1b[A"]));
    } finally {
      vi.useRealTimers();
    }
  });
});
