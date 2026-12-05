<script lang="ts">
  // The phone apps' `cs tunnel` rows in the pane menu: one per listener the
  // app holds on the phone for this page's devserver, read each time the
  // menu opens. A row opens its tunnel in the app's native view, which keeps
  // the app in the foreground and has no access to the app's commands.
  // Nothing renders where the host offers no tunnel list (the desktop, a
  // browser) or while no tunnel is open.

  import { Cable } from "@lucide/svelte";
  import { listPhoneTunnels, openPhoneTunnel, type PhoneTunnel } from "../api/desktop";
  import { setTransientStatus } from "../state/store.svelte";

  let { open, onPicked }: { open: boolean; onPicked: () => void } = $props();
  let rows: PhoneTunnel[] = $state([]);

  $effect(() => {
    // A closed menu forgets its rows, so a reopened one never shows a tunnel
    // that ended while it was closed.
    if (!open) {
      rows = [];
      return;
    }
    let current = true;
    void listPhoneTunnels().then(
      (next) => {
        if (current) rows = next;
      },
      () => {
        if (current) rows = [];
      },
    );
    return () => {
      current = false;
    };
  });

  /// "127.0.0.1:8080 → devserver :3000": where the phone listens, and the
  /// devserver port it reaches.
  function label(row: PhoneTunnel): string {
    return `${new URL(row.url).host} → devserver :${row.devserverPort}`;
  }

  async function pick(row: PhoneTunnel): Promise<void> {
    onPicked();
    try {
      await openPhoneTunnel(row.id);
    } catch (err) {
      setTransientStatus(`tunnel view failed: ${err instanceof Error ? err.message : String(err)}`);
    }
  }
</script>

{#if rows.length > 0}
  <li class="sep" role="separator"></li>
  <li class="menu-label">
    <Cable size={16} strokeWidth={1.75} aria-hidden="true" />
    <span>Tunnels</span>
  </li>
  {#each rows as row (row.id)}
    <li>
      <button role="menuitem" onclick={() => void pick(row)}>
        <span class="menu-row-label">{label(row)}</span>
      </button>
    </li>
  {/each}
{/if}
