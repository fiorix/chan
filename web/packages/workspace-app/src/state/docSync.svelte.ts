import { clientDetached } from "../api/clientSession";
import { onMobileTransportReplaced } from "../api/mobileRecovery";
import { setWindowDiscardedReader } from "../api/windowDiscard";
import { installResumeWakeListeners } from "../wakeGap";
/// Live document sessions: the client half of chan-server's per-document
/// authority (`/api/doc/ws`). While a file tab is ATTACHED, the server owns
/// the document and disk; local edits ride `@codemirror/collab` update logs
/// (push at matching version, rebase on stale), remote edits arrive as
/// `updates` frames, and saves become flush confirmations instead of PUTs.
/// When the channel is unavailable the tab degrades to the classic
/// autosave + CAS path with the last flush token, once no unresolved
/// push can race that replacement.
///
/// One DocSession per TAB (not per path): two panes on the same file are two
/// attaches with independent clientIDs, exactly like two windows. The
/// session outlives editor remounts (mode toggle, cross-pane move) via a
/// short release linger; the confirmed shadow below is what a remounting
/// editor re-attaches against.
///
/// The CONFIRMED SHADOW `{doc, version}` is the client's copy of the
/// authority state, advanced by validated updates (own echoes included)
/// and mirrored to `tab.saved` on every advance. That single choice makes
/// "dirty" mean "unconfirmed local edits", so every existing
/// `content !== saved` consumer (dots, close guards, `cs pane` flags) keeps
/// working with the correct meaning while attached.
///
/// A version counts the updates of ONE server session object, and a path
/// gets another object whenever the server builds its session again (a
/// clean session dropped after its last detach, a restart). The server
/// names the object on every versioned frame as `epoch`; the session keeps
/// that id beside the shadow version, names it on a resume and on each
/// push, and compares two versions only through `versionLineage`. While it
/// holds an id it counts a socket as up when the server has answered the
/// attach, not when the socket opens. A server that sends no id leaves it
/// unknown, and the session then compares and dials as it does against the
/// previous release.
///
/// Import cycle note: tabs.svelte.ts consumes this module only through the
/// registered hooks at the bottom (save delegate + release hook), so the
/// import edge points one way (docSync -> tabs) and the classic save path
/// works even if this module never loads.

import {
  ChangeSet,
  Compartment,
  Text,
  Transaction,
  type Extension,
  type StateEffect,
} from "@codemirror/state";
import { EditorView, ViewPlugin } from "@codemirror/view";
import {
  collab,
  getSyncedVersion,
  receiveUpdates,
  sendableUpdates,
} from "@codemirror/collab";
import { presentableDiff } from "@codemirror/merge";
import { historyField } from "@codemirror/commands";
import {
  clearPeersEffect,
  cursorFrameEffects,
  remoteCursorsField,
  removePeerEffect,
  rosterRestampEffects,
} from "../editor/collab/remoteCursors";
import {
  createSocket,
  withTokenQuery,
  WS_RECONNECT_BACKOFF_MIN_MS,
  WS_RECONNECT_BACKOFF_MAX_MS,
} from "../api/transport";
import { sessionWindowId } from "../api/client";
import { isDraftPath } from "./workspace.svelte";
import { isEditableText, isExcalidraw } from "./fileTypes";
import { readStorageFlag } from "./storage";
import { windowCaps } from "./windowCaps";
import {
  liveFileTabById,
  DOC_SAVE_SENTENCES,
  isClassicSaveRunning,
  flushTabEdits,
  clearUnresolvedLiveSave,
  clearFirstAttachConflict,
  markTabFileMissing,
  noteSavedStat,
  registerLiveSessionKind,
  registerPaneModeSettledSink,
  setTabDocState,
  showFirstAttachConflict,
  withholdUnresolvedLiveSave,
  type DocSyncStatus,
  type DocChoiceReason,
  type FileTab,
  type PushSettlement,
} from "./tabs.svelte";
// Imported after `./tabs.svelte` so `tabs.svelte` always finishes initialising
// before `store.svelte` registers its top-level sinks. Because `store.svelte`
// statically imports this module, registering the discard reader here ensures
// `api/windowDiscard.ts` tracks `isWindowDiscardedByLibrary()` whenever the
// store is loaded, even without `windowReload.ts`.
import { isWindowDiscardedByLibrary } from "./store.svelte";

setWindowDiscardedReader(
  () => typeof isWindowDiscardedByLibrary === "function" && isWindowDiscardedByLibrary(),
);

/// Feature flag. Default ON (the server half is live); localStorage
/// `chan.docsync = "0"` opts a browser out, and the capability probe
/// below silently turns everything off against a pre-doc-sync server.
const DOCSYNC_FLAG_KEY = "chan.docsync";
const DOCSYNC_DEFAULT_ON = true;

/// Keep the socket + shadow alive briefly after the owning editor
/// releases. A cross-pane tab move is a full component remount
/// (Pane.svelte keeps tabs keyed by id, but a move destroys and
/// recreates FileEditorTab); the linger carries the session across
/// the swap so the move costs no resync.
export const DOC_RELEASE_LINGER_MS = 250;

/// Reconnect grace: a socket drop is shown as `reconnecting` (autosave
/// stays suppressed so a blip cannot fire a CAS PUT racing the
/// authority's flush) for at most this many attempts / this long,
/// after which the session degrades. Classic autosave still waits for
/// any unresolved push to be answered or reconciled.
/// Retries continue in the background at capped backoff; a later
/// successful reattach hard-resyncs and returns to `attached`.
const DOC_RECONNECT_GRACE_ATTEMPTS = 2;
const DOC_RECONNECT_GRACE_MS = 3000;

/// A dial that produces no frame within this window counts as a failed
/// attempt. Without it a hung upgrade would pin the tab in `connecting`
/// with autosave suppressed indefinitely.
export const DOC_ATTACH_TIMEOUT_MS = 5000;

/// A socket awaiting its first snapshot has this long after the hello before
/// classic saves resume. Thirty seconds carries about 2 MiB at 0.56 Mbit/s
/// while bounding a stalled attach that would otherwise withhold saves.
export const DOC_SNAPSHOT_TIMEOUT_MS = 30_000;

/// Quiet-window ceiling on a save-funnel flush await: this long with NO
/// frame on the session degrades the save to the classic path. Any
/// progress frame (snapshot, updates, push-ok/-stale, flush) restarts
/// the window, so the deadline is RTT-agnostic: a slow-but-live channel
/// whose frames keep flowing never degrades mid-save, while a silent
/// one still covers the authority's ~800ms flush debounce with margin.
export const DOC_FLUSH_TIMEOUT_MS = 4000;

/// Absolute ceiling on a save-funnel flush await. A session that keeps
/// producing frames without ever confirming clean (peer edit storm,
/// wedged authority) must still fall through to the classic path.
export const DOC_FLUSH_CAP_MS = 30_000;

/// Bound on waiting for a push before considering a classic fallback.
/// Expiry leaves that fallback withheld until an ack/refusal or a fresh
/// session snapshot reconciles the prior outcome.
export const DOC_FALLBACK_SETTLE_MS = 2000;

/// Outbound cursor cadence: trailing-edge throttle on selection moves.
/// The presence field's freshness fade assumes roughly this rate.
const DOC_CURSOR_THROTTLE_MS = 100;

/// Client-side mirror of the server's editable-text write limit
/// (TEXT_WRITE_LIMIT, 2 MiB). Compared against UTF-16 length as a cheap
/// lower bound; a doc that grows past the true byte limit mid-session is
/// rejected loudly by the authority and the session degrades.
const DOC_MAX_LEN = 2 * 1024 * 1024;

const WAITING_FOR_EDITOR_REASON = DOC_SAVE_SENTENCES.waitingForEditor;
const FIRST_ATTACH_CHOICE_REASON = DOC_SAVE_SENTENCES.choosing;
const FIRST_ATTACH_RECONNECT_REASON = DOC_SAVE_SENTENCES.overwriteOffline;
const FIRST_ATTACH_WAIT_REASON = DOC_SAVE_SENTENCES.overwriteWaiting;
const DISCARDED_PUSH_REASON = DOC_SAVE_SENTENCES.discardedWaiting;

/// Capability probe: the FIRST doc-ws connect that closes before any
/// frame latches "unsupported" module-wide, so an old server costs one
/// failed dial total instead of a per-tab retry storm. `null` = unknown.
let serverSupportsDocSync: boolean | null = null;

/// True when doc sync should even be attempted for this page load.
export function docSyncEnabled(): boolean {
  // Live sessions are a workspace-tenant capability. The gate must fire
  // BEFORE any dial: on a standalone window the first failed connect would
  // latch the module off, a silently-correct state that masks a real
  // gating bug, so the window mode short-circuits it instead.
  if (!windowCaps.workspace) return false;
  if (serverSupportsDocSync === false) return false;
  return readStorageFlag(DOCSYNC_FLAG_KEY, DOCSYNC_DEFAULT_ON);
}

/// Whether `tab` qualifies for a live doc session. Reads exactly the
/// fields the acquire/release $effect should track: path, mode, loading,
/// fileMissing and the hold on a refused text. Deliberately NOT content
/// (size is checked untracked at acquire time), NOT the refusal's reason
/// (a new reason is the same hold) and NOT readMode/fsWritable (read-only
/// tabs still attach, they just never send).
export function isDocSyncEligible(tab: FileTab): boolean {
  if (!docSyncEnabled()) return false;
  if (tab.loading || tab.fileMissing) return false;
  // A refused text stays with the classic save until a write of it lands.
  if (tab.refusedUnwritten) return false;
  if (tab.mode !== "source" && tab.mode !== "wysiwyg") return false;
  if (!isEditableText(tab.path) || isExcalidraw(tab.path)) return false;
  // Draft close/promote interleaves saves with file moves, so a draft
  // is excluded.
  if (isDraftPath(tab.path)) return false;
  return true;
}

function freshClientId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `c-${Math.random().toString(36).slice(2)}${Date.now().toString(36)}`;
}

/// Build the doc-ws path. `version` rides only on reconnects that can
/// take the incremental catch-up; a fresh attach omits it and gets a
/// snapshot. `epoch` is the id of the session object that version was read
/// from, named beside it when the session holds one: another object then
/// answers with a snapshot whatever the number.
function docWsPath(
  path: string,
  windowId: string,
  version?: number,
  epoch?: string | null,
): string {
  const params = new URLSearchParams({ path, w: windowId });
  if (version !== undefined) {
    params.set("version", String(version));
    if (epoch != null) params.set("epoch", epoch);
  }
  return `/api/doc/ws?${params.toString()}`;
}

function docWsUrl(path: string, version?: number, epoch?: string | null): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const p = withTokenQuery(docWsPath(path, sessionWindowId(), version, epoch));
  return `${proto}//${window.location.host}${p}`;
}

/// What two versions can say of each other, from the ids of the server
/// session objects that issued them. `held` is the id kept beside a version
/// this page holds; `answered` is the id on the frame it is compared with.
///
/// - `same`: both known and equal. One object, one history: the numbers
///   compare with their full meaning.
/// - `other`: both known and different. Two objects whose numbers mean
///   nothing to each other: an equal number is a coincidence, and nothing
///   kept from the held one may be compared, waited on or resumed.
/// - `unknown`: either is absent, as with a server that names no object.
///   Nothing can be told, and the numbers are compared as they are against
///   that server.
///
/// Every comparison of a held version with an answered one goes through
/// here; a caller acts differently only on `other`.
export function versionLineage(
  held: string | null | undefined,
  answered: string | null | undefined,
): "same" | "other" | "unknown" {
  if (held == null || answered == null) return "unknown";
  return held === answered ? "same" : "other";
}

/// LF-normalize for comparisons against CodeMirror docs (CM normalizes
/// any \r\n / \r on the way in; tab.content may still carry CRLF from a
/// disk read that predates the first edit).
function lf(s: string): string {
  return s.indexOf("\r") === -1 ? s : s.replace(/\r\n?/g, "\n");
}

