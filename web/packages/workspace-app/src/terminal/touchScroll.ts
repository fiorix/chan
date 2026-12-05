/// One-finger vertical drags over a terminal, turned into scroll travel. A
/// touch screen sends no wheel events and the widget ignores touch pointers,
/// so without this a drag over the terminal scrolls nothing: neither the
/// shell's history nor a full-screen program that scrolls on the wheel.
///
/// A drag is claimed once it travels SLOP_PX mostly vertically; a
/// horizontal or multi-finger touch is left to other handlers (the host's
/// `touch-action: none` keeps the browser itself from panning), and so is a
/// stylus, which the widget's pen selection owns: WebKit marks an Apple
/// Pencil's touch as one, and Chrome sends a pen's pointerdown before its
/// touchstart. A claimed drag
/// reports its travel as it moves, then coasts on the release velocity like
/// a native scroll view, until the view stops moving or the page misses its
/// frames. Its release is kept from the widget, whose touchend would
/// otherwise focus the input and raise the soft keyboard. A tap that stops a
/// coasting scroll is kept the same way, as on iOS.

/// Travel, in CSS pixels, before a touch counts as a scroll.
const SLOP_PX = 8;
/// Moves older than this before the release do not count toward its velocity.
const VELOCITY_WINDOW_MS = 100;
/// Moves spanning less than this give no velocity: too few to measure a flick.
const MIN_VELOCITY_SPAN_MS = 10;
/// Release speed, in px/ms, below which the scroll stops with the finger.
const MIN_FLING = 0.25;
/// Coasting speed kept per millisecond: UIScrollView's normal deceleration.
const DECELERATION = 0.998;
/// Coasting speed, in px/ms, at which the scroll stops.
const MIN_COAST = 0.02;
/// A coasting frame later than this after the last one means the page was
/// hidden or stalled; the coast stops there rather than jumping.
const MAX_FRAME_GAP_MS = 100;

export type TouchScrollClock = {
  now(): number;
  frame(callback: (time: number) => void): number;
  cancelFrame(handle: number): void;
};

export type TouchScrollOptions = {
  /// A drag was claimed: its travel starts a new gesture.
  begin(): void;
  /// Scroll by `deltaY` CSS pixels of travel: positive when the finger moves
  /// down, which shows older output. `clientX`/`clientY` is where the travel
  /// happens, the finger or, while coasting, where it left the screen.
  /// Returns false when nothing moved, which ends a coast.
  scroll(deltaY: number, clientX: number, clientY: number): boolean;
  /// The longest a coast may run from the release, in milliseconds, asked
  /// on every frame, so a coast whose travel starts going elsewhere takes
  /// that route's limit; undefined for no limit. For travel that goes to a
  /// program, which cannot say when it stops moving, so the view never ends
  /// the coast.
  coastLimitMs?(): number | undefined;
  clock?: TouchScrollClock;
};

type Sample = { y: number; time: number };

type Gesture = {
  id: number;
  startX: number;
  startY: number;
  lastY: number;
  /// undefined until the touch travels SLOP_PX; then whether it scrolls.
  claimed: boolean | undefined;
  /// The touch stopped a coasting scroll, so its release is no tap.
  stoppedCoast: boolean;
  samples: Sample[];
};

const browserClock: TouchScrollClock = {
  now: () => performance.now(),
  frame: (callback) => requestAnimationFrame(callback),
  cancelFrame: (handle) => cancelAnimationFrame(handle),
};

