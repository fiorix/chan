<script module lang="ts">
  // Drag payload values are protected during hover; panes in this window
  // share the source identity recorded while the payload is writable.
  let localTabDrag: { fromPaneId: string; fromSide: "a" | "b"; tabId: string } | null = null;
  // True from a tab's dragstart to the drop or dragend that ends it. An
  // extension tab's body is an iframe, a document of its own: a drag over it
  // delivers dragover and drop there and never to the pane body's handlers,
  // so for the drag's duration every pane body covers its frames (the
  // `tab-dragging` rule below).
  let tabDragInFlight = $state(false);
</script>

<script lang="ts">
  import { shortcutLetter } from "@chan/web-shared/keyboard";
  // One pane: a horizontal tab strip on top, an editor below.

  import {
    activeLayout,
    activeTabInPane,
    allPaneTabs,
    bumpTabFocusPulse,
    closeTab,
    enterPaneMode,
    adoptCrossWindowTab,
    closeFileTabAfterMove,
    crossWindowTabSnapshot,
    crossWindowTerminalSnapshot,
    flipHybrid,
    focusColorForWindow,
    isDirty,
    detachTabToPaneEdge,
    layout,
    markLocalTabDrop,
    markTerminalMovingOut,
    moveTab,
    openExtensionInPane,
    openInPane,
    type Mode,
    movedTerminalStatus,
    openMovedTerminalInPane,
    reattachTerminalInPane,
    paneMode,
    paneModeRemoveStagedDraftEditor,
    paneModeStagedDraftEditorsFor,
    paneModeStagedTabIds,
    paneActiveTabId,
    paneSideToggleFlash,
    paneWobble,
    paneSide,
    paneShowsTmux,
    paneTabs,
    reorderTab,
    reopenClosedTab,
    selectTabInPane,
    setActivePane,
    setTerminalActivity,
    shouldCloseTabAfterDragEnd,
    tabNamedInPane,
    type PaneSide,
    type LeafNode,
    type SerTab,
    type Tab,
  } from "../state/tabs.svelte";

  import {
    Blocks,
    Bug,
    ChartNoAxesColumn,
    Check,
    ChevronLeft,
    ChevronRight,
    CircleAlert,
    CircleCheck,
    CircleQuestionMark,
    FileText,
    Folder,
    Command as CommandIcon,
    LayoutGrid,
    KeyRound,
    Network,
    Palette,
    Pause,
    Presentation,
    Radio,
    RefreshCw,
    Search as SearchIcon,
    Shield,
    Shapes,
    Terminal,
    User,
    Users,
    X,
  } from "@lucide/svelte";

  import EmptyPaneWelcome from "./EmptyPaneWelcome.svelte";
  import ExtensionTab from "./ExtensionTab.svelte";
  import FailureCard from "./FailureCard.svelte";
  import FileEditorTab from "./FileEditorTab.svelte";
  import DashboardTab from "./DashboardTab.svelte";
  import FileBrowserSurface from "./FileBrowserSurface.svelte";
  import GraphPanel from "./GraphPanel.svelte";
  import HamburgerMenu from "./HamburgerMenu.svelte";
  import TunnelMenuRows from "./TunnelMenuRows.svelte";
  import {
    appInputBlocked,
    browserSidePanes,
    fbActivateInstance,
    currentPreferences,
    modalDialogOpen,
    openCommandLauncherFromMenu,
    ui,
    workspaceDisplayName,
    tree,
  } from "../state/store.svelte";
  import { windowEdges } from "../state/paneEdges";
  import { workspace } from "../state/workspace.svelte";
  import { isExcalidraw } from "../state/fileTypes";
  import "../state/windowReload";
  import {
    isTauriDesktop,
    isTauriMobileApp,
    openWebInspector,
  } from "../api/desktop";
  import { reloadWindowFromMenu } from "../state/menuReload";
  import { notify } from "../state/notify.svelte";
  import {
    tabLabel,
    tabLabelInPane,
    tabTooltip,
    terminalBroadcastReachCount,
  } from "../state/tabs.svelte";
  import type { BrowserLabelCtx } from "../state/tabs.svelte";
  import { chordFor, shortcutLabel, webInspectorChordLabel } from "../state/shortcuts";
  import { openTabMenu, tabMenu } from "../state/tabMenu.svelte";
  import {
    defaultShellProfileId,
    ensureShellProfiles,
    shellProfiles,
  } from "../state/shellProfiles.svelte";
  import {
    dragScopeMimeToken,
    sessionWindowId,
    windowDragScope,
    windowLibraryId,
  } from "../api/client";
  import { persistedPath, revivedPath } from "../api/fileIdentity";
  import { onDestroy, onMount, tick, untrack } from "svelte";
  import { applyPageWidthToElement, pageWidth } from "../state/pageWidth.svelte";
  import { windowCaps } from "../state/windowCaps";
  import { terminalLayer } from "../state/terminalDock.svelte";
  import { paneBodyDropZone, type PaneBodyDropZone } from "../state/paneDropZone";
  import {
    commandById,
    commandContext,
    commandTitle,
    dispatchAllowsCommand,
    type CommandOption,
  } from "../state/commands";
  // The pane's menus name their rows through the catalog, which this fills.
  import "../state/commands/install";
  import { windowModeAllowsCommand } from "../state/windowMode";
  import { programSummary, programVisual } from "../state/programStatus";
  import { windowTabBar, windowTabBarTitleSlot } from "../state/windowTabBar.svelte";
  import { portalTo } from "./portal";
  import { TAB_STRIP_END_FADE_PX, TabStripScroll } from "./tabStripScroll.svelte";

  let { pane }: { pane: LeafNode } = $props();

  /// The strip and the keep-alive body lists are keyed by tab id, and a keyed
  /// each raises `each_key_duplicate` from its own evaluation, where no
  /// per-tab boundary encloses it. So an id the layout repeats, on one side or
  /// across both Hybrid sides, is dropped here before any list is keyed on it;
  /// the first tab with that id is the one drawn. Nothing is known to produce
  /// a repeat, so this masks one rather than repairing the layout, and says so
  /// in the console: a dropped copy stays in the layout, undrawn.
  function uniqueTabs(tabs: Tab[]): Tab[] {
    const seen = new Set<string>();
    return tabs.filter((tab) => {
      if (seen.has(tab.id)) {
        console.warn(`[chan] pane ${pane.id} lists tab ${tab.id} twice; drawing the first copy`);
        return false;
      }
      seen.add(tab.id);
      return true;
    });
  }

  const visibleSide = $derived(paneSide(pane));
  const visibleTabs = $derived(uniqueTabs(paneTabs(pane, visibleSide)));
  let pendingTerminalPress: { tabId: string; side: PaneSide } | null = null;
  let draggedTerminalPress: { tabId: string; side: PaneSide } | null = null;

  function clearPendingTerminalPress(): void {
    pendingTerminalPress = null;
  }

  onMount(() => {
    document.addEventListener("mouseup", clearPendingTerminalPress);
    document.addEventListener("pointercancel", clearPendingTerminalPress);
    window.addEventListener("blur", clearPendingTerminalPress);
    return () => {
      document.removeEventListener("mouseup", clearPendingTerminalPress);
      document.removeEventListener("pointercancel", clearPendingTerminalPress);
      window.removeEventListener("blur", clearPendingTerminalPress);
    };
  });

  $effect(() => {
    const stale = paneMode.stale;
    const tabs = visibleTabs;
    if (pendingTerminalPress && (stale || !tabs.some((tab) => tab.id === pendingTerminalPress?.tabId))) {
      clearPendingTerminalPress();
    }
  });
  const visibleActiveTabId = $derived(paneActiveTabId(pane, visibleSide));
  const active = $derived(activeTabInPane(pane, visibleSide));
  const everyTab = $derived(uniqueTabs(allPaneTabs(pane)));
  // tmux owns its pane's content, so its strip and drag/drop are disabled.
  const tmuxPaneHere = $derived(paneShowsTmux(pane));
  type PaneFlipAxis = "horizontal" | "vertical";

  async function focusLabelWithoutSurface(outer: HTMLElement, tabId: string): Promise<void> {
    // Let the selected surface consume its focus pulse before falling back.
    await tick();
    if (!outer.isConnected || paneMode.stale || activeLayout().activePaneId !== pane.id ||
        visibleActiveTabId !== tabId || document.activeElement !== document.body) return;
    outer.querySelector<HTMLElement>(".tab-label")?.focus({ preventScroll: true });
  }

  function isVisibleTab(tab: Tab): boolean {
    return visibleTabs.some((candidate) => candidate.id === tab.id);
  }

  /// Put the layout's focus on this pane, for a right-click on one of its
  /// tabs. Not while Hybrid Nav is up: this pane is then the draft's, whose
  /// own focus the selection has moved, and it can be a pane the layout
  /// lacks, which the layout's focus must never name.
  function focusLayoutOnThisPane(): void {
    if (!paneMode.active) layout.activePaneId = pane.id;
  }

  function isLiveActive(tab: Tab): boolean {
    return !paneMode.active && tab.id === visibleActiveTabId && isVisibleTab(tab);
  }

  /// Per-row is_dir lookup for the active tree, keyed by path. Workspaces
  /// the File-Browser tab title which needs to render "the parent
  /// dir of the selected file" or "the selected directory" - and
  /// the only way to disambiguate file vs dir on a `selected` path
  /// is to consult the tree. Re-derives whenever the tree refreshes.
  const treeIsDir = $derived<Map<string, boolean>>(
    new Map(tree.entries.map((e) => [e.path, e.is_dir])),
  );
  function browserCtxFor(tab: Tab): BrowserLabelCtx {
    if (tab.kind !== "browser") return {};
    const sel = tab.selected ?? undefined;
    const selectedIsDir = sel ? treeIsDir.get(sel) : undefined;
    return { workspaceName: workspaceDisplayName(), selectedIsDir };
  }

  function tabPathOverflow(
    node: HTMLElement,
    label: string,
  ): { update(label: string): void; destroy(): void } {
    let frame: number | null = null;

    const measure = () => {
      frame = null;
      node.classList.toggle("overflowing", node.scrollWidth > node.clientWidth + 1);
    };
    const schedule = () => {
      if (frame !== null) cancelAnimationFrame(frame);
      frame = requestAnimationFrame(measure);
    };

    const resizeObserver =
      typeof ResizeObserver === "undefined" ? null : new ResizeObserver(schedule);
    resizeObserver?.observe(node);
    void label;
    schedule();

    return {
      update(nextLabel: string) {
        void nextLabel;
        schedule();
      },
      destroy() {
        resizeObserver?.disconnect();
        if (frame !== null) cancelAnimationFrame(frame);
      },
    };
  }

  /// Per-path "is this file a contact?" lookup. Workspaces the tab-strip
  /// icon (User glyph for contacts, FileText otherwise) so a row of
  /// tabs reads as "person, file, file, person" rather than a wall
  /// of equally-weighted text. The kind comes from the tree listing's
  /// `chan.kind: contact` discriminator; re-derives whenever the
  /// tree refreshes.
  const contactPaths = $derived<Set<string>>(
    new Set(
      tree.entries
        .filter((e) => !e.is_dir && e.kind === "contact")
        .map((e) => e.path),
    ),
  );

  /// Resolve a command's chord for the pane chrome menus, override-aware
  /// (user assignment first, then the built-in), empty when unbound.
  function chordLabel(id: string | undefined): string {
    return id ? (chordFor(id) ?? "") : "";
  }
  const flipChord = $derived(chordLabel("app.pane.flip"));
  const sideToggleTitle = $derived(
    `${commandTitle("app.pane.flip")} to side ${visibleSide === "a" ? "B" : "A"}${flipChord ? ` (${flipChord})` : ""}`,
  );

  // The launcher's own toggle has no catalog row; the shortcut table names it.
  const launcherLabel = shortcutLabel("app.launcher.toggle");

  /// The options a choice command offers now. The hamburger's focus colour
  /// rows and shell rows are the options of the commands that list them in
  /// the launcher, so a row and its option are one label and one action.
  function choiceOptions(id: string): readonly CommandOption[] {
    return commandById(id)?.options?.(commandContext()) ?? [];
  }

  /// The pane's right-click menu: the launcher row, Reload window and, on
  /// the desktop, Open Inspector, each with its chord. It opens over the
  /// strip's empty stretch and over the body of a side with no tab, where
  /// nothing else draws a menu and the browser's own would offer Back and
  /// Inspect Element instead. The pane hamburger and the command launcher
  /// stay the discovery surfaces for spawn actions; the hamburger also keeps
  /// the pane-local chrome controls.

  /// Pane chrome menu: the ⋮ in the tab strip that replaces the
  /// per-button split / close controls.
  let paneMenu: HamburgerMenu | undefined = $state();
  let paneMenuOpen = $state(false);
  // Load the selectable shells once per session; the store caches and
  // de-duplicates concurrent callers, so every pane asking is fine. An empty
  // list (older server, or discovery found nothing) collapses the split button
  // back to a plain "+".
  $effect(() => {
    void ensureShellProfiles();
  });
  let paneContextMenu: HamburgerMenu | undefined = $state();
  let paneContextMenuOpen = $state(false);
  // What held focus as the right-click menu opened, for its launcher row to
  // hand back before the launcher opens; see openCommandLauncherFromMenu.
  let paneContextOpener: HTMLElement | null = null;
  const inspectorChord = $derived(webInspectorChordLabel());

  /// Per-pane page-width cap. The ratio (state/pageWidth) is
  /// global, but the px cap is pane-relative so splitting one
  /// pane into two halves correctly halves the cap. A
  /// ResizeObserver on .editor-wrap fires whenever the pane
  /// resizes (split, close, window resize, browser zoom) and
  /// pushes a fresh `--chan-page-max-width` onto the wrapper as
  /// inline style. CSS cascade beats the document-root fallback.
  let editorWrapEl: HTMLDivElement | undefined = $state();
  let editorWrapWidth = $state(0);
  let resizeObs: ResizeObserver | null = null;
  $effect(() => {
    if (!editorWrapEl) return;
    resizeObs?.disconnect();
    const target = editorWrapEl;
    resizeObs = new ResizeObserver((entries) => {
      for (const entry of entries) {
        editorWrapWidth = Math.round(entry.contentRect.width);
      }
    });
    resizeObs.observe(target);
    // Prime synchronously so the first paint already has the cap.
    editorWrapWidth = Math.round(target.getBoundingClientRect().width);
    return () => {
      resizeObs?.disconnect();
      resizeObs = null;
    };
  });
  $effect(() => {
    if (!editorWrapEl) return;
    applyPageWidthToElement(editorWrapEl, editorWrapWidth, pageWidth.ratio);
  });
  onDestroy(() => resizeObs?.disconnect());

  /// Ids of tabs added by app-spawn chords during the current
  /// pane-mode session. Each entry is a "ghost tab": visible in the
  /// draft layout but not yet committed to the live one. Empty when
  /// pane mode is inactive.
  /// Derived so the tab strip rerenders the dimmed class as
  /// chords land and as commit / cancel clear the set.
  const paneModeStagedSet = $derived(paneModeStagedTabIds());
  const paneModeStagedEditors = $derived(
    paneModeStagedDraftEditorsFor(pane.id, visibleSide),
  );
  // Hybrid Nav stages its rows in the strip: the ghost tab an app-spawn chord
  // adds and the New draft / New diagram rows. They are the only view of what
  // Enter will commit, so a side holding one keeps its strip while the mode
  // is active, whatever the tab count.
  const stripHoldsStagedRow = $derived(
    paneMode.active &&
      (paneModeStagedEditors.length > 0 || visibleTabs.some((tab) => paneModeStagedSet.has(tab.id))),
  );
  // With the auto-hide preference on, a side holding one tab or none draws
  // no strip: the lone tab is the whole pane, as in a plain terminal, and an
  // empty pane keeps its welcome. The strip returns with the second tab,
  // when there is something to switch between. Judged per visible side, so
  // flipping to a side with two tabs shows it and flipping back to a lone
  // tab hides it again. The preference is read through `currentPreferences`
  // so a standalone terminal window, which has no workspace, follows it too.
  const stripAutoHidden = $derived(
    (currentPreferences()?.pane_strip_auto_hide ?? false) &&
      visibleTabs.length < 2 &&
      !stripHoldsStagedRow,
  );

  /// Subscribe to the structural-wobble bus. Each splitPane /
  /// closePane / paneModeSwap bumps `paneWobble.versions[pane.id]`;
  /// we mirror that into a class toggle so the CSS animation
  /// re-fires (CSS animations don't replay on a static class -   /// we briefly drop the class, then re-add it on rAF). The
  /// `onanimationend` handler clears the class so the next event
  /// can re-trigger cleanly.
  const wobbleVersion = $derived(paneWobble.versions[pane.id] ?? 0);
  let paneEl: HTMLDivElement | undefined = $state();
  let wobbleActive = $state(false);
  let lastWobbleVersion = 0;
  $effect(() => {
    if (wobbleVersion === lastWobbleVersion) return;
    lastWobbleVersion = wobbleVersion;
    if (wobbleVersion === 0) return;
    wobbleActive = false;
    requestAnimationFrame(() => {
      wobbleActive = true;
    });
  });

  const sideToggleFlashVersion = $derived(paneSideToggleFlash.versions[pane.id] ?? 0);
  let sideToggleFlashActive = $state(false);
  let lastSideToggleFlashVersion = 0;
  let sideToggleFlashFrame: number | null = null;

  function clearSideToggleFlashFrame(): void {
    if (sideToggleFlashFrame !== null) {
      cancelAnimationFrame(sideToggleFlashFrame);
      sideToggleFlashFrame = null;
    }
  }

  $effect(() => {
    if (sideToggleFlashVersion === lastSideToggleFlashVersion) return;
    lastSideToggleFlashVersion = sideToggleFlashVersion;
    if (sideToggleFlashVersion === 0) return;
    sideToggleFlashActive = false;
    clearSideToggleFlashFrame();
    sideToggleFlashFrame = requestAnimationFrame(() => {
      sideToggleFlashFrame = null;
      sideToggleFlashActive = true;
    });
  });

  /// Side flips animate on the axis that matches the pane's shape:
  /// wide panes turn horizontally, tall panes turn vertically, and a
  /// square pane chooses either axis so both orientations stay possible.
  // Tracks the 520ms CSS literal on the `pane-side-flip` animation below. The
  // launcher's flip.ts is a copy of this flip, and nothing ties the two.
  const SIDE_FLIP_DURATION_MS = 520;
  let sideFlipActive = $state(false);
  let sideFlipAxis = $state<PaneFlipAxis>("horizontal");
  let sideFlipStartTransform = $state("rotateY(-180deg)");
  let sideFlipBackTransform = $state("rotateY(-180deg)");
  let lastSideForFlip: PaneSide | null = null;
  let sideFlipFrame: number | null = null;
  let sideFlipTimer: ReturnType<typeof setTimeout> | null = null;

  function clearSideFlipHandles(): void {
    if (sideFlipFrame !== null) {
      cancelAnimationFrame(sideFlipFrame);
      sideFlipFrame = null;
    }
    if (sideFlipTimer !== null) {
      clearTimeout(sideFlipTimer);
      sideFlipTimer = null;
    }
  }

  function sideFlipAxisForPane(): PaneFlipAxis {
    const rect = paneEl?.getBoundingClientRect();
    const width = Math.round(rect?.width ?? 0);
    const height = Math.round(rect?.height ?? 0);
    if (height > width) return "vertical";
    if (width > height) return "horizontal";
    return Math.random() < 0.5 ? "vertical" : "horizontal";
  }

  function configureSideFlip(): void {
    const axis = sideFlipAxisForPane();
    const rotate = axis === "vertical" ? "rotateY" : "rotateX";
    sideFlipAxis = axis;
    sideFlipStartTransform = `${rotate}(-180deg)`;
    sideFlipBackTransform = `${rotate}(-180deg)`;
  }

  $effect(() => {
    const side = visibleSide;
    if (lastSideForFlip === null) {
      lastSideForFlip = side;
      return;
    }
    if (lastSideForFlip === side) return;
    lastSideForFlip = side;
    configureSideFlip();
    sideFlipActive = false;
    clearSideFlipHandles();
    sideFlipFrame = requestAnimationFrame(() => {
      sideFlipFrame = null;
      sideFlipActive = true;
      // animationend clears the class in a real browser; the timer covers
      // jsdom and reduced-motion environments where it never fires, so it
      // must OUTLAST the animation instead of cancelling it mid-turn.
      sideFlipTimer = setTimeout(() => {
        sideFlipActive = false;
        sideFlipTimer = null;
      }, SIDE_FLIP_DURATION_MS + 80);
    });
  });

  onDestroy(() => {
    clearSideFlipHandles();
    clearSideToggleFlashFrame();
  });

  function closePaneMenus(): void {
    paneMenu?.close();
    paneContextMenu?.close();
  }

  $effect(() => {
    if (paneMode.stale) closePaneMenus();
  });

  function closePaneContextMenus(): void {
    paneContextMenu?.close();
  }

  function closePaneHamburgerMenu(): void {
    paneMenu?.close();
  }

  async function doReloadPane(): Promise<void> {
    closePaneMenus();
    await reloadWindowFromMenu();
  }

  /// Offered on the desktop only: a plain browser opens its own inspector.
  async function doOpenInspector(): Promise<void> {
    closePaneMenus();
    if (await openWebInspector()) return;
    notify("Inspector unavailable in this build");
  }

  function doOpenCommands(e: MouseEvent): void {
    const opener = paneContextOpener;
    closePaneMenus();
    openCommandLauncherFromMenu(e.currentTarget as Element, () => {
      if (opener?.isConnected) opener.focus({ preventScroll: true });
    });
  }

  /// A focus colour row or a shell row: run the option the launcher lists
  /// under the same command. The colour option recolours this document and
  /// sends the local-colour PUT that updates other library windows.
  function runChoiceOption(option: CommandOption): void {
    closePaneMenus();
    void option.run();
  }

  /// A side with no tab shows a placeholder that draws no menu of its own,
  /// so its body opens the pane's. Every tab body keeps its own menu, or the
  /// browser's where it has none, and Hybrid Nav's preview is left alone.
  function onBodyContextMenu(e: MouseEvent): void {
    if (active || paneMode.active || e.defaultPrevented) return;
    openPaneContextAt(e);
  }

  function openPaneContextAt(e: MouseEvent): void {
    e.preventDefault();
    const held = document.activeElement;
    paneContextOpener = held instanceof HTMLElement && held !== document.body ? held : null;
    closePaneHamburgerMenu();
    paneContextMenu?.openAtCursor(e.clientX, e.clientY);
  }

  function keepsRightPressFocus(target: EventTarget | null): boolean {
    if (!(target instanceof Element)) return false;
    if (target.closest(".tabs") && !target.closest(".tab")) return true;
    return Boolean(target.closest(".editor-wrap") && (!active || paneMode.active || active.kind === "dashboard" || active.kind === "extension"));
  }

  /// Fire the same `chan:command` event the keymap layer uses so
  /// every shortcut row routes through the existing dispatcher in
  /// App.svelte. Avoids re-implementing the actions here.
  function dispatchCommand(id: string, extra?: Record<string, unknown>): void {
    window.dispatchEvent(
      new CustomEvent("chan:command", { detail: { name: id, ...extra } }),
    );
  }

  /// First-placement height estimate for the pane hamburger. The menu
  /// re-measures itself on rAF, so this only decides the initial above/below
  /// flip -- but a stale value makes it visibly jump, so count the profile
  /// rows that render under "New terminal".
  const PANE_MENU_BASE_HEIGHT = 565;
  const MENU_ROW_HEIGHT = 30;
  function paneMenuHeight(): number {
    const rows = shellProfiles().length;
    return (
      PANE_MENU_BASE_HEIGHT +
      (rows > 1 ? rows * MENU_ROW_HEIGHT : 0) +
      (phoneApp ? MENU_ROW_HEIGHT : 0)
    );
  }

  /// The phone apps have no address bar, and on iOS no right-click to reach
  /// the pane's own menu, so the hamburger carries the window's Reload there.
  const phoneApp = isTauriMobileApp();

  type IconComponent = typeof LayoutGrid;
  type AppRow = { id: string; title: string; icon: IconComponent };

  // One row per spawnable app surface, each named by its command and listed
  // alphabetically by that title. Six ids are the chorded spawn commands;
  // New diagram / New slide deck are the chordless catalog entries
  // runCommand also routes (App.svelte).
  const APP_ROW_ICONS: Record<string, IconComponent> = {
    "app.dashboard.open": ChartNoAxesColumn,
    "app.diagram.new": Shapes,
    "app.draft.new": FileText,
    "app.files.toggle": Folder,
    "app.graph.toggle": Network,
    "app.slides.new": Presentation,
    "app.terminal.teamWork": Users,
    "app.terminal.toggle": Terminal,
  };
  const appRows: AppRow[] = Object.entries(APP_ROW_ICONS)
    .map(([id, icon]) => ({ id, title: commandTitle(id), icon }))
    .sort((a, b) => a.title.localeCompare(b.title));
  const availableAppRows = $derived(appRows.filter((row) =>
    windowModeAllowsCommand(row.id, ui) && dispatchAllowsCommand(row.id, windowCaps),
  ));

  function runAppRow(id: string): void {
    closePaneHamburgerMenu();
    dispatchCommand(id);
  }
  // Single-pane layouts hide the focus highlight: it's only useful
  // when there's more than one pane to disambiguate. Re-derives on
  // every layout mutation so the highlight reappears the moment a
  // split is added and disappears the moment the second pane closes.
  const viewLayout = $derived(activeLayout());
  const multiPane = $derived.by(() => {
    void viewLayout.rootId;
    return Object.values(viewLayout.nodes).some((n) => n.kind === "split");
  });
  const isFocused = $derived(multiPane && viewLayout.activePaneId === pane.id);
  // In the window tab bar mode no pane draws its strip in place. The active
  // pane's strip element moves into the bar, keeping every handler here, and
  // every other pane's strip is hidden, so a focus change never resizes a
  // pane. The active pane is read from the layout the window shows, so a
  // focus move staged in Hybrid Nav moves the strip with it.
  const barSlot = $derived(windowTabBar.on ? windowTabBar.slot : null);
  const stripInBar = $derived(barSlot !== null && viewLayout.activePaneId === pane.id);
  // The sides of this pane on the window's edge, where it draws flush: no
  // margin, square corners, and the terminal's inset down to a hairline. A
  // docked file browser is a surface of its own, so the side it holds keeps
  // the gap a pane keeps from its neighbours.
  const edges = $derived(
    windowEdges(viewLayout, pane.id, {
      left: windowCaps.files && browserSidePanes.left,
      right: windowCaps.files && browserSidePanes.right,
    }),
  );
  // Whether the strip takes the top of the pane, so the body under it does
  // not reach the pane's top side.
  const stripInPlace = $derived(
    !windowTabBar.on && !stripAutoHidden && !(ui.terminalControl || tmuxPaneHere),
  );
  // In the desktop's title bar the strip's empty stretch drags the window;
  // Tauri's drag script reads the attribute on a direct press.
  const barDragRegion = $derived(stripInBar && isTauriDesktop() ? "" : undefined);
  // A strip that shows in the bar offers the bar a place for the window's
  // title, left of its actions.
  const titleSlotHere = $derived(stripInBar && !(ui.terminalControl || tmuxPaneHere));
  // Only the strip's tabs scroll; see tabStripScroll.svelte.ts. A new active
  // tab, a flip and a move into or out of the bar bring the active tab into
  // view.
  const stripScroll = new TabStripScroll();
  $effect(() => {
    void visibleActiveTabId;
    void visibleSide;
    // Only the strip in the bar fades its end (see the fade-end rule).
    stripScroll.endFade = stripInBar ? TAB_STRIP_END_FADE_PX : 0;
    untrack(() => stripScroll.reveal());
  });

  /// A drag held over a scroll button scrolls the tabs. The drop there lands
  /// past the last tab, as anywhere else off the tabs, so the strip shows no
  /// drop bar meanwhile.
  function onScrollButtonDrag(e: DragEvent, direction: -1 | 1): void {
    if (tmuxPaneHere || !isAcceptedDrag(e)) return;
    dropIndicator = -1;
    stripScroll.startDragScroll(direction);
  }

  function onScrollButtonDragLeave(e: DragEvent): void {
    const related = e.relatedTarget as Node | null;
    if (related && (e.currentTarget as Node).contains(related)) return;
    stripScroll.stopDragScroll();
  }
  // Drag state: highlight the tab strip while another pane's tab is being
  // dragged over it. Keyed by pane id so we don't bleed state between
  // panes that share this Svelte 5 component instance.
  let dropActive = $state(false);
  // The body zone the drag over this pane's body would drop into, or null
  // when the body takes nothing there.
  let bodyDropZone: PaneBodyDropZone | null = $state(null);
  // Index where a per-tab drop indicator (a thin vertical bar) is
  // currently shown. -1 means no indicator. We render a visual bar
  // before tab[idx]; idx === visibleTabs.length means "after the
  // last tab".
  let dropIndicator = $state<number>(-1);

  // No Cmd+S save keystroke. Autosave (debounced on idle +
  // tab-close + visibility hooks) is the canonical write path, so an
  // explicit save shortcut wouldn't pull its weight. Cmd+Shift+S
  // strikethrough is owned by the editor.

  function onKeyDown(e: KeyboardEvent): void {
    if (
      layout.activePaneId === pane.id &&
      e.ctrlKey &&
      e.altKey &&
      e.shiftKey &&
      !e.metaKey &&
      shortcutLetter(e) === "T"
    ) {
      e.preventDefault();
      reopenClosedTab();
    }
  }

  function onChanCommand(e: Event): void {
    if (viewLayout.activePaneId !== pane.id) return;
    // The reopen runs here rather than through App's command gate, so it
    // keeps the gate's rule itself: nothing acts under a cover or a dialog.
    if (appInputBlocked() || modalDialogOpen()) return;
    const detail = (e as CustomEvent<{ name?: string }>).detail;
    if (detail?.name !== "app.tab.reopenClosed") return;
    reopenClosedTab();
  }
  onMount(() => window.addEventListener("chan:command", onChanCommand));
  onDestroy(() => window.removeEventListener("chan:command", onChanCommand));

  // ----- drag & drop ------------------------------------------------------

  // Custom mimes for the kinds of drops a pane accepts:
  //   - intra-window tab move (drop from another pane's tab strip in
  //     the same window): TAB_DRAG_MIME carries `{fromPaneId, tabId}`,
  //     resolved against the local layout.
  //   - cross-window tab move (drop from another Tauri window on the
  //     same chan-app instance): CROSS_TAB_MIME carries the full
  //     payload needed to reconstruct the tab in the target window.
  //     EVERY tab kind crosses, each carrying what its kind needs; see
  //     crossWindowPayload, which is exhaustive over the Tab union.
  //   - file open (from the file tree): FILE_DRAG_MIME carries
  //     `{path}`.
  //
  // dragstart sets both TAB_DRAG_MIME and CROSS_TAB_MIME for every tab
  // so the same drag works whether the user drops in the same window
  // (intra) or another (cross). The receiver tries intra first; if
  // `fromPaneId` is not in its layout, it falls through to the cross
  // path. The source's dragend handler removes the tab if the drop
  // happened cross-window (intra moves already mutated the local
  // layout).
  const TAB_DRAG_MIME = "application/x-md-tab";
  const CROSS_TAB_MIME = "application/x-chan-tab+json";
  const FILE_DRAG_MIME = "application/x-md-file";
  type TabDragPayload = {
    fromPaneId: string;
    fromSide?: PaneSide;
    tabId: string;
    fromWindow?: string;
  };
  // Where each tab drag started, by tab id. The drag's dragend reads it rather
  // than the live `pane` prop: a drop that splits this pane at the layout root
  // destroys this component, the tab element keeps its dragend listener, and
  // by the time that fires the prop resolves through the root to the split.
  const activeDragSources = new Map<string, { paneId: string; side: PaneSide }>();
  // The drag's scope (window kind + workspace identity) is carried as a MIME
  // TYPE so a target can read it during `dragover` (when payload VALUES are
  // not readable). The human-readable scope carries `:`/`|`, which WKWebView
  // mangles in a MIME type, so it is hex-encoded (dragScopeMimeToken) into a
  // `[0-9a-f]` token that round-trips byte-identically through
  // `dataTransfer.types`. See windowDragScope + isTabDragScopeCompatible.
  const SCOPE_DRAG_MIME_PREFIX = "application/x-chan-tab-scope+";
  const scopeMime = (scope: string): string =>
    SCOPE_DRAG_MIME_PREFIX + dragScopeMimeToken(scope);
  /// This window's drag scope, computed from what the SPA loaded: the owning
  /// chan-library (`?lib=`), the window kind (standalone vs. workspace), and
  /// the active workspace's stable identity (`metadata_key`, falling back to the
  /// absolute `root`). Two windows of the same workspace in the same library
  /// resolve to the same scope; the opaque `?w=w-<hex>` window id is deliberately
  /// NOT used (it differs per window).
  const currentDragScope = (): string =>
    windowDragScope({
      libraryId: windowLibraryId(),
      standalone: !windowCaps.workspace,
      workspaceKey: workspace.info?.metadata_key ?? workspace.info?.root ?? null,
    });

  function dragHasType(e: DragEvent, mime: string): boolean {
    const types = e.dataTransfer?.types;
    if (!types) return false;
    const bag = types as unknown as {
      includes?: (value: string) => boolean;
      contains?: (value: string) => boolean;
      length: number;
      [index: number]: string;
    };
    if (typeof bag.includes === "function" && bag.includes(mime)) return true;
    if (typeof bag.contains === "function" && bag.contains(mime)) return true;
    for (let i = 0; i < bag.length; i += 1) {
      if (bag[i] === mime) return true;
    }
    return false;
  }

  function onDragStart(e: DragEvent, tabId: string, fromSide: PaneSide): void {
    const wasPressed = pendingTerminalPress?.tabId === tabId;
    clearPendingTerminalPress();
    draggedTerminalPress = null;
    // No tab is dragged while Hybrid Nav is up: the strip shows the draft's
    // placement, and a drop would move the layout's tab, not the one drawn.
    if (paneMode.active) return;
    if (tmuxPaneHere) {
      e.preventDefault();
      return;
    }
    if (!e.dataTransfer) return;
    // Keep the native drag stable: selecting here doubled Chrome's focus
    // report; dragend selects a source that is still in this pane.
    draggedTerminalPress = wasPressed ? { tabId, side: fromSide } : null;
    localTabDrag = { fromPaneId: pane.id, fromSide, tabId };
    tabDragInFlight = true;
    activeDragSources.set(tabId, { paneId: pane.id, side: fromSide });
    e.dataTransfer.effectAllowed = "move";
    // `fromWindow` is what actually separates an intra-window move from a
    // cross-window one: pane IDs are a per-window counter (tabs.svelte.ts
    // `id`) and COLLIDE across Tauri windows, so a stranger pane id can
    // match a same-id local pane. See isIntraWindowDrag.
    e.dataTransfer.setData(
      TAB_DRAG_MIME,
      JSON.stringify({ fromPaneId: pane.id, fromSide, tabId, fromWindow: sessionWindowId() }),
    );
    const t = paneTabs(pane, fromSide).find((tab) => tab.id === tabId);
    if (t) {
      e.dataTransfer.setData(CROSS_TAB_MIME, JSON.stringify(crossWindowPayload(t)));
    }
    // Stamp our drag scope as a type so the target can reject a cross-kind /
    // cross-workspace drop at dragover (no-drop cursor) and on drop. Non-empty
    // data avoids empty-value quirks; only the type string matters.
    e.dataTransfer.setData(scopeMime(currentDragScope()), "1");
  }

  /// Build the CROSS_TAB_MIME payload for a dragged tab. File tabs carry the
  /// path + view state; terminal tabs carry the re-attach fields. All standalone
  /// terminal windows share one `/terminal` tenant (one PTY registry), so a
  /// terminal payload with a live `terminalSessionId` lets the target window
  /// re-attach to the SAME PTY by id (a true MOVE) instead of spawning a fresh
  /// shell; the seq cursors + cwd mirror the source so the re-attach
  /// replays from where this window left off. No session (never spawned /
  /// exited) omits those fields so the target opens fresh. The view-state kinds
  /// (graph, file browser, dashboard) carry a `ser` snapshot from the session
  /// serializer, which the target rebuilds through the same restore path a
  /// reload uses.
  ///
  /// Every kind is enumerated deliberately. The catch-all this replaces
  /// returned `{ kind: "terminal" }` for anything unlisted, so dragging a graph
  /// tab to another window declared it a terminal: the target read a terminal
  /// with no session id, opened a FRESH terminal, and the accepted drop then
  /// closed the original in the source. A graph went in and a terminal came
  /// out.
  function crossWindowPayload(t: Tab): Record<string, unknown> {
    switch (t.kind) {
      case "file": {
        // The payload is text the operating system can read, so a draft's
        // tab travels as its server path and lifetime id, as a saved layout
        // holds it.
        const saved = persistedPath(t.path);
        return {
          kind: "file",
          path: saved.p,
          ...(saved.d ? { draftId: saved.d } : {}),
          mode: t.mode,
          inspectorOpen: t.inspectorOpen,
          outlineOpen: t.outlineOpen,
        };
      }
      case "terminal":
        return {
          kind: "terminal",
          title: t.title,
          group: t.group,
          cwd: t.cwd,
          // Everything else the tab carries, snapshotted by the session
          // serializer so the target rebuilds it the way a reload does.
          // What this drops, and why, is TERMINAL_MOVE_DECISIONS.
          ser: crossWindowTerminalSnapshot(t),
          ...(t.terminalSessionId
            ? {
                terminalSessionId: t.terminalSessionId,
                // The moved shell's real CHAN_TAB_NAME, so the target can decide
                // whether a conflict-forced rename leaves the env stale (warning).
                terminalEnvTabName: t.terminalEnvTabName,
              }
            : {
                // No session to re-attach, so the target starts a new shell and
                // says what did not move. Names only: the start command and the
                // environment belong to creating a session, and an environment
                // can hold secrets.
                left: [
                  "session",
                  ...(t.spawnCommand ? ["command"] : []),
                  ...(t.spawnEnv && Object.keys(t.spawnEnv).length > 0 ? ["environment"] : []),
                ],
              }),
        };
      case "extension":
        return {
          kind: "extension",
          extensionId: t.extensionId,
          title: t.title,
        };
      case "graph":
      case "browser":
      case "dashboard":
        return { kind: t.kind, ser: crossWindowTabSnapshot(t) };
      default: {
        // Exhaustiveness, deliberately not a fallback: a NEW tab kind must
        // decide HERE how it crosses a window. A catch-all would let one
        // inherit the terminal mislabel in silence.
        const unhandled: never = t;
        return unhandled;
      }
    }
  }

  /// Fired on the SOURCE element after the drop completes (anywhere).
  /// `dropEffect === "move"` means a target accepted; for an
  /// intra-window move, the layout was already mutated by
  /// moveTab/reorderTab and the tab is no longer here. If the tab is
  /// still in this pane after a successful move, the drop must have
  /// landed in another window - close it locally so the visual
  /// matches the cross-window result.
  function onDragEnd(e: DragEvent, tabId: string): void {
    clearPendingTerminalPress();
    const draggedPress = draggedTerminalPress?.tabId === tabId ? draggedTerminalPress : null;
    draggedTerminalPress = null;
    localTabDrag = null;
    tabDragInFlight = false;
    const source = activeDragSources.get(tabId);
    activeDragSources.delete(tabId);
    if (!source || paneMode.stale) return;
    const movedOut = shouldCloseTabAfterDragEnd(source.paneId, tabId, e.dataTransfer?.dropEffect, source.side);
    const node = layout.nodes[source.paneId];
    if (node?.kind === "leaf" && draggedPress && !movedOut && allPaneTabs(node).some((tab) => tab.id === tabId)) {
      if (layout.activePaneId !== node.id || paneActiveTabId(node, draggedPress.side) !== tabId) {
        selectTabInPane(node.id, tabId);
      }
    }
    if (!movedOut) return;
    // The pane the drag began in is one the window drew, the draft's while
    // Hybrid Nav is up, so the tab is found as its close finds it.
    const t = tabNamedInPane(source.paneId, tabId);
    if (!t) return;
    if (t.kind === "terminal") {
      // Cross-window MOVE: the target window re-attached to this SAME live PTY
      // (shared `/terminal` registry), or, for a tab with no session, opened a
      // new shell from its snapshot. Remove the source tab WITHOUT killing
      // anything. `markTerminalMovingOut` makes the close-sink skip the WS
      // `close` frame and keep the Rich Prompt draft the moved tab names;
      // `force` skips the "live terminal still running, close anyway?" confirm
      // (a move is not a destroy, and a tab with no session runs nothing).
      markTerminalMovingOut(tabId);
      void closeTab(source.paneId, tabId, { force: true });
      return;
    }
    if (t.kind === "file") {
      // Same distinction one kind over: the target window now owns this file,
      // so the source must let it go without running the draft promote /
      // discard flow, which would delete or relocate the file mid-move.
      void closeFileTabAfterMove(source.paneId, tabId);
      return;
    }
    void closeTab(source.paneId, tabId);
  }

  /// Open a cross-window tab payload in this pane. Used by the
  /// drop handlers when the intra-window check fails (the source
  /// pane belongs to a different window). Drop position is not
  /// honoured for cross-window drops; the user can reorder within
  /// the strip afterwards.
  function acceptCrossWindowTab(payload: string): boolean {
    let parsed: {
      kind?: string;
      path?: string;
      draftId?: string;
      title?: string;
      terminalSessionId?: string;
      extensionId?: string;
      terminalEnvTabName?: string;
      group?: string;
      cwd?: string;
      ser?: SerTab;
      left?: unknown;
      mode?: string;
      inspectorOpen?: boolean;
      outlineOpen?: boolean;
    };
    try {
      parsed = JSON.parse(payload);
    } catch {
      return false;
    }
    // The view-state kinds rebuild from their session snapshot. A snapshot this
    // build cannot rebuild (a peer window on another version) returns false so
    // the drop is refused and the source keeps its tab.
    if (
      parsed.kind === "graph" ||
      parsed.kind === "browser" ||
      parsed.kind === "dashboard"
    ) {
      if (!parsed.ser) return false;
      return adoptCrossWindowTab(pane.id, parsed.ser) !== null;
    }
    if (parsed.kind === "terminal") {
      // A payload carrying a live `terminalSessionId` is a session-preserving
      // MOVE: re-attach to that SAME PTY in the shared `/terminal` registry,
      // keeping its name.
      if (parsed.terminalSessionId) {
        reattachTerminalInPane(pane.id, {
          terminalSessionId: parsed.terminalSessionId,
          title: parsed.title,
          terminalEnvTabName: parsed.terminalEnvTabName,
          group: parsed.group,
          cwd: parsed.cwd,
          // Absent from a window on an older build; the re-attach falls back
          // to the fields above rather than refusing the drop.
          ser: parsed.ser,
        });
        return true;
      }
      // No session: the source's shell exited or never started. The tab
      // arrives as a reload restores it, with a new shell, and this window
      // says what did not move.
      const moved = openMovedTerminalInPane(pane.id, {
        title: parsed.title,
        group: parsed.group,
        cwd: parsed.cwd,
        ser: parsed.ser,
      });
      if (!moved) return false;
      ui.status = movedTerminalStatus(moved.title, parsed.left);
      ui.statusKind = "persistent";
      return true;
    }
    if (parsed.kind === "extension" && parsed.extensionId) {
      // Reports its real outcome: openExtensionInPane rejects a malformed
      // extension id, and claiming success there would let the source close a
      // tab this window never created.
      return (
        openExtensionInPane(
          pane.id,
          parsed.extensionId,
          parsed.title?.trim() || parsed.extensionId,
        ) !== null
      );
    }
    if (!parsed.path) return false;
    // A path that holds the mark is refused, as it is in a saved layout.
    const path = revivedPath({ p: parsed.path, d: parsed.draftId });
    if (!path) return false;
    // The source's view of the file comes with it; a mode this build does
    // not pair with the path falls back to the default there.
    void openInPane(pane.id, path, {
      mode: parsed.mode as Mode | undefined,
      inspectorOpen: parsed.inspectorOpen === true,
      outlineOpen: parsed.outlineOpen === true,
    });
    return true;
  }

  function isAcceptedDrag(e: DragEvent): boolean {
    return (
      dragHasType(e, TAB_DRAG_MIME) ||
      dragHasType(e, CROSS_TAB_MIME) ||
      dragHasType(e, FILE_DRAG_MIME)
    );
  }

  /// A tab MOVE (vs a file-tree drag, which is same-window and always allowed).
  function isTabMoveDrag(e: DragEvent): boolean {
    return dragHasType(e, TAB_DRAG_MIME) || dragHasType(e, CROSS_TAB_MIME);
  }

  /// Whether a tab move is scope-compatible with THIS window: it must carry our
  /// own scope type, which the source stamped at dragstart. Same window, or a
  /// window of the same kind+workspace, shares the scope (present → allowed);
  /// terminal↔workspace and different-workspace drags carry a different scope
  /// (absent → rejected). Blocks the cross-window drags that misbehave today.
  function isTabDragScopeCompatible(e: DragEvent): boolean {
    return dragHasType(e, scopeMime(currentDragScope()));
  }

  function rejectTabMoveDrag(e: DragEvent): void {
    if (e.dataTransfer) e.dataTransfer.dropEffect = "none";
    dropActive = false;
    dropIndicator = -1;
  }

  function onDragOver(e: DragEvent): void {
    if (tmuxPaneHere || !isAcceptedDrag(e)) return;
    // Disallowed cross-window tab move (different kind / workspace): leave it
    // un-prevented so the browser shows the no-drop cursor. File drags pass.
    if (isTabMoveDrag(e) && !isTabDragScopeCompatible(e)) {
      rejectTabMoveDrag(e);
      return;
    }
    e.preventDefault();
    if (e.dataTransfer) {
      e.dataTransfer.dropEffect = isTabMoveDrag(e) ? "move" : "copy";
    }
    dropActive = true;
  }

  function onDragLeave(e: DragEvent): void {
    // Only clear the highlight when the cursor truly leaves the tab strip,
    // not when it crosses into a child element.
    const related = e.relatedTarget as Node | null;
    if (!related || !(e.currentTarget as Node).contains(related)) {
      dropActive = false;
      dropIndicator = -1;
    }
  }

  function tabDragPayload(e: DragEvent): TabDragPayload | null {
    const raw = e.dataTransfer?.getData(TAB_DRAG_MIME);
    if (!raw) return null;
    try {
      const parsed = JSON.parse(raw) as {
        fromPaneId?: string;
        fromSide?: PaneSide;
        tabId?: string;
        fromWindow?: string;
      };
      if (!parsed.fromPaneId || !parsed.tabId) return null;
      return {
        fromPaneId: parsed.fromPaneId,
        fromSide: parsed.fromSide === "a" || parsed.fromSide === "b" ? parsed.fromSide : undefined,
        tabId: parsed.tabId,
        fromWindow: parsed.fromWindow,
      };
    } catch {
      return null;
    }
  }

  /// True when a tab-drag originated in THIS window. The discriminator is
  /// the originating window, NOT the pane id: pane ids are a per-window
  /// counter (tabs.svelte.ts `id`), so a cross-window drag's stranger
  /// pane id can collide with a same-id pane that happens to exist here.
  /// Relying on pane-id presence would send a cross-window drop down the intra
  /// moveTab path, which no-ops on the foreign tab while the source still
  /// closes on dragend, so the tab would vanish instead of moving.
  function isIntraWindowDrag(fromWindow: string | undefined): boolean {
    return fromWindow === sessionWindowId();
  }

  /// The body zone a drag over this pane's body drops into, or null for this
  /// pane's own tab over its own centre, which stays where it is. Only a tab
  /// from this window splits the pane, so only its drag meets the edge bands:
  /// a tab from another window is rebuilt as a tab and a file-tree file opens
  /// as one, and for either the whole body is the centre. So is an empty
  /// side's body, which a drop fills and never splits.
  function bodyDropZoneFor(e: DragEvent): PaneBodyDropZone | null {
    const local = isTabMoveDrag(e) && localTabDrag !== null && paneInThisWindow(localTabDrag.fromPaneId);
    let zone: PaneBodyDropZone = "centre";
    if (local && visibleTabs.length > 0) {
      const rect = (e.currentTarget as HTMLElement).getBoundingClientRect();
      zone = paneBodyDropZone(e.clientX - rect.left, e.clientY - rect.top, rect.width, rect.height);
    }
    return zone === "centre" && local && isSamePaneDrag() ? null : zone;
  }

  // The body takes the three drags the strip takes, wherever nothing inside
  // it took the drag first. The zone is judged afresh at every dragover: the
  // capture listener clears it on the way down, and the bubble listener sets
  // it on the way up only when no surface inside the body cancelled or
  // stopped the dragover (the file tree's rows take a move between folders
  // that way). The drop is then handled on the way down, in the capture
  // phase, from that zone, so the pane acts on the drops it took at dragover
  // and no surface under it acts on the same drop. A file-tree drag over an
  // editor, the Rich Prompt's composer among them, is the editor's: the drag
  // carries the file's path as text for an editor to type, so the body sets
  // no zone there and CodeMirror takes the drop as it does anywhere else. A
  // drag of none of the three, an OS file among them, sets no zone either and
  // passes through untouched to the terminal or editor that takes it.
  function onBodyDragOverCapture(): void {
    bodyDropZone = null;
  }

  /// Whether `target` is inside a CodeMirror editor: a document's editor or
  /// the Rich Prompt's composer, the text surfaces a file-tree drag types its
  /// path into.
  function inEditor(target: EventTarget | null): boolean {
    return target instanceof Element && target.closest(".cm-editor") !== null;
  }

  function onBodyDragOver(e: DragEvent): void {
    if (tmuxPaneHere || e.defaultPrevented || !isAcceptedDrag(e)) return;
    if (!isTabMoveDrag(e) && inEditor(e.target)) return;
    // A tab from another kind of window or another workspace keeps the
    // no-drop cursor, as on the strip.
    if (isTabMoveDrag(e) && !isTabDragScopeCompatible(e)) {
      rejectTabMoveDrag(e);
      return;
    }
    const zone = bodyDropZoneFor(e);
    if (zone === null) {
      if (e.dataTransfer) e.dataTransfer.dropEffect = "none";
      return;
    }
    e.preventDefault();
    e.stopPropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = isTabMoveDrag(e) ? "move" : "copy";
    bodyDropZone = zone;
  }

  function onBodyDragLeave(e: DragEvent): void {
    const related = e.relatedTarget as Node | null;
    if (!related || !(e.currentTarget as Node).contains(related)) {
      bodyDropZone = null;
    }
  }

  function onBodyDropCapture(e: DragEvent): void {
    // A drop ends the drag here, before the source's dragend, which a source
    // pane collapsed by this very drop may not deliver.
    tabDragInFlight = false;
    const zone = bodyDropZone;
    bodyDropZone = null;
    if (zone === null || tmuxPaneHere) return;
    // The centre drops as past the strip's last tab. This pane's own tab
    // never gets here: the body refused it at dragover, so no drop fires.
    if (zone === "centre") {
      if (dropIntoPane(e, { at: "end" })) e.stopPropagation();
      return;
    }
    // Only a tab from this window meets an edge. A cross-window split is not
    // supported (`acceptCrossWindowTab` adds a tab, not a split), so the
    // intra-window check both avoids the id-collision false positive and
    // keeps that boundary.
    const payload = tabDragPayload(e);
    if (
      !payload ||
      !isIntraWindowDrag(payload.fromWindow) ||
      !paneInThisWindow(payload.fromPaneId)
    )
      return;
    e.preventDefault();
    e.stopPropagation();
    markLocalTabDrop(payload.fromPaneId, payload.tabId, payload.fromSide);
    detachTabToPaneEdge(payload.fromPaneId, payload.tabId, pane.id, zone);
  }

  // A drag cancelled over the body, or ended by a drop elsewhere, leaves no
  // highlight behind.
  onMount(() => {
    const clearBodyDropZone = () => {
      bodyDropZone = null;
    };
    document.addEventListener("dragend", clearBodyDropZone);
    return () => document.removeEventListener("dragend", clearBodyDropZone);
  });

  /// Compute the insertion index for a drop with cursor position `clientX`
  /// over a tab element. We split the tab in half: drop on the left half
  /// → insert before; right half → insert after.
  function indicatorIndexFor(tabIdx: number, e: DragEvent): number {
    const el = e.currentTarget as HTMLElement;
    const r = el.getBoundingClientRect();
    return e.clientX < r.left + r.width / 2 ? tabIdx : tabIdx + 1;
  }

  /// Is the current drag from a tab in THIS pane? Affects both the
  /// visual indicator and the drop semantics: same-pane drops use a
  /// "drop on tab T = land at slot T" rule (a swap-like reorder, no
  /// half-tab logic), because users naturally expect dropping on a tab
  /// to displace it. Cross-pane drops keep the precise "insert before
  /// or after this tab" semantic since insertion between tabs is the
  /// useful action there.
  function isSamePaneDrag(): boolean {
    return (
      localTabDrag !== null &&
      localTabDrag.fromPaneId === pane.id &&
      localTabDrag.fromSide === visibleSide
    );
  }

  function onTabDragOver(e: DragEvent, tabIdx: number): void {
    if (tmuxPaneHere || !isAcceptedDrag(e)) return;
    // Disallowed cross-window tab move: bail before preventDefault so the
    // browser shows the no-drop cursor and no insertion indicator appears.
    // Returning before stopPropagation lets the strip-level handler also
    // reject it consistently. File drags pass.
    if (isTabMoveDrag(e) && !isTabDragScopeCompatible(e)) {
      rejectTabMoveDrag(e);
      return;
    }
    e.preventDefault();
    e.stopPropagation(); // don't let the strip-level handler also fire
    if (e.dataTransfer) {
      e.dataTransfer.dropEffect = isTabMoveDrag(e) ? "move" : "copy";
    }
    dropActive = true;
    // Same-pane drops use the target's final index. Account for removing
    // the source when locating that slot in the current strip.
    const from = isSamePaneDrag()
      ? visibleTabs.findIndex((tab) => tab.id === localTabDrag!.tabId)
      : -1;
    dropIndicator = from < 0
      ? indicatorIndexFor(tabIdx, e)
      : from < tabIdx ? tabIdx + 1 : tabIdx;
  }

  /// Whether a `fromPaneId` belongs to this window's layout. Cross-
  /// window drops carry a `fromPaneId` that doesn't exist in the
  /// receiving window; we use that to distinguish.
  function paneInThisWindow(paneId: string): boolean {
    const n = layout.nodes[paneId];
    return !!n && n.kind === "leaf";
  }

  /// Where a drop lands among the visible side's tabs: on the tab at `index`
  /// (a tab from elsewhere is inserted at `insertAt`, by the pointer's half of
  /// that tab), or past the strip's last tab, where the body's centre drops
  /// too.
  type PaneDropPlace = { at: "tab"; index: number; insertAt: number } | { at: "end" };

  /// The one drop rule of the strip and the body's centre, for this pane's
  /// visible side: a tab from this window moves here, a tab from another
  /// window of this scope is rebuilt here, and a file-tree file opens here.
  /// Claiming is `preventDefault`, whose "move" effect tells the source to let
  /// its tab go; returns whether the drop was claimed.
  function dropIntoPane(e: DragEvent, place: PaneDropPlace): boolean {
    const dt = e.dataTransfer;
    if (!dt) return false;
    // Tab move takes precedence over file open if both are present.
    const tabRaw = dt.getData(TAB_DRAG_MIME);
    if (tabRaw) {
      try {
        const { fromPaneId, fromSide, tabId, fromWindow } = JSON.parse(tabRaw) as TabDragPayload;
        if (isIntraWindowDrag(fromWindow) && paneInThisWindow(fromPaneId)) {
          e.preventDefault();
          markLocalTabDrop(fromPaneId, tabId, fromSide);
          if (fromPaneId === pane.id && (fromSide ?? visibleSide) === visibleSide) {
            // Dropped on tab T, the source lands at position T in the final
            // array: no half-tab logic, so either half of the target makes
            // the same swap. Dropped past the last tab (the strip's
            // background or actions area), it moves to the end, so dragging
            // the leftmost tab rightward past the last one does the obvious
            // thing instead of nothing.
            const to = place.at === "tab" ? place.index : Math.max(0, visibleTabs.length - 1);
            reorderTab(pane.id, tabId, to, visibleSide);
          } else {
            moveTab(fromPaneId, tabId, pane.id, place.at === "tab" ? place.insertAt : undefined, {
              fromSide,
              toSide: visibleSide,
            });
          }
          return true;
        }
        // Fall through to cross-window path: the drag is from another
        // window (its pane id may coincidentally match a local one).
      } catch {
        // malformed payload; fall through.
      }
    }
    const crossRaw = dt.getData(CROSS_TAB_MIME);
    if (crossRaw) {
      // Reject a cross-window drop from a different kind/workspace (no
      // preventDefault ⇒ dropEffect "none" ⇒ the source keeps its tab).
      if (!isTabDragScopeCompatible(e)) return false;
      // Adopt FIRST and only claim the drop if it worked: preventDefault is
      // what makes dropEffect "move", which is what tells the source to close
      // its tab. Accepting before knowing would destroy a tab this window
      // failed to rebuild.
      if (!acceptCrossWindowTab(crossRaw)) return false;
      e.preventDefault();
      return true;
    }
    const fileRaw = dt.getData(FILE_DRAG_MIME);
    if (fileRaw) {
      e.preventDefault();
      try {
        const { path } = JSON.parse(fileRaw) as { path: string };
        if (path) void openInPane(pane.id, path);
      } catch {
        // ignore
      }
      return true;
    }
    return false;
  }

  function onTabDrop(e: DragEvent, tabIdx: number): void {
    tabDragInFlight = false;
    if (!e.dataTransfer || tmuxPaneHere) return;
    dropActive = false;
    dropIndicator = -1;
    // A claimed drop stops here, so the strip's own handler does not take it
    // again.
    if (dropIntoPane(e, { at: "tab", index: tabIdx, insertAt: indicatorIndexFor(tabIdx, e) })) {
      e.stopPropagation();
    }
  }

  function onDrop(e: DragEvent): void {
    dropActive = false;
    dropIndicator = -1;
    if (tmuxPaneHere) return;
    dropIntoPane(e, { at: "end" });
  }
