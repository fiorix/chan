<script lang="ts">
  import PrivateField from "@chan/web-shared/PrivateField.svelte";
  import { privacy, privateText } from "@chan/web-shared/privacy";
  // The machine-first library tree: LOCAL, each registered devserver and each
  // tmux control-mode connection as an equal top-level machine, each owning
  // its windows. A machine block is a header
  // (its machine-level actions) over the connected/local content: a TERMINALS
  // section (control terminals pinned first, the machine's own and then the
  // buried ones of the tmux connections its terminals ran, each with its
  // connection's detach, then standalone terminals) and a
  // WORKSPACES section of collapsible cards whose windows nest inside on expand.
  // A disconnected devserver shows only its header + a connect prompt. The
  // grouping is the pure lib/machineTree; this component is the presentation +
  // the per-row actions. The read-only surface shows the on-state statically
  // with no mutation controls, but keeps the [edit config] view and can still
  // expand a card to read its windows.
  //
  // On the desktop surface the machine cards are a carousel deck (Carousel):
  // All windows first, This machine, the devservers by name, the tmux
  // connections, a Connecting card while windows wait for their machine, and
  // the Add devserver card last. Other surfaces list the cards one under
  // another.
  import {
    AppWindow,
    ChevronRight,
    CircleAlert,
    Columns3,
    EyeOff,
    FolderPlus,
    Globe,
    House,
    LoaderCircle,
    CircleQuestionMark,
    Lock,
    Pencil,
    Plug,
    Power,
    SquareTerminal,
    ShieldOff,
    Unplug,
  } from "@lucide/svelte";
  import WindowRow from "./WindowRow.svelte";
  import Carousel from "./Carousel.svelte";
  import AllWindows from "./AllWindows.svelte";
  import AddCard from "./AddCard.svelte";
  import DevserverForm from "./DevserverForm.svelte";
  import OsIcon, { hasOsIcon } from "./OsIcon.svelte";
  import ConnectionFace from "./ConnectionFace.svelte";
  import ConnectionDetail from "./ConnectionDetail.svelte";
  import {
    library,
    revokeDevserverNativeTrust,
    disconnectDevserver,
    reportError,
    clearError,
  } from "../state/library.svelte";
  import {
    ALL_WINDOWS_CARD,
    connectComputer,
    canOpenWorkspaceWindow,
    detachTmux,
    newTerminal,
    newWorkspaceTerminalWindow,
    newTmuxWindow,
    newWorkspaceWindow,
    openTmuxWindow,
    setWorkspacePower,
  } from "../state/computerActions";
  import { checksVisible, isSelected, toggleSelected } from "../state/selection.svelte";
  import { isPending, servedKey, wsKey, dsKey } from "../state/pending.svelte";
  import { hasControlAttention } from "../state/controlAttention.svelte";
  import { openEditDevserver, openNewDialog } from "../state/dialog.svelte";
  import { rootName } from "../lib/windowLabel";
  import {
    buildMachineTree,
    machineName,
    machineWindowCount,
    tmuxWindowMachine,
    type MachineNode,
    type TmuxControlRow,
    type WorkspaceNode,
  } from "../lib/machineTree";
  import { readOnly, hasDesktopBridge, hostOs, isMobileAppShell } from "../state/capabilities";
  import { demoState, resetDemo } from "../state/demo.svelte";
  import { contradictingState, powerWord, unactionable, workspaceCondition } from "../api/library";
  import type { DevserverEntry, TmuxWindowEntry, WorkspaceEntry } from "../api/library";

  // The whole tree, recomputed when any of the feeds change: workspaces,
  // windows, devservers and the tmux connections all drive it.
  const tree = $derived(
    buildMachineTree(
      library.devservers,
      library.workspaces,
      library.windows,
      library.tmuxConnections,
    ),
  );

  function displayName(ws: WorkspaceEntry): string {
    return ws.label || rootName(ws.path) || ws.path;
  }
  function devserverName(ds: DevserverEntry): string {
    return ds.label || `${ds.host}:${ds.port}`;
  }
  function endpoint(ds: DevserverEntry): string {
    return ds.url || `${ds.host}:${ds.port}`;
  }

  // The "via <gateway>" note on a synthesized roster row: the owning gateway's
  // label (or URL host), resolved from the registry; the row's own gateway_url
  // is the fallback when the gateway just left the registry mid-refresh.
  function hostOf(url: string): string {
    try {
      return new URL(url).host;
    } catch {
      return url;
    }
  }
  function owningGatewayName(ds: DevserverEntry): string {
    const gw = library.gateways.find((g) => g.id === ds.gateway_id);
    if (gw) return gw.label || hostOf(gw.url);
    return hostOf(ds.gateway_url);
  }

  // The persisted collapse key for a machine card: "local" for the local card,
  // the devserver's stable id per devserver, and the connection id behind a
  // prefix for a tmux connection, so no two kinds can share a deck key.
  function machineKey(node: MachineNode): string {
    if (node.kind === "local") return "local";
    if (node.kind === "tmux") return `tmux:${node.connection}`;
    return node.devserver!.id;
  }

  // Per-workspace card expand state, keyed by the machine and workspace so it
  // survives the live watch-push re-renders (never reset on a poll). Default
  // collapsed; the count badge shows how many windows are nested.
  const expanded = $state<Record<string, boolean>>({});
  function isExpanded(id: string): boolean {
    return expanded[id] === true;
  }
  function toggleExpand(id: string): void {
    expanded[id] = !expanded[id];
  }

  // Per-row / per-action failures surface in the banner (the actions throw so the
  // bulk loop can count failures; the per-row caller catches here).
  async function run(action: Promise<void>): Promise<void> {
    clearError();
    try {
      await action;
    } catch (e) {
      reportError(e);
    }
  }

  // The pending key for a workspace row (local by workspace_id, served by
  // devserver_id + prefix), matching the action handlers.
  function rowKey(ws: WorkspaceEntry): string {
    return ws.devserver_id === null ? wsKey(ws.workspace_id) : servedKey(ws.devserver_id, ws.prefix);
  }

  // Workspace spinner = backend reports a lifecycle transition OR the optimistic
  // bridge is open between a click and the first refetch.
  function spinning(ws: WorkspaceEntry): boolean {
    return workspaceCondition(ws.status) === "busy" || isPending(rowKey(ws));
  }

  // No lifecycle action may touch the row: another Chan process holds the
  // mount, or whether one does could not be read. The two share the disabled
  // control and differ in wording (`lockUnknown`).
  function locked(ws: WorkspaceEntry): boolean {
    return unactionable(ws.status);
  }

  // The writer lock could not be read. The row must not claim another process
  // holds the workspace, only that its lock state is unknown.
  function lockUnknown(ws: WorkspaceEntry): boolean {
    return workspaceCondition(ws.status) === "unknown";
  }

  // The editable row's power control is its only state text: it is lit from
  // the desired state while New window follows the observed one, so a row
  // whose two disagree says both after the action (`Turn on (Off, running)`).
  function powerAction(ws: WorkspaceEntry, name?: string): string {
    const verb = ws.on ? "Turn off" : "Turn on";
    const target = name === undefined ? verb : `${verb} ${name}`;
    return contradictingState(ws.on, ws.status) === null ? target : `${target} (${powerWord(ws)})`;
  }

  // A mounted tenant whose root is not usable. The row keeps its controls (the
  // mount is up and turning it off is the action that helps) but must not read
  // as healthy, so the accent tint gives way to the degraded one and the
  // reason rides beside the name.
  function degraded(ws: WorkspaceEntry): boolean {
    return workspaceCondition(ws.status) === "degraded";
  }

  const connected = (ds: DevserverEntry): boolean => ds.status === "connected";
  // The desktop lists none of this devserver's windows or workspaces while
  // its workspace poll finds it not answering, so a card with no rows then
  // is not an empty devserver.
  const rowsHidden = (ds: DevserverEntry): boolean => ds.rows_hidden === true;
  // The connection health the desktop reads for a devserver it holds a
  // connection to; null without one, and for a row from a producer that
  // sends no key.
  const health = (ds: DevserverEntry) => ds.connection_health ?? null;
  // The face's image, by id: the edit button around a configured devserver's
  // identity is labelled for its action, which replaces what it holds for a
  // screen reader, so it names the face as its description.
  const faceIdBase = $props.id();
  const faceId = (ds: DevserverEntry): string => `${faceIdBase}-face-${ds.id}`;
  // The faces count waits and ages against this clock. A quarter-second tick
  // while any reading shows moves every count by whole seconds without
  // skipping one, and each fresh list of rows restarts it, so a reading
  // counts from the moment it arrives: a stall the desktop read at 4 s never
  // shows a count from a tick before it. The clock stops while the page is
  // hidden, where no count shows, and reads the time again when it shows.
  let now = $state(Date.now());
  const readingShown = $derived(library.devservers.some((ds) => health(ds) !== null));
  let pageShown = $state(typeof document === "undefined" || document.visibilityState === "visible");
  $effect(() => {
    const read = (): void => { pageShown = document.visibilityState === "visible"; };
    document.addEventListener("visibilitychange", read);
    return () => document.removeEventListener("visibilitychange", read);
  });
  $effect(() => {
    if (!readingShown || !pageShown) return;
    void library.devservers;
    now = Date.now();
    const timer = setInterval(() => { now = Date.now(); }, 250);
    return () => clearInterval(timer);
  });
  // The devserver's connection dropped out from under it: the control script
  // exited, or a connected transport stopped answering. The identity row's
  // machine icon turns RED (the same icon is green while connected)
  // in place of a textual "connection lost" cue; the control row's eye flash
  // rides the same attention state. Both clear on recovery, reconnect, the
  // user acting on the control row, or the row leaving the feed.
  // A devserver whose feed sockets went dead post-sleep (the desktop watchdog
  // sets status `unreachable` while the connection record still exists) is the
  // honest source here: a gateway devserver structurally can't hold control
  // attention (the 5s workspace poll's fresh-TCP successes clear it), so the
  // status field, not attention, carries its lost icon colour.
  const connectionLost = (ds: DevserverEntry): boolean =>
    ds.status === "unreachable" ||
    (ds.library_id !== null && ds.library_id !== undefined && hasControlAttention(ds.library_id));
  // Devserver spinner = backend reports the dial in flight (`connecting`) OR the
  // optimistic bridge is open. A dropped tunnel lands `disconnected` + clears it.
  const dsSpinning = (ds: DevserverEntry): boolean =>
    ds.status === "connecting" || isPending(dsKey(ds.id));
  const machineStatusTitle = (ds: DevserverEntry): string =>
    connectionLost(ds)
      ? "Connection lost"
      : connected(ds)
        ? "Connected"
        : dsSpinning(ds)
          ? "Connecting"
          : "Disconnected";

  // A machine shows its content block while connected, while a fresh dial is
  // `connecting`, while its feed is `unreachable` (a live-but-degraded connection
  // whose record still exists -- keep its windows visible so each can raise its
  // own DisconnectOverlay Reconnect), or while it still owns a control terminal,
  // its own or a tmux connection's.
  // The own control terminal clause keeps a disconnected devserver's DEAD
  // "process exited" control row mounted (the script died, connection torn
  // down, control terminal kept alive) so it can flash for attention and the
  // user can open it to read the death reason; the row clears once the control
  // terminal is closed and its record leaves the feed. The tmux clause keeps a
  // tmux connection's control terminal that the tree moved here, off the
  // connection's card, so that terminal is never on no card.
  function hasContent(node: MachineNode): boolean {
    return (
      node.kind === "local" ||
      (node.devserver !== null &&
        (connected(node.devserver) ||
          node.devserver.status === "connecting" ||
          node.devserver.status === "unreachable" ||
          node.control.length > 0 ||
          node.tmuxControls.length > 0))
    );
  }

  // In the mobile app shell there is no local Chan host, so "This machine" is
  // omitted while remote devservers and tmux connections remain visible. A
  // mobile browser on a devserver's own launcher keeps that devserver's card.
  const visibleMachines = $derived(
    isMobileAppShell ? tree.machines.filter((node) => node.kind !== "local") : tree.machines,
  );

  // The carousel deck: All windows, the machines in tree order (This machine, then the
  // devservers by name), the Connecting card while orphan windows wait, and
  // the Add devserver card last. Keys match the machine collapse keys.
  type DeckCard =
    | { key: string; label: string; kind: "windows" }
    | { key: string; label: string; kind: "machine"; node: MachineNode }
    | { key: string; label: string; kind: "orphans" }
    | { key: string; label: string; kind: "add" };
  const deckCards = $derived.by((): DeckCard[] => {
    const cards: DeckCard[] = [{ key: ALL_WINDOWS_CARD, label: "All windows", kind: "windows" }, ...visibleMachines.map((node) => ({
      key: machineKey(node),
      label: privateText(machineName(node), node.kind === "local" ? "This machine" : "Computer"),
      kind: "machine" as const,
      node,
    }))];
    if (tree.orphans.length) cards.push({ key: "orphans", label: "Connecting", kind: "orphans" });
    cards.push({ key: "add-devserver", label: "Add devserver", kind: "add" });
    return cards;
  });

  function machineIsEmpty(node: MachineNode): boolean {
    return (
      node.control.length === 0 &&
      node.tmuxControls.length === 0 &&
      node.terminals.length === 0 &&
      node.workspaces.length === 0 &&
      node.looseWindows.length === 0 &&
      node.unopened.length === 0
    );
  }