/// Install touch scrolling on `host`. Listens in the capture phase so a
/// claimed release is stopped before it reaches the widget's canvas.
/// Returns the cleanup.
export function installTerminalTouchScroll(host: HTMLElement, options: TouchScrollOptions): () => void {
  const clock = options.clock ?? browserClock;
  let gesture: Gesture | undefined;
  // A pen touches the host: set by its pointerdown, cleared when it lifts or
  // when the next pointer down is not a pen, in case its lift went elsewhere.
  let penDown = false;
  let coast:
    | { handle: number; velocity: number; time: number; released: number; x: number; y: number }
    | undefined;

  const stopCoast = (): boolean => {
    if (!coast) return false;
    clock.cancelFrame(coast.handle);
    coast = undefined;
    return true;
  };

  const coastFrame = (time: number): void => {
    if (!coast) return;
    const elapsed = Math.max(0, time - coast.time);
    const limit = options.coastLimitMs?.();
    if (elapsed > MAX_FRAME_GAP_MS || (limit !== undefined && time - coast.released > limit)) {
      coast = undefined;
      return;
    }
    coast.time = time;
    const travel = coast.velocity * elapsed;
    coast.velocity *= Math.pow(DECELERATION, elapsed);
    const moved = travel === 0 || options.scroll(travel, coast.x, coast.y);
    if (!coast) return;
    if (!moved || Math.abs(coast.velocity) < MIN_COAST) {
      coast = undefined;
      return;
    }
    coast.handle = clock.frame(coastFrame);
  };

  const releaseVelocity = (samples: Sample[], now: number): number => {
    const recent = samples.filter((sample) => now - sample.time <= VELOCITY_WINDOW_MS);
    if (recent.length < 2) return 0;
    const first = recent[0];
    const last = recent[recent.length - 1];
    const elapsed = last.time - first.time;
    return elapsed >= MIN_VELOCITY_SPAN_MS ? (last.y - first.y) / elapsed : 0;
  };

  const tracked = (event: TouchEvent): Touch | undefined => {
    if (!gesture || event.touches.length > 1) return undefined;
    for (const touch of Array.from(event.changedTouches)) {
      if (touch.identifier === gesture.id) return touch;
    }
    return undefined;
  };

  const onTouchStart = (event: TouchEvent): void => {
    const stoppedCoast = stopCoast();
    if (event.touches.length !== 1) {
      gesture = undefined;
      return;
    }
    const touch = event.touches[0];
    if (penDown || (touch as Touch & { touchType?: string }).touchType === "stylus") {
      gesture = undefined;
      return;
    }
    gesture = {
      id: touch.identifier,
      startX: touch.clientX,
      startY: touch.clientY,
      lastY: touch.clientY,
      claimed: undefined,
      stoppedCoast,
      samples: [{ y: touch.clientY, time: clock.now() }],
    };
  };

  const onTouchMove = (event: TouchEvent): void => {
    if (gesture && event.touches.length > 1) {
      gesture = undefined;
      return;
    }
    const touch = tracked(event);
    if (!touch || !gesture || gesture.claimed === false) return;
    if (gesture.claimed === undefined) {
      const dx = touch.clientX - gesture.startX;
      const dy = touch.clientY - gesture.startY;
      if (Math.max(Math.abs(dx), Math.abs(dy)) < SLOP_PX) return;
      gesture.claimed = Math.abs(dy) > Math.abs(dx);
      if (!gesture.claimed) return;
      options.begin();
      // Travel starts here, so the slop does not land as a jump.
      gesture.lastY = touch.clientY;
    }
    if (event.cancelable) event.preventDefault();
    const deltaY = touch.clientY - gesture.lastY;
    gesture.lastY = touch.clientY;
    const now = clock.now();
    gesture.samples.push({ y: touch.clientY, time: now });
    if (gesture.samples.length > 16) gesture.samples.shift();
    if (deltaY !== 0) options.scroll(deltaY, touch.clientX, touch.clientY);
  };

  const onTouchEnd = (event: TouchEvent): void => {
    const touch = tracked(event);
    const ended = gesture;
    if (!touch || !ended) {
      if (event.touches.length === 0) gesture = undefined;
      return;
    }
    gesture = undefined;
    if (!ended.claimed && !ended.stoppedCoast) return;
    // Keep the release from the widget's focus-on-touchend and the
    // compatibility mouse events a tap would raise.
    event.stopPropagation();
    if (event.cancelable) event.preventDefault();
    if (!ended.claimed || event.type !== "touchend") return;
    const now = clock.now();
    const velocity = releaseVelocity(ended.samples, now);
    if (Math.abs(velocity) < MIN_FLING) return;
    coast = { handle: 0, velocity, time: now, released: now, x: touch.clientX, y: touch.clientY };
    coast.handle = clock.frame(coastFrame);
  };

  const onPointerDown = (event: PointerEvent): void => {
    penDown = event.pointerType === "pen";
  };
  const onPointerUp = (event: PointerEvent): void => {
    if (event.pointerType === "pen") penDown = false;
  };
  host.addEventListener("pointerdown", onPointerDown, { capture: true, passive: true });
  host.addEventListener("pointerup", onPointerUp, { capture: true, passive: true });
  host.addEventListener("pointercancel", onPointerUp, { capture: true, passive: true });
  host.addEventListener("touchstart", onTouchStart, { capture: true, passive: true });
  host.addEventListener("touchmove", onTouchMove, { capture: true, passive: false });
  host.addEventListener("touchend", onTouchEnd, { capture: true, passive: false });
  host.addEventListener("touchcancel", onTouchEnd, { capture: true, passive: false });
  return () => {
    stopCoast();
    gesture = undefined;
    host.removeEventListener("pointerdown", onPointerDown, { capture: true });
    host.removeEventListener("pointerup", onPointerUp, { capture: true });
    host.removeEventListener("pointercancel", onPointerUp, { capture: true });
    host.removeEventListener("touchstart", onTouchStart, { capture: true });
    host.removeEventListener("touchmove", onTouchMove, { capture: true });
    host.removeEventListener("touchend", onTouchEnd, { capture: true });
    host.removeEventListener("touchcancel", onTouchEnd, { capture: true });
  };
}

/// Whole rows out of fractional travel, the fraction carried to the next
/// call. One per terminal: the carry belongs to the gesture in progress.
export class TouchScrollRows {
  private partial = 0;

  /// Whole rows `rows` of travel completes, with the carried fraction.
  /// Positive for travel toward older output.
  consume(rows: number): number {
    this.partial += rows;
    const whole = Math.trunc(this.partial);
    this.partial -= whole;
    return whole || 0;
  }

  reset(): void {
    this.partial = 0;
  }
}
