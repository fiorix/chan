<script lang="ts">
  import { onDestroy } from "svelte";
  import { ArrowDown, ArrowLeft, ArrowRight, ArrowUp, ChevronDown } from "@lucide/svelte";
  import {
    cycleLatchMode,
    resetMobileComposition,
    type LatchMode,
    type MobileBarKeyId,
  } from "../terminal/mobileKeyboard";

  let {
    ctrlMode,
    altMode,
    onToggleCtrl,
    onToggleAlt,
    onKey,
    onHideKeyboard,
  }: {
    ctrlMode: LatchMode;
    altMode: LatchMode;
    onToggleCtrl: () => void;
    onToggleAlt: () => void;
    onKey: (key: MobileBarKeyId) => void;
    onHideKeyboard: () => void;
  } = $props();

  const REPEAT_DELAY_MS = 350;
  const REPEAT_INTERVAL_MS = 65;

  let repeatDelayTimer: ReturnType<typeof setTimeout> | null = null;
  let repeatIntervalTimer: ReturnType<typeof setInterval> | null = null;
  let suppressClickKey: MobileBarKeyId | null = null;

  function clearRepeatTimers(): void {
    if (repeatDelayTimer !== null) {
      clearTimeout(repeatDelayTimer);
      repeatDelayTimer = null;
    }
    if (repeatIntervalTimer !== null) {
      clearInterval(repeatIntervalTimer);
      repeatIntervalTimer = null;
    }
  }

  onDestroy(clearRepeatTimers);

  function preserveFocus(e: Event): void {
    e.preventDefault();
  }

  function handleToggleCtrl(): void {
    if (cycleLatchMode(ctrlMode) !== "off") {
      resetMobileComposition(document.activeElement);
    }
    onToggleCtrl();
  }

  function handleToggleAlt(): void {
    if (cycleLatchMode(altMode) !== "off") {
      resetMobileComposition(document.activeElement);
    }
    onToggleAlt();
  }

  function startArrowRepeat(e: PointerEvent, key: MobileBarKeyId): void {
    e.preventDefault();
    if (typeof e.button === "number" && e.button !== 0) return;
    clearRepeatTimers();
    suppressClickKey = key;
    onKey(key);
    repeatDelayTimer = setTimeout(() => {
      repeatDelayTimer = null;
      onKey(key);
      repeatIntervalTimer = setInterval(() => {
        onKey(key);
      }, REPEAT_INTERVAL_MS);
    }, REPEAT_DELAY_MS);
  }

  function endArrowPointerUp(): void {
    clearRepeatTimers();
  }

  function cancelArrowRepeat(): void {
    clearRepeatTimers();
    suppressClickKey = null;
  }

  function handleArrowClick(key: MobileBarKeyId): void {
    if (suppressClickKey === key) {
      suppressClickKey = null;
      return;
    }
    suppressClickKey = null;
    onKey(key);
  }
</script>