// ---- wire frames (pinned contract; serde tag = "type") --------------------

type WireUpdate = { clientID: string; changes: unknown };

type SentBatch = {
  baseText: string;
  baseVersion: number;
  sentText: string;
  updates: WireUpdate[];
  // Per-mount identity without retaining a destroyed view and its DOM.
  slot: Compartment;
  echoed: boolean;
  // Confirmed peer edits already incorporated before unmount are not local edits.
  // Null means teardown could not prove that base, so the next mount must hold.
  remountBaseText?: string | null;
};

function sameUpdates(a: readonly WireUpdate[], b: readonly WireUpdate[]): boolean {
  return a.length === b.length && a.every((u, i) => u.clientID === b[i]!.clientID &&
    JSON.stringify(u.changes) === JSON.stringify(b[i]!.changes));
}

function textChange(from: string, to: string): ChangeSet {
  return ChangeSet.of(presentableDiff(from, to).map(c => ({
    from: c.fromA, to: c.toA, insert: to.slice(c.fromB, c.toB),
  })), from.length);
}

type ServerFrame =
  /// The first message of an accepted upgrade, which a server sends before
  /// it attaches the session. `onFrame` has no arm for it: as a socket's
  /// first frame it sets the latch, ends the attach window and starts the
  /// snapshot bound on a fresh dial or while the session is not attached.
  /// A slow attach is not read as a dial that failed.
  | { type: "hello" }
  /// `epoch` on the four versioned frames names the server session object
  /// their `version` counts in. A server that sends none leaves it unknown.
  | {
      type: "snapshot";
      path: string;
      version: number;
      epoch?: string;
      doc: string;
      dirty: boolean;
      conflicted?: boolean;
      mtime_ns: string | null;
      size?: number;
      cursors: PeerCursorFrame[];
    }
  | { type: "updates"; version: number; epoch?: string; updates: WireUpdate[] }
  | { type: "push-ok"; version: number; epoch?: string }
  | { type: "push-stale"; version: number; epoch?: string }
  | ({ type: "cursor" } & PeerCursorFrame)
  | { type: "cursor-gone"; id: number }
  | { type: "flush"; dirty: boolean; mtime_ns?: string | null; size?: number; error?: string }
  | { type: "conflict"; active: boolean; disk_mtime_ns?: string | null }
  | { type: "removed" }
  | { type: "error"; message: string; reason?: string }
  | { type: "closed"; reason?: string };

export type PeerCursorFrame = {
  /// Server attach id: unique per socket, NOT per window (two panes of
  /// one window attach separately).
  id: number;
  /// window_id, the roster key that resolves a display name.
  w: string;
  anchor: number;
  head: number;
  version: number;
};

/// Error reasons that must not trigger a reconnect loop (the retry
/// would fail identically): an attach the server refused outright
/// (bad path, missing file, non-editable, oversized) and a document
/// past the size limit. Transient reasons (bad-changeset,
/// malformed-frame, session-closed) recover through reconnect +
/// snapshot instead.
const PERMANENT_ERROR_REASONS = new Set(["attach-failed", "doc-too-large"]);

/// Error reasons with which the server refuses a push whole and applies
/// none of it: the push names another session object, a change set does
/// not fit the document, a client id is reserved, or the result is past
/// the size limit. Such a frame on the socket that carries the push in
/// flight is that push's answer. Other reasons say nothing of a push: a
/// frame the server could not parse may have been any frame, and a closed
/// session's refusal follows a `closed` frame that already stopped this one.
const PUSH_REFUSAL_REASONS = new Set([
  "wrong-epoch",
  "bad-changeset",
  "reserved-client-id",
  "doc-too-large",
]);

export type PeerCursor = {
  w: string;
  anchor: number;
  head: number;
  version: number;
};

/// Save-funnel waiter: `quietTimer` is the restartable no-frame window,
/// `capTimer` the absolute ceiling. Either firing resolves false.
type FlushWaiter = {
  resolve: (ok: boolean) => void;
  quietMs: number;
  quietTimer: ReturnType<typeof setTimeout>;
  capTimer: ReturnType<typeof setTimeout>;
};

// ---- session ---------------------------------------------------------------

const registry = new Map<string, DocSession>();

let nextSessionToken = 0;

export class DocSession {
  readonly tabId: string;
  readonly path: string;
  /// Stable per-session identity. A memoizing consumer keys its
  /// minted-once extension on `${token}:${mode}` so a reactive
  /// recompute returns the SAME extension reference (a fresh mint per
  /// recompute would re-run bindView -> tryAttach -> dispatch and storm
  /// microtasks). Changes only when the session is replaced.
  readonly token: number = (nextSessionToken += 1);
  /// The tab handed to the constructor. Read only through `tab`, which
  /// prefers the layout's current object; this is the fallback for the
  /// window between the tab leaving the layout and this session being
  /// released.
  private readonly boundTab: FileTab;

  /// The tab this session mirrors status onto and reads the buffer from.
  /// A move replaces the tab object in the layout, so a session that
  /// kept its constructor argument would write to an object nothing
  /// renders or saves from, and the frozen mirror would tell the classic
  /// save path to stand down for a session that has stopped owning saves.
  private get tab(): FileTab {
    return liveFileTabById(this.tabId) ?? this.boundTab;
  }

  private status: DocSyncStatus = "connecting";
  private ws: WebSocket | null = null;
  private sawFrameOnSocket = false;
  /// The attach timer closed this socket itself (no frame in time).
  /// Read once by onSocketClosed: a self-inflicted timeout close says
  /// nothing about server capability, unlike a server-initiated close.
  private attachDialTimedOut = false;
  private closedByUs = false;
  private retryStopped = false;
  private backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
  private reconnectAttempts = 0;
  private droppedAt = 0;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  /// Holds the first-frame timer, then the post-hello snapshot timer.
  private attachTimer: ReturnType<typeof setTimeout> | null = null;
  private releaseTimer: ReturnType<typeof setTimeout> | null = null;
  private disposeWake: (() => void) | null = null;
  private disposeTransportReplaced: (() => void) | null = null;

  /// Confirmed shadow: the authority text/version as of the last frame.
  private shadowText: Text = Text.empty;
  private shadowVersion = 0;
  /// The id of the server session object `shadowVersion` counts in, from
  /// the frames that set it. Null while unknown: before a first snapshot,
  /// and against a server that names no object.
  private shadowEpoch: string | null = null;
  /// The id the current socket's first versioned frame named (null when it
  /// named none); undefined until that frame. Null too once the server has
  /// answered a resume that named an object with no versioned frame. One
  /// socket is one object.
  private socketEpoch: string | null | undefined = undefined;
  private shadowMtimeNs: string | null = null;
  private shadowConflicted = false;
  private haveSnapshot = false;
  private firstAttachChoice = false;
  /// The base remains live until collab is installed. An update between a
  /// shadow-only snapshot and view bind must re-run the same judgment.
  private firstAttachBase: string | null = null;
  /// Commit, rebase or lineage failure requires an explicit choice, even at equal text.
  private firstAttachMustHold = false;
  /// Presentation follows the hold cause and answer deadline, never save ownership.
  private choiceReason: DocChoiceReason = "first_attach";
  private answerTimedOut = false;
  private firstAttachUnknownPush = false;
  private snapshotSocket: WebSocket | null = null;
  /// True until a fresh snapshot or an unresolved batch's versioned
  /// catch-up has been judged. Holds every pump entry point,
  /// first-attach judgment, promotion, and flush waiter so edits cannot push
  /// before snapshot adoption and lose their collab clientID when the snapshot
  /// lands. Normal remounts (`firstAttachBase === null`) still bind collab
  /// against the confirmed shadow so the snapshot can three-way rebase them.
  private awaitingInitialSnapshot = false;
  /// True from a dial made while the session holds the object's id until
  /// the server has answered that attach: a snapshot adopted, the opening
  /// `updates` frame of a resume judged, or a resume's conflict-and-flush
  /// pair. Until then the socket does not count as up: nothing promotes the
  /// session, resets the backoff or the reconnect grace, or pushes (the
  /// dial sets `awaitingInitialSnapshot` with it), and a degraded session
  /// still reads as an outage to the classic save, an open choice does not
  /// take Overwrite, and the caret is not relayed. A session that holds no
  /// id never sets it, since a server that names no object sends a resume
  /// no frame to wait for.
  private awaitingAnswer = false;
  /// The snapshot bound passed on this socket, a dial that asked for a
  /// snapshot, with its attach unanswered. The socket stays open and its
  /// answer is still what counts it as up, but it stops holding the
  /// classic save, as the bound does for a first attach. A resume's socket
  /// never reads so: the bound closes it.
  private answerOverdue = false;
  /// True when a save during `awaitingInitialSnapshot` withheld the tab's
  /// classic fallback with no actual unresolved push on the wire, so degrading
  /// at the snapshot timeout or permanent stop releases that hold-only gate.
  private holdWithheldSave = false;
  /// Authority-side dirty flag, tracked from snapshot/updates/flush
  /// frames so `flush()` can resolve immediately when there is nothing
  /// unflushed.
  private serverDirty = false;
  /// The save error this session wrote for a flush the server could not
  /// make. A flush that lands clears it, and only it: an error the classic
  /// save wrote stays until a save of that path clears it.
  private flushError: string | null = null;

  private view: EditorView | null = null;
  private slot: Compartment | null = null;
  private collabInstalled = false;
  /// The attach readiness check failed (editor doc had not caught up to
  /// the buffer yet); retry on the next view update.
  private attachQueued = false;

  private pushInFlight = false;
  /// The socket that sent the currently in-flight push, so an initial or
  /// mid-session snapshot cannot retire a push owned by this socket.
  private pushSocket: WebSocket | null = null;
  private pushOutcomeUnresolved = false;
  /// push-stale latch: the authority version our next push must reach
  /// before re-pushing (the missed broadcasts are already in flight on
  /// this socket).
  private staleLatch: number | null = null;
  /// Exact unanswered prefix and its base survive socket and editor replacement.
  private batch: SentBatch | null = null;
  /// Tentative catch-up frames cannot alter the editor before the end marker.
  private judgment: ServerFrame[] | null = null;
  /// A rejected incremental proof requires a snapshot across every retry.
  private needsSnapshot = false;
  /// A resumed answer ends with conflict then flush; later flushes cannot heal a degrade.
  private initialConflict = false;
  private resumedAnswerOpen = false;
  /// A discarded packet can still land until the authority leaves its base version.
  private discardedVersion: number | null = null;

  private cursors = new Map<number, PeerCursor>();
  private cursorTimer: ReturnType<typeof setTimeout> | null = null;

  private flushWaiters: FlushWaiter[] = [];

  /// Fallback-settle waiters receive a positive result only when the
  /// authority has answered the push.
  private pushSettleWaiters: {
    resolve: (outcome: PushSettlement) => void;
    timer: ReturnType<typeof setTimeout>;
  }[] = [];

  constructor(tab: FileTab) {
    this.tabId = tab.id;
    this.path = tab.path;
    this.boundTab = tab;
    this.mirror();
    this.disposeWake = installResumeWakeListeners(() => this.expediteReconnectAfterWake());
    this.disposeTransportReplaced = onMobileTransportReplaced(() =>
      this.recoverAfterTransportReplacement(),
    );
    this.dial();
  }

  /// On generic wake, only expedite a socket already waiting in reconnect
  /// backoff; never close an OPEN, CONNECTING, or pre-snapshot doc socket.
  private expediteReconnectAfterWake(): void {
    if (this.closedByUs || this.retryStopped || serverSupportsDocSync === false || clientDetached()) {
      return;
    }
    if (this.reconnectTimer === null || this.ws !== null) return;
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    this.dial(this.pushOutcomeUnresolved);
  }

