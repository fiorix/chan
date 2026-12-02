import { installResumeWakeListeners } from "@chan/web-shared/wake-gap";

// The launcher's HTTP client against the chan-library loopback server.
//
// The launcher is a pure HTTP client: it never opens native windows, never
// dials a devserver, never parses an opaque window id. Every type here
// mirrors a struct the library serializes, so the field names ARE the wire
// (the server pins them with byte tests).

// ---- The authoritative window record ------------------------------------
// What the library serves at GET /api/library/windows. The launcher renders
// these rows; `cs window list` and the desktop Window menu render the same
// rows off the same feed. Clients never parse `window_id` or `title`;
// remote-row decoration is recomposed from `kind`, `ordinal`, and
// `workspace_path`.

export type WindowKind = "terminal" | "workspace";
export const MAX_WINDOW_LABEL_CHARS = 64;

/** Which surface minted a window: a chan-desktop native window, or a launcher
 * `window.open` target. Drives the desktop watcher's twin-window suppression so
 * a browser-minted record never opens a native window. */
export type WindowOrigin = "native" | "browser";

export interface WindowRecord {
  /** Library-minted, persisted, opaque, stable. The reconciliation key. Never parsed. */
  window_id: string;
  /** "local" (the baked-in local-disk library) or "lib-<16hex>" (a devserver). */
  library_id: string;
  kind: WindowKind;
  /** Library-composed, persisted, auto-derived, and machine-neutral
   * (`chan Window 1`, `Terminal Window 2`): the end of the title a window
   * shows wherever its machine is named. Never parsed. */
  title: string;
  /** Per-(kind, workspace/library) "Window N"; library-owned, persisted. */
  ordinal: number;
  /** Optional user text appended to the generated Terminal Window N / Window N
   * label. Empty values are omitted from the wire. Ordinary terminal and
   * workspace windows expose this as inline-editable text; clients keep the
   * generated ordinal separate. */
  label?: string;
  /** kind=workspace: full root path. Omitted from the wire for a terminal
   * window, so absent here rather than null. */
  workspace_path?: string | null;
  /** Route prefix of the tenant serving this window's content. */
  prefix: string;
  /** Per-tenant bearer for `prefix`; empty when the owning tenant is off. */
  token: string;
  /** A durable library record exists (survives disconnect AND library restart). */
  persisted: boolean;
  /** A /ws socket tagged with window_id is live right now. */
  connected: boolean;
  /** Distinct tags with a live socket for this window; absent when the library does not count holders. */
  holders?: string[];
  /** A file transfer (upload or download) is in flight for this window right
   * now. Volatile per-push state, so a launcher with no socket on the serving
   * tenant still learns a window is mid-transfer and can guard its close. */
  active_transfer: boolean;
  /** The devserver's connect CONTROL terminal (runs the connect script). The
   * feed renders it FIRST in its library group; the desktop mints it. Omitted
   * from the wire for an ordinary window, so absent here rather than false. */
  control?: boolean;
  /** A window of a tmux control-mode connection, omitted on a plain row: the
   * launcher groups the row under its connection's card instead of its
   * library's machine, and the connection's control terminal under the card
   * of the machine whose terminal ran it. Minted with its tabs parked for its
   * first socket, never saved. */
  tmux?: TmuxWindowMark;
  /**
   * Server-persisted visibility. The window is buried/hidden on the
   * desktop, vs shown. Skip-if-default on the wire; OMITTED for visible windows
   * means the field is OPTIONAL here and ABSENT reads as visible. The launcher is
   * a passive consumer: the desktop persists this at the bury/unbury chokepoint
   * and it rides the existing `/api/library/windows` feed.
   */
  hidden?: boolean;
  /**
   * Client-claimed affinity of the surface that minted this window: "native" (a
   * chan-desktop window) or "browser" (a launcher `window.open` target).
   * Skip-if-native on the wire, so ABSENT reads as native. The desktop watcher
   * skips non-native records so a browser-minted window never gets a native twin.
   */
  origin?: WindowOrigin;
  /** A workspace window opens one terminal on its first empty boot. */
  start_terminal?: boolean;
}

/** Full snapshot pushed on connect and on every change over the watch socket. */
export interface WindowSet {
  windows: WindowRecord[];
  /**
   * Per-tenant leadership: `{ "<prefix>": "<leader-window-id>" }` keyed by the
   * tenant route `prefix` (one prefix = one leader). Only tenants with a live
   * leader appear; absent/empty means none. The launcher correlates
   * `leaders[record.prefix]` against the acting window_id for leader-only
   * affordances.
   */
  leaders?: Record<string, string>;
  /** The live tmux control-mode connections, one record each, omitted when
   * there is none. The Computers deck deals each as a card. */
  tmux_connections?: TmuxConnectionEntry[];
}

// ---- tmux control-mode connections ---------------------------------------
// A `tmux -CC` run in a chan terminal is a connection: its control terminal
// keeps the tmux client, and each tmux window the connection opens is a chan
// window. The launcher renders a connection as a card of the Computers
// carousel beside This machine and the devservers. The field names ARE the
// wire (the library's connection record).

/** The tmux mark on a window row: which connection owns it, and whether the
 * row is that connection's control terminal rather than one of its windows. */
export interface TmuxWindowMark {
  /** The control session's id, unique on the host for the connection's life:
   * the key of the connection's record in `WindowSet.tmux_connections`. */
  connection: string;
  control: boolean;
}