</script>

<!--
  Shell profiles, rendered directly beneath the hamburger's "New terminal" row
  as indented siblings rather than a submenu: one click to a named shell, and
  the plain row above still spawns the default. Each row is an option of the
  launcher's New terminal with profile, which routes through the command the
  plain row and the chord use, so a picked shell still gets the
  workspace-root guard and the resolved spawn cwd.

  Nothing renders when the server offers fewer than two profiles: with one
  shell there is nothing to choose, and an empty list means an older server
  with no `/api/terminal/shells`.
-->
{#snippet terminalProfileRows()}
  {@const options = choiceOptions("app.terminal.profile")}
  {#if options.length > 1}
    {#each options as option (option.id)}
      <li>
        <button
          role="menuitem"
          class="menu-row-indent"
          disabled={paneMode.active}
          onclick={() => runChoiceOption(option)}
          title={shellProfiles().find((profile) => profile.id === option.id)?.program}
        >
          <span class="menu-row-label">{option.label}</span>
          {#if option.id === defaultShellProfileId()}
            <span class="menu-row-chord">default</span>
          {/if}
        </button>
      </li>
    {/each}
  {/if}
{/snippet}

<!--
  A scroll button of the tab strip, one on each side of the tabs while they
  overflow. It stays out of the Tab order and a press on it leaves focus where
  it is. At its end it reads as disabled through aria-disabled and stays a
  live target, since engines differ on which mouse and drag events a
  `disabled` button swallows: a drag paused over it still reaches the strip,
  which takes the drop past the last tab.
-->
{#snippet scrollButton(direction: -1 | 1)}
  {@const label = direction < 0 ? "Scroll tabs left" : "Scroll tabs right"}
  {@const enabled = direction < 0 ? stripScroll.back : stripScroll.forward}
  <button
    type="button"
    class="tab-scroll-button"
    class:left={direction < 0}
    class:right={direction > 0}
    tabindex="-1"
    title={label}
    aria-label={label}
    aria-disabled={!enabled}
    {@attach stripScroll.button}
    onmousedown={(e) => e.preventDefault()}
    onclick={() => {
      if (enabled) stripScroll.page(direction);
    }}
    ondragenter={(e) => onScrollButtonDrag(e, direction)}
    ondragover={(e) => onScrollButtonDrag(e, direction)}
    ondragleave={onScrollButtonDragLeave}
  >
    {#if direction < 0}
      <ChevronLeft size={16} strokeWidth={2} aria-hidden="true" />
    {:else}
      <ChevronRight size={16} strokeWidth={2} aria-hidden="true" />
    {/if}
  </button>
{/snippet}

<svelte:window onkeydown={onKeyDown} />

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<div
  class="pane"
  class:focused={isFocused}
  class:sole={!multiPane}
  class:has-strip={stripInPlace}
  class:edge-top={edges.top}
  class:edge-right={edges.right}
  class:edge-bottom={edges.bottom}
  class:edge-left={edges.left}
  class:wobble={wobbleActive}
  class:sideFlipActive={sideFlipActive}
  class:sideFlipHorizontal={sideFlipAxis === "horizontal"}
  class:sideFlipVertical={sideFlipAxis === "vertical"}
  class:pane-mode-stale={paneMode.stale}
  bind:this={paneEl}
  style:--pane-side-flip-start={sideFlipStartTransform}
  style:--pane-side-flip-back={sideFlipBackTransform}
  data-focus-color={focusColorForWindow()}
  data-pane-id={pane.id}
  onmousedown={(e) => {
    if (paneMode.stale) return;
    if (e.button === 2 && keepsRightPressFocus(e.target)) return;
    if (!(e.button === 0 && pendingTerminalPress)) {
      setActivePane(pane.id);
      // A dock can own file commands while this pane is already focused,
      // so a press must activate its browser even without a focus change.
      if (!paneMode.active && active?.kind === "browser") fbActivateInstance(`fb-tab-${active.id}`);
    }
  }}
  onanimationend={(e) => {
    // Svelte scopes keyframe names (svelte-<hash>-pane-wobble-once), so a
    // strict equality against the source name never matches in a real
    // browser; substring-match instead. No other keyframe name contains
    // these as a substring.
    if (e.animationName.includes("pane-wobble-once")) wobbleActive = false;
    if (e.animationName.includes("pane-side-flip")) sideFlipActive = false;
  }}
  role="region"
  aria-label="editor pane"
>
  <div class="pane-card">
    <div class="pane-card-inner" data-side-label={visibleSide.toUpperCase()}>
      <div class="pane-card-face">
  <!-- svelte-ignore a11y_interactive_supports_focus -->
  <div
    class="tabs"
    class:drop-active={dropActive}
    class:control-hidden={ui.terminalControl || tmuxPaneHere}
    class:auto-hidden={stripAutoHidden && !stripInBar}
    class:bar-hidden={windowTabBar.on && !stripInBar}
    class:in-bar={stripInBar}
    class:bar-stale={stripInBar && paneMode.stale}
    data-tauri-drag-region={barDragRegion}
    {@attach portalTo(stripInBar ? barSlot : null)}
    role="tablist"
    ondragover={onDragOver}
    ondragleave={onDragLeave}
    ondrop={onDrop}
    onmousedown={(e) => {
      if (e.button === 0 && (e.target as Element | null)?.closest(".dead-zone")) {
        e.preventDefault();
        setActivePane(pane.id);
        if (active?.kind === "terminal" || active?.kind === "file" || active?.kind === "browser") bumpTabFocusPulse();
        else if (!active) paneEl?.querySelector<HTMLElement>(".welcome")?.focus({ preventScroll: true });
      }
      // The browser blurs the current surface on a right press in empty
      // strip space, or focuses an action button before its native menu.
      if (e.button === 2 && !(e.target as Element | null)?.closest(".tab")) e.preventDefault();
    }}
    oncontextmenu={(e) => {
      if ((e.target as Element | null)?.closest(".tab, .actions")) return;
      openPaneContextAt(e);
    }}
  >
    {#if stripScroll.overflow}
      {@render scrollButton(-1)}
    {/if}
    <!-- The tabs' own viewport: only it scrolls, so the actions after it
         stay at the strip's end. In the desktop's title bar the space
         between tabs drags the window, as the strip's own does. -->
    <div
      class="tab-scroll"
      class:fade-end={stripInBar && stripScroll.forward}
      style:--tab-strip-end-fade={`${TAB_STRIP_END_FADE_PX}px`}
      data-tauri-drag-region={barDragRegion}
      {@attach stripScroll.attach}
    >
    <div class="tab-row" data-tauri-drag-region={barDragRegion}>
    {#each visibleTabs as t, i (t.id)}
      {@const label = tabLabelInPane(t, visibleTabs, browserCtxFor(t))}
      {@const visual = t.kind === "terminal" ? programVisual(t.programStatus) : null}
      {@const attention = visual?.attention}
      {#if dropIndicator === i}
        <div class="drop-bar" aria-hidden="true"></div>
      {/if}
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="tab"
        class:active={t.id === visibleActiveTabId}
        class:staged={paneModeStagedSet.has(t.id)}
        class:stale={paneMode.stale && paneModeStagedSet.has(t.id)}
        tabindex="-1"
        onmousedown={(e) => {
          if (paneMode.stale) return;
          const outer = e.currentTarget;
          const button = e.button;
          // Native mouse focus must finish before the gesture's owner takes
          // the keyboard. A selecting press reuses the surface focus pulse.
          setTimeout(() => {
            const label = outer.querySelector<HTMLElement>(".tab-label");
            if (paneMode.stale || (document.activeElement !== outer &&
                (button === 0 || document.activeElement !== label))) return;
            if (button !== 0) {
              bumpTabFocusPulse();
              void focusLabelWithoutSurface(outer, t.id);
            } else {
              label?.focus({ preventScroll: true });
            }
          }, 0);
          if (t.kind === "terminal" && e.button === 0) {
            pendingTerminalPress = { tabId: t.id, side: visibleSide };
            return;
          }
          // Other buttons retain their press-time selection.
          clearPendingTerminalPress();
          selectTabInPane(pane.id, t.id);
          if (t.kind === "terminal") setTerminalActivity(t, false);
          if (t.kind === "terminal" || t.kind === "file") bumpTabFocusPulse();
        }}
        onmouseup={(e) => {
          if (e.button !== 0) return;
          if (t.kind === "terminal") {
            if (pendingTerminalPress?.tabId !== t.id || pendingTerminalPress.side !== visibleSide) return;
            clearPendingTerminalPress();
            if (paneMode.stale || !allPaneTabs(pane).some((tab) => tab.id === t.id)) return;
            // The strip's mousedown default focuses it before this one pulse.
            // Keep that default so native tab dragstart still works.
            selectTabInPane(pane.id, t.id);
            setTerminalActivity(t, false);
          } else if (t.kind === "file" || t.kind === "browser") {
            // The press's default action focused the strip after the press
            // pulse; take the keyboard back to the surface.
            bumpTabFocusPulse();
          }
        }}
        oncontextmenu={(e) => {
          if (paneMode.stale) return;
          clearPendingTerminalPress();
          e.preventDefault();
          e.stopPropagation();
          selectTabInPane(pane.id, t.id);
          if (t.kind === "terminal") setTerminalActivity(t, false);
          focusLayoutOnThisPane();
          openTabMenu(t.id, {
            left: e.clientX,
            top: e.clientY,
            right: e.clientX,
            bottom: e.clientY,
          });
          void focusLabelWithoutSurface(e.currentTarget, t.id);
        }}
        title={tabTooltip(t)}
        draggable={!paneMode.active}
        ondragstart={(e) => onDragStart(e, t.id, visibleSide)}
        ondragend={(e) => onDragEnd(e, t.id)}
        ondragover={(e) => onTabDragOver(e, i)}
        ondrop={(e) => onTabDrop(e, i)}
      >
        <div
          class="tab-label"
          role="tab"
          tabindex={paneMode.stale ? -1 : 0}
          aria-selected={t.id === visibleActiveTabId}
          aria-disabled={paneMode.stale}
          onkeydown={(e) => {
            if (appInputBlocked() || modalDialogOpen()) return;
            if (paneMode.active || e.ctrlKey || e.metaKey || e.altKey || (e.key !== "Enter" && e.key !== " ")) return;
            e.preventDefault();
            e.stopPropagation();
            clearPendingTerminalPress();
            selectTabInPane(pane.id, t.id);
            if (t.kind === "terminal") setTerminalActivity(t, false);
          }}
        >
          <!-- Spinner appears while the file is still loading from
               disk; once loaded the tab leads with a kind icon (User
               for contacts, FileText otherwise) so the row reads
               scannably. -->
          {#if t.kind === "file" && t.loading}
            <span class="marker spinner" aria-hidden="true"></span>
          {:else if t.kind === "file"}
            <span class="tab-icon" aria-hidden="true">
              {#if contactPaths.has(t.path)}
                <User size={14} strokeWidth={1.75} />
              {:else if isExcalidraw(t.path)}
                <Shapes size={14} strokeWidth={1.75} />
              {:else}
                <FileText size={14} strokeWidth={1.75} />
              {/if}
            </span>
          {:else if t.kind === "terminal"}
            <span
              class="tab-icon program-activity"
              data-program-activity={visual?.activity ?? "icon"}
              role="img"
              aria-label={visual?.activity === "ring" ? `${label}: working, ${visual.progress}%` : visual?.activity === "spinner" ? `${label}: working` : `${label}: terminal`}
              title={visual?.activity === "ring" ? `${label}: working, ${visual.progress}%` : visual?.activity === "spinner" ? `${label}: working` : `${label}: terminal`}
            >
              {#if visual?.activity === "ring"}
                <!-- A pie inside a ring: the sector is a circle stroked as wide
                     as its diameter, so its dash length is the progress. -->
                <svg class="program-progress" width="14" height="14" viewBox="0 0 14 14" aria-hidden="true">
                  <circle cx="7" cy="7" r="6" fill="none" stroke="currentColor" stroke-width="1.3" />
                  <circle cx="7" cy="7" r="1.95" fill="none" stroke="currentColor" stroke-width="3.9" pathLength="100" stroke-dasharray={String(visual.progress) + " 100"} transform="rotate(-90 7 7)" />
                </svg>
              {:else if visual?.activity === "spinner"}
                <!-- The Terminal icon's prompt with its underscore being typed. -->
                <svg class="program-typing" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="m4 17 6-6-6-6" />
                  <path class="cursor" d="M12 19h8" />
                </svg>
              {:else}
                <Terminal size={14} strokeWidth={1.75} aria-hidden="true" />
              {/if}
            </span>
            {#if t.broadcastEnabled}
              {@const reach = terminalBroadcastReachCount(t)}
              <span
                class="broadcast-marker"
                title={`Broadcasting to ${reach} tab(s)`}
                aria-label={`Broadcasting to ${reach} tab(s)`}
              >
                <Radio size={13} strokeWidth={1.9} aria-hidden="true" />
              </span>
            {/if}
          {:else if t.kind === "graph"}
            <span class="tab-icon" aria-hidden="true">
              <Network size={14} strokeWidth={1.75} />
            </span>
          {:else if t.kind === "browser"}
            <span class="tab-icon" aria-hidden="true">
              <Folder size={14} strokeWidth={1.75} />
            </span>
          {:else if t.kind === "extension"}
            <span class="tab-icon" aria-hidden="true">
              <Blocks size={14} strokeWidth={1.75} />
            </span>
          {/if}
          <!-- svelte-ignore a11y_no_static_element_interactions, a11y_click_events_have_key_events -->
          <span
            class="path"
            use:tabPathOverflow={label}
            aria-haspopup="menu"
            aria-expanded={tabMenu.openForTabId === t.id}
            onclick={(e) => {
              e.stopPropagation();
            }}
            oncontextmenu={(e) => {
              e.preventDefault();
              e.stopPropagation();
              selectTabInPane(pane.id, t.id);
              if (t.kind === "terminal") setTerminalActivity(t, false);
              focusLayoutOnThisPane();
              openTabMenu(t.id, {
                left: e.clientX,
                top: e.clientY,
                right: e.clientX,
                bottom: e.clientY,
              });
              void focusLabelWithoutSurface(e.currentTarget.closest<HTMLElement>(".tab")!, t.id);
            }}
          >{label}</span>
          {#if isDirty(t)}
            <span class="dirty unsaved" title="unsaved changes">●</span>
          {/if}
          {#if t.kind === "file" && (t.doc?.peers ?? 0) > 0}
            {@const peers = t.doc?.peers ?? 0}
            <span
              class="peers-pill"
              title={`${peers} collaborator(s) in this file`}
              aria-label={`${peers} collaborator(s) in this file`}
            >{peers}</span>
          {/if}
          {#if t.kind === "terminal"}
          <span class="program-attention-place" data-program-attention={attention ? (attention.state === "blocked" ? (attention.kind ?? "other") : attention.state) : (t.terminalActivity && !visual?.working ? "output" : "none")}>
          {#if attention && t.programStatus}
            <span
              class="program-attention"
              class:blocked={attention.state === "blocked"}
              class:error={attention.state === "error"}
              class:done={attention.state === "done"}
              role="img"
              title={`${label}: ${programSummary(attention, t.programStatus)}`}
              aria-label={`${label}: ${programSummary(attention, t.programStatus)}`}
            >
              {#if attention.state === "blocked" && attention.kind === "permission"}<Shield size={14} strokeWidth={2} aria-hidden="true" />
              {:else if attention.state === "blocked" && attention.kind === "question"}<CircleQuestionMark size={14} strokeWidth={2} aria-hidden="true" />
              {:else if attention.state === "blocked" && attention.kind === "auth"}<KeyRound size={14} strokeWidth={2} aria-hidden="true" />
              {:else if attention.state === "blocked"}<Pause size={14} strokeWidth={2} aria-hidden="true" />
              {:else if attention.state === "error"}<CircleAlert size={14} strokeWidth={2} aria-hidden="true" />
              {:else}<CircleCheck size={14} strokeWidth={2} aria-hidden="true" />{/if}
            </span>
          {:else if t.terminalActivity && !visual?.working}
            <span
              class="dirty activity"
              class:pulsing={t.terminalActivityPulsing}
              title="terminal output since last focus"
              aria-label="terminal output since last focus"
            >●</span>
          {/if}
          </span>
          {/if}
          {#if t.kind === "terminal" && (t.queueDepth ?? 0) > 0}
            <span
              class="queue-pill"
              title="queued terminal messages"
              aria-label="queued terminal messages"
            >{t.queueDepth}</span>
          {/if}
        </div>
        <button
          class="close"
          disabled={paneMode.stale}
          onclick={(e) => {
            e.stopPropagation();
            if (paneMode.stale) return;
            closeTab(pane.id, t.id);
          }}
          title="close"
          aria-label={`close ${label}`}
        >×</button>
      </div>
    {/each}
    {#if dropIndicator === visibleTabs.length}
      <div class="drop-bar" aria-hidden="true"></div>
    {/if}
    {#each paneModeStagedEditors as intent (intent.id)}
      {@const label = commandTitle(intent.kind === "diagram" ? "app.diagram.new" : "app.draft.new")}
      <div
        class="tab staged staged-editor"
        class:stale={paneMode.stale}
        aria-label={label}
      >
        <span class="tab-icon" aria-hidden="true">
          {#if intent.kind === "diagram"}
            <Shapes size={14} strokeWidth={1.75} />
          {:else}
            <FileText size={14} strokeWidth={1.75} />
          {/if}
        </span>
        <span class="path">{label}</span>
        <button
          class="close"
          disabled={paneMode.stale}
          onclick={(e) => {
            e.stopPropagation();
            paneModeRemoveStagedDraftEditor(intent.id);
          }}
          title={`remove ${label.toLowerCase()}`}
          aria-label={`remove ${label.toLowerCase()}`}
        >×</button>
      </div>
    {/each}
    </div>
    </div>
    {#if stripScroll.overflow}
      {@render scrollButton(1)}
    {/if}
    <!-- Top-bar dead zone: the empty stretch between the last tab and
         the hamburger actions. A spacer only; a press, drag or
         double-click there does nothing, except in the desktop's window
         tab bar, where it is the window's drag space. It keeps a minimum
         width while the tabs overflow, so the strip always has one. -->
    <div class="dead-zone" aria-hidden="true" data-tauri-drag-region={barDragRegion}></div>
    {#if titleSlotHere}
      <!-- The window tab bar moves the window's title in here while the
           window has tabs (see WindowTabBar.svelte). -->
      <div class="bar-title-slot" {@attach windowTabBarTitleSlot}></div>
    {/if}
    <div class="actions">
      <button
        class="side-toggle"
        class:side-toggle-flash={sideToggleFlashActive}
        disabled={paneMode.stale}
        onclick={() => flipHybrid(pane.id)}
        onanimationend={(e) => {
          if (e.animationName.includes("pane-side-toggle-flash")) sideToggleFlashActive = false;
        }}
        title={sideToggleTitle}
        aria-label={sideToggleTitle}
      >
        {visibleSide.toUpperCase()}
      </button>
      <!-- Pane chrome menu: command launcher, Hybrid Nav, workspace
           search (where the window can search) and, in the phone apps only,
           Reload window, away from Close pane; then the Apps spawn rows, the
           window's focus border colour, and Close pane last (launcher parity).
           Every row takes its words from the
           command it runs; the launcher row, which has no command, from the
           shortcut table. -->
      <HamburgerMenu
        bind:this={paneMenu}
        bind:open={paneMenuOpen}
        width={250}
        height={paneMenuHeight()}
        onBeforeOpen={closePaneContextMenus}
      >
        <li>
          <button role="menuitem" onclick={() => { dispatchCommand("app.launcher.toggle"); closePaneHamburgerMenu(); }}>
            <CommandIcon size={16} strokeWidth={1.75} aria-hidden="true" />
            <span class="menu-row-label">{launcherLabel}</span>
            <span class="menu-row-chord">{chordLabel("app.launcher.toggle")}</span>
          </button>
        </li>
        <li>
          <button role="menuitem" onclick={() => { closePaneHamburgerMenu(); enterPaneMode(); }}>
            <LayoutGrid size={16} strokeWidth={1.75} aria-hidden="true" />
            <span class="menu-row-label">{commandTitle("app.pane.mode")}</span>
            <span class="menu-row-chord">{chordLabel("app.pane.mode")}</span>
          </button>
        </li>
        {#if !ui.terminalOnly && dispatchAllowsCommand("app.search.toggle", windowCaps)}
          <li>
            <button role="menuitem" onclick={() => { dispatchCommand("app.search.toggle"); closePaneHamburgerMenu(); }}>
              <SearchIcon size={16} strokeWidth={1.75} aria-hidden="true" />
              <span class="menu-row-label">{commandTitle("app.search.toggle")}</span>
              <span class="menu-row-chord">{chordLabel("app.search.toggle")}</span>
            </button>
          </li>
        {/if}
        {#if phoneApp}
          <li>
            <button role="menuitem" onclick={doReloadPane}>
              <RefreshCw size={16} strokeWidth={1.75} aria-hidden="true" />
              <span class="menu-row-label">{commandTitle("app.window.reload")}</span>
              <span class="menu-row-chord">{chordLabel("app.window.reload")}</span>
            </button>
          </li>
        {/if}
        <!-- Spawn rows follow the same mode and capability gates as commands.
             They, the shell rows under New terminal and Close pane act on
             the layout, so none is offered while Hybrid Nav is up: the
             window shows the draft then, and the mode's own keys stage
             tabs and splits into it. -->
        <li class="sep" role="separator"></li>
        {#each availableAppRows as row (row.id)}
          {@const Icon = row.icon}
          <li>
            <button role="menuitem" disabled={paneMode.active} onclick={() => runAppRow(row.id)}>
              <Icon size={16} strokeWidth={1.75} aria-hidden="true" />
              <span class="menu-row-label">{row.title}</span>
              <span class="menu-row-chord">{chordLabel(row.id)}</span>
            </button>
          </li>
          {#if row.id === "app.terminal.toggle"}
            {@render terminalProfileRows()}
          {/if}
        {/each}
        <!-- In the phone apps, the `cs tunnel` listeners the app holds for
             this devserver, read as the menu opens; none elsewhere. -->
        <TunnelMenuRows onPicked={closePaneHamburgerMenu} />
        <li class="sep" role="separator"></li>
        <li class="menu-label">
          <Palette size={16} strokeWidth={1.75} aria-hidden="true" />
          <span>{commandTitle("app.pane.focusColor")}</span>
        </li>
        {#each choiceOptions("app.pane.focusColor") as option (option.id)}
          <li>
            <button role="menuitemradio" aria-checked={option.checked} onclick={() => runChoiceOption(option)}>
              <span class={`color-dot ${option.id}`} aria-hidden="true"></span>
              <span>{option.label}</span>
              {#if option.checked}
                <Check size={14} strokeWidth={2} aria-hidden="true" />
              {/if}
            </button>
          </li>
        {/each}
        <li class="sep" role="separator"></li>
        <li>
          <button role="menuitem" disabled={paneMode.active} onclick={() => { dispatchCommand("app.pane.kill"); closePaneHamburgerMenu(); }}>
            <X size={16} strokeWidth={1.75} aria-hidden="true" />
            <span class="menu-row-label">{commandTitle("app.pane.kill")}</span>
            <span class="menu-row-chord">{chordLabel("app.pane.kill")}</span>
          </button>
        </li>
      </HamburgerMenu>
      <HamburgerMenu
        bind:this={paneContextMenu}
        bind:open={paneContextMenuOpen}
        showTrigger={false}
        width={220}
        height={140}
        onBeforeOpen={closePaneHamburgerMenu}
      >
        <li>
          <button role="menuitem" onclick={doOpenCommands}>
            <CommandIcon size={16} strokeWidth={1.75} aria-hidden="true" />
            <span class="menu-row-label">{launcherLabel}</span>
            <span class="menu-row-chord">{chordLabel("app.launcher.toggle")}</span>
          </button>
        </li>
        <li class="sep" role="separator"></li>
        <li>
          <!-- Window-level reload, like a browser Cmd+R. The
               SPA-level chord in App.svelte and this menu entry both
               route through `reloadWindow()` (this one by way of
               `reloadWindowFromMenu()`, which says so on the status bar
               while it runs) so the affordance reads
               as "one action, two entry points". chan-desktop's
               Tauri-side binding stays as a defense-in-depth
               fallback. -->
          <button role="menuitem" onclick={doReloadPane}>
            <RefreshCw size={16} strokeWidth={1.75} aria-hidden="true" />
            <span class="menu-row-label">{commandTitle("app.window.reload")}</span>
            <span class="menu-row-chord">{chordLabel("app.window.reload")}</span>
          </button>
        </li>
        <!-- The phone apps' release builds have no inspector to open. -->
        {#if isTauriDesktop() && !isTauriMobileApp()}
          <li>
            <button role="menuitem" onclick={doOpenInspector}>
              <Bug size={16} strokeWidth={1.75} aria-hidden="true" />
              <span class="menu-row-label">{commandTitle("app.window.devtools")}</span>
              <span class="menu-row-chord">{inspectorChord ?? ""}</span>
            </button>
          </li>
        {/if}
      </HamburgerMenu>
    </div>
  </div>

  <div
    class="editor-wrap"
    class:body-drop-left={bodyDropZone === "left"}
    class:body-drop-right={bodyDropZone === "right"}
    class:body-drop-top={bodyDropZone === "top"}
    class:body-drop-bottom={bodyDropZone === "bottom"}
    class:body-drop-centre={bodyDropZone === "centre"}
    class:tab-dragging={tabDragInFlight}
    bind:this={editorWrapEl}
    ondragovercapture={onBodyDragOverCapture}
    ondragover={onBodyDragOver}
    ondragleave={onBodyDragLeave}
    ondropcapture={onBodyDropCapture}
    onmousedown={(e) => {
      // These surfaces have no caret to take focus from the current holder.
      if (e.button === 2 && keepsRightPressFocus(e.target)) e.preventDefault();
    }}
    oncontextmenu={onBodyContextMenu}
    role="group"
    aria-label="pane content"
  >
    <!-- The outer net for this pane's body. Every tab body has a boundary of
         its own, the four keep-alive kinds below, the browser kind in the
         active-tab chain above and each terminal in Terminals.svelte, so what
         reaches this one is the rest of what the body draws: the Hybrid Nav
         preview and the empty-pane placeholder.

         The keying of the tab lists is not among them. A keyed each
         evaluates its key in the block's own effect, and each item's subtree
         is a branch below that, while the boundary walk climbs parents only:
         a per-tab boundary is never an ancestor of the block that raises a
         duplicate key, and the strip's list renders outside this boundary as
         well. So `visibleTabs` and `everyTab` drop a repeated id before any
         list is keyed on them (`uniqueTabs`), and no list here can raise one.

         It catches a throw from rendering these children, not one raised
         while this component computes what it passes down. `visibleTabs` and
         the tab labels feed the strip, which renders outside it, so a throw
         in those still reaches the window; that is the price of keeping the
         strip alive. `everyTab` is read only inside it, so a throw from
         `allPaneTabs` is contained here. -->
    <svelte:boundary>
    {#if paneMode.active}
          <div class="pane-mode-preview" aria-label="Hybrid Nav preview">
            {#if paneMode.stale && viewLayout.activePaneId === pane.id}
              <div class="pane-mode-stale-warning" role="status">Layout changed. Esc to discard.</div>
            {:else}
              <div class="pane-mode-title">{active ? tabLabel(active, browserCtxFor(active)) : paneMode.tmux ? "New tmux pane" : "Empty pane"}</div>
              <div class="pane-mode-subtitle">
                {active?.kind === "file"
                  ? active.path
                  : active?.kind === "terminal"
                    ? "terminal"
                    : active?.kind === "graph"
                      ? "graph"
                      : active?.kind === "browser"
                        ? "file browser"
                        : active?.kind === "dashboard"
                          ? "dashboard"
                          : active?.kind === "extension"
                            ? `extension: ${active.extensionId}`
                          : paneMode.tmux
                            ? "terminal"
                            : "no active tab"}
              </div>
            {/if}
          </div>
    {:else if active?.kind === "browser"}
      <svelte:boundary>
        <FileBrowserSurface
          variant="tab"
          tab={active}
          focused={viewLayout.activePaneId === pane.id}
          onClose={() => {
            void closeTab(pane.id, active.id);
          }}
          onFlip={() => flipHybrid(pane.id)}
        />
        {#snippet failed(error, reset)}
          {@render tabFailed(active, error, reset)}
        {/snippet}
      </svelte:boundary>
    {:else if !active}
      <div
        class="placeholder"
        aria-label="no tab open"
        role="presentation"
      >
            <!-- Single-pane lone-pane case renders the static welcome
                 surface: the chan mark over its decorative field. The
                 rotating carousel widget (About / Workspace metadata /
                 Indexing graph) lives inside the Dashboard tab.
                 Multi-pane empty panes and panes with tabs on their hidden
                 Hybrid side keep the minimal chrome (just the chan mark).
                 Right-clicking here opens the pane's menu (the launcher
                 row, Reload window, Open Inspector on the desktop) through
                 the body's handler; spawn actions live in the pane hamburger's Apps
                 rows and the command launcher.

                 Terminal-only windows skip the welcome entirely: they always
                 hold at least one terminal (boot opens one, close-on-last-tab
                 closes the window), so the lone Terminal spawn tile only ever
                 flashed during the transient empty boot layout. Fall through
                 to the minimal chan mark instead. -->
        {#if !multiPane && !ui.terminalOnly && everyTab.length === 0}
          <EmptyPaneWelcome />
        {:else}
          <div class="placeholder-stack">
            <div class="placeholder-mark"></div>
          </div>
        {/if}
      </div>
    {/if}
        <!--
          This pane's terminals are drawn by Terminals.svelte, above the pane
          tree, and docked into this layer, so a split that rebuilds this pane
          or a move to another pane keeps each terminal's widget,
          its scrollback and its socket. They stay mounted across
          Hybrid Nav (pane mode) and side flips too: the active terminal is
          hidden by `class:active` flipping to false during pane mode or
          while the tab is on the hidden side (its `visibility: hidden;
          pointer-events: none` rule does the hiding).
        -->
    <div class="terminal-layer" {@attach terminalLayer(pane.id)}></div>
        <!--
          File tabs are kept mounted for the same reason as terminals:
          unmounting destroys the CM6 EditorView, and on remount
          the decoration walker computes from a pre-layout viewport --
          on WKWebView the document then shows raw un-decorated
          markdown until a click, and scroll/caret/undo/FindBar state
          is rebuilt from scratch. Keeping the editor alive (hidden via
          the same visibility contract, never display:none, so layout
          geometry stays real) removes that whole race category. The
          inactive `active`/`focused` gates mirror the terminal ones;
          `focused` additionally feeds the editors' autoFocus so a
          session restore of N background tabs never steals the caret.
        -->
    {#each everyTab.filter((t) => t.kind === "file") as t (t.id)}
      <svelte:boundary>
        <FileEditorTab
          tab={t}
          active={isLiveActive(t)}
          focused={isLiveActive(t) && viewLayout.activePaneId === pane.id}
        />
        {#snippet failed(error, reset)}
          {@render tabFailed(t, error, reset)}
        {/snippet}
      </svelte:boundary>
    {/each}
        <!--
          Graph tabs join the keep-alive family: rendering GraphPanel
          inside the active-tab if-chain remounted it on every switch,
          and GraphCanvas.start() refetches + re-lays-out from scratch
          (transform reset, sim rebuilt)
          on activation, cheap on small workspaces but painful on a
          large source tree. Kept mounted + hidden via the same
          visibility contract, pan/zoom/selection survive a switch, and
          GraphPanel gates its first load lazily on activation (not
          mount, so N restored graph tabs don't all fetch at once). No
          `focused` prop: a graph owns no keyboard caret (the canvas
          focuses on click, the menu is portal-anchored).
        -->
    {#each everyTab.filter((t) => t.kind === "graph") as t (t.id)}
      <svelte:boundary>
        <GraphPanel
          tab={t}
          active={isLiveActive(t)}
          onClose={() => {
            void closeTab(pane.id, t.id);
          }}
        />
        {#snippet failed(error, reset)}
          {@render tabFailed(t, error, reset)}
        {/snippet}
      </svelte:boundary>
    {/each}
        <!--
          Dashboard tabs join the keep-alive family for the same reason as
          graphs: the Indexing carousel slide hosts a GraphCanvas whose force
          layout + 3s indexer poll would be torn down and rebuilt on every tab
          switch if DashboardTab rendered inside the active-tab if-chain, and
          the graph would visibly reload and re-lay-out each time it was re-shown.
          Kept mounted + hidden via the same visibility contract, the graph
          keeps its layout across switches and only refreshes in place; a
          reload is an explicit user action (Cmd+R or the right-click
          Reload row). The `active` gate also pauses the carousel + poll while
          the tab is hidden. No `focused` prop: a dashboard owns no
          keyboard caret.
        -->
    {#each everyTab.filter((t) => t.kind === "dashboard") as t (t.id)}
      <svelte:boundary>
        <DashboardTab
          tab={t}
          paneId={pane.id}
          active={isLiveActive(t)}
        />
        {#snippet failed(error, reset)}
          {@render tabFailed(t, error, reset)}
        {/snippet}
      </svelte:boundary>
    {/each}
        <!-- Extension iframes stay mounted so switching tabs does not reload
             the subprocess-owned page or discard its in-page state. The
             component resolves its credentialed URL from the memory-only
             catalog; the tab itself carries only a stable id. -->
    {#each everyTab.filter((t) => t.kind === "extension") as t (t.id)}
      <svelte:boundary>
        <ExtensionTab
          tab={t}
          paneId={pane.id}
          active={isLiveActive(t)}
        />
        {#snippet failed(error, reset)}
          {@render tabFailed(t, error, reset)}
        {/snippet}
      </svelte:boundary>
    {/each}

    {#snippet failed(error, reset)}
      <FailureCard
        title="This pane could not be drawn."
        {error}
        hint="The other panes are unaffected. Try again redraws this pane; if it fails again, close the tab below and try once more."
        onRetry={reset}
        closeLabel={active ? tabLabel(active, browserCtxFor(active)) : undefined}
        onClose={() => {
          if (active) void closeTab(pane.id, active.id);
        }}
      />
    {/snippet}
    </svelte:boundary>
  </div>
      </div>
    </div>
  </div>
</div>

<!-- One tab body failed. It is the unit that can fail on its own, so the
     card names that tab and closes that tab, and its siblings in the pane
     keep their sockets, scrollback and editor views. A background tab's
     card is hidden the way a background tab's body is, so it appears when
     the strip switches to it. -->
{#snippet tabFailed(t: Tab, error: unknown, reset: () => void)}
  <div class="tab-failed" class:offscreen={!isLiveActive(t)}>
    <FailureCard
      title="This tab could not be drawn."
      {error}
      hint="The pane's other tabs still work, and so does every other pane."
      onRetry={reset}
      closeLabel={tabLabel(t, browserCtxFor(t))}
      onClose={() => void closeTab(pane.id, t.id)}
    />
  </div>
{/snippet}

<style>
  /* Hosts one tab's failure where that tab's body would be, and hides it
     on the same terms as a background body so two cards never stack. */
  .tab-failed {
    flex: 1;
    display: flex;
    min-height: 0;
  }

  .tab-failed.offscreen {
    display: none;
  }

  /* Docked terminals position against the pane body, as the tab bodies
     beside them do, so the layer adds no box. */
  .terminal-layer {
    display: contents;
  }

  .pane {
    display: flex;
    flex-direction: column;
    min-width: 0;
    min-height: 0;
    flex: 1;
    position: relative;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text);
    /* Pane chrome - floating shade. Margin keeps panes off each
       other and off a docked file browser (the split divider is
       4px; with 4px margin on each side the inter-pane gap reads
       as one clean 12px channel). The card face clips the tabs
       strip + editor body; the drop shadow paints inside the
       margin space so it isn't clipped by the .half wrapper. */
    margin: 4px;
    border-radius: 6px;
    overflow: visible;
    -webkit-perspective: 1200px;
    perspective: 1200px;
    box-shadow: var(--pane-shadow);
    transition:
      border-color 100ms ease,
      box-shadow 120ms ease;
  }
  /* A side on the window's edge draws flush, so the content takes the room
     a gap there would only hand to the backdrop. Its corners are square: a
     rounded one against the window's straight edge shows the backdrop in a
     wedge. */
  .pane.edge-top {
    margin-top: 0;
    border-top-left-radius: 0;
    border-top-right-radius: 0;
  }
  .pane.edge-right {
    margin-right: 0;
    border-top-right-radius: 0;
    border-bottom-right-radius: 0;
  }
  .pane.edge-bottom {
    margin-bottom: 0;
    border-bottom-left-radius: 0;
    border-bottom-right-radius: 0;
  }
  .pane.edge-left {
    margin-left: 0;
    border-top-left-radius: 0;
    border-bottom-left-radius: 0;
  }
  /* The border is the focus ring's reserved line, and a window's only pane
     never draws the ring, so on the window's edge it has no line to keep. */
  .pane.sole.edge-top { border-top-width: 0; }
  .pane.sole.edge-right { border-right-width: 0; }
  .pane.sole.edge-bottom { border-bottom-width: 0; }
  .pane.sole.edge-left { border-left-width: 0; }
  .pane[data-focus-color="blue"] { --pane-active-focus: var(--pane-focus); }
  .pane[data-focus-color="orange"] { --pane-active-focus: #f97316; }
  .pane[data-focus-color="green"] { --pane-active-focus: #22c55e; }
  .pane[data-focus-color="pink"] { --pane-active-focus: #ff5fb7; }
  .pane[data-focus-color="grey"] { --pane-active-focus: #808080; }
  .pane.pane-mode-stale {
    pointer-events: none;
  }
  /* Focus ring is the pane's own border swapping to the focus
     colour. The transparent 1px border on `.pane` reserves the
     space at the outer edge so swapping the colour never shifts
     layout. Single source: no inset shadow, no chrome pseudo
     layer - child elements (tab strip, terminal, editor) can't
     cover the border the way they cover inset shadows, so the
     ring reads uniformly 1px around all four sides instead of
     thicker at the body than at the top bar. */
  .pane.focused {
    /* `--pane-highlight-color` is the per-window library colour the desktop
       carries on the URL (`?pane=<hex>`, applied to the document root at
       boot). When present it overrides the `data-focus-color` preset;
       absent, the preset / default blue accent applies. */
    border-color: var(--pane-highlight-color, var(--pane-active-focus));
  }
  /* Single-shot wobble fires on the newly focused pane when the
     active pane CHANGES (keyboard/click pane-switch via
     setActivePane, plus split / close / pane-move which all land
     on a focused pane). Outer halo pulse via box-shadow only. Same
     easeOutBack curve as the tab-pill / right-click-menu pop. The
     halo expands to ~6px
     into the inter-pane margin then dissipates back to no halo;
     the steady-state focus ring (the border) stays put underneath
     throughout, so the visual reads as "the focus ring just
     popped". */
  .pane.focused.wobble {
    animation: pane-wobble-once 360ms var(--ease-pop);
  }
  @keyframes pane-wobble-once {
    0%, 100% {
      box-shadow: 0 0 0 0 transparent, var(--pane-shadow);
    }
    40% {
      box-shadow:
        0 0 0 6px color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 55%, transparent),
        var(--pane-shadow);
    }
  }
  .pane-card {
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    border-radius: inherit;
    -webkit-transform-style: preserve-3d;
    transform-style: preserve-3d;
  }
  .pane-card-inner {
    position: relative;
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    border-radius: inherit;
    -webkit-transform-style: preserve-3d;
    transform-style: preserve-3d;
  }
  /* The back face carries the incoming side's letter, hidden at rest so it
     only shows mid-flip. WHY the `visibility` gate rather than
     `backface-visibility` alone: WebKitGTK, the Linux desktop webview,
     ignores `backface-visibility` on every element, pseudo or not. This face
     is opaque and sits at z-index 2 over the whole card, so left to the
     backface hints it covers the pane permanently and a terminal renders as
     a bare letter on the card background. Painting it only while the turn
     runs is what keeps it off the screen; the backface hints stay for
     engines that honor them. */
  .pane-card-inner::before {
    content: attr(data-side-label);
    position: absolute;
    inset: 0;
    z-index: 2;
    display: grid;
    place-items: center;
    border-radius: inherit;
    background:
      radial-gradient(circle at 50% 42%, color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 18%, transparent), transparent 34%),
      var(--bg-card);
    color: color-mix(in srgb, var(--text) 70%, transparent);
    font-size: 44px;
    font-weight: 700;
    line-height: 1;
    letter-spacing: 0;
    pointer-events: none;
    visibility: hidden;
    transform: var(--pane-side-flip-back);
    -webkit-backface-visibility: hidden;
    backface-visibility: hidden;
  }
  /* In a transparent window a pane showing a terminal leaves its face clear:
     the terminal paints the tint itself, so the alpha does not stack. */
  :global(:root[data-transparent-window]) .pane-card-face:has(:global(.terminal-tab.active)) {
    background: transparent;
  }
  .pane-card-face {
    position: relative;
    z-index: 1;
    flex: 1;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    border-radius: inherit;
    overflow: hidden;
    background: var(--bg);
    -webkit-backface-visibility: hidden;
    backface-visibility: hidden;
  }
  .pane.sideFlipActive .pane-card-inner {
    transform-origin: center center;
    will-change: transform;
    animation: pane-side-flip 520ms cubic-bezier(0.2, 0.7, 0.2, 1);
  }
  /* The back face shows for the first stretch of the turn and hands over to
     the content face as the card passes edge-on. The handover sits at 14.43%
     of the duration, not at half of it, because that is where the easing
     above reaches half its progress and the card crosses 90deg; swapping on
     duration instead leaves the letter facing the viewer mirrored. The name
     shares no substring with `pane-side-flip` or `pane-wobble-once`, so the
     `animationend` handler on the pane cannot match this animation. */
  .pane.sideFlipActive .pane-card-inner::before {
    animation: pane-back-face-turn 520ms cubic-bezier(0.2, 0.7, 0.2, 1);
  }
  @keyframes pane-side-flip {
    0% {
      transform: var(--pane-side-flip-start);
    }
    100% {
      transform: rotateX(0deg) rotateY(0deg);
    }
  }
  @keyframes pane-back-face-turn {
    0%,
    14.43% {
      visibility: visible;
    }
    14.44%,
    100% {
      visibility: hidden;
    }
  }
  /* iTerm-style strip: a dark bar with no per-tab dividers. The
     active tab is a rounded pill sitting on the bar rather than a
     beveled cap that "merges" with the editor below. The strip itself
     never scrolls; its tabs scroll in .tab-scroll, and the padding of the
     row there makes up the rest of the strip's left inset. */
  .tabs {
    display: flex;
    align-items: center;
    gap: 2px;
    background: var(--bg);
    border-bottom: 1px solid var(--border);
    padding: 4px 6px 4px 2px;
    flex-shrink: 0;
    transition: box-shadow 0.1s;
  }
  /* The tabs' viewport takes the room the strip has left after its actions
     and the dead zone's minimum. Its block padding, taken back by its
     margin, and its row's inline padding keep an active tab's ring and a
     hovered tab's lift inside the clip. No scrollbar: the scroll buttons,
     a wheel and a trackpad move the tabs. */
  .tab-scroll {
    flex: 0 1 auto;
    min-width: 0;
    overflow-x: auto;
    overflow-y: hidden;
    padding: 4px 0;
    margin: -4px 0;
    scrollbar-width: none;
  }
  .tab-scroll::-webkit-scrollbar {
    display: none;
  }
  .tab-row {
    display: flex;
    align-items: center;
    gap: 2px;
    width: max-content;
    padding: 0 4px;
  }
  /* Sized and drawn as the pane menu's trigger beside it. */
  .tab-scroll-button {
    flex: 0 0 auto;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 20px;
    height: 24px;
    padding: 0;
    border: 1px solid transparent;
    border-radius: 3px;
    background: none;
    color: var(--text);
    cursor: pointer;
  }
  .tab-scroll-button:hover {
    border-color: var(--btn-border);
  }
  .tab-scroll-button[aria-disabled="true"] {
    color: var(--text-secondary);
    opacity: 0.45;
    cursor: default;
  }
  .tab-scroll-button[aria-disabled="true"]:hover {
    border-color: transparent;
  }
  .tabs.drop-active {
    box-shadow: inset 0 0 0 2px var(--pane-highlight-color, var(--pane-active-focus));
  }
  /* The control terminal is a chromeless singleton: hide the whole tab strip
     (tab name + dead-zone + pane hamburger) so the connect-script PTY fills the
     window like a plain terminal. Closing is the native red dot; there is no
     in-page tab or split affordance. */
  .tabs.control-hidden {
    display: none;
  }
  /* The auto-hide preference: a side with fewer than two tabs draws no
     strip, so its hamburger and side toggle go with it; the keyboard and the
     command launcher still reach every command, and the body's centre still
     takes every drop the strip takes. */
  .tabs.auto-hidden {
    display: none;
  }
  /* In the window tab bar mode no pane draws its strip in place: the active
     pane's strip lives in the bar and every other one is hidden. The
     auto-hide preference does not apply in the bar, where the strip takes
     no room from the pane. */
  .tabs.bar-hidden {
    display: none;
  }
  /* The bar paints the band, so the strip in it is clear and fills the
     bar's slot; the bar centres the slot on the window controls. */
  .tabs.in-bar {
    flex: 1;
    min-width: 0;
    align-self: stretch;
    background: transparent;
    border-bottom: 0;
    padding: 0 8px 0 0;
  }
  .tabs.in-bar .tab-row {
    padding-left: 2px;
  }
  /* The title's place draws no box, so the title is the strip's own flex
     item, between the dead zone and the actions. */
  .bar-title-slot {
    display: contents;
  }
  /* While tabs lie past the viewport's end, the last ones in view fade out
     toward the window's title instead of ending at a hard edge. The active
     tab is brought into view clear of the fade (tabStripScroll.svelte.ts). */
  .tabs.in-bar .tab-scroll.fade-end {
    mask-image: linear-gradient(to right, black calc(100% - var(--tab-strip-end-fade)), transparent);
    -webkit-mask-image: linear-gradient(to right, black calc(100% - var(--tab-strip-end-fade)), transparent);
  }
  /* A stale Hybrid Nav transaction takes no input; in place the pane's own
     rule covers the strip. */
  .tabs.in-bar.bar-stale {
    pointer-events: none;
  }
  .tab[draggable="true"] { -webkit-user-drag: element; }
  /* Vertical bar between tabs that shows where a drop will land. */
  .drop-bar {
    width: 2px;
    align-self: stretch;
    background: var(--pane-highlight-color, var(--pane-active-focus));
    flex-shrink: 0;
  }
  .tab {
    display: flex;
    gap: 6px;
    align-items: center;
    padding: 3px 10px;
    border-radius: 999px;
    cursor: pointer;
    font-size: 13px;
    color: var(--text-secondary);
    background: transparent;
    user-select: none;
    /* `transform-origin: center bottom` anchors the hover wobble to
       the tab strip's baseline so the tab lifts upward rather than
       drifting sideways. Same easeOutBack curve as the tab-menu
       bubble, bottom pill, and style toolbar so the motion language
       reads as one set. */
    transform-origin: center bottom;
    transition:
      background 80ms ease,
      color 80ms ease,
      transform 260ms var(--ease-pop);
  }
  .tab-label {
    display: flex;
    gap: 6px;
    align-items: center;
    min-width: 0;
    border-radius: inherit;
  }
  .tab-label:focus-visible { outline-offset: 3px; }
  .tab:hover {
    color: var(--text);
    transform: scale(1.04);
  }
  .tab.active {
    background: var(--bg-elev);
    color: var(--text);
    font-weight: 500;
    box-shadow: 0 0 0 1px var(--border);
  }
  /* Ghost tab styling for the T/O/P/G/E spawn staging inside Hybrid
     Nav. Tabs added to the draft
     layout but not yet committed render with a dashed border +
     reduced opacity so the user can scan the staged additions
     before pressing Enter to materialize. Class lifts on commit
     (set is empty) or on cancel (whole tab removed with the
     draft). */
  .tab.staged {
    opacity: 0.65;
    border: 1px dashed var(--border);
    background: transparent;
  }
  .tab.staged.active {
    opacity: 0.85;
  }
  .tab.staged.stale {
    opacity: 0.35;
    filter: saturate(0.4);
  }
  .tab.staged-editor {
    cursor: default;
  }
  .tab.staged-editor:hover {
    transform: none;
  }
  /* CSS-only spinner shown while a tab's content is loading. Inherits
     color from the tab's text-secondary so it sits at the same
     visual weight as the surrounding label. */
  .tab .marker.spinner {
    width: 10px;
    height: 10px;
    border: 1.5px solid currentColor;
    border-top-color: transparent;
    border-radius: 50%;
    animation: tab-spin 0.8s linear infinite;
    flex-shrink: 0;
  }
  .program-activity { min-width: 14px; justify-content: center; }
  /* The cursor grows from a dot to the full underscore, holds, and
     returns; still, it stays a dot, which keeps a working tab apart
     from the plain Terminal icon under reduced motion. */
  .program-typing .cursor {
    stroke-dasharray: 0 100;
    animation: program-typing 1.2s linear infinite;
  }
  @keyframes program-typing {
    55%, 80% { stroke-dasharray: 8 100; }
  }
  .program-attention { display: inline-flex; flex: 0 0 auto; align-items: center; }
  .program-attention-place { display: inline-flex; align-items: center; flex: 0 0 auto; }
  .program-attention-place:empty { display: none; }
  .program-attention.blocked { color: var(--warn-text); }
  .program-attention.error { color: var(--danger-text); }
  .program-attention.done { color: var(--info-text); }
  @keyframes tab-spin {
    to { transform: rotate(360deg); }
  }
  /* Hide inactive close buttons to keep a crowded strip readable;
     keyboard focus reveals the action without requiring a hover. */
  .tab .close {
    background: none;
    border: 0;
    cursor: pointer;
    font-size: 14px;
    line-height: 1;
    color: var(--text-secondary);
    padding: 0 2px;
    opacity: 0;
    transition: opacity 80ms ease, color 80ms ease;
    flex-shrink: 0;
  }
  .tab:hover .close,
  .tab .close:focus-visible,
  .tab.active .close { opacity: 1; }
  .tab.staged-editor .close { opacity: 1; }
  .tab .close:hover { color: var(--text); }
  .tab .close:disabled {
    color: var(--text-secondary);
    cursor: not-allowed;
  }
  .dirty {
    font-size: 10px;
    line-height: 1;
    color: var(--info-text);
  }
  .dirty.activity {
    color: var(--warn-text, #d29922);
  }
  /* Queued-message count for terminal tabs (Rich Prompt submits +
     teammate pokes share the queue); same affordance family as the
     activity dot, but a count needs a pill to read at 9px. */
  .queue-pill {
    flex: 0 0 auto;
    min-width: 14px;
    padding: 1px 4px;
    border-radius: 7px;
    font-size: 9px;
    line-height: 1.2;
    text-align: center;
    color: var(--bg-card);
    background: var(--info-text);
  }
  /* Live collaborator count on a co-edited file tab. Queue-pill's
     shape, but link-blue so presence never reads as the green
     unsaved dot it sits beside. */
  .peers-pill {
    flex: 0 0 auto;
    min-width: 14px;
    padding: 1px 4px;
    border-radius: 7px;
    font-size: 9px;
    line-height: 1.2;
    text-align: center;
    color: var(--bg-card);
    background: var(--link);
  }
  /* The unseen-output dot PULSES while output is actively arriving,
     then holds SOLID once it stops (still unseen). A smooth opacity
     breathe, distinct from the steppy watcher blink. */
  .dirty.activity.pulsing {
    animation: terminal-activity-pulse 1100ms ease-in-out infinite;
  }
  @keyframes terminal-activity-pulse {
    0%,
    100% {
      opacity: 1;
    }
    50% {
      opacity: 0.35;
    }
  }
  /* Chrome-style tab-name clipping. The overflow action adds
     `.overflowing` only when scrollWidth exceeds the rendered label box;
     short titles stay unmasked so their final glyphs render at full opacity.
     The tooltip on the outer tab (`title={tabTooltip(t)}`) still
     surfaces the full path on hover so truncation never costs the user
     disambiguation.
     `max-width` caps the visible width without forcing a hard
     box around shorter titles; `white-space: nowrap` keeps the
     edge straight; `overflow: hidden` is what clips when the text
     is wider than the cap. */
  .path {
    display: inline-block;
    max-width: 22ch;
    overflow: hidden;
    white-space: nowrap;
  }
  .path.overflowing {
    /* The fade covers the last 1.25rem of the BOX, and the box
       only receives the extra width when it actually overflows. */
    padding-right: 5px;
    mask-image: linear-gradient(to right, black calc(100% - 1.25rem), transparent);
    -webkit-mask-image: linear-gradient(to right, black calc(100% - 1.25rem), transparent);
  }
  /* Per-tab kind icon: User for contact-kind files, FileText
     otherwise. Sized to the tab font and stroked with text-secondary
     so it sits one step below the label. */
  .tab-icon {
    display: inline-flex;
    align-items: center;
    color: var(--text-secondary);
    flex-shrink: 0;
  }
  .tab.active .tab-icon { color: var(--text); }
  .broadcast-marker {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: #ff5fb7;
    width: 15px;
    height: 15px;
    font-weight: 700;
    flex-shrink: 0;
  }
  .actions { margin-left: auto; display: flex; align-items: center; gap: 6px; padding-left: 4px; }
  .side-toggle {
    width: 24px;
    height: 24px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border: 1px solid var(--border);
    border-radius: 4px;
    background: var(--bg-card);
    color: var(--text);
    font-size: 11px;
    font-weight: 700;
    line-height: 1;
    cursor: pointer;
    flex: 0 0 auto;
  }
  .side-toggle:hover {
    background: var(--hover-bg);
  }
  /* Shell profiles listed directly under the hamburger's "New terminal" row.
     Not a submenu: they are siblings, indented so they read as choices
     belonging to the row above. 8px padding + a 16px icon + an 8px gap puts a
     normal row's label at 32px, so 40px sets these one step further in. */
  .menu-row-indent {
    padding-left: 40px !important;
  }
  .side-toggle:disabled {
    cursor: not-allowed;
    opacity: 0.55;
  }
  .side-toggle.side-toggle-flash {
    animation: pane-side-toggle-flash 620ms ease-in-out;
  }
  @keyframes pane-side-toggle-flash {
    0%,
    100% {
      border-color: var(--border);
      color: var(--text);
      background: var(--bg-card);
      box-shadow: none;
    }
    50% {
      border-color: #e3b341;
      color: #e3b341;
      background: color-mix(in srgb, #e3b341 18%, transparent);
      box-shadow: 0 0 0 2px color-mix(in srgb, #e3b341 24%, transparent);
    }
  }
  /* Dead zone on the top bar: the stretch between the last tab and
     the hamburger. flex: 1 fills any remaining horizontal space and
     pushes the actions to the end of the strip. Its minimum is what the
     tabs leave when they overflow: room to right-click for the pane menu
     and, in the desktop's title bar, to drag the window. */
  .dead-zone {
    flex: 1;
    min-width: 24px;
    align-self: stretch;
  }
  .tabs.in-bar .dead-zone {
    min-width: 40px;
  }
  :global(.hamburger-menu .menu-label) {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 8px;
    color: var(--text-secondary);
    font-size: 12px;
  }
  :global(.hamburger-menu .color-dot) {
    width: 12px;
    height: 12px;
    border-radius: 50%;
    box-shadow: 0 0 0 1px var(--border);
  }
  :global(.hamburger-menu .color-dot.blue) { background: var(--pane-focus); }
  :global(.hamburger-menu .color-dot.orange) { background: #f97316; }
  :global(.hamburger-menu .color-dot.green) { background: #22c55e; }
  :global(.hamburger-menu .color-dot.pink) { background: #ff5fb7; }
  :global(.hamburger-menu .color-dot.grey) { background: #808080; }
  .editor-wrap {
    position: relative;
    flex: 1;
    display: flex;
    flex-direction: column;
    min-height: 0;
  }
  .editor-wrap::after {
    content: "";
    position: absolute;
    inset: 0;
    pointer-events: none;
    opacity: 0;
    transition: opacity 80ms ease;
    z-index: 20;
  }
  /* The only iframes under a pane body are extension tabs. While a tab drag
     is in flight a transparent cover sits over each one, so the drag's
     dragover and drop land on this body's handlers and the split edges show.
     Turning the frame's pointer events off is not enough: WebKit still hands
     the drag to a frame with `pointer-events: none`, which ends it there. */
  .editor-wrap.tab-dragging :global(.extension-tab)::after {
    content: "";
    position: absolute;
    inset: 0;
    z-index: 1;
  }
  .editor-wrap.body-drop-left::after,
  .editor-wrap.body-drop-right::after,
  .editor-wrap.body-drop-top::after,
  .editor-wrap.body-drop-bottom::after,
  .editor-wrap.body-drop-centre::after {
    opacity: 1;
  }
  /* A drop in the centre fills the pane, so the whole body wears the ring
     the strip wears under a dragged tab, where an edge split marks one side. */
  .editor-wrap.body-drop-centre::after {
    box-shadow: inset 0 0 0 2px var(--pane-highlight-color, var(--pane-active-focus));
    background: color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 8%, transparent);
  }
  .editor-wrap.body-drop-left::after {
    border-left: 4px solid var(--pane-highlight-color, var(--pane-active-focus));
    background: linear-gradient(90deg, color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 14%, transparent), transparent 34%);
  }
  .editor-wrap.body-drop-right::after {
    border-right: 4px solid var(--pane-highlight-color, var(--pane-active-focus));
    background: linear-gradient(270deg, color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 14%, transparent), transparent 34%);
  }
  .editor-wrap.body-drop-top::after {
    border-top: 4px solid var(--pane-highlight-color, var(--pane-active-focus));
    background: linear-gradient(180deg, color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 14%, transparent), transparent 34%);
  }
  .editor-wrap.body-drop-bottom::after {
    border-bottom: 4px solid var(--pane-highlight-color, var(--pane-active-focus));
    background: linear-gradient(0deg, color-mix(in srgb, var(--pane-highlight-color, var(--pane-active-focus)) 14%, transparent), transparent 34%);
  }
  .pane-mode-preview {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    justify-content: center;
    align-items: center;
    gap: 6px;
    padding: 20px;
    text-align: center;
    color: var(--text-secondary);
    background: color-mix(in srgb, var(--bg-card) 36%, transparent);
  }
  .pane-mode-title {
    max-width: 100%;
    color: var(--text);
    font-size: 16px;
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .pane-mode-subtitle {
    max-width: 100%;
    font-size: 12px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .pane-mode-stale-warning {
    color: var(--warn-text);
    font-size: 14px;
    font-weight: 600;
  }
  /* A lone empty pane mounts EmptyPaneWelcome, which owns its layout.
     An empty pane in a split or in a terminal-only window keeps the
     bare mark of the placeholder stack. */
  .placeholder {
    flex: 1;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 2rem 1rem;
    overflow: auto;
  }
  .placeholder-stack {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 1.25rem;
    color: var(--text-secondary);
    opacity: 0.6;
  }
  .placeholder-mark {
    width: 160px;
    height: 160px;
    background-color: var(--text-secondary);
    -webkit-mask: url('/chan-mark.png') center / contain no-repeat;
            mask: url('/chan-mark.png') center / contain no-repeat;
    opacity: 0.45;
  }
  @media (prefers-reduced-motion: reduce) {
    .tab .marker.spinner, .program-typing .cursor, .dirty.activity.pulsing { animation: none; }
    .pane {
      transition: border-color 100ms ease, box-shadow 120ms ease;
    }
    .pane.focused.wobble {
      animation: none;
    }
    .pane.sideFlipActive .pane-card-inner,
    .pane.sideFlipActive .pane-card-inner::before {
      animation: none;
    }
    .tab,
    .tab:hover {
      transition: background 80ms ease, color 80ms ease;
      transform: none;
    }
  }
</style>
