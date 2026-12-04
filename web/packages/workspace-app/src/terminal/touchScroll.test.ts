// @vitest-environment jsdom

import { afterEach, describe, expect, test } from "vitest";

import { installTerminalTouchScroll, TouchScrollRows, type TouchScrollClock } from "./touchScroll";

type Point = { x: number; y: number; id?: number; touchType?: string };

/// A clock the test moves by hand, with the coasting frames it queued.
function manualClock() {
  let time = 0;
  let next = 1;
  const frames = new Map<number, (time: number) => void>();
  const clock: TouchScrollClock = {
    now: () => time,
    frame: (callback) => {
      frames.set(next, callback);
      return next++;
    },
    cancelFrame: (handle) => void frames.delete(handle),
  };
  return {
    clock,
    advance(ms: number) {
      time += ms;
    },
    /// Run the queued frame `ms` after the last one. False when none waits.
    frame(ms = 16): boolean {
      const entry = frames.entries().next();
      if (entry.done) return false;
      const [handle, callback] = entry.value;
      frames.delete(handle);
      time += ms;
      callback(time);
      return true;
    },
    pending: () => frames.size,
  };
}

/// A touch event on `target` with `points` down, `changed` the ones it is
/// about; an end or cancel leaves no touch down.
function touch(target: EventTarget, type: string, points: Point[], changed: Point[] = points): Event {
  const event = new Event(type, { bubbles: true, cancelable: true });
  const list = (ps: Point[]) =>
    ps.map((p) => ({ identifier: p.id ?? 0, clientX: p.x, clientY: p.y, touchType: p.touchType ?? "direct" }));
  const ending = type === "touchend" || type === "touchcancel";
  Object.defineProperty(event, "touches", { value: list(ending ? [] : points) });
  Object.defineProperty(event, "changedTouches", { value: list(changed) });
  target.dispatchEvent(event);
  return event;
}

const cleanups: Array<() => void> = [];
afterEach(() => {
  for (const cleanup of cleanups.splice(0)) cleanup();
  document.body.replaceChildren();
});

/// A host with a canvas inside it that records the touch ends reaching it,
/// as the widget's focus-on-touchend listens. `moves` answers whether a
/// scroll moved anything; by default every one does.
function setup(moves: () => boolean = () => true, coastLimitMs?: () => number | undefined) {
  const host = document.createElement("div");
  const canvas = document.createElement("canvas");
  host.append(canvas);
  document.body.append(host);
  const ends: string[] = [];
  canvas.addEventListener("touchend", (e) => ends.push(e.type));
  canvas.addEventListener("touchcancel", (e) => ends.push(e.type));
  const scrolls: Array<[number, number, number]> = [];
  // How many scrolls came before each claimed drag began.
  const begins: number[] = [];
  const time = manualClock();
  cleanups.push(
    installTerminalTouchScroll(host, {
      begin: () => begins.push(scrolls.length),
      scroll: (deltaY, x, y) => {
        scrolls.push([deltaY, x, y]);
        return moves();
      },
      coastLimitMs,
      clock: time.clock,
    }),
  );
  return { canvas, ends, scrolls, begins, time };
}

/// A slow vertical drag from (100, 100) through `ys`, 50 ms apart.
function drag(canvas: Element, time: ReturnType<typeof manualClock>, ys: number[]): Event[] {
  touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
  return ys.map((y) => {
    time.advance(50);
    return touch(canvas, "touchmove", [{ x: 100, y }]);
  });
}

