<script lang="ts">
  // A tab choice, a retained disk conflict and a classic refusal replace
  // different text. Keep their explanations tied to those existing actions.
  import { tick } from "svelte";
  import {
    conflictDialog,
    dismissConflict,
    reloadConflictedTab,
    overwriteConflictedTab,
    liveFileTabById,
    DOC_CHOICE_COPY,
    DOC_DISK_CONFLICT_BODY,
    DOC_OVERWRITE_READ_ONLY,
    DOC_RECOVERY_UNAVAILABLE,
    tabSendsNothing,
    hasCurrentRecoveryCopy,
  } from "../state/tabs.svelte";
  import ModalShell from "./ModalShell.svelte";

  const held = $derived(conflictDialog.kind === "first_attach");
  const disk = $derived(!held && conflictDialog.diskConflicted);
  const tab = $derived(conflictDialog.tabId ? liveFileTabById(conflictDialog.tabId) : null);
  const reason = $derived(tab?.doc?.choiceReason ?? "first_attach");
  /// Overwrite server text sends the tab's text, which a read-only tab does
  /// not: the choice is not offered there.
  const overwriteReadOnly = $derived(held && tab != null && tabSendsNothing(tab));
  let recoveryUnavailable = $state(false);
  $effect(() => {
    const path = tab?.path;
    const content = tab?.content;
    const showing = conflictDialog.open && held;
    const check = () => showing && (path === undefined || content === undefined || !hasCurrentRecoveryCopy(path, content));
    recoveryUnavailable = check();
    if (!showing) return;
    // Let the held editor queue its write before starting the readback delay.
    let active = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    void tick().then(() => {
      if (active) timer = setTimeout(() => { recoveryUnavailable = check(); }, 510);
    });
    return () => { active = false; clearTimeout(timer); };
  });

  function onReload(): void { void reloadConflictedTab(); }
  function onOverwrite(): void { void overwriteConflictedTab(); }
</script>

{#if conflictDialog.open}
  <ModalShell labelledby="conflict-title" onClose={dismissConflict} minWidth="380px">
    <div id="conflict-title" class="title">{held ? "Choose which text to keep" : disk ? "Choose the live document or the disk file" : "The file changed before your save"}</div>
    <div class="body">
      <p><code>{conflictDialog.path}</code></p>
      {#if held}
        <p>{DOC_CHOICE_COPY[reason].body}</p>
        <p class="muted">Use server text replaces this tab with the last server text received. Overwrite server text sends this tab's text and reverts other people's edits that are missing from it. Decide later changes neither text and leaves saving paused.</p>
        {#if recoveryUnavailable}<p class="muted">{DOC_RECOVERY_UNAVAILABLE}</p>{/if}
      {:else if disk}
        <p>{DOC_DISK_CONFLICT_BODY}</p>
      {:else}
        <p>The server refused this save because the file changed. Reload replaces this tab with the file text the server returns. Overwrite retries this tab's text and replaces other people's changes if the file has not changed again. Decide later closes this dialog without changing either text.</p>
      {/if}
    </div>
    <div class="actions">
      <button class="cancel" onclick={dismissConflict}>Decide later</button>
      <button class="overwrite" disabled={overwriteReadOnly} title={overwriteReadOnly ? DOC_OVERWRITE_READ_ONLY : ""} onclick={onOverwrite}>{held ? "Overwrite server text (revert others' edits)" : disk ? "Overwrite disk (revert external edits)" : "Overwrite file (revert others' edits)"}</button>
      <button class="reload" onclick={onReload}>{held ? "Use server text (discard this tab's edits)" : disk ? "Use disk text (replace everyone's live edits)" : "Reload file (discard this tab's edits)"}</button>
    </div>
  </ModalShell>
{/if}

<style>
  .title {
    font-size: 16px;
    font-weight: 600;
    color: var(--text-heading);
  }
  .body p { margin: 0 0 0.4rem; font-size: 14px; }
  .body code {
    background: var(--code-bg);
    padding: 1px 5px;
    border-radius: 3px;
    font-family: ui-monospace, monospace;
    font-size: 13px;
  }
  .body .muted { color: var(--text-secondary); font-size: 13px; }
  .actions {
    display: flex;
    justify-content: flex-end;
    gap: 0.4rem;
  }
  .actions button {
    padding: 0.35rem 0.85rem;
    border-radius: 4px;
    border: 1px solid var(--btn-border);
    background: var(--btn-bg);
    color: var(--text);
    cursor: pointer;
    font: inherit;
  }
  .actions button:hover { border-color: var(--btn-hover); }
  /* Keep the replacement action visible and the overwrite action neutral. */
  .actions .reload {
    background: var(--link);
    border-color: var(--link);
    color: #fff;
  }
</style>