/** The foreground process that printed the control-mode marker. */
export interface TmuxConnectionOrigin {
  /** The process name the gate read (`tmux`, `ssh`). */
  program: string;
  /** Its command line where the OS let it be read, else null. */
  command: string | null;
  /** The foreground was tmux itself, so the server runs on this machine. */
  local: boolean;
}

/** One tmux window of a connection. */
export interface TmuxWindowEntry {
  /** The tmux window id (`@3`), what `open-window` names. */
  id: string;
  name: string;
  panes: number;
  /** A chan window is open for it. */
  open: boolean;
  /** That chan window's `window_id`; absent for a window past the cap, which
   * the card lists as a hidden row whose show asks the connection to open it. */
  chan_window?: string | null;
}

/** A live tmux control-mode connection: one record per connection in the
 * window feed's snapshot, dropped when the connection ends. */
export interface TmuxConnectionEntry {
  connection: string;
  /** The library whose terminal runs the tmux client. */
  library_id: string;
  origin: TmuxConnectionOrigin;
  /** The tmux server's version string. */
  version: string;
  /** The attached session; the library leaves it out until tmux names it. */
  session?: { id: string; name: string };
  windows: TmuxWindowEntry[];
  /** How many chan windows the connection opens at connect; the rest wait. */
  window_cap: number;
  errors: string[];
  /** The control terminal's `window_id`. */
  control_window: string;
}

/** What the launcher may ask of a connection: the closed set the terminal
 * socket's `tmux-request` takes, posted to the library's request route. */
export type TmuxRequest =
  | { request: "new-window" }
  | { request: "detach" }
  | { request: "end" }
  | { request: "open-window"; window: string };

// ---- The workspace registry ---------------------------------------------

/**
 * Live mount lifecycle of a workspace tenant. `on` is the persisted DESIRED
 * state; `status` is where the mount actually is right now, so the launcher
 * drives spinners off real backend state instead of a timer:
 * - `stopped`     not mounted (desired off, or never started)
 * - `starting`    mount requested / in flight (the spinner state)
 * - `running`     mounted and serving
 * - `locked`      mounted by another live/unknown Chan process; not actionable here
 * - `closing`     unmount requested / in flight (spinner + locked controls)
 * - `removing`    remove requested / in flight (spinner + locked controls)
 * - `error`       mount failed (open error); see `WorkspaceEntry.error`
 * - `unavailable` mounted, but the directory under the root cannot be read;
 *   see `WorkspaceEntry.error`
 * - `unknown`     the writer lock could not be read, so whether another process
 *   holds the workspace is not known; see `WorkspaceEntry.error`
 */
export type WorkspaceStatus =
  | "stopped"
  | "starting"
  | "running"
  | "locked"
  | "closing"
  | "removing"
  | "error"
  | "unavailable"
  | "unknown";

/**
 * How a lifecycle status reads on a control surface. The workspace rows, the
 * command deck and the bulk selection ask this instead of comparing wire
 * strings, so how a status reads on those three is one decision here rather
 * than a set of comparisons that each quietly leave it looking healthy:
 * - `idle`     nothing is mounted; the surface offers turning it on
 * - `busy`     a lifecycle operation is in flight; controls spin and lock
 * - `ready`    mounted and serving; the row offers its whole action set
 * - `foreign`  another Chan process holds the mount; this one cannot act
 * - `degraded` mounted, but its root is not usable, so only turning it off helps
 * - `failed`   a lifecycle operation failed and is worth retrying
 * - `unknown`  nothing is known about the mount, so no action is offered; it is
 *   not read as another process holding it
 */
export type WorkspaceCondition =
  | "idle"
  | "busy"
  | "ready"
  | "foreign"
  | "degraded"
  | "failed"
  | "unknown";

/** Classify a wire status. Total over the union: a status with no case here has
 * no return value, which the build refuses. */
export function workspaceCondition(status: WorkspaceStatus): WorkspaceCondition {
  switch (status) {
    case "stopped":
      return "idle";
    case "starting":
    case "closing":
    case "removing":
      return "busy";
    case "running":
      return "ready";
    case "locked":
      return "foreign";
    case "unavailable":
      return "degraded";
    case "error":
      return "failed";
    case "unknown":
      return "unknown";
  }
}

/** The settled observed state that contradicts a row's desired state, or null
 * when the two agree. A transition (`busy`) is the mount moving toward one of
 * them, so it contradicts neither. The lock conditions and a degraded mount
 * the row wants on have words of their own and are not a disagreement here. */
export function contradictingState(
  on: boolean,
  status: WorkspaceStatus,
): "running" | "degraded" | "stopped" | "failed" | null {
  const condition = workspaceCondition(status);
  if (on) {
    if (condition === "idle") return "stopped";
    if (condition === "failed") return "failed";
    return null;
  }
  if (condition === "ready") return "running";
  if (condition === "degraded") return "degraded";
  return null;
}

/** A row's power word. The word is the desired state (`On` or `Off`); the
 * status is the observed one, and a row whose two disagree says both (`Off,
 * running`), so a mount someone else started never reads as plainly Off. */
export function powerWord(ws: Pick<WorkspaceEntry, "on" | "status">): string {
  const desired = ws.on ? "On" : "Off";
  const observed = contradictingState(ws.on, ws.status);
  return observed === null ? desired : `${desired}, ${observed}`;
}

/** Whether no lifecycle action may be offered on a row with this status: another
 * process holds the mount, or whether one does is not known. Eligibility asks
 * this; wording asks `workspaceCondition`, since the two conditions read
 * differently. */