  /// On mobile, when the native core reports that a listener or tunnel backing
  /// this page was actually replaced, redial once if already OPEN, synced, and
  /// idle with nothing in flight or unresolved (or expedite backoff), without
  /// cancelling a socket still CONNECTING or awaiting its initial snapshot.
  /// Never close a socket whose push is in flight or unresolved: the ack or
  /// the socket's own close ends it.
  private recoverAfterTransportReplacement(): void {
    if (this.closedByUs || this.retryStopped || serverSupportsDocSync === false || clientDetached()) {
      return;
    }
    if (this.reconnectTimer !== null && this.ws === null) {
      this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
      this.dial(this.pushOutcomeUnresolved);
      return;
    }
    if (this.ws?.readyState !== WebSocket.OPEN || this.awaitingInitialSnapshot) return;
    // Any in-flight push also sets pushOutcomeUnresolved; never close until answered or dropped.
    if (this.pushOutcomeUnresolved) return;
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    if (this.status === "attached") this.setStatus("reconnecting");
    this.dial(false);
  }

  // ---- public surface ------------------------------------------------------

  /// True while this session owns saves: the classic autosave/PUT path
  /// must stay quiet through the first snapshot's pending view bind too.
  /// The mirrored status covers the normal attached/connecting states;
  /// the delegate covers a degraded but still-unbound first attach.
  ownsSaves(): boolean {
    if (this.closedByUs) return false;
    return (
      this.firstAttachChoice ||
      (this.firstAttachBase !== null && !this.collabInstalled && !this.retryStopped) ||
      this.status === "attached" ||
      this.status === "connecting" ||
      this.status === "reconnecting"
    );
  }

  /// True when the session is degraded specifically by a CONNECTION-class
  /// outage that is still retrying: the socket is down and background
  /// reconnects are live (`retryStopped` false). In that state a classic
  /// autosave PUT would hit the same unreachable server, fail, and its
  /// `tab.error` would swap the editor for the error placeholder -
  /// unmounting the collab view and losing the unconfirmed buffer. The
  /// save path suppresses the PUT + error here; the buffer stays in the
  /// live editor (and the localStorage editorBuffer) for the reattach
  /// diff-push. Deliberately FALSE when the socket is still open (a
  /// flush-timeout degrade can use classic CAS after its push is answered)
  /// and for every permanent stop (CRLF, doc-too-large,
  /// attach-failed, closed, capability-off - `retryStopped` true or a
  /// self-close - where the server is alive and classic errors belong).
  /// A session that holds the object's id counts an open socket only once
  /// the server has answered the attach (`awaitingAnswer`), so the outage
  /// lasts until then; on a dial that asked for a snapshot, until the
  /// snapshot bound too, while a resume's socket is closed at the bound.
  isOutagePaused(): boolean {
    if (this.retryStopped || this.closedByUs) return false;
    if (this.status !== "degraded") return false;
    if (this.ws === null || this.ws.readyState !== WebSocket.OPEN) return true;
    // An open socket whose attach the server has not answered is not up
    // yet: the outage that degraded the session has not ended, until the
    // snapshot bound gives the classic save back on a dial that asked for
    // a snapshot.
    return this.awaitingAnswer && !this.answerOverdue;
  }

  /// True while the authority holds state the DISK does not:
  /// unconfirmed local edits, a push on the wire, or confirmed text
  /// awaiting the ~800ms flush debounce. The force-reload prompt keys
  /// on this: for an attached tab, `content === saved` only means
  /// "confirmed by the authority", not "safe on disk".
  hasUnflushedState(): boolean {
    if (this.firstAttachChoice) return true;
    if (this.serverDirty || this.pushOutcomeUnresolved) return true;
    if (this.view && this.collabInstalled) {
      return sendableUpdates(this.view.state).length > 0;
    }
    return lf(this.tab.content) !== this.shadowText.toString();
  }

  /// A first snapshot can arrive between editor mounts. Until collab is
  /// installed, a dirty buffer cannot be pushed; a timed-out save must not
  /// turn it into a classic PUT alongside the live authority.
  waitingForEditorAttach(): boolean {
    return this.firstAttachBase !== null && !this.collabInstalled &&
      lf(this.tab.content) !== this.shadowText.toString();
  }

  peers(): number {
    const self = sessionWindowId();
    const windows = new Set<string>();
    for (const c of this.cursors.values()) {
      if (c.w !== self) windows.add(c.w);
    }
    return windows.size;
  }

  /// Snapshot of the peer cursor cache (for the presence layer).
  peerCursorSnapshot(): ReadonlyMap<number, PeerCursor> {
    return this.cursors;
  }

  /// Mint the per-editor-mount extension bundle. A FRESH Compartment per
  /// call: compartment-cycling is the only way to reseed collab's
  /// internal version on re-attach (re-adding while present dedupes and
  /// keeps the stale field), so the slot must never be shared across
  /// mounts. The ViewPlugin self-registers the mounting view; remounts
  /// need no imperative wiring from the host.
  extension(): Extension {
    const slot = new Compartment();
    const session = this;
    return [
      slot.of([]),
      remoteCursorsField,
      ViewPlugin.define((view) => {
        // Defer past the view construction/update cycle: the attach
        // algorithm dispatches transactions, which is illegal from a
        // plugin constructor.
        queueMicrotask(() => session.bindView(view, slot));
        return {
          update(u) {
            if (u.docChanged) session.onViewDocChanged();
            if (u.selectionSet) session.onViewSelectionSet();
          },
          destroy() {
            session.unbindView(view);
          },
        };
      }),
    ];
  }

  /// Save-funnel entry: ensure every local edit is confirmed by the
  /// authority and the authority has flushed to disk. Resolves false
  /// when the channel goes quiet for `quietMs` (or DOC_FLUSH_CAP_MS in
  /// total) or on a flush error; the caller degrades the session and
  /// falls back to the classic PUT.
  flush(quietMs: number = DOC_FLUSH_TIMEOUT_MS): Promise<boolean> {
    if (!this.ownsSaves()) return Promise.resolve(false);
    this.maybePush();
    return new Promise<boolean>((resolve) => {
      const waiter: FlushWaiter = {
        resolve,
        quietMs,
        quietTimer: setTimeout(() => this.expireFlushWaiter(waiter), quietMs),
        capTimer: setTimeout(
          () => this.expireFlushWaiter(waiter),
          DOC_FLUSH_CAP_MS,
        ),
      };
      this.flushWaiters.push(waiter);
      this.checkFlushWaiters();
    });
  }

  /// A waiter's quiet window or absolute cap ran out: resolve false so
  /// the save degrades and evaluates the guarded fallback.
  private expireFlushWaiter(w: FlushWaiter): void {
    const i = this.flushWaiters.indexOf(w);
    if (i === -1) return;
    this.flushWaiters.splice(i, 1);
    clearTimeout(w.quietTimer);
    clearTimeout(w.capTimer);
    w.resolve(false);
  }

  /// A progress frame arrived: restart every waiter's quiet window.
  /// This is what makes the funnel deadline RTT-agnostic (see
  /// DOC_FLUSH_TIMEOUT_MS).
  private noteFlushProgress(): void {
    for (const w of this.flushWaiters) {
      clearTimeout(w.quietTimer);
      w.quietTimer = setTimeout(() => this.expireFlushWaiter(w), w.quietMs);
    }
  }

  /// Resolve and clear every pending funnel waiter.
  private settleFlushWaiters(ok: boolean): void {
    for (const w of this.flushWaiters.splice(0)) {
      clearTimeout(w.quietTimer);
      clearTimeout(w.capTimer);
      w.resolve(ok);
    }
  }

  /// True while an adopted document awaits its replacement snapshot or a
  /// verdict on an unresolved batch. Before the first snapshot no collab
  /// state exists for a classic PUT to duplicate.
  isAwaitingRedialSnapshot(): boolean {
    return this.awaitingInitialSnapshot && this.haveSnapshot;
  }

  isHoldingDiscardedBatch(): boolean {
    return this.discardedVersion !== null;
  }

  private batchInDoubt(): boolean {
    return this.pushOutcomeUnresolved || (!this.haveSnapshot && this.tab.unresolvedLivePush === true);
  }

  /// Remember that the save hold during `awaitingInitialSnapshot` came from
  /// the snapshot wait rather than an actual unresolved push on the wire.
  noteHoldWithheldSave(): void {
    if (!this.pushOutcomeUnresolved && !this.tab.unresolvedLivePush) {
      this.holdWithheldSave = true;
    }
  }

  /// Release the save gate only when it was withheld for a redial snapshot
  /// hold rather than an actual unresolved push on the wire. Called on
  /// terminal transitions (`degrade`, `closed`, `destroy`) and deliberately
  /// not in `onSocketClosed`: a transient socket drop redials incrementally,
  /// where letting a classic PUT through would race catch-up.
  private releaseHoldWithheldSave(): void {
    if (this.holdWithheldSave && !this.pushOutcomeUnresolved) {
      this.holdWithheldSave = false;
      clearUnresolvedLiveSave(this.tab);
    }
  }

  /// Stop the live push pump and consider the classic autosave + CAS
  /// path once any old push is answered. The last flush token is stamped
  /// on the tab. A socket-down degrade heals through background
  /// reconnects; a socket-open degrade heals after a guarded classic save.
  degrade(): void {
    this.releaseHoldWithheldSave();
    if (this.status === "degraded" || this.status === "off") return;
    this.setStatus("degraded");
  }

  /// Silence and socket cleanup do not establish whether a push landed.
  awaitPushSettled(timeoutMs: number = DOC_FALLBACK_SETTLE_MS): Promise<PushSettlement> {
    if (!this.pushOutcomeUnresolved) return Promise.resolve("settled");
    if (!this.pushInFlight) return Promise.resolve("unresolved");
    return new Promise<PushSettlement>((resolve) => {
      const waiter = {
        resolve,
        timer: setTimeout(() => {
          this.pushSettleWaiters = this.pushSettleWaiters.filter(
            (w) => w !== waiter,
          );
          resolve("unresolved");
        }, timeoutMs),
      };
      this.pushSettleWaiters.push(waiter);
    });
  }

  /// Recheck after the wait's microtask: an ack, redial or new push can
  /// change ownership between the timer firing and the delegate resuming.
  fallbackSettlement(): PushSettlement {
    return this.pushOutcomeUnresolved || this.ownsSaves() ? "unresolved" : "settled";
  }

  /// A classic fallback save for this tab landed while the session sat
  /// degraded with the channel still up. Resync now: the fresh snapshot
  /// re-adopts the authority (the PUT divert just updated it) and the
  /// attach path promotes back to `attached`, restoring single-writer
  /// ownership instead of leaving the tab degraded-classic for the rest
  /// of its life. Socket-down degrades keep their background retry
  /// loop; permanent stops stay stopped.
  healAfterFallbackSave(): void {
    if (this.retryStopped || this.closedByUs) return;
    if (this.status !== "degraded") return;
    if (this.ws === null || this.ws.readyState !== WebSocket.OPEN) return;
    this.hardResync();
  }

  /// Re-apply the mirror onto whatever tab the layout holds now.
  ///
  /// A Hybrid Nav commit replaces every tab object with a clone taken when
  /// the draft was entered, so a status mirrored while the draft was up
  /// sits on an object the commit discarded and the tab that replaced it
  /// reads the status this session had at entry. Nothing else corrects it:
  /// `mirror` runs on a status change, a cursor frame or a snapshot, and a
  /// re-acquire only retains. A tab frozen at `attached` over a session
  /// that has stopped owning saves swallows the classic PUT, so this is a
  /// save loss and not a stale label.
  resyncMirror(): void {
    this.mirror();
  }

