<script module lang="ts">
  import type { DeckPosition } from "../state/deck.svelte";

  // The focus request each deck position last answered, as the `focusSeq` it
  // stood at. It lives outside the component because a request can be made
  // while the deck is not on screen: a row that turns the Computers screen to
  // a card from the Gateways screen asks before this deck has mounted. The
  // mounting deck answers what it finds unanswered, and a deck that mounts
  // again does not answer the same request twice. Keyed by the position
  // itself, so a position that starts over has answered nothing.
  const answeredFocus = new WeakMap<DeckPosition, number>();
</script>

<script lang="ts" generics="T extends { key: string; label: string }">
  // A ring of cards around a vertical axis, one card in front. The layout is a
  // port of a 3D circular gallery: each card stands at `index * step` degrees,
  // `radius` out from the axis, under a 2000px perspective, and the deck turns
  // to bring a card forward, dimming the others by their angle from the front
  // (lib/carousel). Each slot carries the whole turn itself: pushed back by the
  // radius, turned by its angle from the front and pushed out again. The slot
  // in front therefore stands on the identity transform and its card renders
  // at its natural size on a flat layer, which is what lets its list scroll
  // under the wheel in WebKit: an overflow box inside a layer pushed out along
  // Z takes no wheel scrolling there, though it takes clicks and keys.
  //
  // Up/Down select rows; Left/Right walk their controls and turn the ring at
  // either edge. Tab also walks the card's controls. Every other card is inert,
  // so focus and the accessibility tree hold only the card in front. A click
  // on a side card, a dot, or the side buttons turns to it, as does a
  // horizontal touch swipe across the stage; touches near the left screen edge
  // or inside fields stay with the host back gesture or the control.
  // Shift+Left/Right turn directly, including from fields; other modified
  // arrows stay local.
  import { tick, type Snippet } from "svelte";
  import { dialog } from "../state/dialog.svelte";
  import { confirm } from "../state/confirm.svelte";
  import { activeCommandLauncherDraft } from "../state/commandLauncher.svelte";
  import { ChevronLeft, ChevronRight } from "@lucide/svelte";
  import { decks, showCard, type DeckName } from "../state/deck.svelte";
  import {
    HIDE_BEYOND_DEG,
    cardWidth,
    mod,
    relativeAngle,
    ringLayout,
    ringRadius,
    shortestDelta,
    slotBrightness,
  } from "../lib/carousel";

  interface Props {
    /** Which screen's deck this is; its position lives in state/deck. */
    deck: DeckName;
    items: T[];
    /** The carousel's accessible name. */
    label: string;
    card: Snippet<[T, boolean]>;
  }

  let { deck: deckName, items, label, card }: Props = $props();
  const deck = $derived(decks[deckName]);

  let root: HTMLElement | null = $state(null);
  let stage: HTMLElement | null = $state(null);
  let stageWidth = $state(0);
  const slotEls: HTMLElement[] = $state([]);

  const count = $derived(items.length);
  const layout = $derived(ringLayout(count));
  const keyedIndex = $derived(items.findIndex((item) => item.key === deck.activeKey));
  // The card a key names stays in front as cards come and go; a card that left
  // the deck hands the front to whatever now holds its place.
  const activeIndex = $derived(
    count === 0 ? 0 : keyedIndex >= 0 ? keyedIndex : Math.min(mod(deck.turn, count), count - 1),
  );
  // The ring's turn in steps. A full ring keeps the running count, so turning
  // past its last card carries on round instead of spinning back; an arc sits
  // at the front card's own index.
  const position = $derived(
    count === 0
      ? 0
      : layout.fullRing
        ? deck.turn - mod(deck.turn, count) + activeIndex
        : activeIndex,
  );
  const width = $derived(cardWidth(stageWidth));
  const radius = $derived(ringRadius(width, layout.slots));

  const EDGE_GUARD_PX = 24;
  const SWIPE_LOCK_PX = 10;
  const SWIPE_COMMIT_PX = 42;
  const SWIPE_FLICK_PX = 18;
  const SWIPE_FLICK_VX = 0.35;
  const CLICK_SUPPRESS_MS = 400;

  type SwipeAxis = "pending" | "horizontal" | "vertical";
  interface TouchGesture {
    startX: number;
    startY: number;
    lastX: number;
    startTime: number;
    axis: SwipeAxis;
  }

  let dragStep = $state(0);
  let swipingHorizontal = $state(false);
  let touchGesture: TouchGesture | null = null;
  let suppressClickUntil = 0;

  const effectivePosition = $derived(position + dragStep);

  function move(delta: number): void {
    if (count === 0) return;
    const next = position + delta;
    const index = mod(next, count);
    showCard(deckName, items[index].key, { turn: layout.fullRing ? next : index });
  }

  function activate(index: number): void {
    move(shortestDelta(activeIndex, index, count, layout.fullRing));
  }

  function focusFront(): void {
    void tick().then(() => slotEls[activeIndex]?.focus({ preventScroll: true }));
  }

  // A pointer press on a side button selects the card it brings in front, as
  // a click on a side card or a dot does. Enter or Space (detail 0) leaves
  // focus on the button, so the keyboard can keep turning from it.
  function turnBy(delta: number, e: MouseEvent): void {
    move(delta);
    if (e.detail > 0) focusFront();
  }

  // Keys typed into these belong to the field: a text caret, a select, a
  // radio group and a range all move on arrows.
  const KEYLESS_INPUTS = new Set(["checkbox", "button", "submit", "reset", "image", "color", "file"]);
  function ownsArrows(el: EventTarget | null): boolean {
    if (!(el instanceof HTMLElement)) return false;
    if (el.isContentEditable || el.closest("[contenteditable]")) return true;
    if (el instanceof HTMLTextAreaElement || el instanceof HTMLSelectElement) return true;
    return el instanceof HTMLInputElement && !KEYLESS_INPUTS.has(el.type);
  }

  function rowControls(row: HTMLElement): HTMLElement[] {
    return [...row.querySelectorAll<HTMLElement>('button, input[type="checkbox"], a[href]')]
      .filter((el) => !el.matches(':disabled, [aria-disabled="true"]') &&
        !el.closest('[hidden], [inert], [aria-hidden="true"]') && el.tabIndex >= 0);
  }

  function focusRowTarget(target: HTMLElement): void {
    target.focus({ preventScroll: true });
    target.scrollIntoView?.({ block: "nearest", inline: "nearest" });
  }

  // The rows a card's keys walk, in order. All windows wraps the shared
  // WindowRow in a list item. The outer row owns navigation there; the same
  // WindowRow owns it in a machine card.
  function deckRows(slot: HTMLElement): HTMLElement[] {
    return [...slot.querySelectorAll<HTMLElement>("[data-deck-row]")]
      .filter((row) => !row.parentElement?.closest("[data-deck-row]") && rowControls(row).length > 0);
  }

  // The row a card stands for: Enter and the row letters act on it from the
  // card. That is the header of a machine or gateway card; All windows has no
  // header row, so it is the first window.
  function cardRow(rows: HTMLElement[]): HTMLElement | undefined {
    return rows[0];
  }

  function navigateRows(e: KeyboardEvent, slot: HTMLElement): boolean {
    const rows = deckRows(slot);
    const fallback = cardRow(rows);
    if (!fallback) return false;
    const target = e.target;
    const index = rows.findIndex((row) => target instanceof Node && row.contains(target));
    const atCard = target === document.body || target === document.documentElement || target === slot;
    if (index < 0 && !atCard) return false;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      const next = index < 0
        ? e.key === "ArrowDown" ? 0 : rows.length - 1
        : Math.max(0, Math.min(rows.length - 1, index + (e.key === "ArrowDown" ? 1 : -1)));
      focusRowTarget(rows[next]);
      return true;
    }
    const row = index < 0 ? fallback : rows[index];
    const controls = rowControls(row);
    if (e.key === "Enter") {
      // Buttons and checkboxes retain native activation; Enter on the row
      // uses its default action, or the first enabled control for a header.
      if (target !== row && !atCard) return false;
      (controls.find((el) => el.hasAttribute("data-deck-default")) ?? controls[0]).click();
      return true;
    }
    if (index < 0) return false;
    const current = controls.findIndex((el) => target instanceof Node && el.contains(target));
    const next = controls[current + (e.key === "ArrowRight" ? 1 : -1)];
    if (!next) return false;
    focusRowTarget(next);
    return true;
  }

  function onKey(e: KeyboardEvent): void {
    const letter = e.key.toLowerCase();
    const rowKey = ["o", "t", "w", "h"].includes(letter);
    if (!rowKey && !["ArrowLeft", "ArrowRight", "ArrowUp", "ArrowDown", "Enter"].includes(e.key)) return;
    if (rowKey && (e.repeat || dialog.open || confirm.open || activeCommandLauncherDraft().visible)) return;
    if (e.defaultPrevented || e.altKey || e.ctrlKey || e.metaKey) return;
    const horizontal = e.key === "ArrowLeft" || e.key === "ArrowRight";
    if (e.shiftKey && !horizontal && !rowKey) return;
    const target = e.target;
    // The page itself, or something inside the deck: a dialog, the command
    // deck or a notice keeps its own arrows.
    const here =
      target === document.body ||
      target === document.documentElement ||
      (target instanceof Node && root?.contains(target) === true);
    if (!here) return;
    const slot = slotEls[activeIndex];
    if (!slot || slot.closest("[inert]")) return;
    if (target instanceof Element && target.closest(".slot") && !slot.contains(target)) return;
    suppressClickUntil = 0;
    if (rowKey) {
      if (ownsArrows(target) || !(target instanceof Element) || target.closest("form, [role=dialog]")) return;
      // The card is selected while its slot holds focus, which its ring shows.
      // With focus on the page nothing is selected and a letter does nothing.
      const row = target === slot ? cardRow(deckRows(slot)) : target.closest<HTMLElement>("[data-deck-row]");
      if (!row || !slot.contains(row)) return;
      const button = rowControls(row).find((control) =>
        control instanceof HTMLButtonElement && control.dataset.deckKey === letter);
      if (!button) return;
      e.preventDefault();
      button.click();
      return;
    }
    if (!e.shiftKey) {
      if (ownsArrows(target)) return;
      if (navigateRows(e, slot)) {
        e.preventDefault();
        return;
      }
    }
    if (!horizontal) return;
    e.preventDefault();
    move(e.key === "ArrowRight" ? 1 : -1);
    focusFront();
  }

  function resetTouch(): void {
    touchGesture = null;
    dragStep = 0;
    swipingHorizontal = false;
  }

  function onTouchStart(e: TouchEvent): void {
    resetTouch();
    suppressClickUntil = 0;
    if (count <= 1 || e.touches.length !== 1) return;
    if (dialog.open || confirm.open || activeCommandLauncherDraft().visible) return;
    const target = e.target instanceof Text ? e.target.parentElement : e.target;
    if (ownsArrows(target)) return;
    const touch = e.touches[0];
    // Leave the left screen edge to iOS's native back gesture.
    if (!touch || touch.clientX <= EDGE_GUARD_PX) return;
    touchGesture = {
      startX: touch.clientX,
      startY: touch.clientY,
      lastX: touch.clientX,
      startTime: performance.now(),
      axis: "pending",
    };
  }

  function onTouchMove(e: TouchEvent): void {
    if (!touchGesture) return;
    if (e.touches.length !== 1) {
      resetTouch();
      return;
    }
    if (touchGesture.axis === "vertical") return;
    const touch = e.touches[0];
    if (!touch) return;
    const dx = touch.clientX - touchGesture.startX;
    const dy = touch.clientY - touchGesture.startY;
    touchGesture.lastX = touch.clientX;
    if (touchGesture.axis === "pending") {
      if (Math.hypot(dx, dy) < SWIPE_LOCK_PX) return;
      if (Math.abs(dy) >= Math.abs(dx)) {
        touchGesture.axis = "vertical";
        return;
      }
      touchGesture.axis = "horizontal";
      swipingHorizontal = true;
    }
    dragStep = Math.max(-0.85, Math.min(0.85, -dx / Math.max(180, width * 0.65)));
  }

  function onTouchEnd(e: TouchEvent): void {
    const gesture = touchGesture;
    if (!gesture) return;
    const endX = e.changedTouches[0]?.clientX ?? gesture.lastX;
    const dx = endX - gesture.startX;
    const elapsedMs = performance.now() - gesture.startTime;
    const vx = dx / Math.max(1, elapsedMs);
    const committed =
      gesture.axis === "horizontal" &&
      (Math.abs(dx) >= SWIPE_COMMIT_PX ||
        (Math.abs(dx) >= SWIPE_FLICK_PX && Math.abs(vx) >= SWIPE_FLICK_VX));
    if (gesture.axis === "horizontal") {
      suppressClickUntil = performance.now() + CLICK_SUPPRESS_MS;
    }
    resetTouch();
    if (committed && dx !== 0) {
      move(dx < 0 ? 1 : -1);
      focusFront();
    }
  }

  function onTouchCancel(): void {
    resetTouch();
  }

  // A horizontal drag starting over a side card or button still ends with the
  // finger lifting over that target; swallow the browser's synthesized click so
  // it does not also activate the target.
  function onStageClickCapture(e: MouseEvent): void {
    if (suppressClickUntil <= 0) return;
    const active = performance.now() < suppressClickUntil;
    suppressClickUntil = 0;
    if (!active) return;
    e.preventDefault();
    e.stopPropagation();
  }

  // A card's own action asked for focus on the card in front (showCard),
  // while this deck was on screen or before it mounted.
  $effect(() => {
    const seq = deck.focusSeq;
    const asked = seq > (answeredFocus.get(deck) ?? 0);
    answeredFocus.set(deck, seq);
    if (asked) focusFront();
  });

  $effect(() => {
    const el = stage;
    if (!el) return;
    const measure = (): void => {
      stageWidth = el.clientWidth;
    };
    measure();
    if (typeof ResizeObserver === "undefined") {
      window.addEventListener("resize", measure);
      return () => window.removeEventListener("resize", measure);
    }
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  });
</script>