export function unactionable(status: WorkspaceStatus): boolean {
  const condition = workspaceCondition(status);
  return condition === "foreign" || condition === "unknown";
}

/**
 * A workspace row in the launcher's workspace feed. Local rows are folders in
 * the local registry (`devserver_id` null); remote rows are workspaces a
 * connected devserver serves (`devserver_id` set), merged into the same feed so
 * the SPA groups them under their devserver. The field names ARE the wire (the
 * server's `LauncherWorkspace`).
 */
export interface WorkspaceEntry {
  /** Registry-assigned stable id (the server owns the scheme). */
  workspace_id: string;
  /** Canonical filesystem path of the workspace root. */
  path: string;
  /** Optional display label; empty falls back to the path basename. */
  label: string;
  /** Persisted DESIRED state: tenant should be served (on) vs registered-but-off. */
  on: boolean;
  /** Live mount lifecycle. The spinner shows while transitional; `locked` disables
   * local control; `error` and `unavailable` render a row affordance carrying
   * `error`; `unknown` disables local control and carries `error` too. Drives
   * the UI in place of `on`. */
  status: WorkspaceStatus;
  /** Short human reason behind `status`: the open failure for `error`, what is
   * wrong with the root for `unavailable`, why the lock could not be read for
   * `unknown`. Absent for every other status, so a row that carries one has a
   * reason worth showing. */
  error?: string;
  /** The library serving this row: host-local id for local rows (`local` in the
   * desktop app, `lib-*` in the standalone devserver); the remote library id for
   * a devserver-served row. Older local rows may omit it. */
  library_id: string | null;
  /** The devserver serving this row: null for a local row; the devserver
   * registry id for a remote row (the row's group key + route target). */
  devserver_id: string | null;
  /** The mounted route prefix. For a local row it equals the workspace_id (the
   * slash-free local prefix; local on/off/rm route by workspace_id). For a
   * devserver row it is the remote mount prefix the devserver workspace
   * on/off/forget routes target. */
  prefix: string;
}

// ---- The devserver registry ---------------------------------------------
// A devserver is a remote library the desktop dials out to. The launcher
// CRUDs the registry over HTTP (so the browser can manage it); the dial-out
// and native-window reconciliation are desktop-internal. The token is
// write-only over the wire: POST/PUT accept it, GET never echoes it back;
// `has_token` reports whether one is stored.

/**
 * Live connection lifecycle of a devserver, driving the launcher's Connect /
 * Disconnect toggle and its spinner off real backend state:
 * - `disconnected` no live connection (the Connect state); emitted when the
 *   tunnel drops or the control script exits, so a dropped devserver clears
 *   its spinner with no manual reload
 * - `connecting`   dial in flight (the spinner state)
 * - `connected`    a live connection is held (the Disconnect state)
 */
export type DevserverStatus = "disconnected" | "connecting" | "connected" | "unreachable";

export interface DevserverEntry {
  /** Stable registry id used for row actions and the connection-state map. For
   * a synthesized gateway roster row this is the desktop-minted
   * `gw:{gateway_id}:{owner}:{devserver_id}` triple; update/remove 404 on it. */
  id: string;
  /** Full configured endpoint URL, including scheme. */
  url: string;
  /**
   * The devserver host the desktop dials: hostname or IP, no scheme or port
   * (`box.example.com`). The desktop forms the dial / tenant URL from `host` +
   * `port` (`http://{host}:{port}{prefix}...`).
   */
  host: string;
  /** The devserver port the desktop dials. */
  port: number;
  /** Optional user label for the launcher section header. */
  label: string;
  /** Optional connect command the control terminal runs (e.g. an ssh forward). */
  script: string;
  /** Whether a bearer token is stored (the value is never returned). */
  has_token: boolean;
  /**
   * The library id this devserver is assigned once known, joining its window
   * rows in the feed to the user's name for it (the "🌐 + name" remote label).
   * null before the devserver's first connect, when no library id exists yet.
   */
  library_id: string | null;
  /**
   * Live connection lifecycle. Drives Connect vs Disconnect and the connect
   * spinner, and gates Edit read-only (the backend rejects edits while a
   * connection is held). `disconnected` on a surface with no desktop bridge.
   */
  status: DevserverStatus;
  /**
   * A gateway sign-in for this devserver is waiting on the user's browser:
   * the desktop opened the identity page and holds this until the deep link
   * returns, the wait times out, or the row is re-clicked (which re-opens
   * the browser). Renders as a waiting spinner row; `status` stays
   * `disconnected` while waiting. Always false off-desktop.
   */
  pending_signin: boolean;
  /**
   * Auto-hide the connect control terminal once the devserver connects: the
   * desktop buries the control-terminal window on success instead of leaving it
   * open. Set from the add/edit dialog; false when unset.
   */
  auto_hide_control: boolean;
  /**
   * The devserver host's OS family (`macos | windows | linux | other`),
   * self-reported at connect, driving the machine icon. Empty before the first
   * connect or when the devserver does not report it; no icon is shown then. A
   * non-empty unrecognized value shows the neutral monitor mark.
   */
  os: string;
  /**
   * Best-effort human OS string for the machine-icon tooltip (e.g. a linux
   * `PRETTY_NAME`); null when unknown.
   */
  pretty_name: string | null;
  /**
   * The owning gateway's registry id for a synthesized gateway roster row;
   * null for a plain (persisted) devserver row. Synthesized rows are
   * read-only in the registry: no checkbox, no edit, no remove.
   */
  gateway_id: string | null;
  /** The owning gateway's URL; empty for plain rows. */
  gateway_url: string;
  /** A roster row shared with the account (role != owner), not owned by it. */
  shared: boolean;
  /** A shared roster row that needs explicit native-IPC consent before connect. */
  native_trust_required: boolean;
  /**
   * The desktop holds a connection to this devserver but lists none of its
   * window, tmux or workspace rows, because its workspace poll finds the
   * devserver not answering; the rows return when the poll is answered
   * again. False for a row whose connection the desktop does not hold and
   * on every surface with no desktop.
   */
  rows_hidden: boolean;
  /**
   * This devserver's connection health while the desktop holds a connection
   * to it; null with no reading: a disconnected or connecting devserver, one
   * whose feed answers no ping, and every row off the desktop.
   */
  connection_health: ConnectionHealth | null;
}

