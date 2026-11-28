// @vitest-environment jsdom
//
// Horizontal touch-swipe navigation on the deck carousel (`Carousel.svelte`):
// horizontal drags preview and commit card turns, fast flicks advance while
// slow short drags snap back, vertical gestures leave card scrolling alone,
// left-edge touches stay with the host back gesture, and touches inside form
// inputs or single-card decks do not turn the ring.

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRawSnippet, flushSync, mount, tick, unmount } from "svelte";
import Carousel from "./Carousel.svelte";
import { decks, resetDeck, showCard } from "../state/deck.svelte";
import { closeDialog, openNewDialog } from "../state/dialog.svelte";

type Card = { key: string; label: string };

const CARDS: Card[] = [
  { key: "local", label: "This machine" },
  { key: "ds-a", label: "alpha" },
  { key: "ds-b", label: "beta" },
];

const card = createRawSnippet<[Card, boolean]>((item) => ({
  render: () =>
    `<div class="card">` +
    `<button type="button" data-card-btn="${item().key}">${item().label}</button>` +
    `<input type="text" aria-label="${item().label} field" />` +
    `</div>`,
}));

let target: HTMLElement;
let mounted: Record<string, unknown> | null = null;
let now = 1_000;

async function mountDeck(items: Card[] = CARDS): Promise<void> {
  mounted = mount(Carousel<Card>, {
    target,
    props: { deck: "computers", items, label: "Computers", card },
  }) as Record<string, unknown>;
  flushSync();
  // Svelte attaches touch listeners in a microtask after mounting.
  await settle();
}

function unmountDeck(): void {
  if (mounted) unmount(mounted);
  mounted = null;
}

async function settle(): Promise<void> {
  await tick();
  await tick();
}

function stageEl(): HTMLElement {
  const el = target.querySelector<HTMLElement>(".stage");
  expect(el, ".stage is mounted").not.toBeNull();
  return el!;
}

function activeCardKey(): string | null {
  return target.querySelector<HTMLElement>('.slot[aria-current="true"]')?.dataset.key ?? null;
}

function focusedCard(): string | null {
  const active = document.activeElement;
  return active instanceof HTMLElement && active.classList.contains("slot")
    ? (active.dataset.key ?? null)
    : null;
}

function touchPoint(on: EventTarget, clientX: number, clientY: number, identifier = 1): Touch {
  return {
    identifier,
    target: on,
    clientX,
    clientY,
    pageX: clientX,
    pageY: clientY,
    screenX: clientX,
    screenY: clientY,
    radiusX: 1,
    radiusY: 1,
    rotationAngle: 0,
    force: 1,
  } as Touch;
}

function dispatchTouch(
  on: EventTarget,
  type: "touchstart" | "touchmove" | "touchend" | "touchcancel",
  touches: Touch[],
  changedTouches: Touch[],
): void {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(event, "touches", { value: touches });
  Object.defineProperty(event, "targetTouches", { value: touches });
  Object.defineProperty(event, "changedTouches", { value: changedTouches });
  on.dispatchEvent(event);
  flushSync();
}

interface SwipeOptions {
  startX?: number;
  startY?: number;
  dx: number;
  dy?: number;
  durationMs?: number;
  on?: EventTarget;
}

function swipe({
  startX = 200,
  startY = 120,
  dx,
  dy = 0,
  durationMs = 120,
  on = stageEl(),
}: SwipeOptions): void {
  const p0 = touchPoint(on, startX, startY);
  dispatchTouch(on, "touchstart", [p0], [p0]);

  now += durationMs / 2;
  const pMid = touchPoint(on, startX + dx / 2, startY + dy / 2);
  dispatchTouch(on, "touchmove", [pMid], [pMid]);

  now += durationMs / 2;
  const pEnd = touchPoint(on, startX + dx, startY + dy);
  dispatchTouch(on, "touchmove", [pEnd], [pEnd]);
  dispatchTouch(on, "touchend", [], [pEnd]);
}

beforeEach(() => {
  now = 1_000;
  vi.spyOn(performance, "now").mockImplementation(() => now);
  closeDialog();
  resetDeck();
  target = document.createElement("div");
  document.body.append(target);
});

afterEach(() => {
  closeDialog();
  unmountDeck();
  target.remove();
  vi.restoreAllMocks();
});

