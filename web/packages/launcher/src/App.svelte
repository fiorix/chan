<script lang="ts">
  // The launcher root: the top bar over the machine-first library tree, with the
  // New/Edit dialog mounted while open. Data loads on mount and the tree stays
  // live through the window-watch subscription.
  import { onMount } from "svelte";
  import { RotateCw } from "@lucide/svelte";
  import TopBar from "./components/TopBar.svelte";
  import PlasmaBackground from "./components/PlasmaBackground.svelte";
  import { DEFAULT_WAVE_SPEED } from "./lib/plasmaBackground";
  import SelectionBar from "./components/SelectionBar.svelte";
  import ScreenFlip from "./components/ScreenFlip.svelte";
  import KeyBar from "./components/KeyBar.svelte";
  import Library from "./components/Library.svelte";
  import Gateways from "./components/Gateways.svelte";
  import NewWorkspaceDialog from "./components/NewWorkspaceDialog.svelte";
  import ConfirmDialog from "./components/ConfirmDialog.svelte";
  import CommandLauncher from "./components/CommandLauncher.svelte";
  import Modal from "./components/Modal.svelte";
  import NoticeBubbles from "./components/NoticeBubbles.svelte";
  import DisconnectedBanner from "./components/DisconnectedBanner.svelte";
  import { clearDisconnected, library, loadLibrary, reportError, resync } from "./state/library.svelte";
  import { pushNotice, type Notice } from "./state/notices.svelte";
  import { dialog } from "./state/dialog.svelte";
  import { confirm } from "./state/confirm.svelte";
  import { checksVisible } from "./state/selection.svelte";
  import { screen, toggleScreen } from "./state/screen.svelte";
  import { onControlAttentionEvent, onControlRestoredEvent } from "./state/controlClosed.svelte";
  import {
    clearControlAttention,
    pruneControlAttention,
    resolvePendingControlAttention,
  } from "./state/controlAttention.svelte";
  import { hasTauriEvents, hideLauncherPanel, onTauriEvent, restartDesktopAfterUpdate } from "./api/desktop";
  import { activeCommandLauncherDraft } from "./state/commandLauncher.svelte";
  import { applyTheme, notifyThemeWatchTransportReplaced, reconcileLocalTheme, watchLocalTheme } from "./state/theme.svelte";
  import { hasDesktopBridge, readOnly, isMobile } from "./state/capabilities";
  import { showDevserverCard, type DevserverCardRequest } from "./state/computerActions";

  let { animatedBackground = true, waveSpeed = DEFAULT_WAVE_SPEED }: {
    animatedBackground?: boolean;
    waveSpeed?: number;
  } = $props();

  let updateReadyVersion: string | null = $state(null);
  let updateOpener: HTMLElement | null = $state(null);
  // Whether the update is already on disk (macOS, the Linux AppImage: it
  // applies on the next launch whatever the user picks) or only downloaded
  // and staged (Windows: the installer runs when the user restarts from here).
  let updateInstalled = $state(true);
  let updateRestarting = $state(false);
  let updateError: string | null = $state(null);

  function onEscape(event: KeyboardEvent): void {
    if (event.key !== "Escape" || event.defaultPrevented || event.repeat ||
      event.metaKey || event.ctrlKey || event.altKey || event.shiftKey ||
      !hasDesktopBridge || !hasTauriEvents() || dialog.open || confirm.open ||
      updateReadyVersion || activeCommandLauncherDraft().visible) return;
    const target = event.target;
    if (target instanceof Element && target.closest("input, textarea, select, [contenteditable], form, [role=dialog]")) return;
    // An Add card can keep its form open while focus moves outside it. Forms
    // on inert, offscreen cards do not own the current screen's Escape.
    if ([...document.querySelectorAll(".form-face")].some((form) => !form.closest("[inert]"))) return;
    event.preventDefault();
    void hideLauncherPanel().catch((error) => console.warn("Returning to the pane failed", error));
  }

  function onWindowKey(event: KeyboardEvent): void {
    if (event.key.toLowerCase() !== "g") {
      onEscape(event);
      return;
    }
    if (event.defaultPrevented || event.repeat || event.metaKey || event.ctrlKey || event.altKey ||
      !hasDesktopBridge || dialog.open || confirm.open || updateReadyVersion || activeCommandLauncherDraft().visible) return;
    const target = event.target;
    if (target instanceof Element && target.closest("input, textarea, select, [contenteditable], form, [role=dialog], [inert]")) return;
    event.preventDefault();
    toggleScreen();
  }

  type DesktopUpdateReadyPayload = {
    version: string;
    installed?: boolean;
  };

  function onDesktopUpdateReady(payload: DesktopUpdateReadyPayload): void {
    updateOpener = document.activeElement instanceof HTMLElement && document.activeElement !== document.body
      ? document.activeElement : null;
    updateReadyVersion = payload.version;
    updateInstalled = payload.installed ?? true;
    updateRestarting = false;
    updateError = null;
  }

  // A devserver window's reconnecting cover (Show in Computers) names its
  // devserver to this window's launcher alone. A card asked for before the
  // library's first reading is asked for again once that reading says
  // whether the devserver's row is there.
  let cardAwaitingLibrary: string | null = $state(null);

  function onShowDevserverCard(request: DevserverCardRequest | null): void {
    const id = typeof request?.devserverId === "string" ? request.devserverId : null;
    cardAwaitingLibrary = showDevserverCard(id) ? null : id;
  }

  $effect(() => {
    if (cardAwaitingLibrary === null || !library.loaded) return;
    const id = cardAwaitingLibrary;
    cardAwaitingLibrary = null;
    showDevserverCard(id);
  });

  async function restartAfterUpdate(): Promise<void> {
    updateRestarting = true;
    updateError = null;
    try {
      await restartDesktopAfterUpdate();
    } catch (e) {
      updateRestarting = false;
      // A Tauri command's Err(String) rejects with the bare string, not an
      // Error (the Windows arm answers "no downloaded update is staged").
      updateError = e instanceof Error ? e.message : String(e);
    }
  }

  onMount(() => {
    applyTheme();
    // Reconcile the first-paint localStorage theme with the authoritative
    // desktop-config value, so a cleared WebView store or a second writer
    // leaves the launcher and the local terminals on the same theme. They
    // differ while a pin an older launcher stored waits to be carried to the
    // store: until its write lands, or for as long as the store refuses it,
    // the launcher shows the pin and the terminals follow the store.
    void reconcileLocalTheme();
    // Follow the desktop theme feed so a switch made in another desktop
    // window updates this Computers window immediately.
    const unwatchLocalTheme = hasDesktopBridge ? watchLocalTheme() : null;
    loadLibrary();
    // A connected devserver stopped answering while its control terminal is
    // still alive: flash that row for attention until the desktop reports the
    // connection responsive again. No-op off-desktop (the global Tauri event
    // bridge is absent in a browser).
    let unlistenAttention: (() => void) | null = null;
    let unlistenRestored: (() => void) | null = null;
    let unlistenUpdate: (() => void) | null = null;
    let unlistenAuthError: (() => void) | null = null;
    let unlistenAuthChanged: (() => void) | null = null;
    let unlistenNotice: (() => void) | null = null;
    let unlistenCard: (() => void) | null = null;
    let unlistenRecovery: (() => void) | null = null;
    void onTauriEvent("devserver-control-attention", onControlAttentionEvent).then((un) => {
      unlistenAttention = un;
    });
    void onTauriEvent("devserver-control-restored", onControlRestoredEvent).then((un) => {
      unlistenRestored = un;
    });
    void onTauriEvent<DesktopUpdateReadyPayload>(
      "desktop-update-ready",
      onDesktopUpdateReady,
    ).then((un) => {
      unlistenUpdate = un;
    });
    // Gateway sign-in narration. auth-error carries a display-ready string
    // (denied/cancelled sign-in, a failed resume connect, the sign-in
    // timeout) that reportError maps into an error notice; auth-changed fires
    // when a sign-in lands, so re-list the registries and the
    // waiting rows resolve without a reload.
    void onTauriEvent<string>("auth-error", reportError).then((un) => {
      unlistenAuthError = un;
    });
    void onTauriEvent("auth-changed", () => resync()).then((un) => {
      unlistenAuthChanged = un;
    });
    // Structured desktop narration (gateway/devserver cascades, migrations,
    // expiries): each payload is one corner bubble.
    void onTauriEvent<Notice>("launcher-notice", pushNotice).then((un) => {
      unlistenNotice = un;
    });
    void onTauriEvent<DevserverCardRequest | null>("launcher-show-devserver-card", onShowDevserverCard).then((un) => {
      unlistenCard = un;
    });
    // Mobile core recovery progress (`phase`: connecting | retrying |
    // listeners-ready | ready, `sequence`, `affectsCurrentPage`, `gatewayId`,
    // `error`, `replaced`): act only on events affecting this page in monotonic
    // sequence order; reload registries and clear errors on both `ready` and
    // `listeners-ready`, and redial local theme watch only when `replaced` is true.
    let lastRecoverySequence = Number.NEGATIVE_INFINITY;
    void onTauriEvent<{
      phase?: string;
      sequence?: number;
      affectsCurrentPage?: boolean;
      gatewayId?: string | null;
      error?: string | null;
      replaced?: boolean;
    }>("mobile-recovery-state", (payload) => {
      if (payload?.affectsCurrentPage !== true) return;
      if (typeof payload.sequence === "number" && Number.isFinite(payload.sequence)) {
        if (payload.sequence <= lastRecoverySequence) return;
        lastRecoverySequence = payload.sequence;
      }
      if (payload.phase === "ready" || payload.phase === "listeners-ready") {
        if (payload.replaced === true) {
          notifyThemeWatchTransportReplaced();
        }
        library.disconnectError = null;
        void loadLibrary().then(() => {
          if (!library.disconnected) clearDisconnected();
        });
      } else if (typeof payload.error === "string" && payload.error && library.disconnected) {
        library.disconnectError = payload.error;
      }
    }).then((un) => {
      unlistenRecovery = un;
    });
    return () => {
      unlistenAttention?.();
      unlistenRestored?.();
      unlistenUpdate?.();
      unlistenAuthError?.();
      unlistenAuthChanged?.();
      unlistenNotice?.();
      unlistenCard?.();
      unlistenRecovery?.();
      unwatchLocalTheme?.();
    };
  });

  // Clear a devserver's control-attention flash when it RECONNECTS (a
  // disconnected -> connected transition). Tracking the transition, not the
  // current state, avoids clearing the flash that the control-closed event just
  // set while the feed still reports the dying devserver as connected.
  const wasConnected = new Map<string, boolean>();
  $effect(() => {
    for (const ds of library.devservers) {
      const now = ds.status === "connected";
      const prev = wasConnected.get(ds.id);
      if (prev === false && now === true && ds.library_id) {
        clearControlAttention(ds.library_id);
      }
      wasConnected.set(ds.id, now);
    }
    resolvePendingControlAttention();
    // Drop flags whose control terminal has left the feed (closed / reaped /
    // torn-down), so a dead lib does not leak a flag or stale-flash on a
    // same-lib reconnect. Reads `library.windows`, so this pass re-runs on any
    // feed change.
    pruneControlAttention();
  });