/**
 * What a devserver's connection health reads: `unknown` before its first
 * reply, `healthy`, `slow` or `stalled` from its replies, and `reconnecting`
 * from the loss of its feed socket until a later one answers.
 */
export type ConnectionFace = "unknown" | "healthy" | "slow" | "stalled" | "reconnecting";

/**
 * A connected devserver's connection health, as the desktop reads it from
 * the replies to the pings it sends on the devserver's window feed. Every
 * time is Unix milliseconds on the desktop's clock, which is this page's.
 */
export interface ConnectionHealth {
  face: ConnectionFace;
  /** A slow face whose latest reply time was under the time that ends slow,
   * with no wait served, when the desktop read it, shown as the mark alone;
   * false for every other face. */
  recovering: boolean;
  /** When `face` took its value. */
  since: number;
  /** The latest reply time in milliseconds; null before the first. */
  rtt_ms: number | null;
  /** When the oldest ping still waiting for its reply left, once it has
   * waited the second that makes a connection slow; null with none waiting
   * that long or before the devserver's first reply. */
  wait_since: number | null;
  /** When the devserver's last frame on the feed arrived; null before the
   * first. */
  last_contact: number | null;
  /** The reply times of the last finished pings in milliseconds, oldest
   * first, at most 60; null for a ping its feed socket was lost before
   * answering. */
  samples: (number | null)[];
}

// ---- The gateway registry -------------------------------------------------
// A gateway is a remote chan-gateway the desktop holds an account-level
// connection to; its devservers surface as synthesized read-only rows in the
// devserver feed (`gateway_id` set). The launcher CRUDs the registry over
// HTTP; discovery, the account sign-in, roster polling, and the connection
// cascade are desktop-internal. The field names ARE the wire (the server's
// GatewayEntry).

/**
 * Live connection lifecycle of a gateway, driving the badge on the Gateways
 * screen:
 * - `disconnected` no live connection (the Connect state)
 * - `connecting`   discovery / sign-in / first roster fetch in flight
 * - `connected`    roster polling is live
 * - `unreachable`  polling kept failing; the desktop keeps the last-known
 *   roster and retries (401 instead cascades to `disconnected`)
 */
export type GatewayStatus = "disconnected" | "connecting" | "connected" | "unreachable";

export interface GatewayEntry {
  /** Stable registry id (desktop-minted `gw-<8hex>`). */
  id: string;
  /** The gateway origin the desktop discovers and polls. */
  url: string;
  /** Optional user label; empty falls back to the URL. */
  label: string;
  /** Persisted DESIRED state: connect on startup vs parked. Connect persists
   * true, disconnect false. */
  enabled: boolean;
  status: GatewayStatus;
  /** An account sign-in for this gateway is waiting on the user's browser. */
  pending_signin: boolean;
  /** How many roster devservers this gateway currently synthesizes. */
  devserver_count: number;
  /** The last connection/roster error, or null. A `WireGuard: ...` reason
   * means the desktop refused the row's file and the row refuses to connect
   * until the file reads again, at the next save of the path or connect. */
  last_error: string | null;
  /** The wg-quick file this gateway is reached through, as stored; null when
   * the gateway is reached directly. */
  wireguard: string | null;
  /** Live tunnel state (connecting, up, lost with handshake age, or lookup
   * failure); absent on an older desktop, null without a tunnel. */
  wireguard_status?: string | null;
  /** Each adopted enrolled ingress's live state or start refusal, in
   * discovery order. Absent on older desktops; empty for manual files and
   * unadopted enrollments. Enrollment-wide refusals use last_error. */
  wireguard_ingresses?: { id: string; status: string }[];
  /** The public half of the WireGuard key the desktop generated for this
   * gateway, base64; absent on an older desktop, null when none was
   * generated. */
  wireguard_public_key?: string | null;
  /** The gateway enrolled the current key at a sign-in; false after a new
   * key replaced an enrolled one, until the next sign-in. Absent on an older
   * desktop. */
  wireguard_enrolled?: boolean;
}

/** Write payload for add and update gateway. Save just adds -- no probe, no
 * sign-in. `label` and `wireguard` are full-replace: absent or blank clears. */
export interface GatewayInput {
  url: string;
  label?: string;
  /** The path of a wg-quick file, absolute or under `~/`. The registry reads
   * it at save time and refuses a bad one with the reader's message. */
  wireguard?: string;
}

/** Write payload for add/edit devserver. `token` absent on edit leaves it unchanged. */
export interface DevserverInput {
  /** Full endpoint URL; preferred for new clients. */
  url?: string;
  /** The devserver host (hostname or IP, no scheme or port). Required, non-empty. */
  host: string;
  /** The devserver port. Required. */
  port: number;
  label?: string;
  script?: string;
  /** Bearer for a proxied/gateway devserver, so the user connects without scraping. */
  token?: string;
  /** Explicitly remove a stored bearer token on edit. */
  clear_token?: boolean;
  /** Auto-hide the connect control terminal on a successful connect. */
  auto_hide_control?: boolean;
}

