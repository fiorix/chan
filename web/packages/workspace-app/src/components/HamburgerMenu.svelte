<script lang="ts">
  // Shared hamburger trigger + bubble popover for overlay headers.
  // The file browser, search, and graph overlays each carry the same
  // affordance: a single (≡) button on the left edge of the title
  // bar that opens a vertically-stacked bubble menu, plus a matching
  // right-click context menu on the overlay body. Both surfaces feed
  // the same item list via the `children` snippet so caller adds new
  // actions in one place.
  //
  // Caller supplies:
  //   - `open` (bindable) - true while the popover is up
  //   - `width` (estimate, for off-screen clamping; defaults to 240px)
  //   - `height` (estimate; controls below-vs-above flip)
  //   - `children` - the <li> rows of the menu (the caller controls
  //     content + per-row click handlers)
  //
  // Two opener APIs:
  //   - `openFromTrigger(el)` - measure the trigger button and anchor
  //     the popover to its bottom-right.
  //   - `openAtCursor(x, y)` - anchor at the cursor, used by the
  //     parent's `oncontextmenu` so right-click feels native.

  import { tick, type Snippet } from "svelte";
  import { clampToViewport, triggerMenuX } from "./menuClamp";
  import { portal } from "./portal";
  import { registerOpenMenu } from "../state/openMenus.svelte";
  import { appInputBlocked } from "../state/store.svelte";

  let {
    open = $bindable(false),
    width = 240,
    height = 256,
    showTrigger = true,
    keyboardNavigation = false,
    onBeforeOpen,
    children,
  }: {
    open?: boolean;
    width?: number;
    height?: number;
    /// Drop the trigger button when the menu is opened only via
    /// `openAtCursor` (e.g. a right-click handler in the parent).
    /// The bubble still portals to <body> and dismisses on outside
    /// click as usual.
    showTrigger?: boolean;
    keyboardNavigation?: boolean;
    onBeforeOpen?: () => void;
    children?: Snippet;
  } = $props();

  let pos = $state<{ top: number; left: number }>({ top: 0, left: 0 });
  let triggerEl: HTMLButtonElement | undefined = $state();
  let menuEl: HTMLElement | undefined = $state();

  $effect(() => {
    if (!open) return;
    return registerOpenMenu();
  });

  // Rows that render after the menu opened, such as a list the host answers
  // once the menu is up, change its box after the first frame's clamp; clamp
  // again whenever the size changes. The observer's first report clamps too,
  // since rows can land between that frame and the report; the clamp gives
  // the same place for a box that did not change. Both measure the layout
  // box (layoutSize). The move waits for the next frame, since moving the
  // menu while the observer delivers trips the browser's resize-loop error.
  $effect(() => {
    const el = menuEl;
    if (!open || !el || typeof ResizeObserver === "undefined") return;
    let seen: { width: number; height: number } | null = null;
    let frame = 0;
    const observer = new ResizeObserver(() => {
      const size = layoutSize(el);
      if (seen && seen.width === size.width && seen.height === size.height) return;
      seen = size;
      if (frame) cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        frame = 0;
        if (placedAnchor) pos = clampToViewport(size.width, size.height, placedAnchor());
      });
    });
    observer.observe(el);
    return () => {
      observer.disconnect();
      if (frame) cancelAnimationFrame(frame);
    };
  });

  /// Two-phase placement: first paint at the estimated position so
  /// the bubble doesn't pop in at (0,0); then, once mounted, measure
  /// its REAL bounding box and re-clamp into the viewport. The
  /// estimated `width` / `height` props are only used for the first
  /// frame - actual content size wins thereafter.
  const TRIGGER_GAP = 6;

  /// Live anchor for a trigger-opened menu: below the trigger's bottom,
  /// X aligned per triggerMenuX. Re-derived from a fresh bounding box so
  /// refineAfterMount can pick up a trigger whose transform (a pane flip
  /// or hover-scale in flight at click time) has settled since.
  function triggerAnchor(): { x: number; y: number } | null {
    if (!triggerEl) return null;
    const r = triggerEl.getBoundingClientRect();
    return { x: triggerMenuX(r, width), y: r.bottom + TRIGGER_GAP };
  }

  function placeNearCursor(x: number, y: number): void {
    pos = clampToViewport(width, height, { x, y });
    refineAfterMount(() => ({ x, y }));
  }

  /// Open below the trigger's bottom-right corner. The clamp helper
  /// keeps the bubble on-screen if the trigger sits close to the
  /// viewport edge (e.g., when its container is near the right or
  /// bottom of the window).
  function placeUnderTrigger(anchor: { x: number; y: number }): void {
    pos = clampToViewport(width, height, anchor);
    refineAfterMount(() => triggerAnchor() ?? anchor);
  }

  /// The anchor the open menu was placed against, kept so a later change of
  /// its box can clamp it again.
  let placedAnchor: (() => { x: number; y: number }) | null = null;

  /// The room the menu takes: its layout box, since the open animation's
  /// scale makes the transformed box read smaller. An element with no
  /// layout box (display: none, or a DOM without layout) falls back to the
  /// transformed one.
  function layoutSize(el: HTMLElement): { width: number; height: number } {
    if (el.offsetWidth || el.offsetHeight) {
      return { width: el.offsetWidth, height: el.offsetHeight };
    }
    const r = el.getBoundingClientRect();
    return { width: r.width, height: r.height };
  }

  /// After the bubble renders, swap the estimated size for the real one
  /// and re-clamp against a freshly resolved anchor. Runs at next-frame
  /// to catch the painted box and any settled trigger transform.
  function refineAfterMount(anchor: () => { x: number; y: number }): void {
    placedAnchor = anchor;
    requestAnimationFrame(() => {
      if (!menuEl) return;
      const size = layoutSize(menuEl);
      pos = clampToViewport(size.width, size.height, anchor());
    });
  }

  export function openFromTrigger(): void {
    if (open) {
      open = false;
      return;
    }
    const anchor = triggerAnchor();
    if (!anchor) {
      onBeforeOpen?.();
      open = true;
      return;
    }
    onBeforeOpen?.();
    placeUnderTrigger(anchor);
    open = true;
  }

  export function openAtCursor(x: number, y: number): void {
    onBeforeOpen?.();
    placeNearCursor(x, y);
    open = true;
  }

  export function close(): void {
    open = false;
  }

  function focusItems(element: HTMLElement): { destroy(): void } {
    if (keyboardNavigation) void tick().then(() => element.querySelector<HTMLButtonElement>("button:not(:disabled)")?.focus());
    return { destroy() {
      const owned = keyboardNavigation && element.contains(document.activeElement);
      if (owned) void tick().then(() => { if (document.activeElement === document.body) triggerEl?.focus(); });
    } };
  }

  function onMenuKeydown(e: KeyboardEvent): void {
    if (!keyboardNavigation) return;
    e.stopPropagation();
    const buttons = [...(menuEl?.querySelectorAll<HTMLButtonElement>("button:not(:disabled)") ?? [])];
    if (["ArrowDown", "ArrowUp", "Home", "End"].includes(e.key)) {
      e.preventDefault();
      const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
      const next = e.key === "Home" ? 0 : e.key === "End" ? buttons.length - 1 : (index + (e.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length;
      buttons[next]?.focus();
    } else if (e.key === "Tab") { e.preventDefault(); open = false; triggerEl?.focus(); }
  }

  function onWindowMousedown(e: MouseEvent): void {
    if (!open) return;
    const target = e.target as HTMLElement | null;
    if (target?.closest(".hamburger-menu, .hamburger-trigger")) return;
    open = false;
  }

  /// An open menu owns Escape: it closes the menu and nothing else, and focus
  /// goes back to the control that opened it.
  ///
  /// Capture, and stopping propagation, because the app's own Escape handler
  /// is a document listener that would otherwise run first and pop whatever
  /// overlay the menu is sitting on. A menu opened at the cursor has no
  /// trigger to return to, so focus stays where it is. Under a cover over the
  /// window, which paints over every menu and holds the keyboard, Escape is
  /// not the menu's: it would move focus under the cover.
  function onWindowKeyCapture(e: KeyboardEvent): void {
    if (!open || e.key !== "Escape" || appInputBlocked()) return;
    e.preventDefault();
    e.stopPropagation();
    open = false;
    triggerEl?.focus();
  }
</script>

<svelte:window onmousedown={onWindowMousedown} onkeydowncapture={onWindowKeyCapture} />

{#if showTrigger}
  <button
    bind:this={triggerEl}
    class="hamburger-trigger hbtn"
    class:on={open}
    type="button"
    title="Menu"
    aria-label="Menu"
    aria-haspopup="menu"
    aria-expanded={open}
    onclick={openFromTrigger}
  >⋮</button>
{/if}

{#if open}
  <!-- Portal the bubble out to <body> so it pins to the viewport
       even when an ancestor (OverlayShell's .panel) has a transform
       set, which would otherwise make `position: fixed` resolve
       relative to that ancestor and land the menu far from
       the click. -->
  <ul
    bind:this={menuEl}
    class="hamburger-menu"
    role="menu"
    onkeydown={onMenuKeydown}
    use:focusItems
    style="top: {pos.top}px; left: {pos.left}px; min-width: {width}px;"
    use:portal
  >
    {#if children}
      {@render children()}
    {/if}
  </ul>
{/if}

<style>
  .hamburger-trigger {
    background: none;
    border: 1px solid transparent;
    border-radius: 3px;
    cursor: pointer;
    color: var(--text);
    font: inherit;
    font-size: 18px;
    font-weight: 700;
    line-height: 1;
    padding: 0 7px;
    height: 24px;
    flex-shrink: 0;
  }
  .hamburger-trigger:hover {
    color: var(--text);
    border-color: var(--btn-border);
  }
  .hamburger-trigger.on {
    color: var(--text);
    border-color: var(--btn-hover);
    background: var(--hover-bg);
  }
  /* Bubble popover. Matches the editor tab-menu bubble's
     bouncy reveal and hover scale so all three overlays read as the
     same affordance. */
  .hamburger-menu {
    position: fixed;
    z-index: 29000;
    margin: 0;
    padding: 6px;
    list-style: none;
    background: var(--bg-card);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 6px 20px rgba(0, 0, 0, 0.18);
    max-width: calc(100vw - 16px - env(safe-area-inset-left, 0px) - env(safe-area-inset-right, 0px));
    max-height: calc(100vh - 24px - env(safe-area-inset-top, 0px) - env(safe-area-inset-bottom, 0px));
    overflow-y: auto;
    font-size: 13px;
    color: var(--text);
    transform-origin: top left;
    animation: hamburger-pop 260ms var(--ease-pop);
    transition: transform 200ms var(--ease-pop);
  }
  .hamburger-menu:hover {
    transform: scale(1.015);
  }
  @keyframes hamburger-pop {
    0% { opacity: 0; transform: scale(0.92); }
    100% { opacity: 1; transform: scale(1); }
  }
  @media (prefers-reduced-motion: reduce) {
    .hamburger-menu { animation: none; transition: none; }
    .hamburger-menu:hover { transform: none; }
  }
  /* Row styling is exposed so per-overlay <li> contents can stay
     terse - they only emit icon + label. Shared cap on hover bg
     and svg sizing for consistency. */
  :global(.hamburger-menu li) { margin: 0; }
  :global(.hamburger-menu li.sep) {
    height: 1px;
    background: var(--separator, var(--border));
    margin: 4px 2px;
  }
  :global(.hamburger-menu button) {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    text-align: left;
    background: none;
    border: 0;
    border-radius: 4px;
    color: var(--text);
    padding: 6px 8px;
    cursor: pointer;
    font: inherit;
    font-size: 13px;
    transform-origin: left center;
    transition:
      background 80ms ease,
      color 80ms ease,
      transform 260ms var(--ease-pop);
  }
  :global(.hamburger-menu button:hover:not(:disabled)) {
    background: var(--hover-bg);
    color: var(--text);
    transform: scale(1.02);
  }
  :global(.hamburger-menu button:disabled) {
    cursor: default;
    opacity: 0.6;
  }
  @media (prefers-reduced-motion: reduce) {
    :global(.hamburger-menu button) {
      transition: background 80ms ease, color 80ms ease;
    }
    :global(.hamburger-menu button:hover:not(:disabled)) {
      transform: none;
    }
  }
  :global(.hamburger-menu svg) {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
    color: var(--text-secondary);
  }
  :global(.hamburger-menu .glyph) {
    width: 14px;
    text-align: center;
    color: var(--text-secondary);
    flex-shrink: 0;
    font-size: 14px;
    line-height: 1;
  }
  /* Two-column row layout used inside HamburgerMenu rows: label
     flush-left, chord (Cmd+P, ...) flush-right. Defined globally so
     every overlay menu and the empty-pane menu share one set of
     class names. Rows without a registered chord still render an
     empty `.menu-row-chord` sibling so the right column stays
     vertically aligned. */
  :global(.menu-row-label) {
    flex: 1;
  }
  :global(.menu-row-chord) {
    margin-left: 1.5rem;
    color: var(--text-secondary);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11.5px;
  }
</style>