describe("carousel touch swipe navigation", () => {
  it("advances on a left swipe and returns to the previous card on a right swipe", async () => {
    await mountDeck();
    expect(activeCardKey()).toBe("local");

    swipe({ dx: -90, dy: 4 });
    await settle();
    expect(decks.computers.activeKey).toBe("ds-a");
    expect(activeCardKey()).toBe("ds-a");
    expect(focusedCard()).toBe("ds-a");

    swipe({ dx: 90, dy: -3 });
    await settle();
    expect(decks.computers.activeKey).toBe("local");
    expect(activeCardKey()).toBe("local");
    expect(focusedCard()).toBe("local");
  });

  it("advances on a fast short flick and snaps back on a slow short drag", async () => {
    await mountDeck();

    // Fast short flick: |dx| = 28 >= 18 and |vx| = 28 / 40 = 0.7 >= 0.35.
    swipe({ dx: -28, durationMs: 40 });
    await settle();
    expect(decks.computers.activeKey).toBe("ds-a");
    expect(activeCardKey()).toBe("ds-a");

    // Slow short drag: |dx| = 20 < 42 and |vx| = 20 / 300 = 0.067 < 0.35.
    swipe({ dx: -20, durationMs: 300 });
    await settle();
    expect(decks.computers.activeKey).toBe("ds-a");
    expect(activeCardKey()).toBe("ds-a");
    expect(stageEl().querySelector(".slot.dragging")).toBeNull();
  });

  it("locks vertical on a vertical swipe without changing activeKey", async () => {
    await mountDeck();
    showCard("computers", "ds-a");
    flushSync();

    const stage = stageEl();
    const p0 = touchPoint(stage, 200, 220);
    dispatchTouch(stage, "touchstart", [p0], [p0]);
    now += 40;
    const pVert = touchPoint(stage, 208, 140);
    dispatchTouch(stage, "touchmove", [pVert], [pVert]);
    expect(stage.querySelector(".slot.dragging")).toBeNull();

    // Even if the finger drifts horizontally later in the same touch, vertical lock holds.
    now += 40;
    const pDrift = touchPoint(stage, 90, 130);
    dispatchTouch(stage, "touchmove", [pDrift], [pDrift]);
    dispatchTouch(stage, "touchend", [], [pDrift]);
    await settle();

    expect(decks.computers.activeKey).toBe("ds-a");
    expect(activeCardKey()).toBe("ds-a");
  });

  it("ignores swipes starting within the left screen edge guard", async () => {
    await mountDeck();
    showCard("computers", "ds-a");
    flushSync();

    swipe({ startX: 12, dx: 108, dy: 0 });
    await settle();

    expect(decks.computers.activeKey).toBe("ds-a");
    expect(activeCardKey()).toBe("ds-a");
  });

  it("ignores horizontal touches starting inside a text input on the active card", async () => {
    await mountDeck();
    const input = target.querySelector<HTMLInputElement>(
      '.slot[data-key="local"] input[type="text"]',
    );
    expect(input).not.toBeNull();

    swipe({ on: input!, dx: -90, dy: 0 });
    await settle();

    expect(decks.computers.activeKey).toBeNull();
    expect(activeCardKey()).toBe("local");
  });

  it("ignores swipes when the deck holds a single card", async () => {
    await mountDeck([CARDS[0]]);
    expect(activeCardKey()).toBe("local");

    swipe({ dx: -90, dy: 0 });
    swipe({ dx: 90, dy: 0 });
    await settle();

    expect(decks.computers.activeKey).toBeNull();
    expect(activeCardKey()).toBe("local");
    expect(stageEl().querySelector(".slot.dragging")).toBeNull();
  });

  it("previews rotation while dragging horizontally and resets cleanly on touchcancel or multi-touch", async () => {
    await mountDeck();
    const stage = stageEl();
    const frontSlot = target.querySelector<HTMLElement>('.slot[data-key="local"]')!;
    const restTransform = frontSlot.style.transform;

    const p0 = touchPoint(stage, 220, 120);
    dispatchTouch(stage, "touchstart", [p0], [p0]);
    now += 30;
    const pMove = touchPoint(stage, 140, 122);
    dispatchTouch(stage, "touchmove", [pMove], [pMove]);

    expect(frontSlot.classList.contains("dragging")).toBe(true);
    expect(frontSlot.style.transform).not.toBe(restTransform);

    dispatchTouch(stage, "touchcancel", [], [pMove]);
    expect(frontSlot.classList.contains("dragging")).toBe(false);
    expect(frontSlot.style.transform).toBe(restTransform);
    expect(activeCardKey()).toBe("local");

    // Multi-finger touch cancels an active horizontal drag without turning.
    dispatchTouch(stage, "touchstart", [p0], [p0]);
    now += 30;
    dispatchTouch(stage, "touchmove", [pMove], [pMove]);
    expect(frontSlot.classList.contains("dragging")).toBe(true);
    const secondFinger = touchPoint(stage, 260, 140, 2);
    dispatchTouch(stage, "touchmove", [pMove, secondFinger], [secondFinger]);
    expect(frontSlot.classList.contains("dragging")).toBe(false);
    expect(frontSlot.style.transform).toBe(restTransform);
    expect(activeCardKey()).toBe("local");
  });

  it("suppresses a synthetic click immediately following a horizontal drag and respects open modals", async () => {
    await mountDeck();
    const button = target.querySelector<HTMLButtonElement>('button[data-card-btn="local"]')!;
    let clicks = 0;
    button.addEventListener("click", () => {
      clicks += 1;
    });

    swipe({ on: button, dx: -90, dy: 2 });
    // Browser synthesizes click on release over the starting element.
    button.click();
    await settle();

    expect(clicks).toBe(0);
    expect(activeCardKey()).toBe("ds-a");

    openNewDialog();
    swipe({ dx: 90, dy: 0 });
    await settle();
    expect(activeCardKey()).toBe("ds-a");
  });
});