<div class="mobile-terminal-bar" role="toolbar" aria-label="Terminal keyboard keys">
  <button
    type="button"
    class="key-btn"
    tabindex="-1"
    data-mobile-key="esc"
    aria-label="Escape"
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={() => onKey("esc")}
  >
    Esc
  </button>
  <button
    type="button"
    class="key-btn"
    tabindex="-1"
    data-mobile-key="tab"
    aria-label="Tab"
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={() => onKey("tab")}
  >
    Tab
  </button>
  <button
    type="button"
    class="key-btn modifier"
    class:active={ctrlMode !== "off"}
    class:locked={ctrlMode === "locked"}
    tabindex="-1"
    data-mobile-key="ctrl"
    data-latch-mode={ctrlMode}
    aria-label="Control modifier"
    aria-pressed={ctrlMode !== "off"}
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={handleToggleCtrl}
  >
    Ctrl
  </button>
  <button
    type="button"
    class="key-btn modifier"
    class:active={altMode !== "off"}
    class:locked={altMode === "locked"}
    tabindex="-1"
    data-mobile-key="alt"
    data-latch-mode={altMode}
    aria-label="Alt modifier"
    aria-pressed={altMode !== "off"}
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={handleToggleAlt}
  >
    Alt
  </button>
  <button
    type="button"
    class="key-btn"
    tabindex="-1"
    data-mobile-key="ctrl-c"
    aria-label="Interrupt (Ctrl+C)"
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={() => onKey("ctrl-c")}
  >
    ^C
  </button>
  <button
    type="button"
    class="key-btn"
    tabindex="-1"
    data-mobile-key="ctrl-d"
    aria-label="End of input (Ctrl+D)"
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={() => onKey("ctrl-d")}
  >
    ^D
  </button>
  <div class="spacer" aria-hidden="true"></div>
  <button
    type="button"
    class="key-btn icon-btn"
    tabindex="-1"
    data-mobile-key="left"
    aria-label="Left arrow"
    onpointerdown={(e) => startArrowRepeat(e, "left")}
    onpointerup={endArrowPointerUp}
    onpointercancel={cancelArrowRepeat}
    onpointerleave={cancelArrowRepeat}
    onmousedown={preserveFocus}
    onclick={() => handleArrowClick("left")}
  >
    <ArrowLeft size={16} strokeWidth={2} aria-hidden="true" />
  </button>
  <button
    type="button"
    class="key-btn icon-btn"
    tabindex="-1"
    data-mobile-key="down"
    aria-label="Down arrow"
    onpointerdown={(e) => startArrowRepeat(e, "down")}
    onpointerup={endArrowPointerUp}
    onpointercancel={cancelArrowRepeat}
    onpointerleave={cancelArrowRepeat}
    onmousedown={preserveFocus}
    onclick={() => handleArrowClick("down")}
  >
    <ArrowDown size={16} strokeWidth={2} aria-hidden="true" />
  </button>
  <button
    type="button"
    class="key-btn icon-btn"
    tabindex="-1"
    data-mobile-key="up"
    aria-label="Up arrow"
    onpointerdown={(e) => startArrowRepeat(e, "up")}
    onpointerup={endArrowPointerUp}
    onpointercancel={cancelArrowRepeat}
    onpointerleave={cancelArrowRepeat}
    onmousedown={preserveFocus}
    onclick={() => handleArrowClick("up")}
  >
    <ArrowUp size={16} strokeWidth={2} aria-hidden="true" />
  </button>
  <button
    type="button"
    class="key-btn icon-btn"
    tabindex="-1"
    data-mobile-key="right"
    aria-label="Right arrow"
    onpointerdown={(e) => startArrowRepeat(e, "right")}
    onpointerup={endArrowPointerUp}
    onpointercancel={cancelArrowRepeat}
    onpointerleave={cancelArrowRepeat}
    onmousedown={preserveFocus}
    onclick={() => handleArrowClick("right")}
  >
    <ArrowRight size={16} strokeWidth={2} aria-hidden="true" />
  </button>
  <button
    type="button"
    class="key-btn icon-btn hide-btn"
    tabindex="-1"
    data-mobile-key="hide-keyboard"
    aria-label="Hide keyboard"
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={onHideKeyboard}
  >
    <ChevronDown size={16} strokeWidth={2} aria-hidden="true" />
  </button>
</div>

<style>
  .mobile-terminal-bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 4px 6px;
    background: var(--bg-card);
    border-top: 1px solid var(--border);
    overflow-x: auto;
    overflow-y: hidden;
    scrollbar-width: none;
    -webkit-overflow-scrolling: touch;
    user-select: none;
    -webkit-user-select: none;
  }

  .mobile-terminal-bar::-webkit-scrollbar {
    display: none;
  }

  .spacer {
    flex: 1 0 4px;
  }

  .key-btn {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 34px;
    height: 30px;
    padding: 0 8px;
    border: 1px solid var(--btn-border);
    border-radius: 6px;
    background: var(--btn-bg);
    color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12.5px;
    font-weight: 500;
    line-height: 1;
    touch-action: manipulation;
    cursor: pointer;
  }

  .key-btn.icon-btn {
    min-width: 34px;
    padding: 0 6px;
  }

  .key-btn:active {
    background: var(--hover-bg);
  }

  .key-btn.modifier.active {
    background: color-mix(in srgb, var(--link) 18%, var(--btn-bg));
    border-color: var(--link);
    color: var(--link);
  }

  .key-btn.modifier.locked {
    background: var(--link);
    border-color: var(--link);
    color: #ffffff;
    font-weight: 600;
    box-shadow: inset 0 -2px 0 rgba(255, 255, 255, 0.75);
  }

  .key-btn.hide-btn {
    color: var(--text-secondary);
  }
</style>