  /// Tear the session down. `linger` keeps the socket + shadow alive for
  /// DOC_RELEASE_LINGER_MS so an editor remount (cross-pane move) can
  /// re-acquire without a resync; an immediate release (tab close,
  /// rename rekey, file discard) detaches now, which also tells the
  /// server to flush promptly (detach sets flush_now server-side).
  release(opts?: { immediate?: boolean }): void {
    if (opts?.immediate) {
      this.destroy();
      return;
    }
    if (this.releaseTimer !== null) return;
    this.releaseTimer = setTimeout(() => this.destroy(), DOC_RELEASE_LINGER_MS);
  }

  /// Cancel a pending lingered release (the tab re-acquired).
  retain(): void {
    if (this.releaseTimer !== null) {
      clearTimeout(this.releaseTimer);
      this.releaseTimer = null;
    }
  }

  // ---- editor binding --------------------------------------------------

  private bindView(view: EditorView, slot: Compartment): void {
    if (this.releaseTimer !== null) this.retain();
    if (this.view && this.view !== view) this.unbindView(this.view);
    this.view = view;
    this.slot = slot;
    this.collabInstalled = false;
    this.attachQueued = true;
    this.seedPeerField();
    this.tryAttach();
  }

  private unbindView(view: EditorView): void {
    if (this.view !== view) return;
    if (this.batch && this.collabInstalled && this.shadowVersion > this.batch.baseVersion) {
      this.batch.remountBaseText = null;
      try {
        if (getSyncedVersion(view.state) === this.shadowVersion) {
          this.batch.remountBaseText = this.shadowText.toString();
        }
      } catch {
        // A reconfiguration can remove collab before its plugin is destroyed.
      }
    }
    // Text survives in the tab, but a remount cannot reconstruct a sent
    // batch's exact pending sequence from that text. Its authority answer must
    // prove a safe adoption or leave the editor held.
    this.view = null;
    this.slot = null;
    this.collabInstalled = false;
    this.attachQueued = false;
    this.clearCursorTimer();
  }

  /// Re-seed a freshly-mounted editor's presence field from the peer
  /// cache (a remount starts from an empty field). Stale seeds paint
  /// carets without flashing name flags.
  private seedPeerField(): void {
    if (!this.view || this.cursors.size === 0) return;
    const effects: StateEffect<unknown>[] = [clearPeersEffect.of(null)];
    for (const [id, c] of this.cursors) {
      effects.push(
        ...cursorFrameEffects(
          { id, w: c.w, anchor: c.anchor, head: c.head },
          { fresh: false },
        ),
      );
    }
    this.view.dispatch({ effects });
  }

  private onViewDocChanged(): void {
    if (this.attachQueued) {
      // The editor may still be filling from the async load; retry the
      // readiness check now that the doc changed.
      queueMicrotask(() => this.tryAttach());
      return;
    }
    if (!this.collabInstalled) return;
    queueMicrotask(() => this.maybePush());
  }

  /// Outbound presence: trailing-edge throttle on selection moves,
  /// suppressed for read-only attaches. Remote-update-caused selection
  /// remaps count too (the caret genuinely moved in doc coordinates).
  private onViewSelectionSet(): void {
    if (!this.collabInstalled || this.isReadOnlyAttach()) return;
    if (this.cursorTimer !== null) return;
    this.cursorTimer = setTimeout(() => {
      this.cursorTimer = null;
      if (!this.view || !this.collabInstalled || this.isReadOnlyAttach()) return;
      // An offset in this page's text means nothing in a document the
      // server has not yet said the socket is attached to.
      if (this.awaitingAnswer) return;
      const sel = this.view.state.selection.main;
      this.send({ type: "cursor", anchor: sel.anchor, head: sel.head });
    }, DOC_CURSOR_THROTTLE_MS);
  }

  private clearCursorTimer(): void {
    if (this.cursorTimer !== null) clearTimeout(this.cursorTimer);
    this.cursorTimer = null;
  }

  private rejudgeFirstAttach(discardViewInput = false): "adopt" | "pending" | "hold" {
    if (!discardViewInput) {
      try {
        flushTabEdits([this.tab]);
      } catch (e) {
        this.firstAttachMustHold = true;
        this.choiceReason = "commit";
        console.warn("[chan] doc first attach: editor commit failed", e);
      }
    }
    const base = this.firstAttachBase!;
    const buffer = lf(this.tab.content);
    const authority = this.shadowText.toString();
    const hold = this.firstAttachMustHold ||
      (this.firstAttachUnknownPush && buffer !== authority) ||
      (buffer !== authority && buffer !== base && authority !== base);
    if (hold) {
      const enteringHold = !this.firstAttachChoice;
      this.firstAttachChoice = true;
      this.answerTimedOut = false;
      if (!this.firstAttachMustHold) this.choiceReason = this.firstAttachUnknownPush ? "unconfirmed" : "first_attach";
      this.tab.diskConflicted = false;
      this.tab.saveError = FIRST_ATTACH_CHOICE_REASON;
      this.mirror();
      if (enteringHold) showFirstAttachConflict(this.tab);
      return "hold";
    }
    this.firstAttachUnknownPush = false;
    this.endFirstAttachChoice();
    this.stampAuthority(this.shadowVersion);
    this.stampMtime(this.shadowMtimeNs);
    this.tab.diskConflicted = false;
    if (buffer === authority || buffer === base) {
      this.firstAttachBase = authority;
      this.tab.saved = authority;
      if (!this.view || this.view.state.doc.toString() !== buffer) {
        this.tab.content = authority;
      }
      this.mirror();
      return "adopt";
    }
    this.tab.saved = authority;
    this.mirror();
    return "pending";
  }

  /// The attach algorithm, run against the shadow: on snapshot receipt
  /// and on view rebind. `pendingOverride` carries the hard-resync
  /// rebased changeset (C' = C.map(B)); when absent, pending is the
  /// content diff shadow -> view doc (degraded-window and pre-attach
  /// edits merge instead of clobbering).
  private tryAttach(pendingOverride?: ChangeSet | null, discardViewInput = false): void {
    if (!this.haveSnapshot) return;
    if (this.firstAttachChoice || this.judgment !== null) return;
    if (this.batch && this.batch.slot !== this.slot && !discardViewInput) return;
    if (this.awaitingInitialSnapshot && this.firstAttachBase !== null && !discardViewInput) return;
    if (!this.collabInstalled && this.firstAttachBase !== null) {
      const decision = this.rejudgeFirstAttach(discardViewInput);
      if (decision === "hold") return;
      if (decision === "adopt") pendingOverride = null;
    }
    if (!this.view || !this.slot) return;
    if (this.collabInstalled && pendingOverride === undefined) return;
    const view = this.view;
    const before = view.state;
    const D = view.state.doc.toString();
    if (!this.collabInstalled && D !== lf(this.tab.content) && !discardViewInput) {
      // Editor doc has not caught up to the buffer yet (mounted mid
      // load); attach on the fill's update instead of pushing a bogus
      // whole-doc delete at the authority.
      this.attachQueued = true;
      return;
    }
    this.attachQueued = false;
    const S = this.shadowText.toString();

    let pending: ChangeSet | { from: number; to: number; insert: string }[] | null =
      null;
    if (D !== S) {
      if (pendingOverride !== undefined) {
        pending =
          pendingOverride !== null && !pendingOverride.empty
            ? pendingOverride
            : null;
      } else {
        pending = presentableDiff(S, D).map((c) => ({
          from: c.fromA,
          to: c.toA,
          insert: D.slice(c.fromB, c.toB),
        }));
        if (pending.length === 0) pending = null;
      }
    }

    let mappedHistory = before.field(historyField, false);
    if (mappedHistory !== undefined && !discardViewInput) {
      try {
        const target = pending === null ? this.shadowText : ChangeSet.of(pending, this.shadowText.length).apply(this.shadowText);
        mappedHistory = before.update({ changes: textChange(D, target.toString()),
          annotations: Transaction.addToHistory.of(false) }).state.field(historyField);
      } catch (e) {
        console.warn("[chan] doc attach: history mapping failed, holding local edits", e);
        this.holdLocalText("combine");
        return;
      }
    }

    // (1) cycle the slot empty so the whole-doc replace below is not a
    // collab-tracked local update and the fresh collab instance reseeds
    // its version field.
    if (this.collabInstalled) {
      view.dispatch({ effects: this.slot.reconfigure([]) });
      this.collabInstalled = false;
    }
    // (2) whole-doc replace D -> S, out of undo history, selection
    // clamped (the applyExternal shape).
    if (D !== S) {
      const prev = view.state.selection.main;
      const lim = S.length;
      view.dispatch({
        changes: { from: 0, to: view.state.doc.length, insert: S },
        selection: {
          anchor: Math.min(prev.anchor, lim),
          head: Math.min(prev.head, lim),
        },
        annotations: Transaction.addToHistory.of(false),
      });
    }
    // (3) install collab at the confirmed version with a FRESH clientID
    // per attachment: never per-SPA (split panes on one path would
    // mis-confirm each other's updates) and never window_id (same).
    const collaboration = collab({ startVersion: this.shadowVersion, clientID: freshClientId() });
    view.dispatch({ effects: this.slot.reconfigure(collaboration) });
    this.collabInstalled = true;
    this.firstAttachBase = null;
    this.firstAttachMustHold = false;
    if (this.tab.saveError === WAITING_FOR_EDITOR_REASON) this.tab.saveError = null;
    this.tab.diskConflicted = this.shadowConflicted;
    // (4) re-dispatch pending as normal edits: they become unconfirmed
    // local updates and push through the pump.
    if (pending !== null) {
      view.dispatch({ changes: pending });
    }
    if (mappedHistory !== undefined && !discardViewInput) {
      // Only the net remote change maps history, not the temporary reset and replay.
      const mapped = mappedHistory;
      view.dispatch({ effects: this.slot.reconfigure([collaboration, historyField.init(() => mapped)]) });
    }
    this.promoteIfChannelUp();
    this.maybePush();
  }

  /// Promote to `attached` whenever the shadow is synced and the
  /// channel is genuinely up. Deliberately not keyed on the CURRENT
  /// status: a degraded session whose background retry lands a
  /// snapshot must heal even if the editor binds later (otherwise the
  /// classic PUT path and the collab pump would run side by side).
  private promoteIfChannelUp(): void {
    if (this.retryStopped || this.awaitingInitialSnapshot) return;
    if (this.ws === null || this.ws.readyState !== WebSocket.OPEN) return;
    this.setStatus("attached");
  }

  // ---- pump ------------------------------------------------------------

  private isReadOnlyAttach(): boolean {
    return this.tab.readMode || !this.tab.fsWritable;
  }

