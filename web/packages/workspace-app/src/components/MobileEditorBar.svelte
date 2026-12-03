<script lang="ts">
  // The editor's bar over a touch keyboard, standing in for the bar the
  // system would draw there: the tab's docked style toolbar when it shows
  // one, and a key that puts the keyboard away, which a multi-line editor
  // has no other way to do. The terminal's key bar is its counterpart.

  import type { Snippet } from "svelte";
  import { ChevronDown } from "@lucide/svelte";

  let {
    children,
    onHideKeyboard,
  }: {
    /// The docked style toolbar, when the tab shows one.
    children?: Snippet;
    onHideKeyboard: () => void;
  } = $props();

  // The key acts on click; taking focus on the way would drop the keyboard
  // before the click lands.
  function preserveFocus(e: Event): void {
    e.preventDefault();
  }
</script>

<div class="mobile-editor-bar">
  {@render children?.()}
  <span class="spacer"></span>
  <button
    type="button"
    class="hide-btn"
    tabindex="-1"
    aria-label="Hide keyboard"
    onpointerdown={preserveFocus}
    onmousedown={preserveFocus}
    onclick={onHideKeyboard}
  >
    <ChevronDown size={16} strokeWidth={2} aria-hidden="true" />
  </button>
</div>

<style>
  .mobile-editor-bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 5px;
    padding: 4px 6px;
    background: var(--bg-card);
    border-top: 1px solid var(--border);
    user-select: none;
    -webkit-user-select: none;
  }

  .spacer {
    flex: 1 0 4px;
  }

  .hide-btn {
    flex: none;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    min-width: 34px;
    height: 30px;
    padding: 0 6px;
    border: 1px solid var(--btn-border);
    border-radius: 6px;
    background: var(--btn-bg);
    color: var(--text-secondary);
    touch-action: manipulation;
    cursor: pointer;
  }

  .hide-btn:active {
    background: var(--hover-bg);
  }
</style>
