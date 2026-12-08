<script lang="ts">
  // Dashboard slides keep stable persisted ids; their display order starts
  // with Metrics. Hover, focus and hidden tabs pause the five-second rotation.

  import { onDestroy, onMount, untrack } from "svelte";
  import { api } from "../api/client";
  import { isTauriDesktop } from "../api/desktop";
  import { withTokenQuery } from "../api/transport";
  import { openExternalUrl } from "../editor/external_links";
  import type { BuildInfo, IndexingStateResponse } from "../api/types";
  import {
    workspace,
    currentPreferences,
    indexStatus,
    ui,
    openGraphForContact,
    openGraphForLanguage,
    revealPathInBrowser,
    openFsGraphForDirectory,
  } from "../state/store.svelte";
  import {
    DASHBOARD_SLOT_COUNT,
    DASHBOARD_SLOT_LABELS,
    DASHBOARD_SLOT_ORDER,
    DASHBOARD_METRICS_SLIDE,
    dashboardSlotEnabled,
    firstEnabledSlot,
    layout,
    nextEnabledSlot,
    openTerminalInPane,
    prevEnabledSlot,
  } from "../state/tabs.svelte";
  import { parentDir } from "../state/format";
  import { directoryNodeId, type CanvasEdge, type CanvasNode } from "../graph/canvasNodes";
  import {
    drawnIndexingNodes,
    drawnOpenedDirs,
    sameIndexingState,
    withoutVanishedDirs,
  } from "../graph/indexingSpine";
  import { terminalFromHereTarget } from "../terminal/fromHere";
  import { indexingCache } from "../state/indexingStatus.svelte";
  import GraphCanvas from "./GraphCanvas.svelte";
  import Inspector from "./Inspector.svelte";
  import InspectorBody from "./InspectorBody.svelte";
  import MetricsSlide from "./MetricsSlide.svelte";
  import WorkspaceInfoBody from "./WorkspaceInfoBody.svelte";
  import {
    ChevronLeft,
    ChevronRight,
    CodeXml,
    Globe,
    Pause,
    Play,
  } from "@lucide/svelte";


  // ---- About slide -------------------------------------------------------
  //
  // Sole home for the version + attribution surface. The embeddings /
  // hybrid-search controls live in Settings > This workspace, not here,
  // so the About card stays "what + who".

  let buildInfo = $state<BuildInfo | null>(null);

  function openAboutLink(event: MouseEvent & { currentTarget: HTMLAnchorElement }): void {
    if (event.defaultPrevented || event.button !== 0 || !isTauriDesktop()) return;
    // Cancel before the asynchronous handoff: older shells inject a second
    // anchor listener, while openExternalUrl owns the compatibility fallback.
    event.preventDefault();
    void openExternalUrl(event.currentTarget.href);
  }

  async function loadBuildInfo(): Promise<void> {
    try {
      buildInfo = await api.buildInfo();
    } catch {
      buildInfo = null;
    }
  }

  onMount(() => {
    void loadBuildInfo();
  });

  // The About slide's bottom pad is for a slide that scrolls (see
  // `.slide-overflows` in the styles), so the slide reads whether its body is
  // taller than the slide itself. The slide's box is the stage's whatever its
  // padding, so the pad it adds cannot change the answer.
  let aboutOverflows = $state(false);

  function watchOverflow(slide: HTMLElement): { destroy(): void } | undefined {
    const body = slide.querySelector<HTMLElement>(":scope > .slide-body");
    if (!body || typeof ResizeObserver === "undefined") return undefined;
    const measure = (): void => {
      aboutOverflows = body.offsetHeight > slide.clientHeight;
    };
    const observer = new ResizeObserver(measure);
    observer.observe(slide);
    observer.observe(body);
    measure();
    return { destroy: () => observer.disconnect() };
  }

  // ---- shared index status label (Search slide stub copy) --------------------

  const indexLabel = $derived.by<string | null>(() => {
    const s = indexStatus.value;
    if (!s) return null;
    if (s.state === "building") {
      if (s.total > 0) return `indexing ${s.current}/${s.total}`;
      return "indexing...";
    }
    if (s.state === "reindexing") return "reindexing...";
    if (s.state === "recovering") return "rebuilding search index...";
    if (s.state === "error") return "index error";
    return null;
  });

  // ---- Search slide (index 1) - indexing graph (read-only spine) ---------

  /// Indexing state response cache. Re-fetched whenever the Search
  /// slide becomes active, again every 3 s while it stays active so
  /// orange (in-flight) nodes can flip to green as the indexer
  /// makes progress, and at once when a directory is opened or closed.
  /// Polling stops the moment the slide hides; the effect cleanup clears
  /// the timer.
  // Seed from the shared cache so a carousel mounted later in the page
  // (another Dashboard tab, or this one mounted again) renders the graph
  // immediately instead of flashing empty (the poll below still refreshes
  // it). A one-shot read of the cache value is exactly the desired
  // semantic; a live `$derived` link is not wanted here.
  // svelte-ignore state_referenced_locally
  let indexing = $state<IndexingStateResponse | null>(indexingCache.last);
  let indexingError = $state<string | null>(null);
  let indexingLoading = $state(false);

  /// Answers are taken in the order of their requests. Requests overlap:
  /// one can take longer than the 3 s between polls, and opening or closing
  /// a directory asks again at once. An answer that lands after a later
  /// request's is dropped: it is older news, and one asked before a
  /// directory was opened would hide the level just drawn until the next
  /// poll. A failure is shown only when no later request has answered.
  let asks = 0;
  let landed = 0;

  async function refreshIndexing(open: readonly string[]): Promise<void> {
    const ask = ++asks;
    indexingLoading = true;
    try {
      const answer = await api.indexingState(open);
      if (ask < landed) return;
      landed = ask;
      // An equal answer keeps the one held. A new object would hand the
      // canvas new arrays, and it warms its layout again for those.
      if (!sameIndexingState(indexing, answer)) indexing = answer;
      // Persist for the next mount so it has data on hand.
      indexingCache.last = indexing;
      indexingError = null;
      if (answer) {
        const held = expandedIndexDirs;
        const kept = withoutVanishedDirs(held, open, answer.nodes);
        if (kept.length !== held.length) expandedIndexDirs = [...kept];
      }
      fitOpenedDirectory(open);
    } catch (e) {
      if (ask > landed) indexingError = (e as Error).message;
    } finally {
      if (ask === asks) indexingLoading = false;
    }
  }

  /// The opened directories the slide draws the level of, which a request
  /// asks for, and their key, which changes only when they do.
  const openDirs = $derived.by(() => drawnOpenedDirs(expandedIndexDirs));
  const openKey = $derived(JSON.stringify(openDirs));

  /// Which directory states are actually present right now. The Search
  /// front legend always shows "indexed" (the steady state) but only
  /// surfaces "indexing" / "pending" while at least one directory is in
  /// that state, so a fully-indexed workspace reads as one clean legend
  /// entry instead of two dead ones.
  const hasIndexingNodes = $derived(
    indexing?.nodes.some((n) => n.state === "indexing") ?? false,
  );
  const hasPendingNodes = $derived(
    indexing?.nodes.some((n) => n.state === "pending") ?? false,
  );
  /// Whether a double-click has a directory to open: the hint under the
  /// graph names the gesture only while one of the listed directories
  /// holds directories of its own.
  const hasOpenableNodes = $derived(
    indexing?.nodes.some((n) => n.path !== "" && n.children_count > 0) ?? false,
  );

  function basename(path: string): string {
    if (path === "") return "/";
    const slash = path.lastIndexOf("/");
    return slash < 0 ? path : path.slice(slash + 1);
  }

  /// Synthesize the read-only directory spine for GraphCanvas. We
  /// emit one `folder` node per drawn directory (the workspace root
  /// sentinel, its directories and those of each opened directory) and
  /// one `contains` edge per parent-child relationship. A closed
  /// directory's state covers its subtree, so the spine reports the whole
  /// workspace at any depth it is opened to. The `indexState` field on each
  /// folder node drives the green/grey/pulsing-orange palette
  /// inside GraphCanvas; the main Graph-tab view leaves
  /// `indexState` unset and falls back to the standard folder
  /// fill, so this surface owns the colour override.
  const indexingGraph = $derived.by<{
    nodes: CanvasNode[];
    edges: CanvasEdge[];
  }>(() => {
    const data = indexing;
    if (!data) return { nodes: [], edges: [] };
    const drawn = drawnIndexingNodes(data.nodes, expandedIndexDirs);
    const nodes: CanvasNode[] = [];
    const known = new Set<string>();
    for (const n of drawn) known.add(n.path);
    for (const n of drawn) {
      // Omit `indexState` for the workspace-root node so
      // GraphCanvas's `indexFill` override does NOT replace the
      // workspace's standard `bgCard` disc fill. The hard-drive icon
      // is stroked in text-secondary to read against `bgCard`;
      // against an indexFill (accent / doc / textSec) the same
      // stroke colour disappears into the fill and the workspace
      // looks like a plain undrawn node, unlike the main Graph tab.
      // Children directories keep their indexState (that's what
      // drives the indexing legend on this slide).
      //
      // Label the workspace root with the workspace name (or
      // "workspace" as the steady-state fallback) the same way the
      // main Graph tab and the file browser title bar do, instead of
      // the literal "/" basename.
      const isWorkspaceRoot = n.path === "";
      const label = isWorkspaceRoot
        ? (workspace.info?.label ?? "workspace")
        : basename(n.path);
      nodes.push({
        kind: "folder",
        id: directoryNodeId(n.path),
        label,
        path: n.path,
        files: 0,
        code: 0,
        ...(isWorkspaceRoot ? {} : { indexState: n.state }),
      });
    }
    const edges: CanvasEdge[] = [];
    for (const n of drawn) {
      if (n.path === "") continue;
      const parent = parentDir(n.path);
      if (!known.has(parent)) continue;
      edges.push({
        source: directoryNodeId(parent),
        target: directoryNodeId(n.path),
        kind: "contains",
      });
    }
    return { nodes, edges };
  });

  /// `visibleNodeIds` mirrors the full synthesized set: the opened
  /// directories already chose what is drawn, and there's no filter chip
  /// to thin it. Same for `visibleEdges`.
  const indexingNodeIds = $derived.by<Set<string>>(() => {
    const out = new Set<string>();
    for (const n of indexingGraph.nodes) out.add(n.id);
    return out;
  });

  /// Workspace root is the focal, pinned at the layout's origin, so the
  /// spine grows upward from it (GraphCanvas's hierarchy `y` + `parentX`
  /// forces lay the depth tiers vertically above it). The view is framed
  /// on the spine's box rather than on the root (`focalAnchor="bounds"`),
  /// so the spine sits in the middle of the canvas.
  const indexingFocal = ["" as string];

  /// Clicks toggle the selected node so GraphCanvas surfaces the
  /// clicked node's label plus its 1-hop neighbours (siblings +
  /// parent + children), matching the main Graph tab's
  /// selection-labeling rule.
  ///
  /// Selection ALSO surfaces a directory inspector on the right
  /// side of the slide (same FileInfoBody the File Browser + Graph
  /// tab use for folder rows). Clicking the canvas background clears
  /// the selection and dismisses the inspector. Clicking the
  /// inspector's close affordance does the same.
  function onIndexingSelect(id: string | null): void {
    if (id !== null && selectedIndexId === null) settleDetails();
    selectedIndexId = id;
  }

  /// A click that opens Details may be the first of a double-click, and
  /// the panel lands where the canvas's right side was: over the node, for
  /// one clicked there. For the length of a double-click the panel is an
  /// overlay the pointer passes through, and the canvas keeps its width, so
  /// the second click reaches the node and not a control of the panel.
  /// After that the panel takes its room in the row. Details restored with
  /// a saved selection takes it at once, as no click opened it.
  const DETAILS_SETTLE_MS = 500;
  let detailsSettling = $state(false);
  let detailsSettled: number | undefined;

  function settleDetails(): void {
    detailsSettling = true;
    window.clearTimeout(detailsSettled);
    detailsSettled = window.setTimeout(() => {
      detailsSettling = false;
    }, DETAILS_SETTLE_MS);
  }

  onDestroy(() => window.clearTimeout(detailsSettled));

  /// A double-click on a directory opens or closes it in place, as the
  /// graph tab's does. The taps before it selected the directory, so this
  /// reads the selection. The root stays open, and a directory that holds
  /// no directory has no level to draw, so both are left as they are.
  function toggleIndexingDirectory(): void {
    const path = selectedIndexPath;
    if (path === null || path === "") return;
    if (expandedIndexDirs.includes(path)) {
      expandedIndexDirs = expandedIndexDirs.filter((dir) => dir !== path);
      if (openedDirectory === path) openedDirectory = null;
      return;
    }
    const node = indexing?.nodes.find((n) => n.path === path);
    if (!node || node.children_count === 0) return;
    expandedIndexDirs = [...expandedIndexDirs, path];
    openedDirectory = path;
  }

  /// The directory a double-click opened, until an answer lists its level.
  /// The canvas is then asked to bring the directory, its parent and what
  /// it holds into view. The press that opened it took the view from the
  /// canvas's own fit, so nothing else would.
  let openedDirectory: string | null = null;
  let indexingFit = $state<{ nonce: number; ids: string[] } | null>(null);

  function fitOpenedDirectory(open: readonly string[]): void {
    const dir = openedDirectory;
    if (dir === null || !open.includes(dir)) return;
    openedDirectory = null;
    const below = (indexing?.nodes ?? []).filter((n) => n.path !== "" && parentDir(n.path) === dir);
    indexingFit = {
      nonce: (indexingFit?.nonce ?? 0) + 1,
      ids: [dir, parentDir(dir), ...below.map((n) => n.path)].map(directoryNodeId),
    };
  }
  /// Resolve the selected node id back to a workspace-relative
  /// path. `directoryNodeId(path)` is the canonical mapping that
  /// generates the ids fed to GraphCanvas; this is its inverse.
  /// Returns null when nothing is selected or the id doesn't
  /// match a known folder node (defensive - the canvas only
  /// emits folder ids from the indexing spine).
  const selectedIndexPath = $derived.by<string | null>(() => {
    if (selectedIndexId === null) return null;
    if (selectedIndexId === "") return "";
    if (selectedIndexId.startsWith("directory:")) {
      return selectedIndexId.slice("directory:".length);
    }
    return null;
  });
  const selectedIndexLabel = $derived.by<string>(() => {
    if (selectedIndexPath === null) return "";
    if (selectedIndexPath === "") return workspace.info?.label ?? "workspace";
    return basename(selectedIndexPath);
  });

  // ---- carousel state ----------------------------------------------------

  // DashboardTab passes the slide cursor in (tab.carouselSlide, which the
  // layout persists, so a window reload restores the slide the user was
  // last on) plus `onSlideChange` to write moves back. The carousel is
  // CONTROLLED: tab.carouselSlide is the single source of truth, so the
  // dots stay in sync with no snapshot to drift, and a host that passes no
  // `onSlideChange` stays on the slide it passed. `active` is false while
  // the tab is hidden; the carousel then force-pauses auto-rotate and the
  // indexing poll.
  type Props = {
    selectedIndexId?: string | null;
    /// The directories opened on the Search slide: workspace-relative
    /// paths, without the root, which is always open. The host keeps them
    /// (a Dashboard tab saves them with its layout).
    expandedIndexDirs?: string[];
    inspectorWidth?: number;
    slide?: number;
    onSlideChange?: (slide: number) => void;
    active?: boolean;
    /// Slide indices the user switched off in the Dashboard tab menu.
    /// Auto-rotate and arrow nav skip these, and the dots hide
    /// them. Empty (the default) means every slot participates.
    disabledSlots?: number[];
    /// Per-tab auto-rotate opt-out. False suppresses
    /// auto-advance for this tab even when the global cycling pref is on;
    /// manual nav (arrows / dots) still works. Default true.
    autoRotate?: boolean;
  };
  let {
    selectedIndexId = $bindable(null),
    expandedIndexDirs = $bindable([]),
    inspectorWidth = $bindable(320),
    slide = DASHBOARD_METRICS_SLIDE,
    onSlideChange,
    active = true,
    disabledSlots = [],
    autoRotate = true,
  }: Props = $props();

  // The slot walks in state/tabs read the switched-off set from a
  // `disabledSlots` field, the way a tab carries it; this carousel has
  // only the prop.
  const slots = $derived({ disabledSlots });
  /// Enabled slide indices in order; backs the pagination dots so a
  /// disabled slot never gets a dot to click.
  const enabledSlots = $derived(
    DASHBOARD_SLOT_ORDER.filter((i) =>
      dashboardSlotEnabled(slots, i),
    ),
  );
  // Clamp the controlled cursor to range, then off any disabled slot to
  // the first enabled one. The template reads the current slot from
  // `slideIndex`, a derived view of the prop, not local state, so there
  // is nothing to keep in sync.
  const slideIndex = $derived.by(() => {
    const clamped = Math.min(
      Math.max(0, Math.floor(slide)),
      DASHBOARD_SLOT_COUNT - 1,
    );
    return dashboardSlotEnabled(slots, clamped)
      ? clamped
      : firstEnabledSlot(slots);
  });
  let hovering = $state(false);
  let focused = $state(false);
  /// `cycling` is the explicit, persisted preference. `hovering` /
  /// `focused` form the transient pause that lets users finish
  /// reading a slide; both axes independently suppress the timer.
  /// Defaults to true so `undefined` reads as "auto-rotate on".
  const cycling = $derived<boolean>(
    currentPreferences()?.empty_pane_carousel_cycling ?? true,
  );
  const paused = $derived(
    hovering || focused || !cycling || !active || !autoRotate,
  );

  /// Auto-rotate while neither hovered nor focused AND the user
  /// hasn't explicitly stopped the cycle. Reset the interval on
  /// every dependency change (slideIndex bumped by keyboard
  /// nudges, paused toggled by hover/focus/cycling) so manual nav
  /// doesn't lose the next-tick budget.
  $effect(() => {
    void slideIndex;
    void disabledSlots;
    if (paused) return;
    const handle = window.setInterval(() => {
      onSlideChange?.(nextEnabledSlot(slots, slideIndex));
    }, 5000);
    return () => window.clearInterval(handle);
  });

  async function toggleCycling(): Promise<void> {
    const next = !cycling;
    try {
      await api.setEmptyPaneCarouselCycling(next);
      const prefs = currentPreferences();
      if (prefs) prefs.empty_pane_carousel_cycling = next;
    } catch (err) {
      ui.status = `carousel toggle failed: ${(err as Error).message}`;
    }
  }

  function prev(): void {
    onSlideChange?.(prevEnabledSlot(slots, slideIndex));
  }
  function next(): void {
    onSlideChange?.(nextEnabledSlot(slots, slideIndex));
  }
  function goTo(i: number): void {
    if (!dashboardSlotEnabled(slots, i)) return;
    onSlideChange?.(
      ((i % DASHBOARD_SLOT_COUNT) + DASHBOARD_SLOT_COUNT) %
        DASHBOARD_SLOT_COUNT,
    );
  }
  function onKeyDown(e: KeyboardEvent): void {
    if (e.key === "ArrowLeft") {
      e.preventDefault();
      prev();
    } else if (e.key === "ArrowRight") {
      e.preventDefault();
      next();
    }
  }

  /// Re-fetch indexing state when the Search slide (index 1) becomes
  /// active, and poll every 3 s while it stays visible so orange (in-flight)
  /// nodes can flip to green as the indexer makes progress. A directory
  /// opened or closed changes the key, which asks again at once for the
  /// levels now drawn. The cleanup clears the timer on slide change /
  /// unmount so we never hammer the server in the background.
  $effect(() => {
    if (slideIndex !== 1 || !active) return;
    void openKey;
    const open = untrack(() => openDirs);
    void refreshIndexing(open);
    const handle = window.setInterval(() => {
      void refreshIndexing(open);
    }, 3000);
    return () => window.clearInterval(handle);
  });