</script>

<!-- A tmux window past the cap: the connection opened no chan window for it,
     so there is no record to focus or hide. It reads as a hidden row, and its
     show asks the connection to open it; the chan window then arrives through
     the feed as an ordinary row. The read-only surface, which can ask nothing,
     shows the hidden mark alone. -->
{#snippet tmuxWindowRow(connection: string, tw: TmuxWindowEntry)}
  {@const name = tw.name || tw.id}
  <div class="row" data-deck-row tabindex="-1">
    <span class="unopened-glyph" aria-hidden="true"><SquareTerminal size={15} /></span>
    <div class="row-main">
      <span class="row-name">{name}</span>
      <span class="row-sub">{tw.id} · {tw.panes} pane{tw.panes === 1 ? "" : "s"}</span>
    </div>
    {#if readOnly}
      <span class="unopened-glyph" title="Hidden" aria-label="Hidden"><EyeOff size={14} /></span>
    {:else}
      <div class="row-actions">
        <button
          class="icon-btn"
          type="button"
          title="Show window (h)"
          data-deck-key="h"
          aria-label={`Show tmux window ${name}`}
          onclick={() => run(openTmuxWindow(connection, tw))}>
          <EyeOff size={16} />
        </button>
      </div>
    {/if}
  </div>
{/snippet}

<!-- A tmux connection's control terminal on the card of the machine whose
     terminal ran `tmux -CC`, the one card that lists it while the connection
     runs: buried, with the connection's detach on the row, since this card
     has no connection title to carry it. The context names the connection
     and its session, so two runs on one machine read apart. A record that
     has not arrived places no row here (the tree keeps it on the connection's
     card), so the row always has a connection to ask.
     The read-only surface, which can ask nothing, shows the row alone. -->
{#snippet tmuxControlRow(row: TmuxControlRow)}
  {@const connection = tmuxWindowMachine(row.node.tmux, row.node.tmuxHost)}
  <WindowRow w={row.window} icon context={connection}>
    {#snippet actions()}
      {#if !readOnly}
        <button
          class="icon-btn on"
          type="button"
          title="Detach (o)"
          data-deck-key="o"
          aria-label={`Detach ${privateText(connection, "tmux computer")}`}
          onclick={() => run(detachTmux(row.node.connection!))}>
          <Unplug size={16} />
        </button>
      {/if}
    {/snippet}
  </WindowRow>
{/snippet}

{#snippet workspaceCard(node: WorkspaceNode, kind: "workspace" | "served", devserverId: string | null)}
  {@const ws = node.ws}
  {@const key = rowKey(ws)}
  {@const hasWindows = node.count > 0}
  {@const checked =
    kind === "workspace"
      ? isSelected("workspace", ws.workspace_id)
      : isSelected("served", ws.prefix, devserverId ?? undefined)}
  <div class="ws-card">
    <div class="ws-head" data-deck-row tabindex="-1" class:selected={!readOnly && checked}>
      {#if !readOnly && checksVisible()}
        <input
          class="row-check"
          type="checkbox"
          {checked}
          aria-label={`Select ${displayName(ws)}`}
          onchange={() =>
            kind === "workspace"
              ? toggleSelected("workspace", ws.workspace_id)
              : toggleSelected("served", ws.prefix, devserverId ?? undefined)} />
      {/if}
      {#if hasWindows}
        <button
          class="chevron"
          class:expanded={isExpanded(key)}
          type="button"
          aria-label={`${isExpanded(key) ? "Collapse" : "Expand"} ${displayName(ws)}`}
          aria-expanded={isExpanded(key)}
          onclick={() => toggleExpand(key)}>
          <ChevronRight size={15} />
        </button>
      {:else}
        <span class="chevron-spacer" aria-hidden="true"></span>
      {/if}
      <div class="row-main">
        <span class="row-name">
          {displayName(ws)}
          {#if ws.error}
            <span class="row-error" class:degraded={degraded(ws)} title={privateText(ws.error, "Workspace unavailable")}>
              <CircleAlert size={14} />
            </span>
          {/if}
        </span>
        <PrivateField field={`workspace:${ws.workspace_id}:path`} label="workspace path"><span class="row-sub" title={ws.path}>{ws.path}</span></PrivateField>
      </div>
      {#if hasWindows}
        {@render windowCount(node.count)}
      {/if}
      {#if readOnly}
        <span
          class="pill"
          class:on={ws.on && !degraded(ws)}
          class:degraded={degraded(ws)}
          title={degraded(ws) ? privateText(ws.error, "Workspace unavailable") : undefined}
          aria-disabled="true">
          {lockUnknown(ws)
            ? "Unknown"
            : locked(ws)
              ? "Locked"
              : degraded(ws)
                ? "Degraded"
                : powerWord(ws)}
        </span>
      {:else}
        <button
          class="icon-btn"
          type="button"
          disabled={workspaceCondition(ws.status) !== "ready" ||
            spinning(ws) ||
            !canOpenWorkspaceWindow(ws)}
          title={!canOpenWorkspaceWindow(ws)
            ? "The session leader manages this workspace's windows"
            : `New window of ${displayName(ws)} (w)`}
          data-deck-key="w"
          aria-label={`New window of ${displayName(ws)}`}
          onclick={() => run(newWorkspaceWindow(ws))}>
          <AppWindow size={16} />
        </button>
        <button
          class="icon-btn"
          type="button"
          disabled={workspaceCondition(ws.status) !== "ready" ||
            spinning(ws) ||
            !canOpenWorkspaceWindow(ws)}
          title={!canOpenWorkspaceWindow(ws)
            ? "The session leader manages this workspace's windows"
            : `New terminal window of ${displayName(ws)} (t)`}
          data-deck-key="t"
          aria-label={`New terminal window of ${displayName(ws)}`}
          onclick={() => run(newWorkspaceTerminalWindow(ws))}>
          <SquareTerminal size={16} />
        </button>
        <button
          class="icon-btn"
          class:on={ws.on && !degraded(ws)}
          class:degraded={degraded(ws)}
          class:locked={locked(ws)}
          type="button"
          disabled={spinning(ws) || locked(ws)}
          title={lockUnknown(ws)
            ? "Could not read this workspace's lock state"
            : locked(ws)
              ? "Workspace is open in another Chan process"
              : spinning(ws)
              ? "Working…"
              : `${powerAction(ws)} (o)`}
          data-deck-key="o"
          aria-label={lockUnknown(ws)
            ? `Lock state of ${displayName(ws)} could not be read`
            : locked(ws)
              ? `${displayName(ws)} is open in another Chan process`
              : spinning(ws)
              ? `Working on ${displayName(ws)}`
              : `${powerAction(ws, displayName(ws))} (o)`}
          onclick={() => run(setWorkspacePower(ws, !ws.on))}>
          {#if spinning(ws)}
            <LoaderCircle class="spin" size={16} />
          {:else if lockUnknown(ws)}
            <CircleQuestionMark size={16} />
          {:else if locked(ws)}
            <Lock size={16} />
          {:else}
            <Power size={16} />
          {/if}
        </button>
      {/if}
    </div>
    {#if hasWindows && isExpanded(key)}
      <div class="ws-windows">
        {#each node.windows as w (w.window_id)}
          <WindowRow {w} icon />
        {/each}
      </div>
    {/if}
  </div>
{/snippet}

{#snippet machineContent(node: MachineNode)}
  {@const kind = node.kind === "local" ? "workspace" : "served"}
  {@const devserverId = node.devserver?.id ?? null}
  <div class="machine-content">
    {#if node.control.length || node.tmuxControls.length || node.terminals.length || node.unopened.length}
      <!-- A tmux card's rows are the connection's windows, and the section
           says so; its windows with no chan window yet follow the open ones.
           Its control terminal leads only while no machine card holds it
           (the tree's rule). A machine's control terminals lead, its own and
           then those of the tmux connections its terminals ran. -->
      <div class="section-label">{node.kind === "tmux" ? "Windows" : "Terminals"}</div>
      <div class="term-list">
        {#each node.control as w (w.window_id)}
          <WindowRow {w} icon />
        {/each}
        {#each node.tmuxControls as row (row.window.window_id)}
          {@render tmuxControlRow(row)}
        {/each}
        {#each node.terminals as w (w.window_id)}
          <WindowRow {w} icon />
        {/each}
        {#each node.unopened as tw (tw.id)}
          {@render tmuxWindowRow(node.connection!, tw)}
        {/each}
      </div>
    {/if}
    {#if node.workspaces.length || node.looseWindows.length}
      <div class="section-label">Workspaces</div>
      {#each node.workspaces as wsNode (wsNode.ws.workspace_id)}
        {@render workspaceCard(wsNode, kind, devserverId)}
      {/each}
      {#if node.looseWindows.length}
        <div class="term-list">
          {#each node.looseWindows as w (w.window_id)}
            <WindowRow {w} icon />
          {/each}
        </div>
      {/if}
    {/if}
    {#if machineIsEmpty(node) && node.kind === "local"}
      {#if readOnly}
        <p class="empty-hint">
          No workspaces yet. Manage workspaces from the desktop app or the chan CLI.
        </p>
      {:else}
        <p class="empty-hint">
          No workspaces yet. Add one with the buttons above, or run
          <code>chan open /path/to/project</code> in a terminal.
        </p>
      {/if}
    {:else if node.devserver !== null && rowsHidden(node.devserver)}
      <p class="empty-hint">Windows and workspaces show again when the connection recovers.</p>
    {:else if machineIsEmpty(node) && node.devserver !== null && connected(node.devserver) && !readOnly}
      <p class="empty-hint">
        No workspaces on this devserver yet. Add one with the buttons above, or run
        <code>chan workspace serve /path/on/that/machine --on {privateText(node.devserver.label || hostOf(node.devserver.url), "COMPUTER")}</code>
        in a terminal here.
      </p>
    {/if}
  </div>
{/snippet}

<!-- The devserver identity block: a left glyph column beside two text rows:
     name + status/token, then the address.
     On the mutable surface the whole block is the click target to open the
     edit-config form, with an inline pencil beside the address; the read-only
     surface renders it static with no edit affordance. -->
{#snippet dsIdentity(ds: DevserverEntry, withPencil: boolean)}
  <span class="ds-name-row">
    <span
      class="ds-glyph"
      class:live={connected(ds) && !connectionLost(ds) && !dsSpinning(ds)}
      class:working={dsSpinning(ds)}
      class:lost={connectionLost(ds)}
      title={privateText(machineStatusTitle(ds), "Connection status")}>
      {#if hasOsIcon(ds.os)}
        <OsIcon os={ds.os} prettyName={ds.pretty_name} size={16} />
      {:else}
        <Globe size={16} />
      {/if}
    </span>
    <PrivateField field={`devserver:${ds.id}:name`} label="computer name"><span class="row-name">{devserverName(ds)}</span></PrivateField>
    {#if ds.has_token}<span class="chip">🔒 token</span>{/if}
    {#if health(ds)}<ConnectionFace health={health(ds)!} {now} id={faceId(ds)} />{/if}
  </span>
  <span class="ds-addr-row">
    <span class="ds-glyph"></span>
    {#if ds.gateway_id}
      <!-- A gateway roster row has no user-entered address: the desktop mints
           per-connect entry URLs. The owning gateway replaces the address. -->
      <PrivateField field={`devserver:${ds.id}:gateway`} label="gateway"><span class="row-sub" title={ds.gateway_url}>via {owningGatewayName(ds)}</span></PrivateField>
    {:else}
      <PrivateField field={`devserver:${ds.id}:address`} label="computer address"><span class="row-sub" title={endpoint(ds)}>{endpoint(ds)}</span></PrivateField>
      {#if withPencil}<Pencil size={12} class="addr-pencil" />{/if}
    {/if}
  </span>
{/snippet}

<!-- The window-count badge on machine and workspace card heads. It is plain
     text, not a control: the workspace chevron is the only expand/collapse
     affordance, and a machine card always shows its windows. Being a span also
     keeps it out of the deck's Left/Right walk across a row's controls. -->
{#snippet windowCount(count: number)}
  <span class="count-badge" title={`${count} window${count === 1 ? "" : "s"}`}>
    <AppWindow size={12} aria-hidden="true" />
    {count}
  </span>
{/snippet}

{#snippet machineCard(node: MachineNode, active: boolean)}
  <section class="card machine">
    {#if node.kind === "local"}
      <div class="card-header machine-header" data-deck-row tabindex="-1">
        <span class="machine-icon live" title="This machine">
          {#if hasOsIcon(hostOs)}
            <OsIcon os={hostOs} size={16} />
          {:else}
            <House size={16} />
          {/if}
        </span>
        <span class="machine-name">This machine</span>
        <div class="card-actions machine-actions">
          {@render windowCount(machineWindowCount(node))}
          {#if !readOnly && !isMobileAppShell}
            <button
              class="icon-btn"
              type="button"
              title="New terminal (t)"
              data-deck-key="t"
              aria-label="New local terminal"
              onclick={() => run(newTerminal())}>
              <SquareTerminal size={16} />
            </button>
            <button
              class="icon-btn"
              type="button"
              title={demoState.reset ? "Reset demo data" : "New workspace"}
              aria-label={demoState.reset ? "Reset demo data" : "New local workspace"}
              onclick={() => (demoState.reset ? run(resetDemo()) : openNewDialog("local"))}>
              <FolderPlus size={16} />
            </button>
          {/if}
        </div>
      </div>
      {@render machineContent(node)}
    {:else if node.kind === "tmux"}
      {@const entry = node.tmux}
      {@const title = privateText(machineName(node), "tmux computer")}
      <!-- A tmux control-mode connection. The glyph reads live, since the card
           exists only while the connection does; the identity block names
           where tmux runs over its session and version, with a mark for the
           errors tmux reported. The actions mirror a connected devserver's:
           t asks for a new tmux window and o detaches in the disconnect
           slot; ending the server is the selection's turn off or remove,
           through the same check the other cards carry. A node whose record
           has not arrived yet has nothing to ask of, so it carries its rows
           alone until the next push. -->
      <div class="card-header machine-header" data-deck-row tabindex="-1">
        {#if entry && !readOnly && checksVisible()}
          <input
            class="row-check"
            type="checkbox"
            checked={isSelected("tmux", entry.connection)}
            aria-label={`Select ${title}`}
            onchange={() => toggleSelected("tmux", entry.connection)} />
        {/if}
        <span class="machine-icon live" title="Connected">
          <Columns3 size={16} />
        </span>
        <div class="ds-id">
          <span class="ds-name-row">
            <span class="row-name">{title}</span>
            {#if entry && entry.errors.length}
              <span class="row-error" title={privateText(entry.errors.join("\n"), "Connection error")}>
                <CircleAlert size={14} />
              </span>
            {/if}
          </span>
          {#if entry}
            <span class="ds-addr-row">
              <span class="row-sub">{entry.session ? `session ${privateText(entry.session.name)} · ` : ""}tmux {entry.version}</span>
            </span>
          {/if}
        </div>
        <div class="card-actions machine-actions">
          {@render windowCount(machineWindowCount(node))}
          {#if entry && !readOnly}
            <button
              class="icon-btn"
              type="button"
              title="New tmux window (t)"
              data-deck-key="t"
              aria-label={`New tmux window in ${title}`}
              onclick={() => run(newTmuxWindow(entry.connection))}>
              <SquareTerminal size={16} />
            </button>
            <button
              class="icon-btn on"
              type="button"
              title="Detach (o)"
              data-deck-key="o"
              aria-label={`Detach ${title}`}
              onclick={() => run(detachTmux(entry.connection))}>
              <Unplug size={16} />
            </button>
          {/if}
        </div>
      </div>
      {@render machineContent(node)}
    {:else if node.devserver}
      {@const ds = node.devserver}
      <div class="card-header machine-header" data-deck-row tabindex="-1">
        {#if !readOnly && checksVisible() && !ds.gateway_id}
          <input
            class="row-check"
            type="checkbox"
            checked={isSelected("devserver", ds.id)}
            aria-label={`Select ${privateText(devserverName(ds), "computer")}`}
            onchange={() => toggleSelected("devserver", ds.id)} />
        {/if}
        {#if readOnly || ds.gateway_id || privacy.enabled}
          <!-- Gateway roster rows are registry-read-only: managed on the
               Gateways screen (select/remove the GATEWAY, not the row), so the
               identity block stays static -- no edit form, no checkbox. The
               connect/disconnect controls below stay: they operate the live
               connection, not the registry. -->
          <div class="ds-id">
            {@render dsIdentity(ds, false)}
            {#if privacy.enabled && !readOnly && !ds.gateway_id}<button class="icon-btn" type="button" title="Edit config" aria-label="Edit computer config" onclick={() => openEditDevserver(ds)}><Pencil size={14} /></button>{/if}
          </div>
        {:else}
          <button
            class="ds-id editable"
            type="button"
            title="Edit config"
            aria-label={`Edit config for ${privateText(devserverName(ds), "computer")}`}
            aria-describedby={health(ds) ? faceId(ds) : undefined}
            onclick={() => openEditDevserver(ds)}>
            {@render dsIdentity(ds, true)}
          </button>
        {/if}
        <div class="card-actions machine-actions">
          {@render windowCount(machineWindowCount(node))}
          {#if hasDesktopBridge && connected(ds)}
            <button
              class="icon-btn"
              type="button"
              title="New terminal (t)"
              data-deck-key="t"
              aria-label={`New terminal on ${privateText(devserverName(ds), "computer")}`}
              onclick={() => run(newTerminal(ds))}>
              <SquareTerminal size={16} />
            </button>
          {/if}
          {#if hasDesktopBridge}
            {#if ds.gateway_id && ds.shared && !ds.native_trust_required}
              <button
                class="icon-btn danger"
                type="button"
                title="Revoke native access. Quit Chan Desktop to purge the runtime ACL."
                aria-label={`Revoke native access for ${privateText(devserverName(ds), "computer")}`}
                onclick={() => run(revokeDevserverNativeTrust(ds.id))}>
                <ShieldOff size={16} />
              </button>
            {/if}
            {#if dsSpinning(ds)}
              <button
                class="icon-btn"
                class:on={connected(ds)}
                type="button"
                disabled
                title="Working…"
                data-deck-key="o"
                aria-label={`Working on ${privateText(devserverName(ds), "computer")}`}>
                <LoaderCircle class="spin" size={16} />
              </button>
            {:else if connected(ds) || ds.status === "unreachable"}
              <!-- `unreachable` keeps the disconnect affordance (its connection
                   record still exists, so a plug-connect would stack a second
                   connect over it); disconnect-then-reconnect is the recovery.
                   connectionLost is true here, so it renders the red "lost"
                   variant. -->
              <button
                class="icon-btn"
                class:on={!connectionLost(ds)}
                class:lost={connectionLost(ds)}
                type="button"
                title={connectionLost(ds) ? "Disconnect lost connection (o)" : "Disconnect (o)"}
                data-deck-key="o"
                aria-label={`Disconnect ${privateText(devserverName(ds), "computer")}`}
                onclick={() => run(disconnectDevserver(ds.id))}>
                <Unplug size={16} />
              </button>
            {:else}
              {@const controlOpen = node.control.length > 0}
              <!-- A disconnected devserver that still owns a control terminal (its
                   script died, sitting at "process exited") is not ready to
                   reconnect: the connect op errors until the control terminal is
                   closed. Gate the button and point the user at the control row
                   (open it to read the reason, close it) or the overlay Reconnect.
                   While a browser sign-in is pending the button stays live: a
                   re-click re-opens the sign-in page (latest-wins desktop-side). -->
              <button
                class="icon-btn"
                type="button"
                disabled={controlOpen}
                title={controlOpen
                  ? "Close the control terminal to reconnect"
                  : ds.pending_signin
                    ? "Re-open sign-in in your browser (o)"
                    : "Connect (o)"}
                data-deck-key="o"
                aria-label={controlOpen
                  ? `Close the control terminal to reconnect ${privateText(devserverName(ds), "computer")}`
                  : ds.pending_signin
                    ? `Re-open sign-in in your browser for ${privateText(devserverName(ds), "computer")}`
                    : `Connect ${privateText(devserverName(ds), "computer")}`}
                onclick={() => run(connectComputer(ds))}>
                <Plug size={16} />
              </button>
            {/if}
          {/if}
        </div>
      </div>
      {#if active && health(ds)}
        <!-- The card in front carries its connection detail under the address. -->
        <div class="ds-health"><ConnectionDetail health={health(ds)!} /></div>
      {/if}
      {#if hasContent(node)}
        {@render machineContent(node)}
      {:else if ds.pending_signin}
        <!-- The connect handed off to a browser sign-in: narrate the wait.
             The row stays Disconnected (a muted icon); the desktop clears
             the state on the deep-link callback, its timeout, or teardown. -->
        <p class="card-prompt connect-prompt waiting">
          <LoaderCircle class="spin" size={14} aria-hidden="true" />
          Waiting for sign-in in your browser...
        </p>
      {:else if dsSpinning(ds)}
        <p class="card-prompt connect-prompt">Connecting…</p>
      {:else}
        <p class="card-prompt connect-prompt">Not connected.</p>
      {/if}
    {/if}
  </section>
{/snippet}

<!-- Fallback for windows whose library_id matches no machine yet (an unsynced
     control terminal minted at first connect, before the registry join lands).
     It empties on the next watch push once the devserver's library id resolves. -->
{#snippet orphanCard()}
  <section class="card machine">
    <div class="section-label">Connecting…</div>
    <div class="term-list">
      {#each tree.orphans as w (w.window_id)}
        <WindowRow {w} icon />
      {/each}
    </div>
  </section>
{/snippet}

<!-- A devserver is dialed through the desktop bridge, so the Add devserver
     card, like the deck itself, exists only where that bridge does. -->
{#if hasDesktopBridge}
  <Carousel deck="computers" items={deckCards} label="Computers">
    {#snippet card(item: DeckCard, active: boolean)}
      {#if item.kind === "windows"}
        <AllWindows {tree} />
      {:else if item.kind === "machine"}
        {@render machineCard(item.node, active)}
      {:else if item.kind === "orphans"}
        {@render orphanCard()}
      {:else}
        <AddCard
          deck="computers"
          kind="devserver"
          label="Add devserver"
          hint="Connect a remote machine to run its terminals and workspaces from here.">
          {#snippet form(onsaved: (id: string) => void, ondismiss: () => void)}
            <DevserverForm {onsaved} {ondismiss} cancellable />
          {/snippet}
        </AddCard>
      {/if}
    {/snippet}
  </Carousel>
{:else}
  {#each visibleMachines as node (machineKey(node))}
    {@render machineCard(node, false)}
  {/each}
  {#if tree.orphans.length}
    {@render orphanCard()}
  {/if}
{/if}

<style>
  /* Each machine (LOCAL or a devserver) is a global `.card` whose background
     hosts the whole set: the header identity plus its terminal + workspace
     lists. The header is the top row; the lists sit below it as an indented peer
     list on the same surface. */

  /* The machine header: icon + name + status on the left, machine-level actions
     pushed to the far right. The top row of the card. */
  .machine-header {
    gap: 0.6rem;
    padding: 0.4rem 0.2rem;
  }

  .machine-icon {
    display: inline-flex;
    align-items: center;
    color: var(--text-secondary);
    flex-shrink: 0;
  }

  .machine-icon.live,
  .ds-glyph.live {
    color: var(--accent);
    filter: drop-shadow(0 0 3px color-mix(in srgb, var(--accent) 70%, transparent));
  }

  .ds-glyph.working {
    color: var(--brand);
    filter: drop-shadow(0 0 3px color-mix(in srgb, var(--brand) 70%, transparent));
  }

  .ds-glyph.lost {
    color: var(--danger);
    filter: drop-shadow(0 0 3px color-mix(in srgb, var(--danger) 70%, transparent));
  }

  .machine-name {
    font-size: 0.95rem;
    font-weight: 600;
    color: var(--text);
  }

  /* The connection detail under the devserver's address, inset as the
     header is (0.2rem), so its chart sits as far from the card's left edge
     as from its right. Its figures keep the name's indent, which the
     detail takes as --figures-indent: the glyph column (1.15rem) and the
     name row's gap (0.4rem). */
  .ds-health { padding: 0.1rem 0.2rem 0.6rem; --figures-indent: 1.55rem; }
  /* The devserver identity block (name row over address row). On the mutable
     surface it is a button: the whole block opens the edit-config form, lifting
     a hover tint; the read-only surface renders it as a static div. */
  .ds-id {
    display: flex;
    flex-direction: column;
    gap: 0.1rem;
    min-width: 0;
    border-radius: 8px;
    padding: 0.2rem 0.45rem;
    margin: -0.2rem -0.45rem;
  }

  button.ds-id {
    border: none;
    background: transparent;
    text-align: left;
    font: inherit;
    color: inherit;
    cursor: pointer;
  }

  button.ds-id.editable:hover {
    background: color-mix(in srgb, var(--text-secondary) 8%, transparent);
  }

  /* Leading icon cell shared by both identity rows: the kind glyph (Globe) on the
     name row, the OS mark directly under it on the address row, so the two marks
     read as one left column. Fixed width keeps them aligned. */
  .ds-glyph {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 1.15rem;
    flex-shrink: 0;
    color: var(--text-secondary);
  }

  .ds-name-row {
    display: flex;
    align-items: center;
    gap: 0.4rem;
  }

  .ds-addr-row {
    display: flex;
    align-items: center;
    gap: 0.4rem;
  }

  /* The inline edit pencil beside the address (mutable surface only). */
  .ds-id :global(.addr-pencil) {
    flex-shrink: 0;
    color: var(--text-secondary);
    transition: color 160ms ease;
  }

  button.ds-id.editable:hover :global(.addr-pencil) {
    color: var(--brand);
  }

  .machine-actions {
    margin-left: auto;
  }

  /* The connected/local content (terminals + workspaces), tucked below the
     header on the same card surface with no left rule. */
  .machine-content {
    margin: 0.4rem 0.15rem 0 0.25rem;
  }

  .section-label {
    margin: 0.6rem 0 0.35rem 0.1rem;
    font-size: 0.66rem;
    font-weight: 600;
    letter-spacing: 0.09em;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  /* Flat (borderless) row lists for control + standalone terminals + loose
     windows: the rows read against the page, not boxed like the registry list. */
  .term-list :global(.row) {
    background: transparent;
    border-radius: 8px;
    padding: 0.45rem 0.5rem;
  }

  .term-list :global(.row:hover) {
    background: color-mix(in srgb, var(--text-secondary) 8%, transparent);
  }

  /* The glyphs of a tmux window row with no chan window yet (WindowRow draws
     its own for a row with a record). */
  .unopened-glyph {
    display: inline-flex;
    align-items: center;
    flex-shrink: 0;
    color: var(--text-secondary);
  }

  .empty-hint code {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 0.85em;
    padding: 0.1em 0.35em;
    border-radius: 4px;
    background: color-mix(in srgb, var(--text-secondary) 16%, transparent);
    color: var(--text);
    white-space: nowrap;
  }

  /* A workspace card: a rounded panel whose header collapses/expands its nested
     windows. Workspace cards stay visually stable; the controls inside them keep
     only their hover highlights. */
  .ws-card {
    position: relative;
    margin-bottom: 0.4rem;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--bg-elev);
    overflow: hidden;
  }

  .ws-head {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.55rem 0.65rem;
  }

  .ws-head.selected {
    background: color-mix(in srgb, var(--brand) 10%, var(--bg-elev));
  }

  /* The expand chevron rotates from ► (collapsed) to ▼ (expanded). */
  .chevron {
    --chevron-rotation: 0deg;

    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 1.25rem;
    height: 1.25rem;
    padding: 0;
    border: none;
    background: transparent;
    color: var(--text-secondary);
    cursor: pointer;
    flex-shrink: 0;
    transform: rotate(var(--chevron-rotation));
    transform-origin: center;
    transition:
      transform 120ms ease,
      color 160ms ease;
  }

  .chevron.expanded {
    --chevron-rotation: 90deg;
  }

  .chevron:hover {
    color: var(--text);
  }

  .chevron-spacer {
    width: 1.25rem;
    flex-shrink: 0;
  }

  /* The window-count badge on a card with nested windows. */
  .count-badge {
    display: inline-flex;
    align-items: center;
    gap: 0.25rem;
    padding: 0.1rem 0.4rem;
    border: 1px solid transparent;
    border-radius: 6px;
    background: color-mix(in srgb, var(--text-secondary) 12%, transparent);
    color: var(--text-secondary);
    font-size: 0.7rem;
    font-weight: 600;
    flex-shrink: 0;
  }

  /* The nested windows panel (darker, inside the card). */
  .ws-windows {
    border-top: 1px solid var(--border);
    background: color-mix(in srgb, #000 14%, var(--bg-elev));
    padding: 0.25rem;
  }

  .ws-windows :global(.row) {
    background: transparent;
    border-radius: 8px;
    padding: 0.4rem 0.5rem;
  }

  .ws-windows :global(.row:hover) {
    background: color-mix(in srgb, var(--text-secondary) 8%, transparent);
  }
</style>