  private maybePush(): void {
    if (!this.view || !this.collabInstalled) return;
    if (this.awaitingInitialSnapshot || this.firstAttachChoice) return;
    // Single-writer discipline: a degraded tab's saves belong to the
    // classic PUT path, so the pump must not keep pushing on a
    // still-open socket (the same edit traveling both channels is the
    // duplicated-text / stale-token-409 recipe). Healing back to
    // `attached` re-opens the pump.
    if (this.status === "degraded" || this.status === "off") return;
    if (this.pushInFlight || this.staleLatch !== null) return;
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) return;
    if (this.isReadOnlyAttach()) return;
    let updates = sendableUpdates(this.view.state);
    if (updates.length === 0) return;
    if (this.batch && !this.batch.echoed) {
      if (!this.hasBatchLineage()) { this.holdLocalText(); return; }
      updates = updates.slice(0, this.batch.updates.length);
    }
    const wire = updates.map(u => ({ clientID: u.clientID, changes: u.changes.toJSON() }));
    if (!this.batch || this.batch.echoed) {
      let sent = this.shadowText;
      for (const u of updates) sent = u.changes.apply(sent);
      this.batch = { baseText: this.shadowText.toString(), baseVersion: this.shadowVersion,
        sentText: sent.toString(), updates: wire, slot: this.slot!, echoed: false };
    }
    this.pushInFlight = true;
    this.pushSocket = this.ws;
    this.pushOutcomeUnresolved = true;
    this.tab.lastLivePushText = this.batch.sentText;
    // The push names the object its base version was read from, so a
    // socket attached to another object refuses it instead of applying it.
    this.send({
      type: "push",
      version: getSyncedVersion(this.view.state),
      ...(this.shadowEpoch !== null ? { epoch: this.shadowEpoch } : {}),
      updates: wire,
    });
  }

  /// Only an authority answer settles the push. A socket loss releases
  /// the bounded wait while leaving the fallback blocked.
  private clearPushInFlight(outcome: PushSettlement): void {
    const settled = outcome === "settled" ? this.batch : null;
    this.pushInFlight = false;
    this.pushSocket = null;
    if (outcome === "settled") {
      this.batch = null;
      this.pushOutcomeUnresolved = this.discardedVersion !== null;
      this.tab.unresolvedLivePush = this.pushOutcomeUnresolved;
      this.tab.lastLivePushText = undefined;
    } else if (this.pushOutcomeUnresolved) {
      withholdUnresolvedLiveSave(this.tab);
      if (this.discardedVersion !== null) this.tab.saveError = DISCARDED_PUSH_REASON;
    }
    for (const w of this.pushSettleWaiters.splice(0)) {
      clearTimeout(w.timer);
      w.resolve(outcome);
    }
    this.attachAfterBatch(settled);
  }

  private send(frame: unknown): void {
    if (!this.ws || this.ws.readyState !== WebSocket.OPEN) return;
    try {
      this.ws.send(JSON.stringify(frame));
    } catch {
      // The close handler owns recovery.
    }
  }

  private hasBatchLineage(): boolean {
    const b = this.batch;
    if (!b || !this.view || b.slot !== this.slot || !this.collabInstalled) return false;
    if (getSyncedVersion(this.view.state) !== b.baseVersion || this.shadowVersion !== b.baseVersion) return false;
    if (this.shadowText.toString() !== b.baseText) return false;
    const pending = sendableUpdates(this.view.state);
    if (!sameUpdates(b.updates, pending.slice(0, b.updates.length).map(u => ({
      clientID: u.clientID, changes: u.changes.toJSON(),
    })))) return false;
    try {
      let doc = Text.of(b.baseText.split("\n"));
      for (const u of pending) doc = u.changes.apply(doc);
      return doc.eq(this.view.state.doc);
    } catch { return false; }
  }

  private holdLocalText(reason: DocChoiceReason = "unconfirmed"): void {
    this.choiceReason = reason;
    if (this.view) this.tab.content = this.view.state.doc.toString();
    if (this.collabInstalled && this.view && this.slot) {
      this.view.dispatch({ effects: this.slot.reconfigure([]) });
      this.collabInstalled = false;
    }
    this.firstAttachBase ??= this.shadowText.toString();
    this.firstAttachMustHold = true;
    this.tab.unresolvedLiveSave = true;
    this.rejudgeFirstAttach();
  }

  /// A new mount has text but no pending log. Rebase only its remaining edits
  /// over the confirmed shadow so settlement cannot erase intervening peer text.
  private attachAfterBatch(batch: SentBatch | null): void {
    if (!batch || !this.view || this.collabInstalled || this.firstAttachChoice || batch.slot === this.slot) return;
    if (batch.remountBaseText === null) { this.holdLocalText("combine"); return; }
    const base = batch.remountBaseText ?? (batch.echoed ? batch.sentText : batch.baseText);
    try {
      this.tryAttach(textChange(base, this.view.state.doc.toString()).map(textChange(base, this.shadowText.toString())));
    } catch (e) {
      console.warn("[chan] doc remount: rebase failed, holding local edits", e);
      this.holdLocalText("combine");
    }
  }

  private judgeFrame(f: ServerFrame): boolean {
    if (f.type === "snapshot") { this.judgment = null; return false; }
    if (f.type === "hello" || f.type === "push-ok" || f.type === "push-stale") return true;
    if (f.type === "closed" || f.type === "error" || f.type === "removed") return false;
    const frames = this.judgment!;
    const ended = f.type === "flush" && frames.at(-1)?.type === "conflict";
    frames.push(f);
    if (!ended) return true;
    const b = this.batch!;
    const updates: WireUpdate[] = [];
    let version = b.baseVersion;
    let afterUpdates = false;
    try {
      if (!this.hasBatchLineage()) throw new Error("missing pending lineage");
      let doc = Text.of(b.baseText.split("\n"));
      for (const frame of frames) {
        if (frame.type === "updates") {
          if (afterUpdates || frame.version !== version) throw new Error("unordered catch-up");
          for (const u of frame.updates) doc = ChangeSet.fromJSON(u.changes).apply(doc);
          version += frame.updates.length;
          updates.push(...frame.updates);
        } else {
          afterUpdates = true;
          if (frame.type === "flush" && frame !== f) throw new Error("incomplete end marker");
        }
      }
      if (!sameUpdates(b.updates, updates.slice(0, b.updates.length))) throw new Error("unproved batch");
      if (updates.slice(b.updates.length).some(u => b.updates.some(sent => sent.clientID === u.clientID))) {
        throw new Error("unexpected own update beyond the sent batch");
      }
      receiveUpdates(this.view!.state, updates.map(u => ({ clientID: u.clientID, changes: ChangeSet.fromJSON(u.changes) })));
    } catch {
      this.hardResync();
      return true;
    }
    this.judgment = null;
    this.onUpdates({ type: "updates", version: b.baseVersion, updates });
    if (this.needsSnapshot) return true;
    this.clearPushInFlight("settled");
    this.awaitingInitialSnapshot = false;
    this.awaitingAnswer = false;
    this.clearAttachTimer();
    this.onChannelUp();
    for (const frame of frames) if (frame.type !== "updates") this.onFrame(frame);
    this.promoteIfChannelUp();
    this.maybePush();
    return true;
  }

  // ---- socket lifecycle --------------------------------------------------

  private dial(fresh = false): void {
    if (clientDetached()) return;
    this.clearReconnectTimer();
    this.clearAttachTimer();
    if (this.pushInFlight) this.clearPushInFlight("unresolved");
    this.staleLatch = null;
    this.closeSocket();
    this.sawFrameOnSocket = false;
    this.needsSnapshot ||= fresh;
    if (this.batch && (this.batch.echoed || this.shadowVersion > this.batch.baseVersion)) this.clearPushInFlight("settled");
    if (this.batch && !this.hasBatchLineage()) this.needsSnapshot = true;
    const version = !this.needsSnapshot && this.haveSnapshot ? this.shadowVersion : undefined;
    this.judgment = version !== undefined && this.batch ? [] : null;
    this.initialConflict = false;
    this.resumedAnswerOpen = version !== undefined;
    // A session that holds the object's id waits for the server's answer
    // on every dial: an incremental resume too, whose socket may be
    // attached to another object than the one the held version counts in.
    this.awaitingAnswer = this.shadowEpoch !== null;
    this.answerOverdue = false;
    this.awaitingInitialSnapshot =
      version === undefined || this.judgment !== null || this.awaitingAnswer;
    this.socketEpoch = undefined;
    let ws: WebSocket;
    try {
      ws = createSocket(docWsUrl(this.path, version, this.shadowEpoch));
    } catch {
      this.onSocketClosed();
      return;
    }
    this.ws = ws;
    this.attachTimer = setTimeout(() => {
      // No frame within the window: count the dial as failed. Flag the
      // close as self-inflicted first so the capability probe in
      // onSocketClosed does not read a slow dial (high RTT, stalled
      // proxy hop) as a server without doc sync.
      if (this.ws === ws && !this.sawFrameOnSocket) {
        this.attachDialTimedOut = true;
        this.closeSocket();
        this.onSocketClosed();
      }
    }, DOC_ATTACH_TIMEOUT_MS);
    ws.onopen = () => {
      if (this.ws !== ws) return;
      // Overwrite's "reconnect first" ends when the socket is up: at open,
      // or at the answer for a session that holds the object's id.
      if (!this.awaitingAnswer) this.endOverwriteOffline();
      // An editor with collab installed is attached on open, including on
      // a fresh redial (so single-writer ownership holds while awaiting the
      // snapshot). `maybePush()` still holds every push until a fresh dial's
      // initial snapshot has been adopted (`awaitingInitialSnapshot`).
      // Not so for a session that holds the object's id: its socket is up
      // when the server has answered the attach (`awaitingAnswer`).
      if (this.collabInstalled && !this.pushOutcomeUnresolved && !this.awaitingAnswer) {
        this.onChannelUp();
        this.setStatus("attached");
        this.maybePush();
      }
    };
    ws.onmessage = (m) => {
      if (this.ws !== ws) return;
      let frame: ServerFrame;
      try {
        frame = JSON.parse(m.data as string) as ServerFrame;
      } catch {
        return;
      }
      if (!this.sawFrameOnSocket) {
        this.sawFrameOnSocket = true;
        serverSupportsDocSync = true;
        this.clearAttachTimer();
        if (!this.batchInDoubt() && !this.awaitingAnswer) this.onChannelUp();
        if (frame.type === "hello" && (version === undefined || this.status !== "attached")) {
          this.attachTimer = setTimeout(() => {
            if (this.ws !== ws) return;
            console.warn("[chan] doc session: no snapshot after the hello, degrading", this.path);
            const doubtful = this.batchInDoubt();
            // A resume that named the object is answered on this socket
            // however late, and that answer promotes the session and pushes.
            // Left open beside a classic save, the socket would send the
            // edit the save is writing. It is a dead channel: it is closed,
            // the session dials for a snapshot, and the classic save stays
            // held as it does while any socket is down.
            const deadResume = this.awaitingAnswer && version !== undefined;
            if (doubtful) this.answerTimedOut = true;
            if (doubtful || deadResume) {
              this.needsSnapshot = true;
              this.closeSocket();
            } else {
              // A dial that asked for a snapshot keeps its socket, which
              // stops holding the classic save for an answer here. The
              // answer is still awaited: pushes and promotion go on
              // waiting for it.
              this.answerOverdue = true;
            }
            this.degrade();
            if (doubtful || deadResume) this.onSocketClosed();
            if (doubtful) this.tab.saveError = DOC_SAVE_SENTENCES.timedOut;
            this.mirror();
          }, DOC_SNAPSHOT_TIMEOUT_MS);
        }
      }
      this.onFrame(frame);
    };
    ws.onclose = () => { if (this.ws === ws) this.onSocketClosed(); };
    ws.onerror = () => {
      // onclose follows; nothing to do here.
    };
    this.mirror();
  }

  private onChannelUp(): void {
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    this.reconnectAttempts = 0;
    this.droppedAt = 0;
  }

  /// An Overwrite asked for while the socket was not up left "reconnect
  /// first" on an open choice. The socket is up: the choice can be taken.
  private endOverwriteOffline(): void {
    if (this.firstAttachChoice && this.tab.saveError === FIRST_ATTACH_RECONNECT_REASON) {
      this.tab.saveError = FIRST_ATTACH_CHOICE_REASON;
    }
  }

  /// The server answered the attach a session holding the object's id was
  /// waiting on, with a frame that continues its shadow: the socket counts
  /// as up from here. A snapshot answer runs the same steps in `onSnapshot`.
  private onAttachAnswered(): void {
    this.awaitingAnswer = false;
    this.awaitingInitialSnapshot = false;
    this.clearAttachTimer();
    this.onChannelUp();
    this.endOverwriteOffline();
    // A first-attach judgment held with the pushes while the answer was
    // awaited runs now.
    if (this.firstAttachBase !== null && !this.collabInstalled) this.tryAttach();
    this.promoteIfChannelUp();
    this.maybePush();
    this.checkFlushWaiters();
  }

  /// The conflict-and-flush pair alone answered a resume that named an
  /// object. A server that names its object answers such a resume with a
  /// versioned frame first, so this one names none: the socket names none
  /// from here, the session holds no id, and neither does the tab where
  /// its pair is the shadow's. With a choice open the tab's pair stays
  /// that of its saved text, whole, until the choice stamps it.
  private onAnswerNamedNoObject(): void {
    this.socketEpoch = null;
    this.shadowEpoch = null;
    if (!this.firstAttachChoice && this.tab.authorityVersion != null) {
      this.stampAuthority(this.shadowVersion);
    }
  }

  /// One socket is attached to one server session object, so every
  /// versioned frame on it names the object its first one named, or none
  /// where that one named none. A resume's first versioned frame continues
  /// the shadow, so it must not name another object than the one the
  /// shadow was read from. A snapshot replaces the shadow and is compared
  /// in `onSnapshot`. False is a protocol error: the caller resyncs from a
  /// snapshot. Passing this check moves nothing the session holds: the
  /// shadow's id follows the socket's where a frame is applied to the
  /// shadow, in `onUpdates` and `onSnapshot`, so a frame that is then
  /// rejected, ignored or held for a batch's judgment leaves it alone.
  private acceptsFrameEpoch(f: ServerFrame): boolean {
    if (f.type !== "snapshot" && f.type !== "updates" &&
        f.type !== "push-ok" && f.type !== "push-stale") return true;
    const epoch = typeof f.epoch === "string" ? f.epoch : null;
    if (this.socketEpoch !== undefined) return epoch === this.socketEpoch;
    this.socketEpoch = epoch;
    if (f.type === "snapshot") return true;
    return versionLineage(this.shadowEpoch, epoch) !== "other";
  }

  private onSocketClosed(): void {
    this.closeSocket();
    const dialTimedOut = this.attachDialTimedOut;
    this.attachDialTimedOut = false;
    this.ws = null;
    this.clearPushInFlight("unresolved");
    this.staleLatch = null;
    if (this.closedByUs || this.retryStopped) return;
    // Capability probe: the first doc-ws connect the SERVER closes
    // before any frame means an old server; latch module-wide and go
    // quiet. A close this client inflicted on itself (the attach
    // timeout above) proves nothing about capability and must retry
    // instead of latching doc sync off for the whole page load.
    if (serverSupportsDocSync === null && !this.sawFrameOnSocket && !dialTimedOut) {
      serverSupportsDocSync = false;
    }
    if (serverSupportsDocSync === false) {
      this.setStatus("off");
      this.retryStopped = true;
      return;
    }
    if (this.droppedAt === 0) this.droppedAt = Date.now();
    this.reconnectAttempts += 1;
    const inGrace =
      this.reconnectAttempts <= DOC_RECONNECT_GRACE_ATTEMPTS &&
      Date.now() - this.droppedAt < DOC_RECONNECT_GRACE_MS;
    if (this.status === "attached" || this.status === "reconnecting") {
      this.setStatus(inGrace ? "reconnecting" : "degraded");
    } else if (this.status === "connecting" && !inGrace) {
      this.setStatus("degraded");
    }
    this.checkFlushWaiters();
    const delay = this.backoffMs;
    this.backoffMs = Math.min(this.backoffMs * 2, WS_RECONNECT_BACKOFF_MAX_MS);
    this.reconnectTimer = setTimeout(() => this.dial(), delay);
    this.mirror();
  }

  /// Live-channel desync recovery: drop the socket and redial WITHOUT a
  /// version so the snapshot can establish a safe adoption or retain the
  /// local editor behind the existing choice.
  private hardResync(): void {
    if (this.status === "attached") this.setStatus("reconnecting");
    this.closeSocket();
    this.dial(true);
  }

  private closeSocket(): void {
    this.clearAttachTimer();
    this.clearCursorTimer();
    this.judgment = null;
    const w = this.ws;
    this.ws = null;
    if (!w) return;
    // Defuse before close so a queued onclose can't fire after a newer
    // socket already took over (the openWatch reconnect race).
    w.onopen = null;
    w.onclose = null;
    w.onerror = null;
    w.onmessage = null;
    try {
      w.close();
    } catch {
      // Already closed; that is what we wanted.
    }
  }

  // ---- frames ------------------------------------------------------------

  private onFrame(f: ServerFrame): void {
    if (!this.acceptsFrameEpoch(f)) {
      console.warn("[chan] doc frame names another session object, resyncing", this.path);
      this.hardResync();
      return;
    }
    if (this.judgment !== null && this.judgeFrame(f)) return;
    if (f.type === "conflict" && this.resumedAnswerOpen) this.initialConflict = true;
    // A resume's answer ends with conflict then flush. It is also the
    // whole answer of a server that names no object to a session that
    // holds an id from before, which then waits on nothing else and holds
    // no id from there.
    if (f.type === "flush" && this.resumedAnswerOpen && this.initialConflict &&
        (!this.awaitingInitialSnapshot || this.awaitingAnswer)) {
      this.initialConflict = false;
      this.resumedAnswerOpen = false;
      this.answerTimedOut = false;
      if (this.awaitingAnswer) {
        if (this.socketEpoch === undefined) this.onAnswerNamedNoObject();
        this.onAttachAnswered();
      } else {
        this.clearAttachTimer();
        this.onChannelUp();
        this.promoteIfChannelUp();
      }
    }
    // Sync-progress frames restart the save funnel's quiet window;
    // presence traffic (cursor frames) deliberately does not, so a
    // session that only relays peer cursors cannot pin a save open past
    // the quiet window.
    if (
      f.type === "snapshot" ||
      f.type === "updates" ||
      f.type === "push-ok" ||
      f.type === "push-stale" ||
      f.type === "flush"
    ) {
      this.noteFlushProgress();
    }
    switch (f.type) {
      case "snapshot":
        this.onSnapshot(f);
        return;
      case "updates":
        // The first one a resume gets while it waits is the server's
        // answer to the attach: it carries what the session missed, or
        // nothing, and names the object that sent it.
        if (this.onUpdates(f) && this.awaitingAnswer && this.resumedAnswerOpen) {
          this.onAttachAnswered();
        }
        return;
      case "push-ok":
        if (this.ws === null || this.pushSocket !== this.ws) return;
        this.stampAuthority(f.version);
        this.clearPushInFlight("settled");
        this.maybePush();
        this.checkFlushWaiters();
        return;
      case "push-stale":
        if (this.ws === null || this.pushSocket !== this.ws) return;
        this.clearPushInFlight("settled");
        this.staleLatch = this.shadowVersion < f.version ? f.version : null;
        this.maybePush();
        return;
      case "cursor":
        this.cursors.set(f.id, {
          w: f.w,
          anchor: f.anchor,
          head: f.head,
          version: f.version,
        });
        if (this.view) {
          const fx = cursorFrameEffects({
            id: f.id,
            w: f.w,
            anchor: f.anchor,
            head: f.head,
          });
          if (fx.length > 0) this.view.dispatch({ effects: fx });
        }
        this.mirror();
        return;
      case "cursor-gone":
        this.cursors.delete(f.id);
        if (this.view) {
          this.view.dispatch({ effects: removePeerEffect.of({ id: f.id }) });
        }
        this.mirror();
        return;
      case "flush":
        this.onFlush(f);
        return;
      case "conflict":
        // The authority holds retained disk divergence (or just
        // resolved it). Mirror onto the tab; the conflict banner and
        // the resolve flow key on this flag.
        this.shadowConflicted = f.active;
        if (!this.firstAttachChoice && this.firstAttachBase === null) {
          this.tab.diskConflicted = f.active;
        }
        return;
      case "removed":
        // The backing file vanished on disk. Route into the missing-file
        // machinery; the acquire/release effect releases this session on
        // the fileMissing flip and the classic recovery UX takes over.
        this.endFirstAttachChoice();
        this.tab.savedMtimeNs = null;
        this.tab.savedMtime = null;
        this.stampAuthority(null);
        markTabFileMissing(this.tabId);
        return;
      case "error": {
        console.warn("[chan] doc session error", this.path, f.reason, f.message);
        const permanent = f.reason !== undefined && PERMANENT_ERROR_REASONS.has(f.reason);
        // An answer to the push in flight on this socket: the server
        // applied none of it, so the batch is refused, not unanswered.
        const refused = this.pushInFlight && this.ws !== null && this.pushSocket === this.ws &&
          f.reason !== undefined && PUSH_REFUSAL_REASONS.has(f.reason);
        if (permanent) {
          this.endFirstAttachChoice();
          this.retryStopped = true;
          this.degrade();
        } else if (refused) {
          // What this session sent does not fit the object it reached.
          // It takes that object's text before it sends again, and drops
          // the socket the server is closing so nothing more goes out on
          // it.
          this.needsSnapshot = true;
          this.closeSocket();
        }
        if (refused) this.clearPushInFlight("settled");
        // An answer leaves nothing unconfirmed: a save held while the push
        // was out holds nothing now. Its edits are unsent text, which the
        // tab reads as unsaved by its content. A discarded batch that can
        // still land keeps its hold.
        if (refused && !this.pushOutcomeUnresolved) {
          this.holdWithheldSave = false;
          clearUnresolvedLiveSave(this.tab);
        }
        if (permanent) this.mirror();
        else if (refused) this.onSocketClosed();
        // The server closes the socket after an error frame; transient
        // reasons recover through the reconnect + snapshot path.
        return;
      }
      case "closed":
        this.answerTimedOut = false;
        // Registry-initiated teardown (storage reset, shutdown): stop
        // for good, classic behaviors resume.
        if (this.discardedVersion !== null) {
          this.discardedVersion = null;
          if (this.tab.saveError === DISCARDED_PUSH_REASON) this.tab.saveError = null;
          if (!this.batch && !this.pushInFlight) {
            this.pushOutcomeUnresolved = false;
            clearUnresolvedLiveSave(this.tab);
          }
        }
        this.releaseHoldWithheldSave();
        this.endFirstAttachChoice();
        this.retryStopped = true;
        this.setStatus("off");
        this.clearPushInFlight("unresolved");
        this.closeSocket();
        return;
    }
  }

  private onSnapshot(f: Extract<ServerFrame, { type: "snapshot" }>): void {
    if (!Number.isSafeInteger(f.version) || f.version < 0 || typeof f.doc !== "string" || !Array.isArray(f.cursors)) {
      this.needsSnapshot = true;
      this.onSocketClosed();
      return;
    }
    const sameSocket = this.ws !== null && this.snapshotSocket === this.ws;
    const pushOwnedByThisSocket = this.ws !== null && this.pushSocket === this.ws;
    const epoch = typeof f.epoch === "string" ? f.epoch : null;
    // Whether this snapshot comes from another server session object than
    // the versions it is about to be compared with: the shadow's on a
    // redial, the tab's on a session's first snapshot. Every number kept
    // from that other object is void here. An unanswered batch is judged
    // by text alone, and no wait on a version is kept or started.
    const otherObject =
      versionLineage(this.haveSnapshot ? this.shadowEpoch : this.tab.authorityEpoch, epoch) === "other";
    if (f.doc.indexOf("\r") !== -1) {
      // CodeMirror normalizes CR/CRLF on input, so client-side UTF-16
      // offsets would desync from the authority's exact text. Degrade to
      // the classic path (which has always LF-converted such files on
      // first save) rather than corrupt.
      console.warn("[chan] doc session: CRLF document, degrading", this.path);
      this.endFirstAttachChoice();
      this.retryStopped = true;
      this.closeSocket();
      this.degrade();
      return;
    }
    if (!this.haveSnapshot) {
      // No session field has overwritten the classic saved base yet. A
      // throwing editor commit cannot turn into a blind pending push.
      try {
        flushTabEdits([this.tab]);
      } catch (e) {
        this.firstAttachMustHold = true;
        this.choiceReason = "commit";
        console.warn("[chan] doc first attach: editor commit failed", e);
      }
      this.firstAttachBase = lf(this.tab.saved);
      if (this.tab.unresolvedLivePush) {
        const sent = this.tab.lastLivePushText;
        const priorVersion = this.tab.authorityVersion;
        if (otherObject) {
          // The old object's packet cannot land in this one, so the text
          // decides below. Without the sent text there is nothing to judge
          // by: hold, and wait on no version.
          if (sent === undefined) {
            this.firstAttachMustHold = true;
            if (this.choiceReason !== "commit") this.choiceReason = "unconfirmed";
          }
        } else if (priorVersion == null || sent === undefined || f.version === priorVersion) {
          this.firstAttachMustHold = true;
          if (this.choiceReason !== "commit") this.choiceReason = "unconfirmed";
          this.discardedVersion = priorVersion ?? f.version;
        }
        if (sent !== undefined && f.doc === sent) this.firstAttachBase = sent;
        else if (f.doc !== this.firstAttachBase) this.firstAttachUnknownPush = true;
        this.tab.unresolvedLivePush = false;
        this.tab.lastLivePushText = undefined;
      }
    }
    const batch = this.batch;
    let keepState = false;
    let hold = this.firstAttachChoice;
    let holdReason: DocChoiceReason = hold ? this.choiceReason : "unconfirmed";
    try { flushTabEdits([this.tab]); } catch { hold = true; holdReason = "commit"; }
    const local = this.view?.state.doc.toString() ?? lf(this.tab.content);
    // With one authority, a changed base version or text rules out the old batch.
    // Another session object rules it out whatever its version and text:
    // the sent text there means the batch landed, its base text means it
    // did not and no longer can, and anything else is not known.
    const batchBaseChanged = batch !== null &&
      (otherObject || f.version !== batch.baseVersion || f.doc !== batch.baseText);
    let pendingOverride: ChangeSet | null | undefined;
    if (batch && !batch.echoed && !sameSocket && !pushOwnedByThisSocket) {
      if (!batchBaseChanged) {
        keepState = this.hasBatchLineage();
        hold ||= !keepState;
      } else if (f.doc === local || f.doc === batch.baseText || f.doc === batch.sentText) {
        pendingOverride = textChange(f.doc, local);
      } else {
        hold = true;
      }
    } else if (this.view && this.collabInstalled) {
      keepState = !otherObject &&
        f.doc === this.shadowText.toString() && f.version === this.shadowVersion &&
        getSyncedVersion(this.view.state) === this.shadowVersion;
      if (!keepState) {
        try {
          const changes = textChange(this.shadowText.toString(), f.doc);
          const pending = sendableUpdates(this.view.state);
          let combined = ChangeSet.empty(this.shadowText.length);
          for (const u of pending) combined = combined.compose(u.changes);
          pendingOverride = combined.map(changes);
        } catch (e) {
          console.warn("[chan] doc resync: rebase failed, holding local edits", e);
          hold = true;
          holdReason = "combine";
        }
      }
    }
    this.shadowText = Text.of(f.doc.split("\n"));
    this.shadowVersion = f.version;
    this.shadowEpoch = epoch;
    this.shadowMtimeNs = f.mtime_ns ?? null;
    this.shadowConflicted = f.conflicted ?? false;
    this.noteDiskStat(f.mtime_ns, f.size);
    this.haveSnapshot = true;
    this.snapshotSocket = this.ws;
    this.awaitingInitialSnapshot = false;
    this.awaitingAnswer = false;
    this.resumedAnswerOpen = false;
    this.answerTimedOut = false;
    this.needsSnapshot = false;
    this.clearAttachTimer();
    this.onChannelUp();
    if (this.discardedVersion !== null && (otherObject || f.version !== this.discardedVersion)) {
      this.discardedVersion = null;
      if (!this.batch && !this.pushInFlight) this.pushOutcomeUnresolved = false;
    }
    if (this.discardedVersion === null && this.tab.saveError === DISCARDED_PUSH_REASON) this.tab.saveError = null;
    if (batchBaseChanged) this.batch = null;
    this.holdWithheldSave = false;
    // A snapshot cannot acknowledge a request on its own socket. A retired
    // sender may still deliver at the old version, so its unresolved batch
    // also survives an unchanged-base snapshot.
    if (!sameSocket && !pushOwnedByThisSocket) {
      this.clearPushInFlight("unresolved");
      this.pushOutcomeUnresolved = this.batch !== null || this.discardedVersion !== null;
      this.tab.unresolvedLivePush = this.pushOutcomeUnresolved;
    }
    this.staleLatch = null;
    this.serverDirty = f.dirty;
    this.cursors.clear();
    for (const c of f.cursors) {
      this.cursors.set(c.id, { w: c.w, anchor: c.anchor, head: c.head, version: c.version });
    }
    if (hold) {
      this.holdLocalText(holdReason);
    } else if (keepState) {
      this.stampAuthority(f.version);
      this.stampMtime(f.mtime_ns ?? null);
      this.tab.diskConflicted = this.shadowConflicted;
      this.writeSaved();
      this.promoteIfChannelUp();
      this.maybePush();
    } else if (this.collabInstalled) {
      this.stampAuthority(f.version);
      this.stampMtime(f.mtime_ns ?? null);
      this.tab.diskConflicted = this.shadowConflicted;
      this.writeSaved();
      this.tryAttach(pendingOverride);
    } else if (this.firstAttachBase !== null) {
      this.tryAttach();
    } else {
      this.stampAuthority(f.version);
      this.stampMtime(f.mtime_ns ?? null);
      this.tab.diskConflicted = this.shadowConflicted;
      this.writeSaved();
      this.tryAttach();
    }
    this.mirror();
    if (this.view) {
      // Replace the presence field wholesale from the snapshot roster,
      // one dispatch, stale seeds (carets paint without flashing flags).
      const effects: StateEffect<unknown>[] = [clearPeersEffect.of(null)];
      for (const c of f.cursors) {
        effects.push(...cursorFrameEffects(c, { fresh: false }));
      }
      this.view.dispatch({ effects });
    }
    if (!this.view && !this.firstAttachChoice) {
      // Shadow-only session (editor between mounts): the snapshot is
      // fully absorbed; the next bindView attaches against it.
      this.promoteIfChannelUp();
    }
    // Snapshot replies stand alone; no later flush is promised to clear a settled save.
    if (!this.serverDirty &&
        this.allLocalConfirmed() && lf(this.tab.content) === this.shadowText.toString()) {
      clearUnresolvedLiveSave(this.tab);
    }
    this.checkFlushWaiters();
  }

  /// Resolve the first-snapshot choice through this session's existing
  /// collab channel. The prompt's click is the only path that permits a
  /// pending diff over a changed authority.
  firstAttachChoicePending(): boolean {
    return this.firstAttachChoice;
  }

  /// A menu/banner disk reload adopts its HTTP answer synchronously after
  /// this hook returns. Redial in the next microtask so the new snapshot
  /// sees that answer as the tab's current buffer.
  discardFirstAttachChoice(): void {
    if (!this.firstAttachChoice) return;
    this.endFirstAttachChoice();
    queueMicrotask(() => {
      if (!this.closedByUs && registry.get(this.tabId) === this) {
        this.firstAttachBase = lf(this.tab.saved);
        this.hardResync();
      }
    });
  }

  chooseFirstAttach(action: "reload" | "overwrite"): boolean {
    if (!this.firstAttachChoice) return false;
    // Overwrite pushes over the text of the object the socket reached, so
    // it needs a socket that is up: one whose attach the server has yet to
    // answer may be another object's than the one this choice was shown
    // against.
    if (action === "overwrite" &&
        (this.ws === null || this.ws.readyState !== WebSocket.OPEN || this.awaitingAnswer)) {
      this.tab.saveError = FIRST_ATTACH_RECONNECT_REASON;
      showFirstAttachConflict(this.tab);
      return true;
    }
    const authority = this.shadowText.toString();
    if (this.batch && this.shadowVersion > this.batch.baseVersion) this.clearPushInFlight("settled");
    if (action === "overwrite" && this.discardedVersion !== null && !this.batch) {
      this.tab.saveError = FIRST_ATTACH_WAIT_REASON;
      showFirstAttachConflict(this.tab);
      return true;
    }
    if (this.batch && this.shadowVersion <= this.batch.baseVersion) {
      if (action === "overwrite" && !this.hasBatchLineage()) {
        this.tab.saveError = FIRST_ATTACH_WAIT_REASON;
        showFirstAttachConflict(this.tab);
        return true;
      }
      if (action === "reload") this.discardedVersion = this.batch.baseVersion;
    }
    if (action === "reload") {
      this.batch = null;
      this.clearPushInFlight("settled");
    }
    this.endFirstAttachChoice();
    this.firstAttachBase = authority;
    this.firstAttachMustHold = false;
    this.firstAttachUnknownPush = false;
    this.stampAuthority(this.shadowVersion);
    this.stampMtime(this.shadowMtimeNs);
    if (action === "reload") {
      this.tab.content = authority;
      // Reload discards pending editor input, including a commit hook that
      // throws. Replace the view from the authority without reading it first.
      this.tryAttach(null, true);
    } else {
      this.tryAttach();
    }
    this.writeSaved();
    if (action === "reload" && this.discardedVersion === null && !this.batch && !this.serverDirty) {
      clearUnresolvedLiveSave(this.tab);
    }
    if (this.discardedVersion !== null) {
      withholdUnresolvedLiveSave(this.tab);
      this.tab.saveError = DISCARDED_PUSH_REASON;
    }
    if (!this.view) this.promoteIfChannelUp();
    return true;
  }

  private endFirstAttachChoice(): void {
    if (!this.firstAttachChoice) return;
    this.firstAttachChoice = false;
    this.answerTimedOut = false;
    if (this.tab.saveError === FIRST_ATTACH_CHOICE_REASON ||
        this.tab.saveError === FIRST_ATTACH_RECONNECT_REASON ||
        this.tab.saveError === FIRST_ATTACH_WAIT_REASON) {
      this.tab.saveError = null;
    }
    clearFirstAttachConflict(this.tabId);
    this.mirror();
  }

  /// Apply an `updates` frame to the shadow and the editor. False when the
  /// frame was not applied and the session resynced instead.
  private onUpdates(f: Extract<ServerFrame, { type: "updates" }>): boolean {
    if (f.version !== this.shadowVersion) {
      // Frames are strict version order per socket; a gap means this
      // client is desynced. Resync loudly rather than guess.
      console.warn(
        "[chan] doc updates version gap",
        this.path,
        f.version,
        this.shadowVersion,
      );
      this.hardResync();
      return false;
    }
    let parsed: { clientID: string; changes: ChangeSet }[];
    let text = this.shadowText;
    try {
      parsed = f.updates.map((u) => ({
        clientID: u.clientID,
        changes: ChangeSet.fromJSON(u.changes),
      }));
      for (const u of parsed) text = u.changes.apply(text);
    } catch (e) {
      console.warn("[chan] doc updates failed to apply, resyncing", e);
      this.hardResync();
      return false;
    }
    if (this.batch && f.version === this.batch.baseVersion &&
        sameUpdates(this.batch.updates, f.updates.slice(0, this.batch.updates.length))) this.batch.echoed = true;
    this.shadowText = text;
    this.shadowVersion += parsed.length;
    // The shadow now continues in the object this socket is attached to,
    // so its id is the socket's: learned from a server that names its
    // object, dropped for one that names none.
    if (this.socketEpoch !== undefined) this.shadowEpoch = this.socketEpoch;
    if (parsed.length > 0 && this.firstAttachChoice && this.tab.saveError === FIRST_ATTACH_WAIT_REASON) {
      this.tab.saveError = FIRST_ATTACH_CHOICE_REASON;
    }
    if (this.discardedVersion !== null && this.shadowVersion > this.discardedVersion) {
      this.discardedVersion = null;
      if (this.tab.saveError === DISCARDED_PUSH_REASON) this.tab.saveError = null;
      if (!this.pushInFlight) {
        this.pushOutcomeUnresolved = false;
        this.tab.unresolvedLivePush = false;
      }
    }
    // A frame with no update in it is the opening frame of a resume that
    // is current: it changes nothing the server has to write.
    if (parsed.length > 0) this.serverDirty = true;
    const hadCollab = this.collabInstalled;
    if (this.firstAttachBase !== null && !this.collabInstalled) {
      this.tryAttach();
    } else if (!this.firstAttachChoice) {
      this.stampAuthority(this.shadowVersion);
      this.writeSaved();
    }
    if (this.view && hadCollab && this.collabInstalled && !this.firstAttachChoice) {
      try {
        // The ONLY writer of remote changes into the view. Own-clientID
        // echoes confirm pending updates instead of re-applying, and the
        // transaction never enters local undo (pinned by test).
        this.view.dispatch(receiveUpdates(this.view.state, parsed));
      } catch (e) {
        console.warn("[chan] receiveUpdates failed, resyncing", e);
        this.hardResync();
        return false;
      }
    }
    if (this.staleLatch !== null && this.shadowVersion >= this.staleLatch) {
      this.staleLatch = null;
      this.maybePush();
    }
    this.checkFlushWaiters();
    return true;
  }

  private onFlush(f: Extract<ServerFrame, { type: "flush" }>): void {
    if (f.error !== undefined) {
      // Repeated flush failure server-side; the session stays alive
      // (data safe in memory and on every client), so the editor stays
      // and the save line says the file lacks it. Any pending save falls
      // back through the degrade path.
      this.flushError = `the server could not write it (${f.error})`;
      this.tab.saveError = this.flushError;
      this.settleFlushWaiters(false);
      return;
    }
    if (this.flushError !== null && this.tab.saveError === this.flushError) {
      this.tab.saveError = null;
    }
    this.flushError = null;
    this.serverDirty = f.dirty;
    if (f.mtime_ns !== undefined) {
      this.shadowMtimeNs = f.mtime_ns;
      if (!this.firstAttachChoice) this.stampMtime(f.mtime_ns);
      this.noteDiskStat(f.mtime_ns, f.size);
    }
    if (!this.serverDirty && !this.pushOutcomeUnresolved && this.allLocalConfirmed() &&
        lf(this.tab.content) === this.shadowText.toString()) {
      this.holdWithheldSave = false;
      clearUnresolvedLiveSave(this.tab);
    }
    this.checkFlushWaiters();
  }

  // ---- state mirroring -----------------------------------------------------

  /// Advance `tab.saved` to the confirmed shadow. Dirty then means
  /// "unconfirmed local edits" for every existing consumer.
  private writeSaved(): void {
    this.tab.saved = this.shadowText.toString();
  }

  /// Stamp the authority version the tab's saved text has, with the id of
  /// the session object that counts it. The two are one statement, which a
  /// classic write echoes whole; a null version takes the id with it.
  private stampAuthority(version: number | null): void {
    this.tab.authorityVersion = version;
    this.tab.authorityEpoch = version === null ? null : this.shadowEpoch;
  }

  /// Stamp the authority's flush mtime as the tab's CAS token; this is
  /// what makes a later degradation CAS-correct.
  private stampMtime(mtimeNs: string | null): void {
    this.tab.savedMtimeNs = mtimeNs;
    if (mtimeNs === null) {
      this.tab.savedMtime = null;
      return;
    }
    const n = Number(mtimeNs);
    this.tab.savedMtime = Number.isFinite(n) ? n / 1e9 : null;
  }

  /// Report the file as the authority last wrote or read it on disk, for the
  /// tree's entry, whatever the tab's own first-attach choice. A conflicted
  /// authority's token and size are those of its last flush, not of the disk
  /// the conflict found, so it reports nothing.
  private noteDiskStat(mtimeNs: string | null | undefined, size: number | undefined): void {
    if (this.shadowConflicted) return;
    noteSavedStat(this.path, mtimeNs, size);
  }

  private setStatus(s: DocSyncStatus): void {
    if (this.status === s) return;
    this.status = s;
    this.mirror();
    this.checkFlushWaiters();
  }

  private mirror(): void {
    if (this.closedByUs) return;
    const saveUnconfirmedReason = this.retryStopped
      ? DOC_SAVE_SENTENCES.stopped
      : this.answerTimedOut
        ? DOC_SAVE_SENTENCES.timedOut
        : this.ws === null
          ? DOC_SAVE_SENTENCES.disconnected
          : this.serverDirty && !this.pushOutcomeUnresolved && !this.awaitingInitialSnapshot
            ? DOC_SAVE_SENTENCES.waitingForDisk
            : this.awaitingInitialSnapshot && !this.pushOutcomeUnresolved
              ? DOC_SAVE_SENTENCES.disconnected
              : DOC_SAVE_SENTENCES.checking;
    setTabDocState(this.tab, {
      state: this.status,
      peers: this.peers(),
      firstAttachChoice: this.firstAttachChoice,
      choiceReason: this.firstAttachChoice ? this.choiceReason : undefined,
      answerTimedOut: this.answerTimedOut && !this.retryStopped,
      saveUnconfirmedReason,
    });
    if (this.tab.saveError?.startsWith("Save unconfirmed:")) this.tab.saveError = saveUnconfirmedReason;
  }

  private allLocalConfirmed(): boolean {
    if (this.firstAttachChoice || this.discardedVersion !== null) return false;
    if (this.view && this.collabInstalled) {
      return !this.pushInFlight && sendableUpdates(this.view.state).length === 0;
    }
    // No bound editor: confirmed iff the buffer matches the shadow.
    return lf(this.tab.content) === this.shadowText.toString();
  }

  private checkFlushWaiters(): void {
    if (this.flushWaiters.length === 0) return;
    if (!this.ownsSaves()) {
      // Degraded/off mid-wait: resolve false so the save falls back to
      // the classic path instead of timing out.
      this.settleFlushWaiters(false);
      return;
    }
    if (this.status !== "attached" || this.awaitingInitialSnapshot) return;
    if (!this.allLocalConfirmed() || this.serverDirty) {
      this.maybePush();
      return;
    }
    this.settleFlushWaiters(true);
  }

  // ---- teardown --------------------------------------------------------

  /// Restamp peer name flags after a roster change (see
  /// `docSyncRosterChanged`).
  restampPeerNames(): void {
    if (!this.view) return;
    const fx = rosterRestampEffects(this.view.state);
    if (fx.length > 0) this.view.dispatch({ effects: fx });
  }

  private destroy(): void {
    this.closedByUs = true;
    this.awaitingInitialSnapshot = false;
    this.awaitingAnswer = false;
    this.releaseHoldWithheldSave();
    this.disposeWake?.();
    this.disposeWake = null;
    this.disposeTransportReplaced?.();
    this.disposeTransportReplaced = null;
    this.endFirstAttachChoice();
    if (this.releaseTimer !== null) clearTimeout(this.releaseTimer);
    this.releaseTimer = null;
    this.clearReconnectTimer();
    this.clearAttachTimer();
    this.clearCursorTimer();
    this.settleFlushWaiters(false);
    this.clearPushInFlight("unresolved");
    this.closeSocket();
    this.view = null;
    this.slot = null;
    this.collabInstalled = false;
    this.cursors.clear();
    registry.delete(this.tabId);
    if (this.pushOutcomeUnresolved) this.tab.saveError = DOC_SAVE_SENTENCES.stopped;
    setTabDocState(this.tab, null);
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) clearTimeout(this.reconnectTimer);
    this.reconnectTimer = null;
  }

  private clearAttachTimer(): void {
    if (this.attachTimer !== null) clearTimeout(this.attachTimer);
    this.attachTimer = null;
  }
}