<svelte:window onkeydown={onKey} />

<div
  class="carousel"
  bind:this={root}
  role="region"
  aria-roledescription="carousel"
  aria-label={label}>
  <!-- Touch swipes mirror the arrow keys and the side buttons inside the
       carousel region, so the viewport wrapper itself carries no extra role. -->
  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="stage"
    bind:this={stage}
    style:--card-width={`${width}px`}
    ontouchstart={onTouchStart}
    ontouchmove={onTouchMove}
    ontouchend={onTouchEnd}
    ontouchcancel={onTouchCancel}
    onclickcapture={onStageClickCapture}>
    <div class="ring" class:dragging={swipingHorizontal}>
      {#each items as item, i (item.key)}
        {@const angle = relativeAngle(i, effectivePosition, layout.step)}
        {@const active = i === activeIndex}
        <!-- A side card is a pointer target that turns the ring to it; the
             keyboard reaches it through the arrows, so the card itself takes
             no key handler and is focused only programmatically. -->
        <!-- svelte-ignore a11y_click_events_have_key_events, a11y_no_noninteractive_element_interactions -->
        <div
          class="slot"
          class:active
          class:dragging={swipingHorizontal}
          class:away={Math.abs(angle) > HIDE_BEYOND_DEG}
          role="group"
          aria-roledescription="card"
          aria-label={`${item.label}, ${i + 1} of ${count}`}
          aria-current={active ? "true" : undefined}
          data-key={item.key}
          tabindex="-1"
          bind:this={slotEls[i]}
          style:transform={`translateZ(${-radius}px) rotateY(${(i - effectivePosition) * layout.step}deg) translateZ(${radius}px)`}
          style:filter={active ? undefined : `brightness(${slotBrightness(angle)})`}
          onclick={() => {
            if (active) return;
            activate(i);
            focusFront();
          }}>
          <div class="slot-body" inert={!active}>
            {@render card(item, active)}
          </div>
        </div>
      {/each}
    </div>
    {#if count > 1}
      <button
        class="icon-btn nav prev"
        type="button"
        title="Previous"
        aria-label="Previous card"
        onclick={(e) => turnBy(-1, e)}>
        <ChevronLeft size={18} />
      </button>
      <button
        class="icon-btn nav next"
        type="button"
        title="Next"
        aria-label="Next card"
        onclick={(e) => turnBy(1, e)}>
        <ChevronRight size={18} />
      </button>
    {/if}
  </div>
  {#if count > 1}
    <!-- Pointer convenience mirroring the arrows: hidden from assistive tech
         and out of the tab order, since the arrows and the side buttons
         already turn the ring. -->
    <div class="dots" aria-hidden="true">
      {#each items as item, i (item.key)}
        <button
          class="dot"
          class:active={i === activeIndex}
          type="button"
          tabindex="-1"
          title={item.label}
          onclick={() => {
            activate(i);
            focusFront();
          }}></button>
      {/each}
    </div>
  {/if}
</div>

<style>
  .carousel {
    /* The 11rem is the rest of the window: the 4rem bands above and below
       the deck (App), the content's padding, and the dots under the stage. */
    --deck-height: clamp(12rem, calc(100vh - 11rem), 48rem);
    /* The room under a card's last row, as end padding and as scroll padding. */
    --card-end-gap: 0.75rem;

    display: flex;
    flex-direction: column;
    gap: 0.6rem;
  }

  /* The viewport onto the ring. It clips without being a scroll container:
     a hidden overflow can still be scrolled by focusing something past its
     edge, and with no scrollbar to bring it back the deck would stay shifted.
     `hidden` stands in where `clip` is unknown. */
  .stage {
    position: relative;
    height: var(--deck-height);
    perspective: 2000px;
    overflow: hidden;
    overflow: clip;
    touch-action: pan-y;
  }

  /* One 3D context for the slots to sort by depth in. The ring itself carries
     no transform, so the slot in front is the only transform over its card. */
  .ring {
    position: absolute;
    inset: 0;
    transform-style: preserve-3d;
  }

  .slot {
    position: absolute;
    top: 0.75rem;
    bottom: 0.75rem;
    left: 50%;
    width: var(--card-width);
    margin-left: calc(var(--card-width) / -2);
    outline: none;
    cursor: pointer;
    transition:
      transform 600ms cubic-bezier(0.2, 0.7, 0.2, 1),
      filter 300ms linear;
  }

  .slot.active {
    cursor: auto;
  }

  .slot.dragging {
    transition: none;
  }

  .slot.away {
    visibility: hidden;
  }

  .slot-body {
    height: 100%;
  }

  /* A card fills its slot and scrolls inside it, so every card in the ring
     has one size whatever it holds. The end padding keeps the last row clear
     of the card's border at the end of the range, and the same length as
     scroll padding parks a row the keys select above the border, since
     scrollIntoView otherwise aligns it to the padding edge. */
  .slot-body > :global(.card) {
    box-sizing: border-box;
    height: 100%;
    margin: 0;
    padding-bottom: var(--card-end-gap);
    overflow-y: auto;
    scroll-padding-block-end: var(--card-end-gap);
  }

  /* The ring moves the cards; a card does not also grow under the pointer. */
  .slot :global(.card:hover) {
    transform: none;
  }

  .slot.active:focus :global(.card) {
    outline: 2px solid var(--launcher-focus-color, var(--brand));
    outline-offset: 2px;
  }

  /* A letter acts on the row around the focused control, and a control the
     mouse focused draws no ring of its own, so the innermost row around it
     draws the selection. A control with its own ring lights no row. */
  .slot :global([data-deck-row]:focus),
  .slot :global([data-deck-row]:has(:focus:not(:focus-visible)):not(:has([data-deck-row]:focus-within))) {
    outline: 1px solid var(--launcher-focus-color, var(--brand));
    outline-offset: -1px;
    border-radius: 8px;
  }

  .nav {
    position: absolute;
    top: 50%;
    z-index: 2;
    transform: translateY(-50%);
    background: var(--bg-card);
  }

  .nav.prev {
    left: 0.75rem;
  }

  .nav.next {
    right: 0.75rem;
  }

  .dots {
    display: flex;
    justify-content: center;
    gap: 0.45rem;
  }

  .dot {
    width: 0.5rem;
    height: 0.5rem;
    padding: 0;
    border: none;
    border-radius: 50%;
    background: color-mix(in srgb, var(--text-secondary) 35%, transparent);
    cursor: pointer;
    transition: background 160ms ease;
  }

  .dot.active {
    background: var(--launcher-focus-color, var(--brand));
  }

  @media (prefers-reduced-motion: reduce) {
    .slot {
      transition: none;
    }
  }
</style>