// ---- The client surface -------------------------------------------------
// The live HTTP client and in-memory transports implement this interface.
// `watchWindows` returns an unsubscribe handle.

/** Mint parameters beyond the window kind. */
export interface CreateWindowOptions {
  /** kind=workspace: the workspace root path. Omitted for a terminal. */
  workspacePath?: string;
  /** Client-claimed affinity. The window manager mints "browser"; desktop paths
   * omit it (absent => native), so a browser-minted record never opens a native
   * twin. */
  origin?: WindowOrigin;
  /** The caller's claimed leader window_id for the per-tenant mint gate. A
   * missing claim, a leaderless target, or a claim matching the live leader
   * is allowed. */
  actingWindowId?: string;
  /** Ask a new workspace window to start with one terminal tab. */
  startTerminal?: boolean;
}

export interface LibraryApi {
  listWorkspaces(): Promise<WorkspaceEntry[]>;
  addLocalWorkspace(path: string, label?: string): Promise<WorkspaceEntry>;
  /** Turn a local workspace on/off. `on` answers with the workspace's row, in
   * the same shape a list row carries, so a mount whose root is not usable
   * comes back on and `unavailable` rather than as a refusal; the launcher
   * re-lists instead of reading that body, the way it does after an add. An
   * unforced off of a workspace with live terminal sessions answers 409
   * with the code `live_terminals` (read with `liveTerminalsCount`); retry with
   * `force: true` to off it anyway. */
  setWorkspaceOn(id: string, on: boolean, force?: boolean): Promise<void>;
  removeWorkspace(id: string, force?: boolean): Promise<void>;
  listDevservers(): Promise<DevserverEntry[]>;
  addDevserver(input: DevserverInput): Promise<DevserverEntry>;
  updateDevserver(id: string, input: DevserverInput): Promise<DevserverEntry>;
  removeDevserver(id: string): Promise<void>;
  /** Tell the desktop to connect a devserver (run its connect command + dial
   * the URL). A pure desktop action: a surface with no desktop bridge answers
   * 409, so the launcher only offers it where window-ops are available. */
  connectDevserver(id: string): Promise<void>;
  /** Tear down the desktop's live connection to a devserver (its windows leave
   * the feed). A desktop action; a surface with no desktop bridge answers 409. */
  disconnectDevserver(id: string): Promise<void>;
  /** Persist consent for one current shared gateway devserver's native IPC. */
  grantDevserverNativeTrust(id: string): Promise<void>;
  /** Revoke consent and wait for its desktop connection/windows to close. */
  revokeDevserverNativeTrust(id: string): Promise<void>;
  /** Open a terminal window on a connected devserver (desktop action, 409 with
   * no bridge). */
  openDevserverTerminal(id: string): Promise<void>;
  /** Open a window onto one of a connected devserver's served workspaces by its
   * remote path (desktop action, 409 with no bridge). */
  openDevserverWorkspace(id: string, path: string, startTerminal?: boolean): Promise<void>;
  /** Turn a connected devserver's served workspace on/off by its mounted prefix
   * (desktop action, 409 with no bridge). An unforced off of a workspace that
   * still has live terminal sessions answers 409 `{error, code:"live_terminals",
   * active_terminals:N}`; pass `force` to tear them down and turn off anyway.
   *
   * An `on` answers 200 with the workspace's row, the same shape the list
   * route sends, so a caller reads a degraded mount off the answer instead of
   * refetching for it. It answers 204, and this resolves undefined, where the
   * desktop holds no row to report: a devserver that answered the turn-on
   * without one, or a local devserver whose toggle it could not complete. An
   * `off` carries no row and always resolves undefined. */
  setDevserverWorkspaceOn(
    id: string,
    prefix: string,
    on: boolean,
    force?: boolean,
  ): Promise<WorkspaceEntry | undefined>;
  /** Forget (unmount + drop) a connected devserver's served workspace by its
   * mounted prefix (desktop action, 409 with no bridge). An unforced forget with
   * live terminals answers the same `live_terminals` refusal as off. */
  forgetDevserverWorkspace(id: string, prefix: string, force?: boolean): Promise<void>;
  /** List the gateway registry. Empty on surfaces that hold none. */
  listGateways(): Promise<GatewayEntry[]>;
  /** Register a gateway by URL. Save just adds: no probe, no sign-in; the
   * first Connect discovers + signs in. */
  addGateway(input: GatewayInput): Promise<GatewayEntry>;
  /** Edit a gateway (label and WireGuard file). The URL is the gateway's
   * identity and stays fixed: remove + re-add changes the origin. */
  updateGateway(id: string, input: GatewayInput): Promise<GatewayEntry>;
  /** Remove a gateway. The desktop cascades: live roster connections tear
   * down and the synthesized rows leave the feed. */
  removeGateway(id: string): Promise<void>;
  /** Connect a gateway (persists enabled=true; discovery, sign-in, and the
   * roster poll are desktop-internal). A surface with no desktop bridge
   * answers 409. */
  connectGateway(id: string): Promise<void>;
  /** Disconnect a gateway (persists enabled=false; cascades its live rows).
   * A surface with no desktop bridge answers 409. */
  disconnectGateway(id: string): Promise<void>;
  /** Generate a WireGuard key pair for a gateway, replacing any earlier key:
   * the desktop keeps the private half and answers the row with the public
   * half. A gateway whose discovery offers no enrollment answers 400; a
   * surface with no desktop bridge answers 409. */
  generateWireguardKey(id: string): Promise<GatewayEntry>;
  /** Open the desktop's native folder picker; resolves to the chosen absolute
   * path, or null if the user cancelled. A pure desktop action (no desktop
   * bridge → 409), offered only where window-ops are available. */
  pickFolder(): Promise<string | null>;
  listWindows(): Promise<WindowRecord[]>;
  watchWindows(onSet: (set: WindowSet) => void): () => void;
  /** Mint a window of the local library (client supplies the kind; the library
   * supplies the id + persists). A terminal window has no workspacePath. The
   * window manager mints `origin:"browser"` and stamps the acting window_id (its
   * leader claim for the per-tenant mint gate); desktop paths omit both (absent
   * origin => native, absent claim allowed when leaderless). */
  createWindow(kind: WindowKind, opts?: CreateWindowOptions): Promise<WindowRecord>;
  /** Read a same-origin tenant page before navigating a browser window. Keep
   * the response intact: success carries HTML, and a startup refusal carries
   * Retry-After beside the envelope that ApiError reads. */
  checkWindowPage(url: string, signal: AbortSignal): Promise<Response>;
  /** Open (focus a live window / un-hide a buried one) via the desktop window
   * bridge. Rejects on a surface with no desktop attached. */
  openWindow(id: string): Promise<void>;
  /** Hide (bury) a window via the desktop window bridge, notification-free,
   * unlike the OS close button. Rejects with no desktop attached. */
  hideWindow(id: string): Promise<void>;
  /** Count live terminal sessions associated with a window. `null` means the
   * row is remote and its devserver feed does not carry a count. */
  liveTerminalCount(id: string): Promise<number | null>;
  /** Permanently close a native window through the desktop bridge after the
   * launcher confirms with `liveTerminalCount`. The owning row is discarded. */
  closeWindow(id: string): Promise<void>;
  /** Discard (unpersist + reap) a window record: the web-op close, distinct from
   * the desktop `/hide` bridge and reachable bridgeless. A follower never calls
   * it. `actingWindowId` claims the caller's leader identity for the per-tenant
   * gate; a mismatch against a live leader answers 403. */
  discardWindow(id: string, actingWindowId?: string): Promise<void>;
  /** Flip a window's server-persisted visibility (the bridgeless web op, not the
   * desktop `/hide` bridge). `actingWindowId` is the same leader claim as
   * discardWindow. */
  setWindowVisibility(id: string, hidden: boolean, actingWindowId?: string): Promise<void>;
  /** Persist optional user text beside a non-control window's generated label. */
  setWindowLabel(id: string, label: string, actingWindowId?: string): Promise<void>;
  /** Ask a tmux control-mode connection for a new window, a detach, an end,
   * or to open one of its windows that has no chan window yet. 404 for a
   * connection the library no longer holds. The outcome rides the feed. */
  tmuxRequest(connection: string, request: TmuxRequest): Promise<void>;
}