// ---- registry --------------------------------------------------------------

/// Acquire (or re-acquire within the release linger) the doc session for
/// `tab`. Returns null when doc sync is off, unsupported, or the content
/// is over the size gate; the caller then simply has no session and the
/// classic paths run.
export function acquireDocSession(tab: FileTab): DocSession | null {
  if (!docSyncEnabled()) return null;
  const existing = registry.get(tab.id);
  if (existing?.path === tab.path) {
    existing.retain();
    return existing;
  }
  // A classic PUT that started before this acquisition must finish under
  // classic preconditions before the server creates a session for the tab.
  if (isClassicSaveRunning(tab.id)) return null;
  // Size gate read untracked on purpose: eligibility must not re-run
  // the acquire effect per keystroke. Growth past the server's byte
  // limit mid-session is rejected loudly by the authority instead.
  if (tab.content.length > DOC_MAX_LEN) return null;
  if (existing) {
    existing.release({ immediate: true });
  }
  const session = new DocSession(tab);
  registry.set(tab.id, session);
  return session;
}

/// Release the session for `tabId`. Lingers by default (editor remount);
/// immediate for tab close, rename rekey, and file discard.
export function releaseDocSession(
  tabId: string,
  opts?: { immediate?: boolean },
): void {
  registry.get(tabId)?.release(opts);
}