</script>

<svelte:window onkeydown={onWindowKey} />

{#if animatedBackground}<PlasmaBackground speed={waveSpeed} />{/if}
<div class="launcher-surface" class:deck={hasDesktopBridge} inert={dialog.open || confirm.open || !!updateReadyVersion}>
  <TopBar />

  <main
    class="content"
    class:with-bulk-bar={!readOnly && checksVisible()}
    class:deck={hasDesktopBridge}>
    <ScreenFlip
      transparent={animatedBackground}
      flips={screen.flips}
      backLabel={screen.current === "computers" ? "Computers" : "Gateways"}>
      {#if screen.current === "computers"}
        <Library />
      {:else}
        <Gateways />
      {/if}
    </ScreenFlip>
  </main>

  {#if hasDesktopBridge && !isMobile}
    <KeyBar />
  {/if}

  {#if !readOnly}
    <SelectionBar />
  {/if}

  {#if !readOnly}
    <CommandLauncher />
  {/if}
</div>

{#if dialog.open}
  <NewWorkspaceDialog />
{/if}

{#if confirm.open}
  <ConfirmDialog />
{/if}

{#if updateReadyVersion}
  <Modal title="Update ready" onclose={() => (updateReadyVersion = null)} returnFocus={updateOpener}>
    <p class="update-copy">
      {#if updateInstalled}
        chan-desktop {updateReadyVersion} has been downloaded and will apply on the next launch.
      {:else}
        chan-desktop {updateReadyVersion} has been downloaded. Restart now to install it.
      {/if}
    </p>
    {#if updateError}
      <p class="update-error" role="alert">{updateError}</p>
    {/if}
    <div class="update-actions">
      <button
        class="btn secondary"
        type="button"
        onclick={() => (updateReadyVersion = null)}
        disabled={updateRestarting}
      >
        Later
      </button>
      <button
        class="btn primary"
        type="button"
        onclick={() => void restartAfterUpdate()}
        disabled={updateRestarting}
      >
        <RotateCw size={15} strokeWidth={1.8} aria-hidden="true" />
        <span>{updateRestarting ? "Restarting..." : "Restart"}</span>
      </button>
    </div>
  </Modal>
{/if}

<DisconnectedBanner />
<NoticeBubbles />

<style>
  .launcher-surface {
    display: contents;
  }

  /* Equal space above and below centers the deck in the whole window. The
     top bar occupies the upper space; the lower space clears the bulk bar and
     holds the key bar along its bottom edge, inside the band's 4rem floor, so
     the key bar takes none of the deck's height. */
  .launcher-surface.deck {
    display: grid;
    height: 100vh;
    height: 100svh;
    grid-template-rows: minmax(4rem, 1fr) minmax(0, auto) minmax(4rem, 1fr);
    /* Mobile safe areas: status bar, home indicator, display cutout. Zero
       everywhere else, so desktop and embeds are unaffected. */
    padding-top: env(safe-area-inset-top);
    padding-right: env(safe-area-inset-right);
    padding-bottom: env(safe-area-inset-bottom);
    padding-left: env(safe-area-inset-left);
  }

  .launcher-surface.deck > :global(.topbar) {
    align-self: start;
  }

  .launcher-surface.deck > :global(.key-bar) {
    grid-row: 3;
    align-self: end;
  }

  .content {
    max-width: 44rem;
    margin: 0 auto;
    padding: 1.5rem 1.25rem 4rem;
  }

  /* In select mode the bottom-docked bulk bar overlays the viewport; extra
     bottom padding keeps the last rows clear of it. */
  .content.with-bulk-bar {
    padding-bottom: 6rem;
  }

  /* The desktop's Computers and Gateways decks span the window so the side
     cards of the carousel show beside the one in front. */
  .content.deck {
    grid-row: 2;
    width: 100%;
    max-width: none;
    padding: 0.75rem 0;
  }

  .update-copy {
    margin: 0;
    color: var(--text);
    line-height: 1.45;
  }

  .update-error {
    margin: 0.85rem 0 0;
    padding: 0.55rem 0.65rem;
    border: 1px solid color-mix(in srgb, var(--danger) 35%, transparent);
    border-radius: 6px;
    background: color-mix(in srgb, var(--danger) 12%, transparent);
    color: var(--danger);
    font-size: 0.88rem;
  }

  .update-actions {
    display: flex;
    justify-content: flex-end;
    gap: 0.6rem;
    margin-top: 1.1rem;
  }

  .update-actions button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 0.4rem;
    min-height: 2.1rem;
    font-family: inherit;
  }
</style>