/**
 * A non-2xx response, carrying the status and the server's refusal body.
 *
 * `body` is what the server sent; `data` keeps its parsed JSON and `message`
 * is what a person reads. Non-JSON bodies stay readable as text. Callers
 * that branch on a refusal's shape read `data` rather than the sentence.
 */
export class ApiError extends Error {
  readonly data: unknown;

  constructor(
    readonly status: number,
    readonly body: string,
  ) {
    let data: unknown = null;
    let reason = body;
    try {
      data = JSON.parse(body);
      if (data !== null && typeof data === "object") {
        const error = (data as { error?: unknown }).error;
        if (typeof error === "string") reason = error;
      }
    } catch {
      // A non-JSON body is its own readable reason.
    }
    super(reason || `HTTP ${status}`);
    this.name = "ApiError";
    this.data = data;
  }
}

/**
 * The live-terminal count carried by an unforced devserver-workspace off that
 * was refused because the workspace still has live terminal sessions. Returns
 * `active_terminals` when `e` is an `ApiError` whose 409 data carries
 * `code: "live_terminals"` and a numeric `active_terminals`, else null, so the launcher
 * can confirm-and-retry only that case and let other 409s, including
 * `NO_DESKTOP` and a locked workspace, reach the generic error banner.
 * The parsed data keeps the count beside the unwrapped message.
 */
export function liveTerminalsCount(e: unknown): number | null {
  if (!(e instanceof ApiError) || e.status !== 409) return null;
  if (e.data === null || typeof e.data !== "object") return null;
  const body = e.data as { code?: unknown; active_terminals?: unknown };
  if (body.code === "live_terminals" && typeof body.active_terminals === "number") {
    return body.active_terminals;
  }
  return null;
}

// The bearer the library hands the SPA. On loopback the launcher is served
// same-origin with a `?t=<token>` query (mirrors web/'s transport); a plain
// browser test passes it the same way. Empty means same-origin with no
// bearer (the local loopback default).
function authToken(): string {
  return new URLSearchParams(location.search).get("t") ?? "";
}

function cookieValue(name: string): string {
  if (typeof document === "undefined") return "";
  const prefix = `${name}=`;
  for (const part of document.cookie.split(";")) {
    const s = part.trim();
    if (s.startsWith(prefix)) {
      try {
        return decodeURIComponent(s.slice(prefix.length));
      } catch {
        return "";
      }
    }
  }
  return "";
}