</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<!-- svelte-ignore a11y_no_noninteractive_tabindex -->
<div
  class="carousel"
  class:carousel-wide={slideIndex === 1 || slideIndex === DASHBOARD_METRICS_SLIDE}
  role="region"
  aria-label="Dashboard carousel"
  aria-roledescription="carousel"
  tabindex="0"
  onmouseenter={() => (hovering = true)}
  onmouseleave={() => (hovering = false)}
  onfocusin={() => (focused = true)}
  onfocusout={() => (focused = false)}
  onkeydown={onKeyDown}
>
  <!-- The indexing and Metrics slides drop the 720px stage cap: the
       graph fills the tab width/height (minus a 10px breathing
       border), and the Metrics cards lay out in a grid under the
       slide's own, wider cap. The About + Workspace slides keep the
       centered column: their content is text-shaped and centered
       reads better there. -->
  <div class="slide-stage" class:slide-stage-wide={slideIndex === 1 || slideIndex === DASHBOARD_METRICS_SLIDE}>
    {#if slideIndex === DASHBOARD_METRICS_SLIDE}
      <MetricsSlide {active} />
    {:else if slideIndex === 2}
      <!-- About slot (id 2, shown last): version + attributions plus
           a "Fund the work" CTA with the donation QR + the website
           / source links, so the user has one self-contained
           surface to learn what chan is and how to support it. -->
      <div
        class="slide slide-about"
        class:slide-overflows={aboutOverflows}
        aria-label="About"
        use:watchOverflow
      >
        <div class="slide-body">
          <div class="slide-title">About</div>
          <div class="about-grid">
            <span class="k">chan version</span>
            <span class="v mono">{buildInfo?.version ?? "n/a"}</span>
            <span class="k">build</span>
            <span class="v mono">{buildInfo?.build ?? "n/a"}</span>
          </div>

          <div class="about-links">
            <a
              class="about-link"
              href="https://chan.app"
              onclick={openAboutLink}
              target="_blank"
              rel="noopener"
              title="chan.app"
            >
              <Globe size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>chan.app</span>
            </a>
            <a
              class="about-link"
              href="https://github.com/hexcroft/chan"
              onclick={openAboutLink}
              target="_blank"
              rel="noopener"
              title="github.com/hexcroft/chan"
            >
              <CodeXml size={14} strokeWidth={1.75} aria-hidden="true" />
              <span>github.com/hexcroft/chan</span>
            </a>
          </div>

          <div class="about-fund">
            <div class="fund-copy">
              <div class="fund-title">Fund the work</div>
              <p class="fund-text">
                Chan is independent software. Small tips help cover time
                spent on releases, packaging, and documentation.
                Share the love, cheers!
              </p>
            </div>
            <img
              class="fund-qr"
              src={withTokenQuery("/qr-donate.png")}
              alt="Donation QR code"
              width="160"
              height="160"
            />
          </div>

          <!-- Separator below the Fund-the-work QR, above the
               free/open-source tagline. -->
          <div class="about-sep" role="separator" aria-hidden="true"></div>

          <!-- A one-line statement that chan is built on open source and is
               itself free/open-source. The detailed dependency list is too
               much for the About page, and the license link
               lives in the repository rather than on this surface. -->
          <div class="about-credits">
            <p class="credits-tagline">
              Built on a strong open-source foundation. Chan is free and
              open-source software.
            </p>
          </div>
        </div>
      </div>
    {:else if slideIndex === 0}
      <!-- Workspace slot (id 0, shown after Metrics) hosts `WorkspaceInfoBody`,
           the same inspector body the file browser shows when the
           workspace-root row is selected. `WorkspaceInfoBody` owns its own
           scroll affordance via the slide's `overflow: auto`. -->
      <div class="slide slide-workspace" aria-label="Workspace info">
        <div class="slide-body">
          <div class="slide-title">Workspace</div>
          <div class="workspace-info-host">
            <WorkspaceInfoBody
              variant="dashboard"
              onLanguageClick={openGraphForLanguage}
              onContactNavigate={openGraphForContact}
            />
          </div>
        </div>
      </div>
    {:else}
      <!-- Search slot (index 1 / middle): the read-only, spine-only
           indexing graph. We synthesize a directory-only `folder`-node spine from
           `/api/indexing/state` and feed it to the same
           `GraphCanvas` the main Graph tab uses; the per-directory
           `indexState` drives the green / grey / pulsing-orange
           palette inside the canvas. The spine is drawn by level, the
           root's and each opened directory's, and a double-click opens
           or closes a directory. No other chrome (depth slider / filter
           chips): the slide is a status read-out. -->
      <div class="slide slide-indexing" aria-label="Indexing graph">
        <!-- The slot is labelled "Search": the graph itself is the indexing
             spine, so its aria-label stays "Indexing graph". -->
        <div class="slide-title">Search</div>
        {#if indexingError}
          <div class="indexing-stub">
            <p>Couldn't load indexing state.</p>
            <p class="indexing-state">{indexingError}</p>
          </div>
        {:else if !indexing && indexingLoading}
          <div class="indexing-stub">
            <p>Loading indexing state...</p>
          </div>
        {:else if !indexing}
          <div class="indexing-stub">
            <p>Indexing state unavailable.</p>
          </div>
        {:else if indexingGraph.nodes.length === 0}
          <div class="indexing-stub">
            <p>No directories to graph yet.</p>
            {#if indexLabel}
              <p class="indexing-state">currently {indexLabel}</p>
            {/if}
          </div>
        {:else}
          <div class="indexing-row" class:details-settling={detailsSettling}>
            <div class="indexing-graph-host">
              <GraphCanvas
                open={slideIndex === 1}
                paused={!active}
                nodes={indexingGraph.nodes}
                edges={indexingGraph.edges}
                visibleNodeIds={indexingNodeIds}
                visibleEdges={indexingGraph.edges}
                focalIds={indexingFocal}
                focalAnchor="bounds"
                selectedId={selectedIndexId}
                onSelect={onIndexingSelect}
                onSetAsScope={toggleIndexingDirectory}
                expansionFitRequest={indexingFit}
              />
            </div>
            <!-- Selecting a directory node surfaces the same
                 FileInfoBody (via InspectorBody's directory arm)
                 that the File Browser + Graph tab use for folder
                 rows. Clicking the canvas background calls
                 onSelect(null) which clears `selectedIndexId`; the
                 inspector collapses with it. -->
            {#if selectedIndexPath !== null}
              <Inspector
                title={selectedIndexLabel}
                floating
                reserveSpace={!detailsSettling}
                bind:width={inspectorWidth}
                onClose={() => onIndexingSelect(null)}
              >
                <div class="indexing-inspector-body">
                  <!-- This index-graph inspector is directory-only and
                       read-only. Suppress Upload (allowUpload=false) and bind
                       the same dir helpers the File Browser tree menu uses, so
                       it offers Show Directory / Graph from here / New Terminal
                       (Download stays). Each guards on selectedIndexPath; the
                       block is already gated on it being non-null. -->
                  <InspectorBody
                    selection={{
                      kind: "directory",
                      path: selectedIndexPath,
                      label: selectedIndexLabel,
                    }}
                    showRefs={false}
                    allowUpload={false}
                    onReveal={() => {
                      if (selectedIndexPath === null) return;
                      revealPathInBrowser(selectedIndexPath, {
                        enter: true,
                        inspectorOpen: true,
                      });
                    }}
                    onSetAsScope={() => {
                      if (selectedIndexPath === null) return;
                      openFsGraphForDirectory(selectedIndexPath);
                    }}
                    onNewTerminal={() => {
                      if (selectedIndexPath === null) return;
                      openTerminalInPane(
                        layout.activePaneId,
                        terminalFromHereTarget(selectedIndexPath, true),
                      );
                    }}
                  />
                </div>
              </Inspector>
            {/if}
          </div>
          <div class="indexing-legend" aria-hidden="true">
            <span class="legend-pair">
              <span class="dot" style="background: var(--accent);"></span>
              indexed
            </span>
            {#if hasIndexingNodes}
              <span class="legend-pair">
                <span class="dot pulse" style="background: var(--g-doc);"></span>
                indexing
              </span>
            {/if}
            {#if hasPendingNodes}
              <span class="legend-pair">
                <span class="dot" style="background: var(--text-secondary);"></span>
                pending
              </span>
            {/if}
          </div>
          {#if hasOpenableNodes}
            <div class="indexing-hint">double-click a directory to open it</div>
          {/if}
        {/if}
      </div>
    {/if}
  </div>

  <div class="carousel-controls">
    <button
      class="nav-arrow"
      type="button"
      onclick={prev}
      aria-label="previous slide"
    >
      <ChevronLeft size={16} strokeWidth={1.75} aria-hidden="true" />
    </button>
    <div class="dots" role="tablist" aria-label="carousel slides">
      {#each enabledSlots as i (i)}
        <button
          type="button"
          class="dot-btn"
          class:active={slideIndex === i}
          role="tab"
          aria-selected={slideIndex === i}
          aria-label={DASHBOARD_SLOT_LABELS[i]}
          onclick={() => goTo(i)}
        ></button>
      {/each}
    </div>
    <button
      class="nav-arrow"
      type="button"
      onclick={next}
      aria-label="next slide"
    >
      <ChevronRight size={16} strokeWidth={1.75} aria-hidden="true" />
    </button>
    <!-- Persisted cycle toggle. Sits to the right of the dots so it
         doesn't compete with the navigation affordances; the icon
         mirrors the standard play/pause-while-cycling convention.
         Pointer-hover-pause and focus-pause stay independent (those
         are transient, this one is the explicit user choice). -->
    <button
      class="cycle-toggle"
      type="button"
      onclick={toggleCycling}
      aria-label={cycling ? "stop carousel cycle" : "resume carousel cycle"}
      title={cycling ? "Stop cycling" : "Resume cycling"}
    >
      {#if cycling}
        <Pause size={14} strokeWidth={1.75} aria-hidden="true" />
      {:else}
        <Play size={14} strokeWidth={1.75} aria-hidden="true" />
      {/if}
    </button>
  </div>
</div>

<style>
  .carousel {
    /* The carousel must size to its tab host. `flex: 1` +
       `min-height: 0` lets it fill the Dashboard tab's flex column
       without trapping overflow at the carousel root. Slide-level
       scroll handles content that overflows the current size;
       resizing the host tab reflows naturally because the
       slide-stage uses the parent's box. */
    flex: 1;
    min-height: 0;
    min-width: 0;
    display: flex;
    flex-direction: column;
    align-items: center;
    padding: 2rem 1rem 1rem;
    outline: none;
    gap: 1rem;
  }
  /* Slides use a centered-stack rhythm (soft type, secondary
     color). The stage fills the remaining vertical space inside the
     carousel; each slide scrolls independently when its content
     exceeds the stage. */
  .slide-stage {
    display: flex;
    flex-direction: column;
    align-items: stretch;
    flex: 1;
    min-height: 0;
    width: 100%;
    max-width: 720px;
  }
  /* Wide variant, for the indexing and Metrics slides. The graph
     slide needs the full tab width/height to read; the column cap
     that suits About + Workspace text content makes the spine look
     constrained to a vertical band, and the Metrics slide caps its
     own width and centers itself in the stage. `max-width: none`
     drops the 720px cap; the carousel-wide variant tightens the
     carousel's own padding so the breathing border around the canvas
     reads as ~10px instead of the 16-32px the About/Workspace slides
     want. */
  .slide-stage-wide {
    max-width: none;
  }
  .carousel-wide {
    padding: 10px 10px 1rem;
  }
  .slide {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 1.25rem;
    color: var(--text-secondary);
    flex: 1;
    min-height: 0;
    width: 100%;
    /* Slide owns the vertical overflow so the inspector / about
       content stays scrollable when the tab shrinks. Horizontal
       stays hidden so the dot/nav row below the stage never
       wraps. */
    overflow-y: auto;
    overflow-x: hidden;
  }
  /* The Workspace and About slides keep the stage's whole box and their own
     scroll, and hold their content in a body with auto margins. The margins
     take only the room the slide has to spare: in a slide larger than the
     body they put it in the middle on both axes, and in a smaller one they
     are zero, so the body starts at the slide's top and scrolls from its
     first line. `justify-content: center` would push a taller body's first
     lines above the scroll origin, out of reach. */
  .slide-body {
    display: flex;
    flex-direction: column;
    flex: none;
    width: 100%;
    margin: auto;
  }
  .slide-title {
    font-size: 14px;
    letter-spacing: 0.05em;
    text-transform: uppercase;
    color: var(--text-secondary);
    opacity: 0.7;
  }
  /* --- Slide 2 (About) --- */
  .slide-about {
    align-items: stretch;
    color: var(--text);
    opacity: 1;
    /* The side padding sits inside the column's width, so the content is
       centered in the column rather than 4px right of its middle. */
    box-sizing: border-box;
    padding: 0 0.25rem;
  }
  /* A slide that scrolls ends with a bottom pad matching the carousel's own
     2rem above the slide; without it the credits line ends flush against the
     stage edge while the top of the same card keeps its margin. A slide that
     fits takes none, since the pad would take room from below the body and
     move it off the middle. */
  .slide-about.slide-overflows {
    padding-bottom: 2rem;
  }
  .slide-about .slide-body {
    gap: 0.9rem;
  }
  .slide-about .slide-title {
    align-self: center;
  }
  .about-grid {
    display: grid;
    grid-template-columns: max-content 1fr;
    gap: 6px 14px;
    font-size: 13px;
    width: 100%;
  }
  .about-grid .k {
    color: var(--text-secondary);
  }
  .about-grid .v {
    color: var(--text);
  }
  .about-grid .v.mono {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
  /* Chan's own license sits on the version row, spaced from the
     version string and styled as a link rather than mono text. */
  .about-links {
    display: flex;
    flex-wrap: wrap;
    gap: 0.5rem 1rem;
    font-size: 13px;
  }
  .about-link {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    color: var(--link, var(--text));
    text-decoration: none;
  }
  .about-link:hover,
  .about-link:focus-visible {
    text-decoration: underline;
  }
  .about-fund {
    display: flex;
    gap: 1rem;
    align-items: center;
    padding-top: 0.5rem;
    border-top: 1px dashed var(--border);
    flex-wrap: wrap;
  }
  .fund-copy {
    flex: 1;
    min-width: 200px;
  }
  .fund-title {
    font-size: 14px;
    font-weight: 600;
    color: var(--text);
    margin-bottom: 4px;
  }
  .fund-text {
    margin: 0;
    color: var(--text-secondary);
    font-size: 13px;
    line-height: 1.4;
  }
  .fund-qr {
    width: 160px;
    height: 160px;
    image-rendering: pixelated;
    border-radius: 6px;
    background: #fff;
    padding: 6px;
    flex-shrink: 0;
  }
  /* Separator between the Fund-the-work QR and the free/open-source
     tagline below it. */
  .about-sep {
    height: 1px;
    background: var(--border);
    opacity: 0.6;
    margin: 0.25rem 0;
  }
  /* Open-source attribution. A flowing credits paragraph rather
     than the k/v grid above, since the library list is long; same
     muted/underlined-link treatment as the licenses block. */
  .about-credits {
    width: 100%;
    font-size: 13px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .about-credits .credits-tagline {
    color: var(--text);
    margin: 0;
  }
  /* --- Slide 0 (Workspace info) --- */
  .slide-workspace {
    align-items: stretch;
    padding: 0;
    color: var(--text);
    opacity: 1;
  }
  .slide-workspace .slide-body {
    gap: 0.5rem;
  }
  .slide-workspace .slide-title {
    align-self: center;
  }
  /* --- Slide 1 (Indexing graph) --- */
  /* `slide` defaults to `align-items: center` which would collapse
     the canvas host to its intrinsic width. The indexing slide
     wants the spine to occupy the full slide width, so we stretch
     the cross-axis here. */
  .slide-indexing {
    align-items: stretch;
    gap: 0.5rem;
    color: var(--text);
    opacity: 1;
    overflow: hidden;
  }
  .slide-indexing .slide-title {
    align-self: center;
  }
  /* A waiting, error or empty note takes the graph's place: auto margins put
     it in the middle of the room under the title, across and down, as the
     Metrics slide places its body. */
  .indexing-stub {
    text-align: center;
    max-width: 360px;
    margin: auto;
    font-size: 13px;
    line-height: 1.45;
    color: var(--text-secondary);
  }
  .indexing-stub p {
    margin: 0 0 0.5rem;
  }
  /* The note's box ends at its last line, so its text is what is centered. */
  .indexing-stub p:last-child {
    margin-bottom: 0;
  }
  .indexing-state {
    color: var(--warn-text);
    font-size: 12px;
  }
  /* GraphCanvas fills its host. The host itself flex-grows inside
     the slide so the spine renders into the full available area and
     reflows with the Dashboard tab resize, just like the main Graph
     tab. `.indexing-row` wraps the canvas host + the inline
     inspector side-by-side; the host flex-grows so the inspector
     slides in without pushing the graph off-screen. */
  .indexing-row {
    flex: 1;
    min-height: 0;
    width: 100%;
    display: flex;
    flex-direction: row;
    align-items: stretch;
    min-width: 0;
    position: relative;
    isolation: isolate;
    overflow-x: auto;
  }
  /* Details as a click has just opened it: see `settleDetails`. */
  .indexing-row.details-settling :global(aside.inspector) {
    pointer-events: none;
  }
  .indexing-graph-host {
    flex: 1;
    min-height: 0;
    min-width: 200px;
    position: relative;
  }
  .indexing-inspector-body {
    flex: 1;
    min-height: 0;
    overflow: auto;
    padding: 0.5rem 0.75rem;
  }
  .indexing-legend {
    display: flex;
    gap: 14px;
    font-size: 11px;
    color: var(--text-secondary);
    margin-top: 4px;
    align-self: center;
  }
  .indexing-hint {
    font-size: 11px;
    color: var(--text-secondary);
    margin-top: 2px;
    align-self: center;
  }
  .indexing-legend .legend-pair {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }
  .indexing-legend .dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
  }
  /* Indexing-state legend pulse mirrors the GraphCanvas pulse on
     in-flight directory nodes (alpha modulation, ~1100ms cycle).
     The canvas paint loop handles the node-level animation in JS;
     this keyframe keeps the legend swatch in sync visually. */
  .indexing-legend .dot.pulse {
    animation: indexing-pulse 1.1s ease-in-out infinite;
  }
  @keyframes indexing-pulse {
    0%, 100% { opacity: 1; }
    50%      { opacity: 0.55; }
  }
  @media (prefers-reduced-motion: reduce) {
    .indexing-legend .dot.pulse {
      animation: none;
    }
  }
  /* --- Controls --- */
  .carousel-controls {
    display: flex;
    align-items: center;
    gap: 8px;
    padding-top: 0.25rem;
  }
  .nav-arrow,
  .cycle-toggle {
    background: none;
    border: 0;
    padding: 4px;
    color: var(--text-secondary);
    cursor: pointer;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 4px;
    opacity: 0.5;
    transition: opacity 120ms ease, background 120ms ease;
  }
  .nav-arrow:hover,
  .cycle-toggle:hover {
    opacity: 1;
    background: var(--hover-bg);
  }
  /* Soft separator between the navigation cluster and the
     cycle toggle so they read as two control groups. */
  .cycle-toggle {
    margin-left: 6px;
    border-left: 1px solid var(--border);
    border-radius: 0 4px 4px 0;
    padding-left: 8px;
  }
  .dots {
    display: inline-flex;
    gap: 6px;
  }
  .dot-btn {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    border: 0;
    padding: 0;
    background: var(--text-secondary);
    opacity: 0.35;
    cursor: pointer;
    transition: opacity 120ms ease, transform 120ms ease;
  }
  .dot-btn:hover {
    opacity: 0.7;
  }
  .dot-btn.active {
    opacity: 0.9;
    transform: scale(1.2);
  }
  /* No inset focus ring here. The surrounding `.pane.focused` style
     (Pane.svelte) already draws the focus indicator around the
     entire pane in the multi-pane case; a second 2px ring around
     just the carousel body would paint a visibly thicker border on
     the body than along the top-bar chrome. Single-pane empty
     carousels have no indicator either way (there's only one pane to
     be focused). */
</style>
