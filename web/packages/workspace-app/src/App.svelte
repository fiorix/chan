<script lang="ts">
  import { shortcutLetter } from "@chan/web-shared/keyboard";
  import { onDestroy, onMount, untrack } from "svelte";
  import AppStatusBar from "./components/AppStatusBar.svelte";
  import RequestColumn from "./components/RequestColumn.svelte";
  import { keyboardOwnedAbovePanes, mayFocus } from "./state/keyboardOwner.svelte";
  import { disposeUploadRequests } from "./state/uploadRequest.svelte";
  import ConfirmModal from "./components/ConfirmModal.svelte";
  import ConflictModal from "./components/ConflictModal.svelte";
  import DisconnectOverlay from "./components/DisconnectOverlay.svelte";
  import SessionEndedOverlay from "./components/SessionEndedOverlay.svelte";
  import CloseConfirmOverlay from "./components/CloseConfirmOverlay.svelte";
  import { connectionHealth } from "./state/connectionHealth.svelte";
  import { installWakeGapDetector } from "./wakeGap";
  import {
    flushAndCloseWindow,
    flushAndHideWindow,
    nativeCloseOccupancy,
    uiCloseConfirm,
    requestNativeWindowClose,
  } from "./state/closeConfirm.svelte";
  import DraftCloseModal from "./components/DraftCloseModal.svelte";
  import WorkspaceWarningsModal from "./components/WorkspaceWarningsModal.svelte";
  import TeamDialog from "./components/TeamDialog.svelte";
  import { teamDialogState, openTeamDialog } from "./state/teamDialog.svelte";
  import { currentPreferences, usesNativeWindowClose } from "./state/store.svelte";
  import {
    effectiveBackgroundOpacity,
    markTerminalOpacityRoot,
    windowIsTransparent,
  } from "./terminal/backgroundOpacity";
  import {
    desktopTerminalOpacity,
    startDesktopTerminalOpacity,
  } from "./terminal/desktopTerminalOpacity.svelte";
  import { installSeeThroughBackdrop } from "./terminal/seeThroughBackdrop";
  import { installVisualViewportInset, isMobileTouchHost, startSoftKeyboardWatch } from "./terminal/mobileKeyboard";
  import { installFileDropGuard } from "./state/fileDropGuard";
  import { refreshDrafts } from "./state/drafts.svelte";
  import { reportUncertainOutcome } from "./state/mutationReport";
  import { toggleRichPromptForTab } from "./state/richPrompt.svelte";
  import FileBrowserSidePane from "./components/FileBrowserSidePane.svelte";
  import MissingTokenOverlay from "./components/MissingTokenOverlay.svelte";
  import PreflightOverlay from "./components/PreflightOverlay.svelte";
  import BubbleOverlay from "./components/BubbleOverlay.svelte";
  import PathPromptModal from "./components/PathPromptModal.svelte";
  import PaneModeHelp from "./components/PaneModeHelp.svelte";
  import PromptModal from "./components/PromptModal.svelte";
  import SearchPanel from "./components/SearchPanel.svelte";
  import CommandLauncher from "./components/CommandLauncher.svelte";
  import SettingsOverlay from "./components/SettingsOverlay.svelte";
  import ImportContactsModal from "./components/ImportContactsModal.svelte";
  import Workspace from "./components/Workspace.svelte";
  import WindowTabBar from "./components/WindowTabBar.svelte";
  import PaneTreeOverlay from "./components/PaneTreeOverlay.svelte";
  import {
    startWindowTabBar,
    windowTabBar,
    windowTabBarSettled,
  } from "./state/windowTabBar.svelte";
  import {
    applyInitialTheme,
    bootstrap,
    installSessionFlushHook,
    markLayoutPersistenceReady,
    browserSelection,
    browserSidePanes,
    closeOverlay,
    closeEmptiedWindow,
    closeWindowFromLastPane,
    clearRemoteApplyEmptyWindow,
    applyLocalTheme,
    discardWindowSession,
    wasWindowEmptiedByRemoteApply,
    fileOps,
    openGraphWithContext,
    noteDraftCreated,
    persistLayoutToHash,
    schedulePersistStateToHash,
    resumeWatcher,
    reconcileWorkspaceRootAvailability,
    resyncDrafts,
    refreshWorkspace,
    refreshTree,
    resolveSpawnContext,
    revealAndSelect,
    revealPathInBrowser,
    scheduleSessionSave,
    searchPanel,
    launcherPanel,
    settingsPanel,
    openSettings,
    importContactsPanel,
    closeImportContacts,
    toggleCommandLauncher,
    appInputBlocked,
    coverOwnsTextEntry,
    coverOwnsButton,
    modalDialogOpen,
    setTransientStatus,
    syncOverlayStack,
    toggleBrowserSidePane,
    topOverlay,
    tree,
    ui,
    watchSystemTheme,
  } from "./state/store.svelte";
  import { windowModeAllowsCommand } from "./state/windowMode";
  import { initWindowTitle, refreshWindowTitle } from "./state/windowTitle.svelte";
  import {
    activeFileTab,
    activePane,
    activeTabInPane,
    activeTerminalTab,
    allPaneTabs,
    cancelPaneMode,
    closeFind,
    closePane,
    confirmPaneClose,
    closeTab,
    closeTabsInPane,
    commitPaneMode,
    consumeLastMovedOutSession,
    peekLastMovedOutSession,
    createTeamWorkLeadTerminal,
    defaultBrowserInspectorOpen,
    enterPaneMode,
    flipHybrid,
    flushEditsToRecovery,
    focusColorForWindow,
    hasAnyTab,
    isDirty,
    isDocSavePaused,
    isWindowFullyReadOnly,
    layout,
    openBrowserInActivePane,
    openDashboardInActivePane,
    openFind,
    openInActivePane,
    openInPane,
    openTerminalInActivePane,
    paneActiveTabId,
    paneMode,
    paneModeEqualize,
    paneModeMoveFocus,
    paneModeOpenBrowser,
    paneModeOpenDashboard,
    paneModeOpenGraph,
    paneModeOpenTerminal,
    paneModeResize,
    paneModeSplit,
    paneModeStageDiagramEditor,
    paneModeStageDraftEditor,
    paneModeSwap,
    paneTabs,
    requestPaneSideToggleFlash,
    resolveTabDestination,
    scheduleAutosave,
    selectNextPane,
    selectNextTabInActivePane,
    selectPrevPane,
    selectPrevTabInActivePane,
    selectTabAtIndexInActivePane,
    setActivePane,
    setWindowFocusColor,
    splitActive,
    tmuxPaneTabs,
    tmuxRequestCarrier,
    toggleActiveFileTabMode,
    toggleActiveTerminalBroadcastSelectAll,
    type PaneModeStagedDraftEditor,
  } from "./state/tabs.svelte";
  import {
    setTmuxPaneArea,
    tmuxLayout,
    tmuxPaneArea,
    tmuxWindowGrid,
    tmuxWindowSizeHeld,
  } from "./state/tmuxWindowSize.svelte";
  import { tmuxPaneModeRequests, type TmuxCall } from "./state/tmuxResize";
  import { applyEditorTheme, DEFAULT_EDITOR_THEME } from "./state/editorTheme";
  import { pruneEditorBuffers } from "./state/editorBuffer";
  import { sweepTerminalSnapshots } from "./terminal/snapshotCache";
  import { closeWindowRefusal, isManagedNativeCloseSurface, isTauriDesktop, reloadWindow, supportsNativeWindowClose, toggleLauncherPanel } from "./api/desktop";
  import { isMenubarWindowChord } from "./state/menubarChords";
  import { activeTransferCount } from "./state/transfers.svelte";
  import {
    currentOS,
    resolvedEventKey,
    resolveEventChord,
  } from "./state/shortcuts";
  import {
    allCommands,
    commandContext,
    dashboardOpenAllowed,
    dispatchAllowsCommand,
  } from "./state/commands";
  import { windowCaps } from "./state/windowCaps";
  import { defaultCreateDirectory, filesContext } from "./state/fileContext.svelte";
  import { loadExtensions } from "./state/extensions.svelte";
  import { createDiagramAndOpen } from "./state/commands/diagram";
  import { createSlidesAndOpen } from "./state/commands/slides";
  import {
    builtInChordSuperseded,
    commandIdForChord,
  } from "./state/keymapOverrides.svelte";
  import { api, openLocalColorWatch, openLocalThemeWatch } from "./api/client";
  import { errorText } from "./api/errors";
  import {
    applyInitialPageWidth,
    watchPageWidth,
  } from "./state/pageWidth.svelte";
  import {
    applyInitialPaneColor,
    applyLivePaneColor,
    seedInitialFocusColor,
    syncLiveFocusColorMenu,
  } from "./state/paneColor";
  import { installIdleTracker, setReadMode } from "./state/idle.svelte";
  import { installLockMediaPause } from "./state/lockMedia.svelte";
  import {
    installScreensaverTracker,
    loadScreensaverState,
    lockNow,
  } from "./state/screensaver.svelte";
  import ScreensaverOverlay from "./components/ScreensaverOverlay.svelte";

  // Keep the URL hash in sync with the current layout so reload (and
  // copy-paste of the URL) restores the same panes/tabs. We touch
  // every reactive bit of `layout` in the effect so Svelte tracks
  // mutations to nested arrays/strings: JSON.stringify in
  // serializeLayout() already does that, but the function is called
  // synchronously, and Svelte only tracks reads that happen *during*
  // the effect's run.
  const NEW_DRAFT_TITLE_SELECTION = {
    from: "# ".length,
    to: "# Draft".length,
  };
  let bootstrapped = $state(false);
  // `h` inside Hybrid Nav toggles a cheatsheet overlay listing every
  // in-mode binding. The flag lives in App.svelte because Hybrid Nav is
  // global (one transaction per Cmd+. press), no per-pane scoping needed.
  let paneModeHelpVisible = $state(false);

  $effect(refreshWindowTitle);

  $effect(() => {
    // Touch enough of the layout to trip reactivity on common
    // mutations (URL persistence) AND watch every file tab's content
    // for autosave.
    void layout.rootId;
    void layout.activePaneId;
    for (const node of Object.values(layout.nodes)) {
      if (node.kind !== "leaf") continue;
      void node.activeTabId;
      void node.bActiveTabId;
      void node.side;
      void node.tabs.length;
      void (node.bTabs?.length ?? 0);
      // The Hybrid visible side + per-Hybrid theme persist on the pane, not a
      // tab. Read them here so a bare side flip or theme change schedules the
      // save.
      void node.theme;
      for (const t of allPaneTabs(node)) {
        if (t.kind !== "extension") void t.inspectorWidth;
        if (t.kind === "file") void t.outlineWidth;
        if (t.kind === "terminal") {
          void t.title;
          void t.broadcastEnabled;
          void t.broadcastTargetIds.length;
          void t.cliCommandPending;
          void t.cliReloadNotice;
          continue;
        }
        if (t.kind !== "file") {
          if (t.kind === "graph") {
            void t.depth;
            void t.inspectorOpen;
            void t.pendingSelectId;
            // The opened directories: a depth move replaces them whole,
            // which this read follows; a double-click sets or deletes one
            // key in place and schedules the saves itself, so this effect
            // does not follow each opened directory.
            void t.expanded;
            void t.filters.link;
            void t.filters.tag;
            void t.filters.mention;
            void t.filters.language;
            void t.filters.img;
            void t.filters.folder;
          } else if (t.kind === "browser") {
            void t.inspectorOpen;
          } else {
            // Dashboard Details is tracked by the visibility effect below.
            // Keep observing tab-list mutations for the remaining kinds.
            void t.id;
          }
          continue;
        }
        void t.path;
        void t.mode;
        // Reading t.content here makes the effect rerun on every
        // keystroke, which then debounces the actual save.
        void t.content;
        // Track caret so selection moves bump the URL hash too;
        // without this, the persisted layout never picks up the
        // updated offset and reloads land at doc start.
        void t.caret;
        void t.slidePreview?.open;
        void t.slidePreview?.index;
        void t.slidePreview?.mode;
        // A tab whose live session holds its save is skipped: the
        // session saves it. Reading t.doc here re-arms autosave the
        // moment a session stops holding it (the mirror's write re-runs
        // this effect for a dirty tab). Unsaved is `isDirty`, not the
        // buffer against the saved text alone: a session that ended
        // before the server confirmed its text was written leaves the
        // tab marked unsaved with the two equal, and this save takes it.
        if (bootstrapped && isDirty(t) && !isDocSavePaused(t)) {
          scheduleAutosave(node.id, t.id);
        }
      }
    }
    if (bootstrapped) {
      schedulePersistStateToHash();
      // Same payload, mirrored to the per-window session.json so
      // the layout restores on next launch. Heavier debounce than
      // the URL hash since it touches disk.
      scheduleSessionSave();
    }
  });

  // Within the shared write budget, focus reaches the address at the event
  // boundary. Other layout churn debounces; an unload write can miss reload.
  $effect(() => {
    if (!bootstrapped) return;
    void layout.activePaneId;
    untrack(() => schedulePersistStateToHash({ focus: true }));
  });

  // Visibility changes flush while history capacity is available. Keep
  // this separate from keystrokes and resize drags, which debounce.
  $effect(() => {
    if (!bootstrapped) return;
    void searchPanel.open;
    void searchPanel.inspectorOpen;
    for (const node of Object.values(layout.nodes)) {
      if (node.kind !== "leaf") continue;
      for (const tab of allPaneTabs(node)) {
        if (tab.kind === "extension") continue;
        if (tab.kind === "dashboard") {
          void tab.indexingSelectedId;
        } else {
          void tab.inspectorOpen;
          if (tab.kind === "file") {
            void tab.outlineOpen;
            void tab.styleToolbarOpen;
          }
        }
      }
    }
    untrack(() => {
      persistLayoutToHash();
      scheduleSessionSave();
    });
  });

  // Search open state, query, inspector, and browser side panes and selection
  // re-run the debounced hash write and session save. The hash carries layout
  // and search state; the session payload carries layout and tree expansion.
  // The save helper dedupes a serialized session matching its last snapshot.
  $effect(() => {
    if (!bootstrapped) return;
    void searchPanel.open;
    void searchPanel.query;
    void searchPanel.inspectorOpen;
    void browserSidePanes.left;
    void browserSidePanes.right;
    void browserSelection.path;
    // The graph + browser surfaces are tabs; their per-tab state
    // (scope/depth/filters/inspector) is tracked by the layout-walking
    // effect above, so this effect does not mirror overlay state.
    schedulePersistStateToHash();
    scheduleSessionSave();
  });

  // Push the active editor theme onto the document root whenever
  // the server-known workspace info changes. The CSS in editor/themes/*
  // keys typography + chrome off this attribute.
  $effect(() => {
    const theme = currentPreferences()?.editor_theme;
    applyEditorTheme(theme ?? DEFAULT_EDITOR_THEME);
  });

  // Terminal background opacity. Only a window chan-desktop built
  // transparent (`?transparent=1`, fixed for the page, and every window the
  // desktop builds) is marked; the root markers and `--terminal-opacity`
  // follow the desktop's own value live, never this window's tenant
  // preference, which a devserver window would otherwise paint with.
  const transparentWindow = windowIsTransparent();
  $effect(() => {
    markTerminalOpacityRoot(
      document.documentElement,
      transparentWindow,
      desktopTerminalOpacity(),
    );
  });
  // Below 100 the workspace backdrop keeps painting, with a hole behind each
  // pane showing a terminal (see seeThroughBackdrop.ts).
  let workspaceBackdrop: HTMLElement | undefined = $state();
  const terminalSeeThrough = $derived(
    effectiveBackgroundOpacity(desktopTerminalOpacity(), transparentWindow) !== null,
  );
  $effect(() => {
    if (!terminalSeeThrough || !workspaceBackdrop) return;
    return installSeeThroughBackdrop(workspaceBackdrop);
  });

  // The window tab bar is fixed over the top of the window, so the app
  // starts below it.
  const windowTabBarInset = $derived(windowTabBar.on ? `${windowTabBar.height}px` : undefined);

  // Single-writer bridge from per-tab read mode to the window-level
  // readMode flag (which workspaces the bottom pill's grey state and
  // the idle tracker's read-mode timing window). Computing this in
  // App.svelte means there's exactly one effect mutating the
  // signal regardless of how many panes are open, which avoids the
  // multi-pane fight that the previous per-FileEditorTab effect
  // produced (cleanup-then-set on every toggle, with sibling panes
  // racing to overwrite each other's value).
  $effect(() => {
    setReadMode(isWindowFullyReadOnly());
  });

  // Window-level overlay stack. Each overlay's `.open` flag is the
  // single source of truth for "is it on screen"; this effect mirrors
  // the set of currently-open overlays into `overlayStack.ids` so the
  // most-recently-opened paints on top and Escape can pop one overlay
  // at a time (handler below). Touching each flag explicitly is what
  // ties the effect to their reactivity; the helper doesn't read them
  // back through reactive paths.
  $effect(() => {
    void searchPanel.open;
    void launcherPanel.open;
    void settingsPanel.open;
    syncOverlayStack();
  });

  // Disposer for the per-library focus-colour watch (opened once per
  // window in the onMount below; closed on unmount).
  let disposeLocalColorWatch: (() => void) | null = null;
  onDestroy(() => disposeLocalColorWatch?.());
  // Only a local standalone terminal window follows the launcher's light/dark
  // choice (workspace windows keep the config theme). Closed on unmount.
  let disposeLocalThemeWatch: (() => void) | null = null;
  onDestroy(() => disposeLocalThemeWatch?.());
  // The trackers the mount below starts for this app's life. The mount is
  // async, so it cannot return their teardown; it starts them before its
  // first await and leaves each one's stop here, so an unmount stops them
  // whether or not the bootstrap has ended, and a later mount starts its own.
  const stopTrackers: Array<() => void> = [];
  onDestroy(() => {
    for (const stop of stopTrackers.splice(0)) stop();
  });

  onMount(async () => {
    // Apply persisted theme + default editor theme to the document
    // root immediately, before any component renders, to avoid a flash.
    applyInitialTheme();
    applyEditorTheme(DEFAULT_EDITOR_THEME);
    applyInitialPageWidth();
    // Per-window pane-highlight colour from the URL `?pane=<hex>` the desktop
    // mints. Sets `--pane-highlight-color` (consumed by the active-pane border
    // + focus halo in Pane.svelte) when the param is a valid hex; a no-op
    // otherwise, so the `data-focus-color` presets stay in effect.
    applyInitialPaneColor();
    // Title the browser tab the way the launcher names this window. Fire and
    // forget: it needs a library capability, and a window that cannot mint one
    // simply keeps the document's static title.
    void initWindowTitle();
    // Follow chan-desktop's terminal background opacity for the life of the
    // page. A no-op in a browser tab, where the terminals stay opaque.
    void startDesktopTerminalOpacity();
    // Decide the window tab bar mode and, in chan-desktop, opt in or out of
    // the overlay title bar; the bootstrap below waits for it.
    const windowTabBarStart = startWindowTabBar();
    stopTrackers.push(windowTabBarStart.stop);
    // Live per-library focus-colour broadcast. Subscribe ONCE PER
    // WINDOW (the var is per-document; <Pane> is per leaf node, so per-pane would
    // open redundant sockets) to this library's colour watch and recolour
    // `--pane-highlight-color` the instant ANY window of the library changes it,
    // so an open window does not wait for its next mint to pick it up. Pushes
    // the current colour on connect, so this also reconciles with `?pane=`.
    // Apply the var (border) AND sync the menu/`data-focus-color` so a live push
    // doesn't leave the checkmark + new split panes disagreeing with the border.
    // Disposed on unmount.
    //
    // Launcher-hosted surfaces only: the watch route lives on the root
    // launcher router, mounted by the desktop embedded host and the headless
    // devserver, the hosts every desktop window is served from. A standalone
    // `chan serve` server never mounts it, so subscribing there just 404s the
    // handshake into the endless reconnect backoff. Same gating idea as the
    // sibling theme watch below (whose terminal-only windows are also
    // desktop-minted).
    if (isTauriDesktop()) {
      disposeLocalColorWatch = openLocalColorWatch((color) => {
        applyLivePaneColor(color);
        syncLiveFocusColorMenu(color, setWindowFocusColor);
      });
    }
    // A local standalone window follows the launcher's light/dark choice:
    // subscribe to the local-theme watch (push-on-connect seeds it, then live
    // on each toggle), applying `null` as OS-follow. Keyed on "no workspace"
    // rather than terminal-only, so a standalone window that also browses
    // files keeps following the launcher. Workspace windows never subscribe;
    // a devserver/remote terminal's host installs no theme store, so the
    // watch just reports null and the OS query stands.
    if (!windowCaps.workspace) {
      disposeLocalThemeWatch = openLocalThemeWatch((theme) => {
        applyLocalTheme(theme);
      });
    }
    // Match the focus-colour menu's checkmark to the library colour this
    // window opened with: if `?pane=` is one of the named preset hexes, select
    // that preset so `focusColorForWindow()` agrees with the colour shown. A
    // custom or absent colour leaves the menu at its default.
    seedInitialFocusColor(setWindowFocusColor);
    // While in "system" mode, follow OS-level theme changes live.
    // The listener stays alive for the whole app's lifetime.
    stopTrackers.push(watchSystemTheme());
    // Cross-window sync of the page-width setting via the storage event.
    stopTrackers.push(watchPageWidth());
    // Idle tracker: after 2.5s without scroll/click/keypress, the
    // floating pills fade. Any input flips them back on.
    stopTrackers.push(installIdleTracker());
    // Screensaver inactivity tracker. Runs at a different cadence
    // (default 5 min, per-workspace configurable) with a wider event
    // set (keydown + scroll + pointer move) than the idle-pill tracker.
    // Listeners install unconditionally so a later /api/screensaver/state
    // load doesn't need a re-install pass; the lock fires only when
    // `enabled=true`.
    stopTrackers.push(installScreensaverTracker());
    stopTrackers.push(installLockMediaPause());
    stopTrackers.push(installVisualViewportInset());
    // The phone editor's keyboard bar reads this watcher; started here, its
    // heights predate any keyboard.
    if (isMobileTouchHost()) stopTrackers.push(startSoftKeyboardWatch());
    // Hook pagehide BEFORE bootstrap so a fast reload during the
    // initial load still flushes any in-flight session changes.
    installSessionFlushHook();
    // The bar's mode and the desktop's title bar settle before the layout
    // restores, so the first terminal fits once, to the size it keeps.
    if (windowTabBarStart.pending) await windowTabBarSettled(windowTabBarStart.pending);
    await bootstrap();
    void requestNativeWindowClose({ terminalExit: true });
    if (windowCaps.workspace) await loadExtensions();
    // The docked FB default lives in chan-server's
    // `BrowserSidePanes::default()`: a new preferences.toml ships with
    // both docks OFF (`left: false`), so a new workspace opens with just
    // the empty pane. SPA respects any user toggle; the load path reads
    // server preferences before this point. A lone empty pane shows the
    // welcome surface in Pane.svelte.
    bootstrapped = true;
    markLayoutPersistenceReady();
    // Fire-and-forget load of the per-workspace screensaver state.
    // Populates the singleton with the server-side enabled/timeout/
    // pin_set view. Failure is non-fatal (the singleton stays in its
    // default disarmed state). Terminal-only windows skip it: the slim
    // terminal tenant has no workspace to hold screensaver config and
    // mounts no /api/screensaver routes, so the tracker stays disarmed.
    if (windowCaps.workspace) {
      void loadScreensaverState();
    }
    // Resume hook after the tab (or the whole machine) was dormant. Browsers
    // throttle / suspend backgrounded tabs. Probe an open watcher before
    // replacing it, or skip backoff for a watcher already reconnecting.
    // Debounced 300 ms so a quick tab-switch flicker sends no extra probe.
    //
    // This runs after the bootstrap, so an app unmounted while it waited
    // installs nothing here.
    if (wakeReleased) return;
    let resumeTimer: ReturnType<typeof setTimeout> | null = null;
    function scheduleResume(): void {
      if (resumeTimer) clearTimeout(resumeTimer);
      resumeTimer = setTimeout(() => {
        resumeTimer = null;
        resumeWatcher();
        // The tree refresh hits /api/fs and the workspace refresh
        // /api/workspace; a window gets each only where its tenant serves it,
        // so a terminals-only window takes the watcher probe alone. A
        // workspace root check retries transient errors within a bound;
        // standalone Files keeps its ordinary best-effort tree refresh.
        if (!windowCaps.files) return;
        if (windowCaps.workspace) {
          void reconcileWorkspaceRootAvailability();
          // A draft discarded or saved elsewhere while this window slept.
          resyncDrafts();
        } else {
          refreshTree().catch((err) => console.warn("[chan] resume tree refresh failed", err));
        }
        if (windowCaps.workspace) {
          refreshWorkspace().catch((err) =>
            console.warn("[chan] resume workspace refresh failed", err),
          );
        }
      }, 300);
    }
    function onVisibility(): void {
      if (document.visibilityState !== "visible") return;
      scheduleResume();
    }
    document.addEventListener("visibilitychange", onVisibility);
    // macOS WKWebView holds the window "visible" + focused across a display /
    // system sleep, so visibilitychange never fires on wake. The shared
    // wall-clock detector catches that sleep off a late-firing coarse interval
    // and runs the same resume, so a post-sleep window is not left on a dead
    // watcher under a stale tree.
    const disposeWakeGap = installWakeGapDetector(scheduleResume);
    releaseWake = () => {
      document.removeEventListener("visibilitychange", onVisibility);
      disposeWakeGap();
      if (resumeTimer) clearTimeout(resumeTimer);
      resumeTimer = null;
    };
  });

  // The wake path's teardown. The mount above is async and installs the wake
  // path only after the bootstrap, so it cannot return its cleanup; it leaves
  // it here instead, and an unmount that lands first stops the install.
  let wakeReleased = false;
  let releaseWake: (() => void) | null = null;
  onDestroy(() => {
    wakeReleased = true;
    releaseWake?.();
    releaseWake = null;
  });

  /// Context-aware spawn helpers shared by all chord entry paths (top-level
  /// chords, Hybrid Nav, and `chan:command` events from chan-desktop).
  /// Each resolves the focused surface's context via `resolveSpawnContext`
  /// so all entry points (chord / Hybrid Nav / hamburger / right-click)
  /// behave identically.
  /// `profile` is the shell the picker chose; absent uses the server's default
  /// profile. It rides this path rather than opening a tab directly so a
  /// picked shell still gets the rootUnavailable guard, the resolved spawn
  /// cwd, and the session save that every other entry point gets.
  function spawnTerminalFromContext(profile?: string): void {
    // In a tmux window a new terminal is a new tmux window, which opens in a
    // chan window of its own, since a chan window shows one tmux window as
    // its pane tree; a split makes a new pane here. Nothing exists ahead of
    // tmux.
    if (requestTmuxWindow()) return;
    if (tree.rootUnavailable) {
      setTransientStatus(
        `New terminal failed: ${tree.error ?? "workspace root does not exist"}`,
      );
      return;
    }
    const ctx = resolveSpawnContext();
    openTerminalInActivePane({ cwd: ctx.dir, profile });
    scheduleSessionSave();
  }

  /// In a tmux window a split is tmux's: the active pane's tmux pane is split
  /// and the new pane arrives through the window's layout, so the pane never
  /// exists ahead of tmux. False when the active tab is not a tmux pane.
  function requestTmuxSplit(horizontal: boolean): boolean {
    const active = activeTabInPane(activePane());
    if (active?.kind !== "terminal" || !active.tmuxPane || !active.terminalSessionId) return false;
    void api
      .tmuxRequest(active.terminalSessionId, { request: "split", pane: active.tmuxPane.pane, horizontal })
      .catch((error) => setTransientStatus(`tmux split failed: ${errorText(error)}`));
    return true;
  }

  // Focus follows the page into tmux: when the active pane changes to one
  // showing a tmux pane, tmux's active pane follows, so a split or a new
  // window opens where the user is. Sent once per change.
  let tmuxFocusSent: string | null = null;
  $effect(() => {
    const node = layout.nodes[layout.activePaneId];
    if (!node || node.kind !== "leaf") return;
    const active = activeTabInPane(node);
    if (active?.kind !== "terminal" || !active.tmuxPane || !active.terminalSessionId) return;
    const key = `${active.terminalSessionId}:${active.tmuxPane.pane}`;
    if (tmuxFocusSent === key) return;
    tmuxFocusSent = key;
    void api
      .tmuxRequest(active.terminalSessionId, { request: "focus", pane: active.tmuxPane.pane })
      .catch(() => {});
  });

  /// Send tmux requests one at a time, in the order the draft staged them, so
  /// tmux's new panes land where the draft showed them; the first refusal
  /// ends the run.
  async function sendTmuxCalls(calls: TmuxCall[]): Promise<void> {
    for (const { sessionId, request } of calls) {
      try {
        await api.tmuxRequest(sessionId, request);
      } catch (error) {
        setTransientStatus(`tmux ${request.request} failed: ${errorText(error)}`);
        return;
      }
    }
  }

  /// Ask the tmux connection this window shows for a new tmux window, which
  /// opens in a chan window of its own. False when this window shows no
  /// tmux pane, and nothing was asked. The request rides the active pane
  /// tab's session when it is one, else a pane's; a control window has no
  /// pane and asks nothing, since the launcher's card is the connection's
  /// console.
  function requestTmuxWindow(): boolean {
    const carrier = tmuxRequestCarrier();
    if (!carrier) return false;
    void api
      .tmuxRequest(carrier.terminalSessionId!, { request: "new-window" })
      .catch((error) => setTransientStatus(`tmux new window failed: ${errorText(error)}`));
    return true;
  }

  // tmux owns a tmux window's geometry: this window tells it the grid its
  // panes can show together, each pane's host folded over tmux's layout with
  // a cell per divider; tmux lays the panes out inside it and each pane
  // session learns its size from the layout, which its renderer adopts. The
  // ask follows the box around the pane tree alone, read whenever it
  // resizes: the fold moves with every divider, so a fold change inside an
  // unchanged box, as the layout tmux answers with makes, asks nothing back,
  // and a divider drag holds the ask until tmux has answered it. While the
  // box has moved since the last ask, each fold change re-arms the 150 ms
  // wait, so the hosts settle before the ask, which carries the fold as it
  // stands when the wait ends.
  const showsTmuxPanes = $derived(tmuxPaneTabs().length > 0);
  $effect(() => {
    const area = workspaceBackdrop;
    if (!area || !showsTmuxPanes) return;
    const measure = () => {
      const box = area.getBoundingClientRect();
      setTmuxPaneArea({ width: box.width, height: box.height });
    };
    const observer = new ResizeObserver(measure);
    observer.observe(area);
    measure();
    return () => {
      observer.disconnect();
      setTmuxPaneArea(null);
    };
  });
  let tmuxWindowSizeSentArea: string | null = null;
  let tmuxWindowSizePending: { key: string; timer: ReturnType<typeof setTimeout> } | null = null;
  $effect(() => {
    const area = tmuxPaneArea();
    const carrier = tmuxPaneTabs()[0];
    const pane = carrier?.tmuxPane;
    const sessionId = carrier?.terminalSessionId;
    const areaKey = area && pane ? `${pane.connection}:${Math.round(area.width)}x${Math.round(area.height)}` : null;
    const moved = areaKey !== null && areaKey !== tmuxWindowSizeSentArea && !tmuxWindowSizeHeld();
    // The fold is read only while the box has moved since the last ask, so a
    // fold change inside an unchanged box runs nothing here.
    const grid = moved ? tmuxWindowGrid() : null;
    const key = grid ? `${areaKey}@${grid.cols}x${grid.rows}` : null;
    if (tmuxWindowSizePending?.key === key) return;
    if (tmuxWindowSizePending) clearTimeout(tmuxWindowSizePending.timer);
    tmuxWindowSizePending = null;
    if (!key || !grid || !areaKey || !pane || !sessionId) return;
    const timer = setTimeout(() => {
      tmuxWindowSizePending = null;
      const fold = untrack(tmuxWindowGrid) ?? grid;
      tmuxWindowSizeSentArea = areaKey;
      void api
        .tmuxRequest(sessionId, { request: "window-size", pane: pane.pane, cols: fold.cols, rows: fold.rows })
        .catch(() => {});
    }, 150);
    tmuxWindowSizePending = { key, timer };
  });
  function spawnBrowserFromContext(): void {
    // A window whose tenant serves no filesystem has no browser surface
    // (there is no /api/fs to list); the spawn is a no-op.
    if (!windowCaps.files) return;
    const ctx = resolveSpawnContext();
    // With no context to open at, a workspace window lands on its root -- but
    // a standalone window's root is `/`, so it lands on the home directory
    // its tenant reported instead of the whole machine.
    const rootless = windowCaps.workspace ? null : (filesContext.current?.homeWire ?? null);
    const dir = ctx.dir || rootless;
    // A directory target is ENTERED, not merely highlighted. `revealAndSelect`
    // expands ancestors only, so a standalone window -- whose root is the whole
    // machine -- would render `/` with the target collapsed somewhere below it,
    // and the user would have to walk down to the directory they had just asked
    // for. Opening at `$HOME` rather than `/` is the visible half of it on a
    // standalone terminal window.
    if (dir !== null && dir !== undefined && ctx.file === undefined) {
      revealPathInBrowser(dir, {
        enter: true,
        // Keep the pane's own default rather than forcing the inspector open:
        // this is a spawn, not a reveal-this-entry gesture.
        inspectorOpen: defaultBrowserInspectorOpen(),
      });
      scheduleSessionSave();
      return;
    }
    const select = ctx.file;
    // Prime the expanded-dirs map + browserSelection so the new
    // tab's tree opens with the context path visible.
    if (select) revealAndSelect(select);
    // Always spawn a new FB tab so this chord stays consistent with the
    // other spawn chords (Cmd+T = new terminal every press). The `select` arg threads the context
    // path into the tab's `selected` field directly so `restoreFromTab`'s
    // mount wipe doesn't clobber the prime.
    openBrowserInActivePane({ select });
    scheduleSessionSave();
  }
  /// Team Work entry, the New team command's: instantiates the Lead Terminal
  /// (fresh terminal with the markdown editor armed) then opens the
  /// Spawn-agents dialog over it. The dialog owns Cancel (deletes the lead
  /// tab) and Bootstrap.
  function spawnTeamWorkFromContext(): void {
    // Team Work needs a workspace (the lead terminal arms the markdown
    // editor + drafts dir), so it is a workspace-window spawn only.
    if (!windowCaps.workspace) return;
    // One team dialog at a time. The dialog edits the lead it opened over,
    // so a second lead would take it over and leave the first with no
    // Cancel that closes it. The launcher still answers over the dialog.
    if (teamDialogState.request !== null) return;
    const ctx = resolveSpawnContext();
    const lead = createTeamWorkLeadTerminal({ cwd: ctx.dir });
    if (!lead) return;
    openTeamDialog({ leadTabId: lead.id, leadPaneId: activePane().id });
    scheduleSessionSave();
  }
  function spawnGraphFromContext(): void {
    // No graph surface without a workspace (no /api/graph route).
    if (!windowCaps.workspace) return;
    const ctx = resolveSpawnContext();
    openGraphWithContext(ctx);
  }

  const LAUNCHER_TOGGLE = "app.launcher.toggle";

  /// Whether a key is the command launcher's chord: one the user assigned to
  /// it, or the built-in one where no assigned command that can run claims
  /// the key first, the order `onWindowKey` applies. The open launcher reads
  /// it too: it takes every key ahead of that listener, and closes on this
  /// one.
  function isLauncherChord(e: KeyboardEvent): boolean {
    const assigned = resolveEventChord(e);
    const commands = allCommands();
    const assignedId = assigned ? commandIdForChord(assigned, commands) : undefined;
    if (assignedId === LAUNCHER_TOGGLE) return true;
    if (assignedId && commands.find((c) => c.id === assignedId)?.available(commandContext())) {
      return false;
    }
    return isTauriDesktop() && currentOS() === "mac"
      ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && shortcutLetter(e) === "K"
      : e.ctrlKey && !e.metaKey && e.altKey && !e.shiftKey && shortcutLetter(e) === "K";
  }

  /// An enabled button the keyboard's owner may hold under the raised
  /// covers: one in an owner's root painted over every cover.
  function ownerButtonOverCovers(target: EventTarget | null): boolean {
    return target instanceof HTMLButtonElement && !target.matches(":disabled") && mayFocus(target);
  }

  /// App-level keyboard shortcuts. Layout follows VS Code where possible.
  ///
  /// Context-aware spawn chord (resolves focused surface context):
  ///   Cmd+T          -> Terminal (macOS desktop; Ctrl+Shift+T elsewhere)
  ///   File Browser, Graph and Team Work have no chord: their commands run
  ///   from the launcher and the pane menu's Apps rows. On chan-desktop the
  ///   menubar owns Cmd+P (View > Computers).
  ///   Mod+. t/f/g/b/n/e -> stage a terminal, file browser, graph,
  ///   dashboard, draft or Excalidraw via Hybrid Nav
  ///
  /// Other app chords:
  ///   Cmd/Ctrl+,             -> Settings
  ///   Cmd+Shift+S            -> Search on macOS
  ///   Ctrl+Alt+S             -> Search on Linux / Windows
  ///   Alt+Shift+[ / ]        -> previous / next tab  (web fallback)
  ///   Ctrl+Alt+1..9          -> jump to tab N        (web fallback)
  ///   Ctrl+Alt+/             -> split pane right     (web fallback)
  ///   Ctrl+Alt+?             -> split pane bottom    (web fallback)
  ///
  /// Mac note: bare-Alt chords are off-limits for letters/digits because
  /// Option is a dead-key for special characters (Alt+G prints `c`, etc.).
  /// All letter/digit chords use Cmd/Ctrl-based combos or Ctrl+Alt.
  /// Alt+Shift+[/] is kept only because an Option glyph resolves through
  /// its physical position and preventDefault suppresses the typed glyph
  /// before it reaches the editor.
  ///
  /// Browser-reserved chord notes:
  ///   Cmd+P (browser print) -> preventDefault wins in Chrome/Safari/Firefox.
  ///   Cmd+W / Cmd+N / Cmd+Shift+[/] / Cmd+1..9 are OS-level reserved in
  ///   browsers; native binds the VS Code-shaped chords directly.
  function onWindowKey(e: KeyboardEvent): void {
    const meta = e.metaKey || e.ctrlKey;
    // Cancel app keys behind a cover. Preserve text insertion and native
    // Enter/Space activation on the raised cover's own controls, and native
    // activation on the buttons of an owner that paints over every raised
    // cover and so holds the keyboard over it (the close prompt); cancelling
    // a button's keydown also cancels the browser's synthesized click.
    if (appInputBlocked()) {
      // Let cmd+` through to the native window cycler: the overlay must not trap
      // the macOS window-switch chord, so the user can leave a disconnected
      // window for another (mac-relevant only; a harmless no-op elsewhere).
      if (e.code === "Backquote") return;
      // chan-desktop's macOS menubar acts on the window or the app for these
      // (Computers, New Window, Hide, Minimize, Quit), and WKWebView
      // hands the menubar only a key the page did not cancel. Keep the
      // default so the Computers launcher opens over a reconnecting window;
      // stop the key here so nothing in the app acts on it.
      if (isMenubarWindowChord(e, isTauriDesktop() && currentOS() === "mac")) {
        e.stopPropagation();
        return;
      }
      if (!e.ctrlKey && !e.metaKey && !e.altKey && (
        coverOwnsTextEntry(e.target) ||
        ((e.key === "Enter" || e.key === " ") && (coverOwnsButton(e.target) || ownerButtonOverCovers(e.target)))
      )) return;
      e.preventDefault();
      e.stopPropagation();
      return;
    }
    // A dialog answers its own keys and stops them inside its panel, so
    // whatever arrives here is not the dialog's to act on, and nothing under
    // it may: no app chord fires and Hybrid Nav neither starts nor takes the
    // key, so a staged draft waits for the dialog to close. The default is
    // left alone, so the dialog's fields keep their typing and editing chords
    // and its buttons their native activation. Cmd+` passes untouched to the
    // window cycler, as it does behind a cover.
    if (modalDialogOpen()) {
      if (e.code !== "Backquote") e.stopPropagation();
      return;
    }
    if (paneMode.active) {
      e.preventDefault();
      e.stopPropagation();
      handlePaneModeKey(e);
      return;
    }
    // A user-assigned override chord fires its command ahead of the
    // built-in chords below. Only overrides match here (commandIdForChord
    // skips a chord equal to the command's own built-in, so the default
    // branch and this path never double-fire), and cmd.available re-applies
    // the same window-mode + surface gate the launcher shows. The chord is
    // the one the keystroke resolves to, the same winner the terminal escape
    // registry reads. The command is told a chord ran it, for the one whose
    // chord does less than its row.
    {
      const overrideChord = resolveEventChord(e);
      const commands = allCommands();
      const overrideId = overrideChord
        ? commandIdForChord(overrideChord, commands)
        : undefined;
      if (overrideId && overrideId !== LAUNCHER_TOGGLE) {
        const cmd = commands.find((c) => c.id === overrideId);
        if (cmd && cmd.available(commandContext())) {
          e.preventDefault();
          cmd.run(undefined, "chord");
          return;
        }
      }
    }
    if (isLauncherChord(e)) {
      e.preventDefault();
      toggleCommandLauncher();
      return;
    }
    // The key and Shift the matcher resolved: the layout's symbol, with a
    // Shift that only typed a punctuation symbol consumed when the unshifted
    // chord is the claimed one. The punctuation branches below read these
    // rather than `e.code` / `e.shiftKey`, so they and the terminal escape
    // registry agree on every layout.
    const pressed = resolvedEventKey(e);
    const pressedKey = pressed?.key;
    const pressedShift = pressed?.shiftKey ?? e.shiftKey;
    const os = currentOS();
    const settingsChord =
      os === "mac"
        ? e.metaKey &&
          !e.ctrlKey &&
          !e.altKey &&
          !pressedShift &&
          pressedKey === ","
        : e.ctrlKey &&
          !e.metaKey &&
          !e.altKey &&
          !pressedShift &&
          pressedKey === ",";
    if (settingsChord && !builtInChordSuperseded("app.settings.open")) {
      e.preventDefault();
      openSettings();
      return;
    }
    const searchChord =
      os === "mac"
        ? e.metaKey && !e.ctrlKey && !e.altKey && e.shiftKey && shortcutLetter(e) === "S"
        : e.ctrlKey && !e.metaKey && e.altKey && !e.shiftKey && shortcutLetter(e) === "S";
    if (searchChord && !builtInChordSuperseded("app.search.toggle")) {
      // Swallow the chord either way (the browser's Save dialog must not
      // open), but route the toggle through runCommand: its window-mode gate
      // drops it in terminal-only/control windows, where the slim tenant
      // serves no search routes and the overlay would 404.
      e.preventDefault();
      runCommand("app.search.toggle", {});
      return;
    }
    // Cmd+. enters Hybrid Nav. Cmd+, / Ctrl+, opens Settings above so the
    // pane flip stays on its explicit command or user-assigned chord.
    // Cmd+. is not browser-reserved on macOS (Safari + Chrome both let JS
    // intercept it), so the same chord works on the web SPA and desktop shell.
    if (meta && !pressedShift && !e.altKey && pressedKey === ".") {
      e.preventDefault();
      enterPaneMode();
      return;
    }
    if (
      e.ctrlKey &&
      !e.metaKey &&
      !e.altKey &&
      !pressedShift &&
      pressedKey === "`" &&
      !builtInChordSuperseded("app.pane.flip")
    ) {
      e.preventDefault();
      if (!keyboardOwnedAbovePanes()) flipHybrid(layout.activePaneId);
      return;
    }
    // Escape: pop just the topmost overlay so a stack of open
    // surfaces unwinds one at a time. An Escape a handler nearer the focus
    // already took (a menu, a viewer, a dialog closing itself) is that
    // handler's. Only Escape defers to a prevented default; the chords
    // above act whatever a nearer handler did with theirs.
    if (e.key === "Escape" && !e.defaultPrevented && !meta && !e.altKey && !e.shiftKey) {
      const top = topOverlay();
      if (top) {
        e.preventDefault();
        closeOverlay(top);
      return;
    }
  }

  function handlePaneModeKey(e: KeyboardEvent): void {
    if (paneMode.stale) {
      if (e.key === "Escape") {
        cancelPaneMode();
        paneModeHelpVisible = false;
      } else if (e.key === "h" || e.key === "H") {
        paneModeHelpVisible = !paneModeHelpVisible;
      }
      return;
    }
    switch (e.key) {
      case "Enter": {
        // Prime browserSelection before commit when a browser spawn is staged
        // so the new tab's tree opens with the context path visible.
        // Peek the intent before commitPaneMode clears it.
        // revealAndSelect is a no-op for empty paths.
        const intent = paneMode.spawnIntent;
        if (intent && intent.kind === "browser") {
          if (intent.ctx.file) revealAndSelect(intent.ctx.file);
          else if (intent.ctx.dir) revealAndSelect(intent.ctx.dir);
        }
        const stagedEditors = paneMode.stagedDraftEditors.slice();
        // In a tmux window the draft previews what tmux is asked for here;
        // tmux's next layout shows the result.
        const tmuxCalls =
          paneMode.tmux && paneMode.draft ? tmuxPaneModeRequests(paneMode.draft, paneMode.tmux, tmuxLayout()) : [];
        commitPaneMode();
        // A draft the commit refuses as stale stays up with what it staged,
        // and nothing staged is made of it: only Escape ends the mode then.
        if (paneMode.active) return;
        scheduleSessionSave();
        paneModeHelpVisible = false;
        materializeStagedDraftEditors(stagedEditors);
        void sendTmuxCalls(tmuxCalls);
        return;
      }
      case "Escape":
        // Discard staged additions. T / F / G / B additions live inside the
        // draft layout and disappear automatically when commitPaneMode does
        // not run. Esc bails before materializeStagedDraftEditors fires,
        // so no orphan drafts are created.
        cancelPaneMode();
        paneModeHelpVisible = false;
        return;
      case "Tab":
        if (paneMode.draft) flipHybrid(paneMode.draft.activePaneId);
        return;
      // Arrows navigate (move focus); WASD moves tiles (swap).
      // Intentionally asymmetric: arrow = focus, letter = move.
      case "ArrowUp":
        paneModeMoveFocus("up");
        return;
      case "ArrowLeft":
        paneModeMoveFocus("left");
        return;
      case "ArrowDown":
        paneModeMoveFocus("down");
        return;
      case "ArrowRight":
        paneModeMoveFocus("right");
        return;
      case "w":
      case "W":
        paneModeSwap("up");
        return;
      case "a":
      case "A":
        paneModeSwap("left");
        return;
      // `s` / `S` are in the WASD swap-tile group.
      case "s":
      case "S":
        paneModeSwap("down");
        return;
      case "d":
      case "D":
        paneModeSwap("right");
        return;
      case "[":
        paneModeResize("row", false);
        return;
      case "]":
        paneModeResize("row", true);
        return;
      case "-":
        paneModeResize("column", false);
        return;
      case "=":
        paneModeResize("column", true);
        return;
      case "0":
        paneModeEqualize();
        return;
      // Hybrid Nav `t` STAGES a new terminal into the draft layout instead of
      // committing immediately. Multiple presses stack; Enter materializes,
      // Esc discards.
      case "t":
      case "T":
        paneModeOpenTerminal(resolveSpawnContext());
        return;
      case "f":
      case "F":
        if (!windowCaps.files) return;
        paneModeOpenBrowser(resolveSpawnContext());
        return;
      case "g":
      case "G":
        if (!windowCaps.workspace) return;
        paneModeOpenGraph(resolveSpawnContext());
        return;
      // The launcher's rule for New dashboard, so `b` stages one in every
      // window the command opens one in, a window with no workspace included,
      // and in no control terminal or tmux window.
      case "b":
      case "B":
        if (!dashboardOpenAllowed(ui)) return;
        paneModeOpenDashboard();
        return;
      case "n":
      case "N":
        if (!windowCaps.drafts) return;
        paneModeStageDraftEditor();
        return;
      case "e":
      case "E":
        if (!windowCaps.drafts) return;
        paneModeStageDiagramEditor();
        return;
      // `h` toggles the Hybrid Nav help cheatsheet without committing the draft;
      // the user is still shaping their layout.
      case "h":
      case "H":
        paneModeHelpVisible = !paneModeHelpVisible;
        return;
      // `<` / `>` toggle the docked file browsers. Arrow direction is
      // intentionally opposite to the dock side:
      //   `<` (less-than) -> right dock toggle
      //   `>` (greater-than) -> left dock toggle
      // Same commit-then-act semantics as the other exit keys: a commit
      // that refuses a stale draft toggles nothing.
      case "<":
        // Docked file browsers: they need a filesystem to list.
        if (!windowCaps.files) return;
        commitPaneMode();
        if (paneMode.active) return;
        scheduleSessionSave();
        toggleBrowserSidePane("right");
        return;
      case ">":
        if (!windowCaps.files) return;
        commitPaneMode();
        if (paneMode.active) return;
        scheduleSessionSave();
        toggleBrowserSidePane("left");
        return;
      // Split right (`/`) and split bottom (`?` = Shift+/) mirror the
      // top-level Cmd+/ / Cmd+Shift+/ chords. New pane lands as the focus
      // so subsequent transaction edits target it. `?` avoids 1Password's
      // global Cmd+\ hotkey.
      case "/":
        paneModeSplit("row");
        return;
      case "?":
        paneModeSplit("column");
        return;
    }
  }
    // New terminal (registry app.terminal.toggle). On the web the chord is
    // the literal Ctrl+Shift+T on every OS; the desktop uses Cmd+T (mac) /
    // Ctrl+Shift+T (off-mac) through KEY_BRIDGE_JS -> the app.terminal.toggle
    // command. On a browser Ctrl+Shift+T is the reopen-tab chord, so we
    // preventDefault and browser clients rebind if the browser wins.
    if (e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && shortcutLetter(e) === "T") {
      e.preventDefault();
      spawnTerminalFromContext();
      return;
    }
    // `terminal.richPrompt` toggles the Rich Prompt bubble, PER-TERMINAL, on
    // the focused pane's active terminal only. No-op when the focused tab is
    // not a terminal. Cmd+Shift+P on macOS; Ctrl+Alt+P off macOS on both the
    // desktop webview and the browser (the Win/Super key is ruled out, and
    // Ctrl+Shift+P is the desktop's View > Computers). Keep in sync with
    // osChord's RICH_PROMPT_ID branch. Also on the terminal right-click row and
    // the launcher entry.
    if (shortcutLetter(e) === "P") {
      const richPromptChord =
        currentOS() === "mac"
          ? e.metaKey && !e.ctrlKey && !e.altKey && e.shiftKey
          : e.ctrlKey && !e.metaKey && e.altKey && !e.shiftKey;
      if (richPromptChord) {
        e.preventDefault();
        // Rich Prompt needs a drafts store behind it.
        if (!windowCaps.drafts) return;
        const term = activeTerminalTab();
        if (term) toggleRichPromptForTab(term.id);
        return;
      }
    }
    // `app.terminal.broadcastToggle` flips broadcast select-all for the
    // focused pane's active terminal group. Cmd+Shift+I on the macOS
    // desktop only (the registry mints no off-mac or web default; those
    // surfaces bind through user overrides, which fire in the override
    // path above). Keep in sync with osChord's BROADCAST_TOGGLE_ID branch.
    if (shortcutLetter(e) === "I" && isTauriDesktop() && currentOS() === "mac") {
      const broadcastChord =
        e.metaKey &&
        !e.ctrlKey &&
        !e.altKey &&
        e.shiftKey &&
        !builtInChordSuperseded("app.terminal.broadcastToggle");
      if (broadcastChord) {
        e.preventDefault();
        toggleActiveTerminalBroadcastSelectAll();
        return;
      }
    }
    // Pane nav on the web and on the Linux / Windows desktop: Cmd+[/] is
    // browser back/forward and Ctrl+[/] is ESC / GS to a focused shell, so
    // both take Alt+[/] (osChord names it, so a focused terminal lets it
    // out). The macOS desktop's Cmd+[/] goes through KEY_BRIDGE_JS with
    // stopImmediatePropagation before this handler runs. The resolved
    // key reads an Option-mangled glyph through its physical position;
    // unshifted keeps Alt+Shift+[/] (tab nav) separate.
    if (e.altKey && !pressedShift && !meta && pressedKey === "[") {
      e.preventDefault();
      selectPrevPane();
      return;
    }
    if (e.altKey && !pressedShift && !meta && pressedKey === "]") {
      e.preventDefault();
      selectNextPane();
      return;
    }
    // Cmd+W is the macOS close-tab primary (registry app.tab.close). The
    // control terminal takes the same path as every other window kind:
    // app.tab.close reaches confirmCloseTabs, which prompts when the
    // connect script's PTY is live, and the terminal-only $effect closes
    // the window once the last tab is gone. Off-mac Ctrl+W is not
    // claimed here (off-mac tab close is Ctrl+Shift+W via the desktop
    // bridge; Ctrl+D is the alternate; the browser owns Ctrl+W), so it
    // falls through.
    if (meta && !e.altKey && !e.shiftKey && shortcutLetter(e) === "W") {
      if (e.metaKey) {
        e.preventDefault();
        e.stopPropagation();
        runCommand("app.tab.close", {});
        return;
      }
    }
    if (e.altKey && pressedShift && !meta) {
      // The resolved key falls back to the physical position when Option
      // mangles e.key into a glyph on a Mac, and reads `{` / `}` as
      // Shift+[ / ] elsewhere. preventDefault suppresses the typed
      // character before it reaches the focused editor.
      if (pressedKey === "[") {
        e.preventDefault();
        selectPrevTabInActivePane();
        return;
      }
      if (pressedKey === "]") {
        e.preventDefault();
        selectNextTabInActivePane();
        return;
      }
    }
    // Ctrl+Alt+1..9 jump-to-tab. e.code === "Digit<N>" so the
    // comparison survives modifiers changing e.key to a glyph on
    // non-US layouts AND Option mangling it on Mac. metaKey
    // excluded so this is distinct from Cmd+1..9 (which the
    // browser owns for tab switching). A refused keystroke (AltGr
    // typing a character, which Windows reports as Ctrl+Alt) resolves
    // to no key and never jumps.
    if (pressed && e.ctrlKey && e.altKey && !e.shiftKey && !e.metaKey) {
      const m = e.code.match(/^Digit([1-9])$/);
      if (m) {
        e.preventDefault();
        selectTabAtIndexInActivePane(Number(m[1]) - 1);
        return;
      }
    }
    // Split on the web and on the Linux / Windows desktop. Ctrl+/ is claimed
    // by the terminal (US to a shell) and editor comment-toggle, so this uses
    // the Ctrl+Alt fallback family (osChord names it, so a focused terminal
    // lets it out) and routes through the command guards. The macOS
    // desktop's Cmd+/ goes through KEY_BRIDGE_JS.
    if (e.ctrlKey && e.altKey && !e.metaKey && pressedKey === "/") {
      e.preventDefault();
      runCommand(pressedShift ? "app.pane.splitDown" : "app.pane.splitRight", {});
      return;
    }
    // Window reload. macOS: Cmd+R. Linux/Windows: Ctrl+Shift+R, so plain
    // Ctrl+R falls through to a focused terminal's shell (reverse-search) -
    // one `Mod+R` binding would claim Ctrl+R here and take reverse-search
    // from the shell. Branch per-OS (the desktop bridge and
    // shouldEscapeTerminal apply the same Cmd-vs-Ctrl+Shift rule).
    // preventDefault suppresses the browser default (soft reload via
    // reloadWindow / the desktop IPC).
    const reloadChord =
      currentOS() === "mac"
        ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && shortcutLetter(e) === "R"
        : e.ctrlKey && e.shiftKey && !e.metaKey && !e.altKey && shortcutLetter(e) === "R";
    if (reloadChord) {
      e.preventDefault();
      void reloadWindow();
      return;
    }
    // Hide window (registry app.window.hide = native Mod+Shift+H): the
    // close-confirm overlay's Hide answer without the prompt -- bury this
    // window via the desktop IPC (sessions stay warm, the record persists
    // hidden and reopens from the launcher). Desktop-only: the IPC is an
    // explicit no-op in a plain browser, so no web chord is claimed.
    // Cmd+Shift+H on macOS, Ctrl+Shift+H on Linux / Windows.
    if (shortcutLetter(e) === "H" && isTauriDesktop()) {
      const hideChord =
        (currentOS() === "mac"
          ? e.metaKey && !e.ctrlKey && !e.altKey && e.shiftKey
          : e.ctrlKey && !e.metaKey && !e.altKey && e.shiftKey) &&
        !builtInChordSuperseded("app.window.hide");
      if (hideChord) {
        e.preventDefault();
        flushAndHideWindow();
        return;
      }
    }
    // Mod+E (Obsidian-style "Show Source Code") flips the active file tab
    // between source and rendered views. No-op when no file tab is active.
    // Split per-OS so Ctrl+E reaches it off macOS (registry
    // app.editor.toggleMode = Mod+E).
    const toggleModeChord =
      currentOS() === "mac"
        ? e.metaKey && !e.ctrlKey && !e.altKey && !e.shiftKey && shortcutLetter(e) === "E"
        : e.ctrlKey && !e.metaKey && !e.altKey && !e.shiftKey && shortcutLetter(e) === "E";
    if (toggleModeChord) {
      e.preventDefault();
      toggleActiveFileTabMode();
      return;
    }
    // No `KeyI` branch here: the editor claims Cmd+I for italic
    // (Wysiwyg.svelte's CM6 keymap); outside the editor Cmd+I is inert.
    // Dashboard is reachable from the launcher and the pane hamburger.
  }

  async function createDraftAndOpen(): Promise<void> {
    try {
      const { path } = await api.createDraft();
      await noteDraftCreated(path);
      await openInActivePane(path, {
        initialSelection: NEW_DRAFT_TITLE_SELECTION,
      });
    } catch (err) {
      console.warn("[chan] createDraft failed", err);
      setTransientStatus(
        reportUncertainOutcome("New draft", err, refreshDrafts) ??
          `New draft failed: ${(err as Error).message}`,
      );
    }
  }

  /// Materialize every staged editor independently after the layout commits.
  /// `allSettled` consumes every result, so one failed request cannot cancel a
  /// sibling or roll back a file that was already created.
  function materializeStagedDraftEditors(
    queue: readonly PaneModeStagedDraftEditor[],
  ): void {
    const creations = queue.map(async (entry) => {
      try {
        const { path } =
          entry.kind === "diagram"
            ? await api.createDiagram()
            : await api.createDraft();
        try {
          await noteDraftCreated(path);
        } catch (err) {
          console.warn("[chan] staged editor workspace refresh failed", err);
        }
        const recorded = resolveTabDestination({
          paneId: entry.paneId,
          side: entry.side,
        });
        const destination = recorded ?? resolveTabDestination();
        if (!destination) throw new Error("no pane available for created file");
        await openInPane(destination.paneId, path, {
          side: destination.side,
          ...(entry.kind === "draft"
            ? { initialSelection: NEW_DRAFT_TITLE_SELECTION }
            : {}),
        });
        if (!recorded) {
          setTransientStatus("Target pane disappeared; opened here.");
        }
      } catch (err) {
        console.warn("[chan] paneMode stagedDraftEditor failed", err);
        const kind = entry.kind === "diagram" ? "diagram" : "draft";
        setTransientStatus(
          reportUncertainOutcome(`New ${kind}`, err, refreshDrafts) ??
            `New ${kind} failed: ${(err as Error).message}`,
        );
        throw err;
      }
    });
    void Promise.allSettled(creations);
  }
  function leafPaneCount(): number {
    return Object.values(layout.nodes).filter((node) => node.kind === "leaf").length;
  }
  function closeTabsInActivePane(): void {
    const paneId = layout.activePaneId;
    void closeTabsInPane(paneId).then((closed) => {
      if (closed) scheduleSessionSave();
    });
  }
  let lastPaneCloseInFlight = 0;
  let lastPaneCloseStartedWindow = false;
  let nativeWindowWasOccupied = $state(false);
  // Memoize occupancy so empty-to-empty pane splits or merges after Cancel
  // keep the derived boolean unchanged and do not re-trigger auto-empty close.
  const windowHasTabs = $derived(hasAnyTab());
  function shouldCloseEmptiedStandaloneDesktopWindow(): boolean {
    return (
      (!windowCaps.workspace || usesNativeWindowClose()) &&
      (usesNativeWindowClose() ? nativeWindowWasOccupied : ui.terminalArmed) &&
      !windowHasTabs &&
      !wasWindowEmptiedByRemoteApply() &&
      isTauriDesktop()
    );
  }
  async function killActivePaneAsync(opts?: { force?: boolean }): Promise<void> {
    const paneId = layout.activePaneId;
    const wasOnlyPane = leafPaneCount() <= 1;
    let refused = false;
    if (wasOnlyPane) lastPaneCloseInFlight += 1;
    try {
      if (wasOnlyPane && isTauriDesktop()) {
        if (isManagedNativeCloseSurface() && await supportsNativeWindowClose()) {
          const occupancy = nativeCloseOccupancy();
          if (!(await confirmPaneClose(paneId, opts))) {
            refused = true;
            return;
          }
          if (nativeCloseOccupancy() !== occupancy) {
            refused = true;
            setTransientStatus("Window changed; close it again to confirm.");
            return;
          }
          if (await requestNativeWindowClose()) {
            refused = true;
            return;
          }
        }
        const refusal = await closeWindowRefusal();
        if (refusal) {
          refused = true;
          setTransientStatus(refusal);
          return;
        }
      }
      const closed = await closePane(paneId, opts);
      if (!closed) return;
      if (wasOnlyPane && leafPaneCount() <= 1 && !hasAnyTab()) {
        lastPaneCloseStartedWindow = true;
        await closeWindowFromLastPane({
          movedOut: consumeLastMovedOutSession(),
          discard: discardWindowSession,
        });
        return;
      }
      scheduleSessionSave();
    } finally {
      if (wasOnlyPane) {
        lastPaneCloseInFlight -= 1;
        if (lastPaneCloseInFlight === 0) {
          const started = lastPaneCloseStartedWindow;
          lastPaneCloseStartedWindow = false;
          // The empty-window effect skips transitions while any last-pane
          // close is in flight so it cannot double-close alongside an
          // explicit close. Re-check once the last one ends in case
          // the window emptied under a cancelled prompt without starting a
          // close. A native refusal must leave the window open.
          if (!started && !refused && shouldCloseEmptiedStandaloneDesktopWindow()) {
            void closeEmptiedWindow({ movedOut: peekLastMovedOutSession() });
          }
        }
      }
    }
  }
  function killActivePane(opts?: { force?: boolean }): void {
    void killActivePaneAsync(opts);
  }
  async function closeEmptyPaneWindow(): Promise<void> {
    // The empty-window effect must not discard while that answer is pending.
    lastPaneCloseInFlight += 1;
    try {
      const moved = peekLastMovedOutSession();
      if (isManagedNativeCloseSurface() && await requestNativeWindowClose({ moved: moved ? { session: moved.session ?? null } : null })) return;
      const refusal = await closeWindowRefusal();
      if (refusal) {
        setTransientStatus(refusal);
        return;
      }
      if (hasAnyTab() || leafPaneCount() !== 1) return;
      lastPaneCloseStartedWindow = true;
      await closeEmptiedWindow({ movedOut: consumeLastMovedOutSession() });
    } finally {
      lastPaneCloseInFlight -= 1;
      if (lastPaneCloseInFlight === 0) lastPaneCloseStartedWindow = false;
    }
  }
  function closeActiveEmptyPane(): boolean {
    const p = activePane();
    if (paneTabs(p).length !== 0) return false;
    if (allPaneTabs(p).length !== 0) {
      requestPaneSideToggleFlash(p.id);
      flipHybrid(p.id);
      return true;
    }
    // The last empty pane triggers window close on desktop, returning focus
    // to the workspace launcher. Web stays a no-op (Cmd+W falls through to
    // the browser). The launcher's CloseRequested hides rather than destroys,
    // so re-showing is instant.
    if (leafPaneCount() <= 1) {
      if (isTauriDesktop()) {
        // A user-initiated close of an empty window (Cmd+W / ^W / ^D) is an
        // intentional DISCARD: once the native guard allows it, delete its blob
        // before asking the host to close, so it leaves `cs window list`. Suppress
        // the reap if the window emptied via a terminal move-out (the moved PTY
        // must survive in the target window). (Restored-empty windows survive a
        // RESTART via the persisted record + the native-close bury, not by
        // blocking this explicit close.)
        void closeEmptyPaneWindow();
        return true;
      }
      return false;
    }
    killActivePane({ force: true });
    return true;
  }
  // Only a previously occupied window can auto-close. New routed windows
  // wait for their first content, and a peer apply cannot discard its row.
  // Modern native workspace and standalone windows ask before cleanup;
  // older standalone hosts keep their terminalArmed close behavior.
  $effect(() => {
    const occupied = windowHasTabs;
    if (occupied) {
      clearRemoteApplyEmptyWindow();
      nativeWindowWasOccupied = true;
    }
    if (windowCaps.workspace || ui.terminalArmed) return;
    if (occupied) ui.terminalArmed = true;
  });

  $effect(() => {
    // Evaluate before checking the in-flight guard so Svelte keeps tracking
    // tabs while a last-pane confirmation is pending.
    const shouldClose = shouldCloseEmptiedStandaloneDesktopWindow();
    if (lastPaneCloseInFlight > 0 || !shouldClose) return;
    // Last terminal closed (^W / ^D / Cmd+W): the window is empty, which is a
    // discard -- delete its blob before the host destroys the window so it
    // leaves nothing in `cs window list`. But if the window emptied because its
    // terminal MOVED to another window, suppress the reap: the moved PTY lives
    // on (re-bound to the target), and the source's synchronous DELETE could
    // otherwise beat the target's re-attach and kill it.
    untrack(() => { void closeEmptiedWindow({ movedOut: peekLastMovedOutSession() }); });
  });
  onMount(() => {
    const exited = (): void => { void requestNativeWindowClose({ terminalExit: true }); };
    window.addEventListener("chan:terminal-exit", exited);
    return () => window.removeEventListener("chan:terminal-exit", exited);
  });
  onMount(() => document.addEventListener("keydown", onWindowKey));
  // SPA-global file-drop guard: an OS file dropped outside an
  // intentional zone must never navigate the webview away from the
  // SPA (see state/fileDropGuard.ts). Installed for the App's whole
  // lifetime; in-page drags are untouched (Files-type gate).
  onMount(() => installFileDropGuard());
  onDestroy(() => document.removeEventListener("keydown", onWindowKey));

  /// Ctrl+D: close the focused non-terminal tab. Terminal tabs forward
  /// Ctrl+D to the shell as EOF; this handler stays out of that path.
  /// The listener fires at CAPTURE phase to pre-empt CodeMirror's
  /// `selectNextOccurrence` binding; bubble phase loses the race and
  /// leaves a stale multi-selection on every close.
  function onCtrlDCapture(e: KeyboardEvent): void {
    if (!e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    if (builtInChordSuperseded("app.tab.close")) return;
    // Match the layout-resolved letter, not the key's position, so this is
    // the D the user typed on whatever layout is active, and Caps Lock does
    // not change it. Shifted and Cmd-modified variants are already excluded
    // above.
    if (shortcutLetter(e) !== "D") return;
    // A full-window cover is up: swallow Ctrl+D entirely (capture phase, so
    // the terminal or editor behind the cover never sees it) rather than
    // closing a tab the user cannot act on or even see.
    if (appInputBlocked()) {
      e.preventDefault();
      e.stopPropagation();
      return;
    }
    // An overlay, an app-root dialog and the Hybrid Nav dispatcher own
    // their own keyboard contexts; never close a tab from under them.
    if (keyboardOwnedAbovePanes()) return;
    if (paneMode.active) return;
    const p = activePane();
    const active = activeTabInPane(p);
    if (!active) {
      if (closeActiveEmptyPane()) {
        e.preventDefault();
        e.stopPropagation();
      }
      return;
    }
    // Terminal: leave the event alone so the terminal sends Ctrl+D
    // (EOF) to the shell. The shell exit collapses the tab through
    // the existing terminal-session lifecycle.
    if (active.kind === "terminal") return;
    // Excalidraw canvas: leave Ctrl+D for the board (its duplicate
    // chord off macOS). Only in canvas mode; source mode of the same
    // file closes the tab like any other editor.
    if (active.kind === "file" && active.mode === "canvas") return;
    // Files / Graph / Doc tabs: pre-empt the default handler and
    // close the tab. stopPropagation prevents CodeMirror's
    // selectNextOccurrence from firing on the same keystroke.
    e.preventDefault();
    e.stopPropagation();
    void closeTab(p.id, active.id);
  }
  onMount(() => document.addEventListener("keydown", onCtrlDCapture, true));
  onDestroy(() => document.removeEventListener("keydown", onCtrlDCapture, true));

  /// Host-driven command bridge. Native wrappers dispatch a `chan:command`
  /// window event to trigger actions by stable string id without depending
  /// on any in-app key chord. Unknown ids are a no-op so hosts can ship
  /// ahead of chan adding the command.
  /// The one command a full-window cover or a modal dialog must not swallow.
  /// The host has already prevented an OS close and is asking the SPA what to
  /// do about it; dropping it leaves the desktop holding a close nothing
  /// answers. Its own arm below is cover-aware: the reconnect overlay closes
  /// straight away and everything else, the screen lock included, raises the
  /// prompt.
  const COVER_EXEMPT_COMMANDS = new Set(["app.window.confirmClose"]);

  function runCommand(name: string, detail: Record<string, unknown>): void {
    const commandName = name === "app.settings.toggle" ? "app.pane.flip" : name;
    // A cover or a modal dialog blocks host commands the way it blocks chords.
    // chan-desktop's key bridge turns its chords (Cmd+W, Cmd+/, Cmd+1 to
    // Cmd+9) into `chan:command` events before the page sees the key, and
    // every native menu row arrives the same way, so this one gate covers the
    // bridge and the menu; Tauri's predefined items act on the window or the
    // OS and never come through here.
    if ((appInputBlocked() || modalDialogOpen()) && !COVER_EXEMPT_COMMANDS.has(commandName)) return;
    // Terminal-only and control windows drop the commands they can't run;
    // windowMode.ts is the single gate the command launcher's availability
    // reads too, so a hidden launcher row and a dropped dispatch never
    // disagree.
    if (
      !windowModeAllowsCommand(commandName, {
        terminalOnly: ui.terminalOnly,
        terminalControl: ui.terminalControl,
      })
    )
      return;
    // Every window that is more than terminals gates on the catalog's
    // requirement table instead of the terminal allow-list: ids beyond its
    // capabilities (and ids the catalog does not classify) drop before the
    // dispatch switch, the same filter the launcher's visibility applies.
    if (!ui.terminalOnly && !dispatchAllowsCommand(commandName, windowCaps))
      return;
    switch (commandName) {
      case "app.settings.open":
        openSettings();
        return;
      case "app.window.reload":
        void reloadWindow();
        return;
      case "app.pane.mode":
        enterPaneMode();
        return;
      case "app.pane.flip":
        if (keyboardOwnedAbovePanes()) return;
        flipHybrid(layout.activePaneId);
        return;
      // chan-desktop's KEY_BRIDGE_JS fires app.terminal.toggle on native
      // Cmd+T; the other spawn ids arrive from Hybrid Nav and the hamburger.
      // Same context-aware helpers as the web chords so every entry point
      // behaves identically.
      case "app.files.toggle":
        spawnBrowserFromContext();
        return;
      case "app.search.toggle":
        searchPanel.open = !searchPanel.open;
        return;
      case "app.launcher.toggle":
        toggleCommandLauncher();
        return;
      case "app.graph.toggle":
        spawnGraphFromContext();
        return;
      case "app.terminal.toggle":
        spawnTerminalFromContext(
          typeof detail.profile === "string" ? detail.profile : undefined,
        );
        return;
      case "app.terminal.teamWork":
        spawnTeamWorkFromContext();
        return;
      case "app.terminal.broadcastToggle":
        toggleActiveTerminalBroadcastSelectAll();
        return;
      case "terminal.richPrompt": {
        const term = activeTerminalTab();
        if (term) toggleRichPromptForTab(term.id);
        return;
      }
      // Route through createDraftAndOpen so the command launcher, pane
      // hamburger Apps row, Cmd+N chord, and desktop native menu all
      // converge on a single handler.
      case "app.draft.new":
        void createDraftAndOpen();
        return;
      // Chordless Apps spawns: the launcher catalog run()s these actions
      // directly, and the pane hamburger's Apps rows (plus any host
      // bridge) reach the same handlers through this dispatch.
      case "app.diagram.new":
        void createDiagramAndOpen();
        return;
      case "app.slides.new":
        void createSlidesAndOpen();
        return;
      // Lock screen now has no built-in chord: plain Cmd+L stays with the
      // browser's location bar. The launcher row and a chord the user
      // assigns in Settings both dispatch here.
      case "app.screensaver.lock":
        lockNow();
        return;
      // A control terminal or a pane showing tmux has no tab strip to
      // switch back from a Dashboard, so opening one is refused.
      case "app.dashboard.open":
        if (!openDashboardInActivePane()) setTransientStatus("no dashboard in a tmux pane");
        return;
      // Obsidian-style Mod+E "Show Source Code" toggle. Flips the active
      // file tab's mode between source and rendered surface. No-op when
      // no file tab is active.
      case "app.editor.toggleMode":
        toggleActiveFileTabMode();
        return;
      case "app.pane.next":
        selectNextPane();
        return;
      case "app.pane.prev":
        selectPrevPane();
        return;
      case "app.pane.closeTabs":
        closeTabsInActivePane();
        return;
      case "app.pane.kill":
        killActivePane();
        return;
      // Top-level split chords (desktop Cmd+/ right, Cmd+Shift+/ bottom via
      // KEY_BRIDGE_JS). row = split right, column = split bottom, matching
      // the Hybrid Nav `/` and `?` keybinds.
      case "app.pane.splitRight":
        if (!requestTmuxSplit(true)) splitActive("row");
        return;
      case "app.pane.splitDown":
        if (!requestTmuxSplit(false)) splitActive("column");
        return;
      case "app.tab.next":
        selectNextTabInActivePane();
        return;
      case "app.tab.prev":
        selectPrevTabInActivePane();
        return;
      case "app.tab.jump": {
        const i = Number(detail?.index);
        if (Number.isInteger(i) && i >= 0) selectTabAtIndexInActivePane(i);
        return;
      }
      case "app.tab.close": {
        const p = activePane();
        const activeTabId = paneActiveTabId(p);
        if (activeTabId) closeTab(p.id, activeTabId);
        else closeActiveEmptyPane();
        return;
      }
      // Explicit "close this window" (native Ctrl+Alt+W off-mac via
      // KEY_BRIDGE_JS, Cmd+Shift+W on macOS). The OS close button never
      // lands here: it prompts through `app.window.confirmClose` below.
      // Discard intent: delete this window's saved blob now -- the server
      // reaps its terminal sessions -- then ask the host to close the window.
      // Distinct from a bury (Hide), which keeps the blob so the window can be
      // re-surfaced.
      case "app.window.close":
        if (closeActiveEmptyPane()) return;
        void flushAndCloseWindow({ discard: () => discardWindowSession() });
        return;
      // The desktop's New Window on a tmux window: a new tmux window in a chan
      // window of its own, the request Cmd+T makes too. The desktop asks here
      // because the page knows which of its sessions is a pane.
      case "app.tmux.newWindow":
        if (!requestTmuxWindow()) setTransientStatus("not a tmux window");
        return;
      // Native admission includes empty and covered windows. Older hosts
      // retain their immediate empty/disconnected close.
      case "app.window.confirmClose":
        flushEditsToRecovery();
        void (async () => {
          if (!(await supportsNativeWindowClose()) &&
              (!hasAnyTab() || (ui.disconnectBlocking && !connectionHealth.watcherOpen))) {
            discardWindowSession({ reap: true });
            await flushAndCloseWindow();
            return;
          }
          await uiCloseConfirm();
        })();
        return;
      // The "Hide window" command (launcher row / Mod+Shift+H / host bridge):
      // the close-confirm overlay's Hide answer without the prompt -- invoking
      // the command already expresses the intent the overlay asks for. The
      // bury IPC is an explicit no-op off desktop, where the launcher entry is
      // not offered.
      case "app.window.hide":
        flushAndHideWindow();
        return;
      // `app.save` is intentionally absent: autosave covers the write path.
      case "app.file.new":
        void fileOps.createFile(defaultCreateDirectory());
        return;
      case "app.find.open": {
        const t = activeFileTab();
        if (!t) return;
        openFind(t.id);
        return;
      }
      case "app.find.next": {
        const t = activeFileTab();
        if (!t?.find?.open) return;
        const n = t.find.matches.length;
        if (n === 0) return;
        const cur = t.find.currentIndex < 0 ? 0 : t.find.currentIndex;
        t.find.currentIndex = (cur + 1) % n;
        return;
      }
      case "app.find.prev": {
        const t = activeFileTab();
        if (!t?.find?.open) return;
        const n = t.find.matches.length;
        if (n === 0) return;
        const cur = t.find.currentIndex < 0 ? 0 : t.find.currentIndex;
        t.find.currentIndex = (cur - 1 + n) % n;
        return;
      }
      case "app.find.close": {
        const t = activeFileTab();
        if (!t) return;
        closeFind(t.id);
        return;
      }
    }
    // Extension commands register after the process catalog loads, so they
    // cannot have compile-time switch cases. Resolve them through the same
    // registry used by the launcher; this is also the path user-assigned
    // extension shortcuts and native command dispatch take.
    if (commandName.startsWith("extension.")) {
      const command = allCommands().find((candidate) => candidate.id === commandName);
      if (command?.available(commandContext())) command.run();
    }
  }
  function onChanCommand(e: Event): void {
    const detail = (e as CustomEvent).detail ?? {};
    if (typeof detail.name !== "string") return;
    runCommand(detail.name, detail);
  }
  onMount(() => window.addEventListener("chan:command", onChanCommand));
  onDestroy(() => window.removeEventListener("chan:command", onChanCommand));

  // Tidy localStorage at app load. The terminal snapshots older builds kept
  // there go whole, and go first: nothing else removes them, and the prune
  // after them does not catch an error from a removal. Then stale or over-cap
  // editor-buffer entries are pruned; editorBuffer self-prunes on
  // quota-exceeded too, but an up-front sweep keeps storage tidy for
  // long-lived sessions.
  onMount(() => {
    sweepTerminalSnapshots();
    pruneEditorBuffers();
  });

  // Synchronously put every tab's unsaved input in its recovery buffer before
  // the page tears down. window.location.reload() does NOT trigger Svelte
  // component cleanup, so a drawing's stroke still waiting for its serialize
  // and the last ~500ms of edits would be lost without this. `beforeunload` +
  // `pagehide` both fire reliably; pagehide is the mobile-safe variant,
  // beforeunload covers desktop reloads.
  // Handlers are deliberately synchronous - async work in beforeunload is
  // unreliable, and a synchronous localStorage write is fine.
  function onUnloadFlushBuffers(): void {
    flushEditsToRecovery();
    // Reserve history capacity for the final layout, including each tab's
    // caret. Focus has its own event-boundary persistence path.
    persistLayoutToHash({ exiting: true });
  }
  onMount(() => {
    window.addEventListener("beforeunload", onUnloadFlushBuffers);
    window.addEventListener("pagehide", onUnloadFlushBuffers);
  });
  onDestroy(() => {
    window.removeEventListener("beforeunload", onUnloadFlushBuffers);
    window.removeEventListener("pagehide", onUnloadFlushBuffers);
  });

  // Pure-browser close guard for in-flight transfers (the desktop has its own
  // CloseRequested hold/cancel prompt, so this is gated off on the desktop to
  // avoid a double prompt). The XHR dies on unload, so a standard-cancellable
  // beforeunload gives the user the chance to keep the page.
  function onBeforeUnloadTransfers(e: BeforeUnloadEvent): void {
    if (!isTauriDesktop() && activeTransferCount() > 0) {
      e.preventDefault();
      e.returnValue = "";
    }
  }
  onMount(() => window.addEventListener("beforeunload", onBeforeUnloadTransfers));
  onDestroy(() => window.removeEventListener("beforeunload", onBeforeUnloadTransfers));
  onMount(() => {
    window.addEventListener("pagehide", disposeUploadRequests);
    return () => {
      window.removeEventListener("pagehide", disposeUploadRequests);
      disposeUploadRequests();
    };
  });

  /// Pane-focus-click restore: when chan-desktop is unfocused and the user
  /// clicks back, the first click should also select the pane under the
  /// cursor (not stay on the previously-focused pane). Cmd+Tab keyboard
  /// refocus must NOT change pane selection (focus event without mousedown).
  ///
  /// Detection: track the last `window` focus event timestamp and listen for
  /// mousedown at the window level. If a mousedown fires within
  /// `FOCUS_CLICK_WINDOW_MS` of a focus event, walk the DOM to find the
  /// nearest `.pane[data-pane-id]` and call `setActivePane`. Clear the
  /// timestamp after the first matching mousedown.
  ///
  /// On macOS/Tauri the first mousedown after window-focus restore is sometimes
  /// consumed by the OS for the activation gesture and doesn't reach Pane.svelte's
  /// per-pane handler; this top-level catch covers that case.
  const FOCUS_CLICK_WINDOW_MS = 50;
  let focusRestoreAt = 0;
  function onWindowFocus(): void {
    focusRestoreAt = Date.now();
  }
  function onWindowMouseDown(e: MouseEvent): void {
    if (focusRestoreAt === 0) return;
    if (Date.now() - focusRestoreAt > FOCUS_CLICK_WINDOW_MS) {
      focusRestoreAt = 0;
      return;
    }
    focusRestoreAt = 0;
    const target = e.target;
    if (!(target instanceof Element)) return;
    const paneEl = target.closest<HTMLElement>(".pane[data-pane-id]");
    if (!paneEl) return;
    const paneId = paneEl.dataset.paneId;
    if (!paneId) return;
    setActivePane(paneId);
  }
  onMount(() => {
    window.addEventListener("focus", onWindowFocus);
    window.addEventListener("mousedown", onWindowMouseDown, true);
  });
  onDestroy(() => {
    window.removeEventListener("focus", onWindowFocus);
    window.removeEventListener("mousedown", onWindowMouseDown, true);
  });
</script>

<div class="app" class:pane-mode={paneMode.active} class:window-tab-bar={windowTabBar.on} style:padding-top={windowTabBarInset} data-focus-color={focusColorForWindow()}>
  <!-- The window tab bar holds the active pane's tab strip in place of every
       pane's own; fixed over the top of the window, inside the app so the
       strip it hosts reads the window's focus colour from here. -->
  {#if windowTabBar.on}
    <WindowTabBar restored={bootstrapped} />
  {/if}
  <!-- The docked file browsers render wherever there is a filesystem to
       list: a workspace window's workspace, or a standalone window whose
       tenant serves one. Without either there is no /api/fs, and the pane
       layout (terminal splits + Hybrid Nav) is the only surface. -->
  {#if windowCaps.files && browserSidePanes.left}
    <FileBrowserSidePane side="left" />
  {/if}
  <main bind:this={workspaceBackdrop}>
    <Workspace />
  </main>
  {#if windowCaps.files && browserSidePanes.right}
    <FileBrowserSidePane side="right" />
  {/if}
</div>
<!-- Top-right ambient status bar: indexer state, import
     progress, transient ui.status messages. Window-level and
     lifted above every overlay so users keep visibility on
     long-running work no matter which panel they're in. -->
<AppStatusBar />
<RequestColumn />
<!-- Hybrid Nav (Cmd+.) cheatsheet, toggled with `h` while pane mode
     is active. Gated on the live `paneMode.active` so it auto-hides
     the moment the transaction commits / discards. -->
{#if paneMode.active && paneModeHelpVisible}
  <PaneModeHelp />
{/if}
<!-- Window-level overlays. Mounted once. -->
<PromptModal />
<PathPromptModal />
<ConfirmModal />
<DraftCloseModal />
<WorkspaceWarningsModal />
<SearchPanel />
<CommandLauncher
  allComputers={isTauriDesktop() ? () => toggleLauncherPanel() : undefined}
  toggleChord={isLauncherChord}
/>
<!-- Every pane of this window, its sides and their tabs. -->
<PaneTreeOverlay />
<SettingsOverlay />
<ImportContactsModal
  open={importContactsPanel.open}
  defaultDir={importContactsPanel.defaultDir}
  onClose={closeImportContacts}
/>
<!-- CAS conflict prompt: surfaces when a save returns 409. Mounted
     once per window so any pane can trigger it; the dialog itself
     keys off `conflictDialog.tabId`. -->
<ConflictModal />
<!-- Team Work Spawn-agents dialog, mounted at App root so its
     `position: fixed` backdrop is never clipped by a pane's
     `overflow: hidden` stacking context. Renders only when a request
     is pending (set by the New team lead-terminal flow); the dialog
     closes itself on Bootstrap / Cancel / Escape / backdrop click and
     owns deleting the lead tab on Cancel. -->
{#if teamDialogState.request}
  <TeamDialog request={teamDialogState.request} />
{/if}
<!-- Disconnect overlay applies in every mode: any window is just
     as broken when the watcher dies, regardless of layout. -->
<DisconnectOverlay />
<!-- Cover when the leader closes/hides this window: a discard stays terminal,
     while Show clears this window's hidden cover. It stacks above reconnect. -->
<SessionEndedOverlay />
<!-- Desktop red-dot close prompt (Hide / Close / Cancel); stacks above the
     reconnect and session-ended overlays. Desktop-only by construction. -->
<CloseConfirmOverlay />
<!-- Missing-token overlay: surfaces when the user landed on the
     SPA shell without the launch token, so /api 401s and the app
     is unusable until they reopen the original URL. -->
<MissingTokenOverlay />
<!-- Preflight is workspace onboarding (index, model, cs link); terminal-only
     windows are served by the slim terminal tenant, which has no workspace
     and mounts no /api/preflight route. -->
{#if windowCaps.workspace}
  <PreflightOverlay />
{/if}
<!-- Survey overlay, WINDOW-WIDE FALLBACK: renders a survey raised by
     `cs terminal survey` with no resolvable target terminal (a --tab-group
     broadcast, an unmatched --tab-name, or a frame without
     tabName) as a centered modal. Per-terminal surveys render over their own
     terminal (TerminalTab mounts <BubbleOverlay tabId={tab.id} />); this
     App-root mount (default tabId=null) is the fallback slot. Renders nothing
     when the window-wide slot is empty. -->
<BubbleOverlay />
<!-- Screensaver cover. Mounts at App root so z-index sits above every
     chan overlay (screensaver-backdrop uses z=39000). Renders nothing
     while screensaver.locked === false; when locked it covers the SPA
     and accepts PIN entry. -->
<ScreensaverOverlay />

<style>
  /* Theme palette. Defaults to dark; [data-theme="light"] overrides.
     The neutrals mirror Apple's Notes / system grays so chan reads
     as "the markdown notes app" rather than "GitHub Dark with our
     stuff in it"; functional colors (link blue, accent green, warn
     amber, pane focus) are kept distinct. */
  /* Surface-scoped theme overrides re-apply the same token block at
     `[data-theme="..."]` so a Hybrid body theme pick cascades only
     through that surface subtree without touching the root. */
  :global(:root),
  :global([data-theme="dark"]) {
    /* Tells the engine the scheme its own controls paint in: a select's
       popup list, scrollbars, number spinners and the colour swatch are
       native on WebKitGTK and WebView2 and follow this, not the page's
       colours; WKWebView followed the OS appearance alone. Inherited, so
       a Hybrid surface's own data-theme carries it. */
    color-scheme: dark;
    --bg: #1c1c1e;
    --bg-card: #232325;
    --bg-elev: #2a2a2c;
    --border: #3a3a3c;
    /* Softened dark-mode text. Pure white #f5f5f7 on near-black
       #1c1c1e measures ~17:1 contrast, far above Apple's spec for
       primary label on system dark (which lands ~13:1). #ebebf0
       is Apple's "primary label" off-white; --text-heading dimmed
       a notch further so H1/H2 don't fight the body. Light mode
       is intentionally untouched. */
    --text: #ebebf0;
    --text-secondary: #8e8e93;
    /* The quiet text and dot colour the status bars read. */
    --muted: var(--text-secondary);
    --text-heading: #d8d8de;
    --link: #58a6ff;
    /* Code background needs a clear step away from --bg (#1c1c1e) so
       fenced blocks and inline `code` read as a slab; #232325 collides
       with --bg-card. Light-mode value (below) does the same against
       the white canvas. */
    --code-bg: #2a2a2c;
    --btn-bg: #2a2a2c;
    --btn-border: #3a3a3c;
    --btn-hover: #98989d;
    --accent: #3fb950;
    --warn-text: #e3b341;
    --danger-text: #f85149;
    /* "Unsaved buffer" color used by the dirty-dot in the file
       tree and tab strip. */
    --info-text: #4ade80;
    --hover-bg: rgba(255, 255, 255, 0.06);
    --selection-bg: rgba(56, 139, 253, 0.4);
    /* Subtle tint on the off-page area when the page-width cap is
       active. Sits below --hover-bg so the page itself still pops. */
    --page-shade: rgba(255, 255, 255, 0.025);
    /* Subtle alternating row tint for tree views (file browser).
       Sits well below --hover-bg in opacity so hover/selection still
       wins over zebra striping at the cascade level. */
    --zebra-bg: rgba(255, 255, 255, 0.025);
    /* Right-side inspector panel background. Distinct from --bg-card
       so the inspector visually separates from the editor canvas
       (especially in light mode where --bg-card is close to --bg). */
    --inspector-bg: #232325;
    /* Resize-handle bar color. Brighter than --border so the 4px bar
       between inspector and canvas is findable in light mode (where
       --border can blend with bg). */
    --separator: #4a4a4d;
    --tab-active-bg: #1c1c1e;
    --tab-inactive-bg: #232325;
    --smart-bg: rgba(88, 166, 255, 0.18);
    --pane-focus: #388bfd;
    --bubble-bg: #2a2a2c;
    --bubble-right-bg: rgba(88, 166, 255, 0.28);
    /* Graph palette: doc / image / tag share the chan brand warm-orange
       primary plus hue-separated pairs (purple for images, green for tags). */
    --g-doc: #ff8a3d;
    --g-img: #b07dff;
    --g-tag: #6cd07a;
    --chan-color-language: #ff4db8;
    --chan-color-code: var(--chan-color-language);
    --g-language: var(--chan-color-language);
    /* Graph node-type colour scheme: markdown / source / binary / media.
       --g-doc (above) -> orange for markdown (.md, .txt).
       --g-source (royalblue) -> code + config text files (.rs, .py, .ts, ...).
       --g-binary (dark grey) -> opaque files (archives, executables, fonts).
       --g-img (above) -> purple for media (image / pdf).
       --g-folder (medium grey) -> directory nodes; darker than binary so
         the two don't visually collapse. */
    --g-source: #4169e1;
    --g-binary: #5e5e62;
    --g-folder: #8e8e93;
    /* Edges of the filesystem spine: a symlink to its target, and the
       names of one hardlinked file to each other. */
    --g-symlink: #3cc8d8;
    --g-hardlink: #b4cc3a;
    /* Contact + mention graph nodes read --g-contact, which defaults to
       the warning hue and is settable per colour scheme as part of the
       graph palette (editor.graph_colors.*). Surfaces outside the graph
       read it with a var(--g-contact, var(--warn-text)) fallback. */
    --g-contact: var(--warn-text);
    /* Drafts folder: distinct yellow tone. The configured Drafts dir
       (default .Drafts) is a real in-workspace directory; this tint
       marks its FB row + graph node as a category without dominating
       the panel. */
    --fb-drafts-fg: #e3b341;
    --fb-drafts-bg: rgba(227, 179, 65, 0.10);
    /* Inline editor pills (wiki link, image, tag, contact, date,
       broken). Hues track the canonical concept palette so the
       same item reads with the same color across the graph, the
       file tree, the info panel, and the editor: document ->
       orange, media -> purple, tag -> green, contact -> yellow,
       date/time -> grey, broken -> red. See web/packages/workspace-app/src/design.md
       for the full cross-surface table. Backgrounds are alpha
       tints of the foreground so each pill reads as a badge
       rather than a button. */
    --pill-wiki-fg: var(--text);
    --pill-wiki-bg: rgba(255, 138, 61, 0.18);
    --pill-wiki-bg-hover: rgba(255, 138, 61, 0.28);
    --pill-image-fg: var(--text);
    --pill-image-bg: rgba(176, 125, 255, 0.20);
    --pill-tag-fg: var(--text);
    --pill-tag-bg: rgba(108, 208, 122, 0.18);
    --pill-tag-bg-hover: rgba(108, 208, 122, 0.28);
    --pill-contact-fg: var(--text);
    --pill-contact-bg: rgba(227, 179, 65, 0.18);
    --pill-date-fg: var(--text);
    --pill-date-bg: rgba(152, 152, 157, 0.15);
    --pill-broken-fg: var(--text);
    --pill-broken-bg: rgba(255, 80, 75, 0.20);
    /* Floating-pane drop shadow. Dark mode reads against a
       near-black canvas, so the shadow is a subtle white-ish
       glow rather than a darker tone (which would disappear
       into the background). */
    --pane-shadow: 0 1px 6px rgba(255, 255, 255, 0.08);
    /* JSON tree value colours, in the syntax-highlight palette's hues.
       Tokens, so a surface themed apart from the app takes its own. */
    --json-string: #7ee787;
    --json-number: #79c0ff;
    --json-boolean: #ffa657;
    /* The pop easing: it overshoots, then settles. Motion is not themed,
       so the light block does not repeat it, and a themed surface or a
       menu portaled to the body inherits it from the root. */
    --ease-pop: cubic-bezier(0.34, 1.56, 0.64, 1);
  }
  :global([data-theme="light"]) {
    color-scheme: light;
    --bg: #ffffff;
    --bg-card: #f5f5f7;
    --bg-elev: #ffffff;
    --border: #d1d1d6;
    --text: #1c1c1e;
    --text-secondary: #6c6c70;
    --muted: var(--text-secondary);
    --text-heading: #1c1c1e;
    --link: #0969da;
    --code-bg: #e8e8ec;
    --btn-bg: #f2f2f4;
    --btn-border: #d1d1d6;
    --btn-hover: #6c6c70;
    --accent: #1a7f37;
    --warn-text: #9a6700;
    --danger-text: #cf222e;
    --info-text: #16a34a;
    --hover-bg: rgba(0, 0, 0, 0.05);
    --selection-bg: rgba(9, 105, 218, 0.18);
    --page-shade: rgba(0, 0, 0, 0.035);
    --zebra-bg: rgba(0, 0, 0, 0.025);
    /* Light mode: pull the inspector several shades off white so the
       resize handle reads as a real boundary instead of a
       hairline at the same brightness as the editor canvas. */
    --inspector-bg: #ececef;
    --separator: #b0b0b6;
    --tab-active-bg: #ffffff;
    --tab-inactive-bg: #ececec;
    --smart-bg: rgba(80, 120, 200, 0.12);
    --pane-focus: #7aa6e0;
    --bubble-bg: #ececef;
    --bubble-right-bg: #cfe1fb;
    /* Light-mode graph palette: deeper, less saturated than dark
       mode so the same node hues stay legible against light bg
       without glaring. */
    --g-doc: #c25a1f;
    --g-img: #7a4cd8;
    --g-tag: #2f9444;
    --chan-color-language: #c71585;
    --chan-color-code: var(--chan-color-language);
    --g-language: var(--chan-color-language);
    /* Light-mode graph node colours: deeper hues balanced against the bright bg. */
    --g-source: #2851c4;
    --g-binary: #4e4e54;
    --g-folder: #6c6c70;
    --g-symlink: #0b7f8f;
    --g-hardlink: #6b8a14;
    /* Light-mode --g-contact: same zero-pixel default as dark mode. */
    --g-contact: var(--warn-text);
    /* Light-mode Drafts folder: deeper yellow for contrast against the bright bg. */
    --fb-drafts-fg: #9a6700;
    --fb-drafts-bg: rgba(154, 103, 0, 0.08);
    /* Light-mode pill palette. Same canonical mapping as dark
       (document orange, media purple, tag green, contact yellow,
       date grey, broken red), but deeper foreground hues and
       lower-alpha backgrounds so the pills still read as badges
       against the bright canvas. */
    --pill-wiki-fg: #c25a1f;
    --pill-wiki-bg: rgba(255, 138, 61, 0.14);
    --pill-wiki-bg-hover: rgba(255, 138, 61, 0.22);
    --pill-image-fg: #7a4cd8;
    --pill-image-bg: rgba(122, 76, 216, 0.10);
    --pill-tag-fg: #2f9444;
    --pill-tag-bg: rgba(47, 148, 68, 0.12);
    --pill-tag-bg-hover: rgba(47, 148, 68, 0.20);
    --pill-contact-fg: #9a6700;
    --pill-contact-bg: rgba(154, 103, 0, 0.10);
    --pill-date-fg: #6c6c70;
    --pill-date-bg: rgba(108, 108, 112, 0.10);
    --pill-broken-fg: #c93232;
    --pill-broken-bg: rgba(255, 59, 48, 0.12);
    /* Standard soft drop-shadow against the light canvas. */
    --pane-shadow: 0 1px 6px rgba(0, 0, 0, 0.14);
    --json-string: #1a7f37;
    --json-number: #0550ae;
    --json-boolean: #953800;
  }

  /* CM6's drawSelection paints the highlight into .cm-selectionLayer
     markers, and its base theme hard-codes light greys (#d7d4f0
     focused, #d9d9d9 unfocused) regardless of the app's color scheme -
     in dark mode that washed near-white text under a light lavender
     fill. Route the layer through --selection-bg so the selection
     follows the app palette (the dark value matches GitHub's
     accent-muted selection blue). Peer-collab selections use their own
     .cm-peer-sel classes and are unaffected. */
  :global(.cm-selectionBackground) {
    background: var(--selection-bg) !important;
  }

  :global(html), :global(body), :global(#app) {
    height: 100%; margin: 0; padding: 0;
  }
  /* The page fills the whole screen on a phone or tablet (viewport-fit=cover),
     so the window keeps clear of the status bar, the notch, the rounded
     corners and the home indicator through the safe-area insets, which are 0
     on a desktop. */
  :global(#app) {
    box-sizing: border-box;
    padding: env(safe-area-inset-top, 0px) env(safe-area-inset-right, 0px)
      max(env(safe-area-inset-bottom, 0px), var(--vv-keyboard-inset, 0px)) env(safe-area-inset-left, 0px);
  }
  :global(body) {
    font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    /* Baseline; chrome / file tree / overlays inherit this where
       no explicit size is set. Component-level font-sizes are
       in the 12-16 px range; baseline 15 keeps the small ones
       readable on 4k panels at 100% scale. */
    font-size: 15px;
    color: var(--text);
    background: var(--bg);
    overflow: hidden;
  }
  /* Below 100% terminal opacity in a transparent window the page itself is
     clear and the workspace backdrop moves to `main::before`, masked with a
     hole behind each pane showing a terminal, so only the terminals are
     see-through: they paint their own tint, and the gutters and frames around
     panes and splits stay as they are. */
  :global(:root[data-terminal-see-through]),
  :global(:root[data-terminal-see-through] body) {
    background: transparent;
  }
  :global(:root[data-terminal-see-through]) main {
    background: transparent;
    isolation: isolate;
  }
  :global(:root[data-terminal-see-through]) main::before {
    content: "";
    position: absolute;
    inset: 0;
    z-index: -1;
    pointer-events: none;
    background: var(--bg-card);
    -webkit-mask-image: var(--see-through-mask, none);
    mask-image: var(--see-through-mask, none);
    -webkit-mask-size: 100% 100%;
    mask-size: 100% 100%;
    -webkit-mask-repeat: no-repeat;
    mask-repeat: no-repeat;
  }
  :global(.md-bubble .md-bubble-status.md-bubble-status-empty) {
    border-top: 0;
    margin-top: 0;
    padding: 0;
  }
  :global(.md-bubble .md-bubble-empty-state) {
    padding: 7px 8px;
    color: var(--text-secondary, #888);
    gap: 2px;
  }
  :global(.md-bubble .md-bubble-empty-primary) {
    display: flex;
    align-items: center;
    gap: 6px;
    color: var(--text);
  }
  :global(.md-bubble .md-bubble-empty-secondary) {
    font-size: 12px;
  }
  :global(.md-bubble .md-bubble-spinner) {
    width: 10px;
    height: 10px;
    border: 2px solid var(--border, #ddd);
    border-top-color: var(--accent, #2563b8);
    border-radius: 999px;
    animation: md-bubble-spin 700ms linear infinite;
  }
  @keyframes md-bubble-spin {
    to { transform: rotate(360deg); }
  }
  /* The window fills #app, which is the viewport less the safe-area insets. */
  .app {
    display: flex;
    height: 100%;
    width: 100%;
  }
  /* The window's focus colour preset, for what no pane encloses: the docked
     file browser's resize handle reads `--pane-active-focus` from here, as a
     pane's chrome reads it from the pane's own preset rules. */
  .app[data-focus-color="blue"] { --pane-active-focus: var(--pane-focus); }
  .app[data-focus-color="orange"] { --pane-active-focus: #f97316; }
  .app[data-focus-color="green"] { --pane-active-focus: #22c55e; }
  .app[data-focus-color="pink"] { --pane-active-focus: #ff5fb7; }
  .app[data-focus-color="grey"] { --pane-active-focus: #808080; }
  /* The window tab bar is fixed over the top of the window; the inline top
     padding starts the panes and the docked file browsers below it. */
  .app.window-tab-bar {
    box-sizing: border-box;
  }
  .app.pane-mode :global(.pane) {
    position: relative;
    transition: box-shadow 90ms ease;
  }
  .app.pane-mode :global(.pane.focused) {
    box-shadow:
      inset 0 0 0 2px var(--pane-active-focus),
      0 0 0 1px color-mix(in srgb, var(--pane-active-focus) 40%, transparent);
  }
  main {
    flex: 1;
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    position: relative;
    /* Workspace backdrop sits one step off the pane background so
       the pane chrome (rounded corners + drop shadow) reads as a
       floating card. Without this contrast the shadow has nothing
       to fall onto and the rounded corners hug the same color on
       both sides. */
    background: var(--bg-card);
  }

</style>