function isUnsafeMethod(method: string): boolean {
  return method === "POST" || method === "PUT" || method === "PATCH" || method === "DELETE";
}

async function req<T>(method: string, path: string, body?: unknown): Promise<T> {
  const headers: Record<string, string> = {};
  const token = authToken();
  if (token) headers.authorization = `Bearer ${token}`;
  const csrf = isUnsafeMethod(method) ? cookieValue("__Host-devserver_csrf") : "";
  if (csrf) headers["x-chan-csrf"] = csrf;
  if (body !== undefined) headers["content-type"] = "application/json";
  const res = await fetch(path, {
    method,
    headers,
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  if (!res.ok) {
    const text = await res.text().catch(() => res.statusText);
    throw new ApiError(res.status, text);
  }
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

/** The live HTTP client for the serving /api/library/* handlers. */
export const liveApi: LibraryApi = {
  checkWindowPage: (url, signal) => fetch(url, { cache: "no-store", signal }),
  listWorkspaces: () => req("GET", "/api/library/workspaces"),
  addLocalWorkspace: (path, label) => req("POST", "/api/library/workspaces", { path, label }),
  setWorkspaceOn: (id, on, force) =>
    req(
      "POST",
      `/api/library/workspaces/${encodeURIComponent(id)}/${on ? "on" : "off"}`,
      // The off route accepts a `{ force }` body (live-terminal confirm); on
      // takes no body.
      on ? undefined : { force },
    ),
  removeWorkspace: (id, force) =>
    req("DELETE", `/api/library/workspaces/${encodeURIComponent(id)}${force ? "?force=true" : ""}`),
  listDevservers: () => req("GET", "/api/library/devservers"),
  addDevserver: (input) => req("POST", "/api/library/devservers", input),
  updateDevserver: (id, input) =>
    req("PUT", `/api/library/devservers/${encodeURIComponent(id)}`, input),
  removeDevserver: (id) => req("DELETE", `/api/library/devservers/${encodeURIComponent(id)}`),
  connectDevserver: (id) =>
    req("POST", `/api/library/devservers/${encodeURIComponent(id)}/connect`),
  disconnectDevserver: (id) =>
    req("POST", `/api/library/devservers/${encodeURIComponent(id)}/disconnect`),
  grantDevserverNativeTrust: (id) =>
    req("PUT", `/api/library/devservers/${encodeURIComponent(id)}/native-trust`),
  revokeDevserverNativeTrust: (id) =>
    req("DELETE", `/api/library/devservers/${encodeURIComponent(id)}/native-trust`),
  openDevserverTerminal: (id) =>
    req("POST", `/api/library/devservers/${encodeURIComponent(id)}/terminal`),
  // The devserver-workspace ops carry the remote mount `prefix` / `path` in the
  // JSON body, not a path segment: a mount prefix can hold characters axum's
  // Path extractor + intervening (gateway) proxies mangle. on/off/forget are
  // distinct POST routes; forget is POST (a DELETE body is poorly supported).
  openDevserverWorkspace: (id, path, startTerminal) =>
    req("POST", `/api/library/devservers/${encodeURIComponent(id)}/workspaces/open`, {
      path,
      ...(startTerminal ? { start_terminal: true } : {}),
    }),
  // `on` posts just the prefix; `off` carries `force` so an unforced off can
  // answer 409 live_terminals and the launcher retry the same route forced.
  setDevserverWorkspaceOn: (id, prefix, on, force) =>
    req(
      "POST",
      `/api/library/devservers/${encodeURIComponent(id)}/workspaces/${on ? "on" : "off"}`,
      on ? { prefix } : { prefix, force },
    ),
  forgetDevserverWorkspace: (id, prefix, force) =>
    req("POST", `/api/library/devservers/${encodeURIComponent(id)}/workspaces/forget`, {
      prefix,
      force,
    }),
  listGateways: () => req("GET", "/api/library/gateways"),
  addGateway: (input) => req("POST", "/api/library/gateways", input),
  updateGateway: (id, input) =>
    req("PUT", `/api/library/gateways/${encodeURIComponent(id)}`, input),
  removeGateway: (id) => req("DELETE", `/api/library/gateways/${encodeURIComponent(id)}`),
  connectGateway: (id) => req("POST", `/api/library/gateways/${encodeURIComponent(id)}/connect`),
  disconnectGateway: (id) =>
    req("POST", `/api/library/gateways/${encodeURIComponent(id)}/disconnect`),
  generateWireguardKey: (id) =>
    req("POST", `/api/library/gateways/${encodeURIComponent(id)}/wireguard-key`),
  pickFolder: () => req("POST", "/api/library/fs/pick-folder"),
  listWindows: () => req("GET", "/api/library/windows"),
  watchWindows: (onSet) => {
    // The feed is the live resync channel: the server pushes a FULL snapshot on
    // connect and on every change, so a fresh connection re-syncs the whole world.
    // Heartbeat (`{"type":"ping"}` -> `{"type":"pong"}`) and resume-wake probes
    // retire half-open sockets left behind by sleep or mobile suspension, and
    // waking during backoff dials immediately.
    const WS_PING_MS = 15_000;
    const WS_READ_DEADLINE_MS = 45_000;
    const WS_WAKE_PROBE_MS = 3_000;
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    let ws: WebSocket | null = null;
    let stopped = false;
    let attempt = 0;
    let timer: ReturnType<typeof setTimeout> | null = null;
    let pingTimer: ReturnType<typeof setInterval> | null = null;
    let deadlineTimer: ReturnType<typeof setTimeout> | null = null;
    let probePending = false;

    const clearReconnectTimer = (): void => {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
    };

    const clearLiveness = (): void => {
      probePending = false;
      if (pingTimer !== null) {
        clearInterval(pingTimer);
        pingTimer = null;
      }
      if (deadlineTimer !== null) {
        clearTimeout(deadlineTimer);
        deadlineTimer = null;
      }
    };

    const closeSocket = (): void => {
      const current = ws;
      ws = null;
      if (!current) return;
      current.onopen = null;
      current.onmessage = null;
      current.onclose = null;
      current.onerror = null;
      try {
        current.close();
      } catch {
        // Already closed.
      }
    };

    const sendPing = (): void => {
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      try {
        ws.send('{"type":"ping"}');
      } catch {
        // The close or deadline path handles recovery.
      }
    };

    const armDeadline = (ms: number): void => {
      if (deadlineTimer !== null) clearTimeout(deadlineTimer);
      deadlineTimer = setTimeout(() => {
        deadlineTimer = null;
        if (stopped) return;
        clearLiveness();
        closeSocket();
        attempt = 0;
        open();
      }, ms);
    };

    const scheduleReconnect = (): void => {
      if (stopped || timer !== null) return;
      // 0.5s, 1s, 2s, 4s ... capped at 15s.
      const delay = Math.min(500 * 2 ** attempt, 15000);
      attempt += 1;
      timer = setTimeout(() => {
        timer = null;
        if (!stopped) open();
      }, delay);
    };

    const open = (): void => {
      if (stopped) return;
      clearReconnectTimer();
      clearLiveness();
      closeSocket();
      const token = authToken();
      const q = token ? `?t=${encodeURIComponent(token)}` : "";
      const socket = new WebSocket(`${proto}//${location.host}/api/library/windows/watch${q}`);
      ws = socket;
      socket.onopen = () => {
        if (stopped || ws !== socket) return;
        armDeadline(WS_READ_DEADLINE_MS);
        pingTimer = setInterval(sendPing, WS_PING_MS);
      };
      socket.onmessage = (ev) => {
        if (stopped || ws !== socket) return;
        attempt = 0; // a frame proves the link is healthy: reset the backoff
        probePending = false;
        armDeadline(WS_READ_DEADLINE_MS);
        try {
          const frame = JSON.parse(ev.data) as Partial<WindowSet> & { type?: unknown };
          if (frame.type === "pong" || !Array.isArray(frame.windows)) return;
          onSet(frame as WindowSet);
        } catch {
          // A malformed frame is dropped; the next full snapshot self-heals.
        }
      };
      socket.onclose = () => {
        if (ws !== socket) return;
        ws = null;
        clearLiveness();
        if (!stopped) scheduleReconnect();
      };
      socket.onerror = () => {
        // Surface the failure as a close so the single reconnect path runs.
        socket.close();
      };
    };

    const probeAfterWake = (): void => {
      if (stopped) return;
      if (timer !== null || ws === null) {
        attempt = 0;
        open();
        return;
      }
      if (ws.readyState === WebSocket.OPEN) {
        if (!probePending) {
          probePending = true;
          armDeadline(WS_WAKE_PROBE_MS);
          sendPing();
        }
        return;
      }
      if (ws.readyState !== WebSocket.CONNECTING) {
        attempt = 0;
        open();
      }
    };

    const disposeWake = installResumeWakeListeners(probeAfterWake);
    open();
    return () => {
      stopped = true;
      disposeWake();
      clearReconnectTimer();
      clearLiveness();
      closeSocket();
    };
  },
  createWindow: (kind, opts) =>
    req("POST", "/api/library/windows", {
      kind,
      ...(opts?.workspacePath ? { workspace_path: opts.workspacePath } : {}),
      ...(opts?.actingWindowId ? { acting_window_id: opts.actingWindowId } : {}),
      ...(opts?.origin ? { origin: opts.origin } : {}),
      ...(opts?.startTerminal ? { start_terminal: true } : {}),
    }),
  openWindow: (id) => req("POST", `/api/library/windows/${encodeURIComponent(id)}/open`),
  hideWindow: (id) => req("POST", `/api/library/windows/${encodeURIComponent(id)}/hide`),
  liveTerminalCount: async (id) =>
    (
      await req<{ count: number | null }>(
        "GET",
        `/api/library/windows/${encodeURIComponent(id)}/live-terminals`,
      )
    ).count,
  closeWindow: (id) => req("POST", `/api/library/windows/${encodeURIComponent(id)}/close`),
  discardWindow: (id, actingWindowId) =>
    req(
      "DELETE",
      `/api/library/windows/${encodeURIComponent(id)}${
        actingWindowId ? `?acting_window_id=${encodeURIComponent(actingWindowId)}` : ""
      }`,
    ),
  setWindowVisibility: (id, hidden, actingWindowId) =>
    req("POST", `/api/library/windows/${encodeURIComponent(id)}/visibility`, {
      hidden,
      ...(actingWindowId ? { acting_window_id: actingWindowId } : {}),
    }),
  setWindowLabel: (id, label, actingWindowId) =>
    req("PUT", `/api/library/windows/${encodeURIComponent(id)}/label`, {
      label,
      ...(actingWindowId ? { acting_window_id: actingWindowId } : {}),
    }),
  tmuxRequest: (connection, request) =>
    req("POST", `/api/library/tmux/${encodeURIComponent(connection)}/request`, request),
};
