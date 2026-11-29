<script lang="ts">
  // Cover shown when this client detaches or the leader closes or hides this
  // window. A discard is terminal; a hidden record persists and window_shown
  // for this window removes its cover.
  // This stacks above the reconnect overlay. The detached arm also covers
  // native desktop windows; hidden and closed arms follow the watcher.

  import { onDestroy, untrack } from "svelte";
  import { windowLifecycle } from "../state/windowLifecycle.svelte";
  import { clientSession, reconnectClient } from "../state/clientSession.svelte";
  import { setCoverBlocking, topCoverRoot } from "../state/store.svelte";
  import { mayFocus, registerKeyboardTaker } from "../state/keyboardOwner.svelte";

  let overlayEl: HTMLDivElement | null = $state(null);
  let closeBtn: HTMLButtonElement | null = $state(null);

  const ended = $derived(clientSession.detached ? "detached" : windowLifecycle.ended);

  // A cover hides the app but not its keyboard: the global handlers are
  // document-level and fire whatever has focus. Register the block for as
  // long as this surface is up, and release it on teardown so a stale one
  // cannot outlive the cover.
  $effect(() => {
    setCoverBlocking("session-ended", ended !== null);
  });
  onDestroy(() => setCoverBlocking("session-ended", false));

  const title = $derived(
    ended === "detached"
      ? "client session detached"
      : ended === "hidden"
        ? "hidden by the session leader"
        : ended === "closed"
          ? "window closed"
          : "closed by the session leader",
  );
  const subline = $derived(
    ended === "detached"
      ? "This client's connection ended; you are not signed out. Running terminals and saved layouts are preserved. Reconnect reloads this view."
      : ended === "hidden"
        ? "the leader hid this window; reopen it from Computers"
        : ended === "closed"
          ? "this window and its terminals were closed; it cannot be reopened"
          : "the leader closed this window and ended its terminals; it cannot be reopened",
  );

  // Steal focus so keystrokes don't leak to the dead buffer behind the
  // backdrop, but only while this cover paints on top of the covers (not
  // under the screen lock, whatever holds the keyboard there), and not from
  // an owner that paints over this cover and so holds the keyboard over it
  // (the close prompt).
  $effect(() => {
    if (!ended) return;
    const active = document.activeElement;
    if (untrack(() => topCoverRoot() !== overlayEl || mayFocus(active))) return;
    (active as HTMLElement | null)?.blur();
    queueMicrotask(() => {
      if (topCoverRoot() === overlayEl && !mayFocus(document.activeElement)) (closeBtn ?? overlayEl)?.focus();
    });
  });

  // Handed the keyboard as the cover on top (the close prompt over it went,
  // or a cover over it lifted), it takes it onto its button.
  $effect(() => {
    if (!overlayEl) return;
    return registerKeyboardTaker(overlayEl, () => (closeBtn ?? overlayEl)?.focus());
  });

  // Best-effort self-close. window.close() only acts on a script-opened window
  // (the launcher's window.open targets); a directly-navigated tab ignores it and
  // the user closes it themselves, so the overlay simply stays.
  function closeWindow(): void {
    try {
      window.close();
    } catch {
      /* not script-closable; the user closes the tab */
    }
  }

  function trapTab(e: KeyboardEvent): void {
    if (e.key !== "Tab") return;
    e.preventDefault();
    closeBtn?.focus();
  }
</script>

{#if ended}
  <div
    class="overlay"
    data-cover="session-ended"
    role="alertdialog"
    aria-modal="true"
    aria-live="assertive"
    aria-label={title}
    tabindex="-1"
    bind:this={overlayEl}
    onkeydown={trapTab}
  >
    <div class="card">
      <div class="title">{title}</div>
      <div class="subline">{subline}</div>
      <div class="actions">
        {#if ended === "detached"}
          <button class="close" bind:this={closeBtn} disabled={clientSession.busy} onclick={() => void reconnectClient()}> Reconnect </button>
        {:else}
          <button class="close" bind:this={closeBtn} onclick={closeWindow}> Close window </button>
        {/if}
      </div>
    </div>
  </div>
{/if}

<style>
  /* Model on DisconnectOverlay: full-viewport backdrop and centered card,
     with no spinner, stacked ABOVE the reconnect overlay (30000). */
  .overlay {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.62);
    display: flex;
    align-items: center;
    justify-content: center;
    z-index: 30001;
    backdrop-filter: blur(2px);
  }
  .card {
    background: var(--bg-elev);
    color: var(--text);
    border: 1px solid var(--border);
    border-radius: 8px;
    box-shadow: 0 14px 44px rgba(0, 0, 0, 0.5);
    padding: 18px 22px;
    max-width: 420px;
    text-align: center;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .title {
    font-size: 16px;
    font-weight: 600;
  }
  .subline {
    font-size: 14px;
    color: var(--text-secondary);
    line-height: 1.4;
  }
  .actions {
    display: flex;
    gap: 10px;
    justify-content: center;
    margin-top: 4px;
  }
  .close {
    background: transparent;
    color: var(--text-secondary);
    border: 1px solid var(--border);
    border-radius: 4px;
    padding: 6px 14px;
    font: inherit;
    cursor: pointer;
  }
  .close:hover {
    border-color: var(--link);
    color: var(--link);
  }
</style>