describe("installTerminalTouchScroll", () => {
  test("a vertical drag scrolls by its travel once past the slop, with no jump", () => {
    const { canvas, scrolls, begins, time } = setup();
    const moves = drag(canvas, time, [104, 112, 130, 120]);

    expect(begins).toEqual([0]);
    expect(scrolls).toEqual([
      [18, 100, 130],
      [-10, 100, 120],
    ]);
    expect(moves.map((e) => e.defaultPrevented)).toEqual([false, true, true, true]);
  });

  test("a claimed release is kept from the canvas and a slow one does not coast", () => {
    const { canvas, ends, time } = setup();
    drag(canvas, time, [112, 130]);
    time.advance(200);
    const end = touch(canvas, "touchend", [], [{ x: 100, y: 130 }]);

    expect(ends).toEqual([]);
    expect(end.defaultPrevented).toBe(true);
    expect(time.pending()).toBe(0);
  });

  test("a tap reaches the canvas, so it can still raise the keyboard", () => {
    const { canvas, ends, scrolls, begins } = setup();
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    touch(canvas, "touchmove", [{ x: 102, y: 103 }]);
    const end = touch(canvas, "touchend", [], [{ x: 102, y: 103 }]);

    expect(begins).toEqual([]);
    expect(scrolls).toEqual([]);
    expect(ends).toEqual(["touchend"]);
    expect(end.defaultPrevented).toBe(false);
  });

  test("a horizontal drag stays with the page", () => {
    const { canvas, ends, scrolls, begins, time } = setup();
    const moves = drag(canvas, time, [100, 104]).concat(touch(canvas, "touchmove", [{ x: 140, y: 104 }]));
    touch(canvas, "touchmove", [{ x: 160, y: 140 }]);
    touch(canvas, "touchend", [], [{ x: 160, y: 140 }]);

    expect(begins).toEqual([]);
    expect(scrolls).toEqual([]);
    expect(moves.some((e) => e.defaultPrevented)).toBe(false);
    expect(ends).toEqual(["touchend"]);
  });

  test("a second finger ends the scroll", () => {
    const { canvas, scrolls, time } = setup();
    drag(canvas, time, [120, 130]);
    touch(canvas, "touchstart", [{ x: 100, y: 130 }, { x: 200, y: 130, id: 1 }], [{ x: 200, y: 130, id: 1 }]);
    touch(canvas, "touchmove", [{ x: 100, y: 160 }, { x: 200, y: 160, id: 1 }]);

    expect(scrolls).toEqual([[10, 100, 130]]);
  });

  test("a flick coasts with a decaying speed until it stops", () => {
    const { canvas, scrolls, time } = setup();
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [120, 140, 160, 180]) {
      time.advance(10);
      touch(canvas, "touchmove", [{ x: 100, y }]);
    }
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    const dragged = scrolls.length;

    expect(time.frame()).toBe(true);
    // 2 px/ms over 16 ms, at the release point.
    expect(scrolls[dragged]).toEqual([32, 100, 180]);
    let frames = 1;
    while (time.frame()) frames += 1;
    const coast = scrolls.slice(dragged).map(([d]) => d);
    expect(coast.every((d, i) => i === 0 || (d > 0 && d < coast[i - 1]))).toBe(true);
    expect(frames).toBeGreaterThan(10);
  });

  test("a coast stops at its limit, counted from the release", () => {
    const { canvas, ends, scrolls, time } = setup(
      () => true,
      () => 100,
    );
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [120, 140, 160, 180]) {
      time.advance(10);
      touch(canvas, "touchmove", [{ x: 100, y }]);
    }
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    const dragged = scrolls.length;

    let frames = 0;
    while (time.frame()) frames += 1;
    // Frames at 16 to 96 ms travel; the one at 112 ms is past the limit.
    expect(scrolls.length - dragged).toBe(6);
    expect(frames).toBe(7);

    // The coast is over, so the next tap reaches the canvas.
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    touch(canvas, "touchend", [], [{ x: 100, y: 100 }]);
    expect(ends).toEqual(["touchend"]);
  });

  test("a coast takes a limit that appears mid-coast, as when a program takes the screen", () => {
    let limit: number | undefined;
    const { canvas, scrolls, time } = setup(
      () => true,
      () => limit,
    );
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [120, 140, 160, 180]) {
      time.advance(10);
      touch(canvas, "touchmove", [{ x: 100, y }]);
    }
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    const dragged = scrolls.length;
    expect(time.frame()).toBe(true);
    expect(time.frame()).toBe(true);
    expect(time.frame()).toBe(true);
    // 48 ms after the release the route changes to one limited to 40 ms.
    limit = 40;
    expect(time.frame()).toBe(true);
    expect(time.frame(), "no frame queued past the limit").toBe(false);
    expect(scrolls.length - dragged).toBe(3);
  });

  test("a stylus is left to the widget's pen selection", () => {
    const { canvas, ends, scrolls, begins } = setup();
    touch(canvas, "touchstart", [{ x: 100, y: 100, touchType: "stylus" }]);
    const moves = [140, 180].map((y) => touch(canvas, "touchmove", [{ x: 100, y, touchType: "stylus" }]));
    touch(canvas, "touchend", [], [{ x: 100, y: 180, touchType: "stylus" }]);
    expect(scrolls).toEqual([]);
    expect(begins).toEqual([]);
    expect(moves.some((e) => e.defaultPrevented)).toBe(false);
    expect(ends).toEqual(["touchend"]);
  });

  test("a pen that Chrome names by its pointerdown is left to the widget, and a finger after it scrolls", () => {
    const { canvas, scrolls, begins } = setup();
    const pointer = (type: string, pointerType: string): void => {
      const event = new Event(type, { bubbles: true, cancelable: true });
      Object.defineProperty(event, "pointerType", { value: pointerType });
      canvas.dispatchEvent(event);
    };
    pointer("pointerdown", "pen");
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    const moves = [140, 180].map((y) => touch(canvas, "touchmove", [{ x: 100, y }]));
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    pointer("pointerup", "pen");
    expect(scrolls).toEqual([]);
    expect(begins).toEqual([]);
    expect(moves.some((e) => e.defaultPrevented)).toBe(false);

    pointer("pointerdown", "touch");
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [140, 180]) touch(canvas, "touchmove", [{ x: 100, y }]);
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    expect(scrolls.length, "the pen's lift leaves a finger's drag to scroll").toBeGreaterThan(0);

    // A pen whose lift never reaches the host does not hold off the next finger.
    const before = scrolls.length;
    pointer("pointerdown", "pen");
    pointer("pointerdown", "touch");
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [140, 180]) touch(canvas, "touchmove", [{ x: 100, y }]);
    expect(scrolls.length, "a finger after a lost pen lift scrolls").toBeGreaterThan(before);
  });

  test("a coast ends where the view stops moving, so the next tap reaches the canvas", () => {
    let moving = true;
    const { canvas, ends, scrolls, time } = setup(() => moving);
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [120, 140, 160, 180]) {
      time.advance(10);
      touch(canvas, "touchmove", [{ x: 100, y }]);
    }
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    expect(time.frame()).toBe(true);
    moving = false;
    expect(time.frame()).toBe(true);
    const clamped = scrolls.length;

    expect(time.frame()).toBe(false);
    touch(canvas, "touchstart", [{ x: 100, y: 300 }]);
    touch(canvas, "touchend", [], [{ x: 100, y: 300 }]);

    expect(scrolls).toHaveLength(clamped);
    expect(ends).toEqual(["touchend"]);
  });

  test("a coast whose frames stop for a while ends instead of jumping", () => {
    const { canvas, scrolls, time } = setup();
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [120, 140, 160, 180]) {
      time.advance(10);
      touch(canvas, "touchmove", [{ x: 100, y }]);
    }
    touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
    expect(time.frame()).toBe(true);
    const coasted = scrolls.length;

    // The page was hidden for 10 s: no frame ran in between.
    expect(time.frame(10_000)).toBe(true);

    expect(scrolls).toHaveLength(coasted);
    expect(time.frame()).toBe(false);
  });

  test("a frame 100 ms late still coasts, one 101 ms late ends the coast", () => {
    for (const [gap, coasts] of [
      [100, true],
      [101, false],
    ] as const) {
      const { canvas, scrolls, time } = setup();
      touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
      for (const y of [120, 140, 160, 180]) {
        time.advance(10);
        touch(canvas, "touchmove", [{ x: 100, y }]);
      }
      touch(canvas, "touchend", [], [{ x: 100, y: 180 }]);
      expect(time.frame()).toBe(true);
      const coasted = scrolls.length;

      expect(time.frame(gap)).toBe(true);

      expect(scrolls).toHaveLength(coasts ? coasted + 1 : coasted);
      expect(time.frame()).toBe(coasts);
    }
  });

  test("a tap stops a coast and is kept from the canvas", () => {
    const { canvas, ends, scrolls, time } = setup();
    touch(canvas, "touchstart", [{ x: 100, y: 100 }]);
    for (const y of [80, 60, 40]) {
      time.advance(10);
      touch(canvas, "touchmove", [{ x: 100, y }]);
    }
    touch(canvas, "touchend", [], [{ x: 100, y: 40 }]);
    time.frame();
    const coasted = scrolls.length;

    touch(canvas, "touchstart", [{ x: 100, y: 300 }]);
    touch(canvas, "touchend", [], [{ x: 100, y: 300 }]);

    expect(time.frame()).toBe(false);
    expect(scrolls).toHaveLength(coasted);
    expect(ends).toEqual([]);
  });

  test("the cleanup stops a coast and every listener", () => {
    const host = document.createElement("div");
    document.body.append(host);
    const scrolls: number[] = [];
    const time = manualClock();
    const cleanup = installTerminalTouchScroll(host, {
      begin: () => {},
      scroll: (d) => scrolls.push(d) > 0,
      clock: time.clock,
    });
    touch(host, "touchstart", [{ x: 0, y: 0 }]);
    for (const y of [20, 40, 60]) {
      time.advance(10);
      touch(host, "touchmove", [{ x: 0, y }]);
    }
    touch(host, "touchend", [], [{ x: 0, y: 60 }]);
    cleanup();
    const before = scrolls.length;
    touch(host, "touchstart", [{ x: 0, y: 0 }]);
    touch(host, "touchmove", [{ x: 0, y: 50 }]);

    expect(time.pending()).toBe(0);
    expect(scrolls).toHaveLength(before);
  });
});

describe("TouchScrollRows", () => {
  test("carries the fraction toward the next whole row, either way", () => {
    const rows = new TouchScrollRows();
    expect([0.4, 0.4, 0.4, -0.5, -1.9].map((r) => rows.consume(r))).toEqual([0, 0, 1, 0, -2]);
  });

  test("reset drops the carried fraction", () => {
    const rows = new TouchScrollRows();
    rows.consume(0.9);
    rows.reset();
    expect(rows.consume(0.5)).toBe(0);
  });
});
