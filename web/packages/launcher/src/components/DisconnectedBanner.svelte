<script lang="ts">
  // Single disconnected banner shown when loopback/network requests cannot
  // reach the launcher server. Replaces per-click "Load failed" / "Failed to
  // fetch" bubbles with one Retry + Reload recovery surface.
  import { reloadLauncher } from "../api/desktop";
  import { library, retryConnection } from "../state/library.svelte";

  let reloading = $state(false);
  let reloadError: string | null = $state(null);

  const detail = $derived(reloadError ?? library.disconnectError);

  async function onRetry(): Promise<void> {
    reloadError = null;
    await retryConnection();
  }

  async function onReload(): Promise<void> {
    if (reloading) return;
    reloading = true;
    reloadError = null;
    try {
      await reloadLauncher();
    } catch (e) {
      console.error("[chan-launcher] reload failed:", e);
      reloadError = e instanceof Error ? e.message : String(e);
    } finally {
      reloading = false;
    }
  }
</script>

{#if library.disconnected}
  <section class="disconnected-banner" data-disconnected-banner role="status" aria-live="polite">
    <div class="disconnected-copy">
      <p class="disconnected-title">Disconnected from Chan</p>
      <p class="disconnected-body">
        The connection stopped answering. Retry to reconnect or reload the screen.
      </p>
      {#if detail}
        <p class="disconnected-error" role="alert">{detail}</p>
      {/if}
    </div>
    <div class="disconnected-actions">
      <button
        class="btn primary"
        type="button"
        disabled={library.retrying}
        onclick={() => void onRetry()}
      >
        {library.retrying ? "Retrying..." : "Retry"}
      </button>
      <button
        class="btn"
        type="button"
        disabled={reloading}
        onclick={() => void onReload()}
      >
        {reloading ? "Reloading..." : "Reload"}
      </button>
    </div>
  </section>
{/if}

<style>
  .disconnected-banner {
    position: fixed;
    top: calc(env(safe-area-inset-top) + 4.25rem);
    left: 50%;
    transform: translateX(-50%);
    z-index: 45;
    width: min(34rem, calc(100vw - 2rem));
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 0.75rem 1rem;
    padding: 0.85rem 1rem;
    border-radius: 10px;
    border: 1px solid color-mix(in srgb, var(--danger) 45%, var(--border));
    background: var(--bg-card);
    color: var(--text);
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.35);
  }

  .disconnected-copy {
    min-width: 0;
    flex: 1 1 16rem;
  }

  .disconnected-title {
    margin: 0;
    font-size: 0.92rem;
    font-weight: 600;
  }

  .disconnected-body {
    margin: 0.2rem 0 0;
    font-size: 0.82rem;
    color: var(--text-secondary);
    line-height: 1.35;
  }

  .disconnected-error {
    margin: 0.45rem 0 0;
    font-size: 0.8rem;
    color: var(--danger);
    overflow-wrap: anywhere;
  }

  .disconnected-actions {
    display: flex;
    gap: 0.5rem;
    flex-shrink: 0;
  }
</style>