export function docSessionFor(tabId: string): DocSession | undefined {
  return registry.get(tabId);
}

/// Roster hook: after a `session_roster` snapshot applies, re-resolve
/// every bound editor's peer name flags (a rename swaps flag text
/// without flashing it). Called by the /ws frame router.
export function docSyncRosterChanged(): void {
  for (const s of registry.values()) s.restampPeerNames();
}

/// Test seam: drop every session and reset the module-wide capability
/// latch. Never called in production.
export function resetDocSyncForTests(): void {
  for (const s of [...registry.values()]) s.release({ immediate: true });
  registry.clear();
  serverSupportsDocSync = null;
}

// ---- tabs.svelte.ts hooks ---------------------------------------------------
// Registered at module load (FileEditorTab imports this module with the
// app); the classic save path runs unhooked until then, which is correct
// because no session can exist before this module loads.

registerLiveSessionKind({
  async save(t: FileTab) {
    const session = registry.get(t.id);
    if (!session || !session.ownsSaves()) return "classic";
    if (session.firstAttachChoicePending()) {
      t.saveError = FIRST_ATTACH_CHOICE_REASON;
      showFirstAttachConflict(t);
      return "refused";
    }
    if (session.waitingForEditorAttach()) {
      t.saveError = WAITING_FOR_EDITOR_REASON;
      return "refused";
    }
    if (await session.flush()) return "saved";
    if (session.ownsSaves() && session.isHoldingDiscardedBatch()) {
      const live = liveFileTabById(t.id) ?? t;
      withholdUnresolvedLiveSave(live);
      live.saveError = DISCARDED_PUSH_REASON;
      return "refused";
    }
    if (session.ownsSaves() && session.isAwaitingRedialSnapshot()) {
      session.noteHoldWithheldSave();
      return "unresolved";
    }
    session.degrade();
    // Degrade stops new pushes. Only an answer to the pending push
    // permits a classic PUT; silence leaves the buffer unsaved.
    await session.awaitPushSettled();
    return session.fallbackSettlement() === "settled" ? "degraded" : "unresolved";
  },
  release(tabId: string, immediate: boolean) {
    releaseDocSession(tabId, { immediate });
  },
  savePaused(tabId: string) {
    return registry.get(tabId)?.isOutagePaused() ?? false;
  },
  unflushed(tabId: string) {
    return registry.get(tabId)?.hasUnflushedState() ?? false;
  },
  fallbackSaved(tabId: string) {
    registry.get(tabId)?.healAfterFallbackSave();
  },
  // A document session holds nothing of the buffer outside the editor,
  // whose text the resolution's answer replaces.
  tookDisk(tabId: string) {
    registry.get(tabId)?.discardFirstAttachChoice();
  },
  firstAttachChoice(tabId: string, action: "reload" | "overwrite") {
    return registry.get(tabId)?.chooseFirstAttach(action) ?? false;
  },
});

// Hybrid Nav settles by swapping the whole tree, which replaces the tab
// object every live session mirrors onto. Re-apply each mirror against the
// tree that won, whether that was the draft (commit) or the live one
// (cancel, where this is a no-op).
registerPaneModeSettledSink(() => {
  for (const session of registry.values()) session.resyncMirror();
});
