import { clientDetached } from "../api/clientSession";
import { onMobileTransportReplaced } from "../api/mobileRecovery";
import { setWindowDiscardedReader } from "../api/windowDiscard";
import { installResumeWakeListeners } from "../wakeGap";
/// Live document sessions: the client half of chan-server's per-document
/// authority (`/api/doc/ws`). While a file tab is ATTACHED, the server owns
/// the document and disk; local edits ride `@codemirror/collab` update logs
/// (push at matching version, rebase on stale), remote edits arrive as
/// `updates` frames, and saves become flush confirmations instead of PUTs.
/// The session keeps the tab's saves in every state until it stops for
/// good: a save it cannot complete is held with its reason on the save
/// line, never sent by the classic path, and the session's own redial is
/// what completes it. Only a session that has stopped for good, or was
/// released, leaves the tab to the classic autosave + CAS path with the
/// last flush token.
///
/// One DocSession per TAB (not per path): two panes on the same file are two
/// attaches with independent clientIDs, exactly like two windows. The
/// session outlives editor remounts (mode toggle, cross-pane move) via a
/// short release linger; the confirmed shadow below is what a remounting
/// editor re-attaches against.
///
/// The CONFIRMED SHADOW `{doc, version}` is the client's copy of the
/// authority state, advanced by validated updates (own echoes included)
/// and mirrored to `tab.saved` only where an editor carries the tab's text
/// through collab at it. Anywhere else (no editor, one remounted or still
/// filling, a choice that holds the text) the tab names a base its text is
/// proved to descend from, never a text it did not take: one gate writes
/// what the tab names ("the base the tab names" below). That single choice
/// makes "dirty" mean "unconfirmed local edits", so every existing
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
/// attach, not when the socket opens. A server that sends no id is of the
/// previous release: a version it counts and one an id names are two
/// objects', so a resume across a release is answered by a snapshot judged
/// as another object's, and between two such servers the session compares
/// and dials as it does against the previous release.
///
/// Import cycle note: tabs.svelte.ts consumes this module only through the
/// registered hooks at the bottom (save delegate + release hook), so the
/// import edge points one way (docSync -> tabs) and the classic save path
/// works even if this module never loads.

import {
  Annotation,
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
  getClientID,
  getSyncedVersion,
  receiveUpdates,
  sendableUpdates,
} from "@codemirror/collab";
import { diff } from "@codemirror/merge";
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
import { sessionWindowId, type ConflictDisk } from "../api/client";
import { externalValue } from "../editor/base";
import { isDraftPath } from "./workspace.svelte";
import { isEditableText, isExcalidraw } from "./fileTypes";
import { linesHeld } from "./linesHeld";
import { readStorageFlag } from "./storage";
import { windowCaps } from "./windowCaps";
import {
  liveFileTabById,
  checkFileAfterRefusedAttach,
  draftHoldsClosedFileTab,
  conflictDialog,
  dismissConflict,
  DOC_SAVE_SENTENCES,
  isClassicSaveRunning,
  flushTabEdits,
  endCreateOnly,
  endUnsavedMark,
  clearFirstAttachConflict,
  isAtOrUnder,
  leavesByOwnMove,
  markTabFileMissing,
  noteSavedStat,
  registerLiveSessionKind,
  setTabDocState,
  showFirstAttachConflict,
  tabSendsNothing,
  withholdLiveSave,
  withholdUnresolvedLiveSave,
  type DocSyncStatus,
  type DocChoiceReason,
  type FileTab,
  type PushSettlement,
  type ResolutionTook,
  type ResolvedText,
  noteLocalEdit,
  tabsForPath,
} from "./tabs.svelte";
import { uiConfirm } from "./confirm.svelte";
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
/// Marks a change of the editor's document the session makes itself (its
/// replace and replay at an attach): no edit of the person's.
const sessionChange = Annotation.define<boolean>();

const DOCSYNC_FLAG_KEY = "chan.docsync";
const DOCSYNC_DEFAULT_ON = true;

/// Keep the socket + shadow alive briefly after the owning editor
/// releases. A cross-pane tab move is a full component remount
/// (Pane.svelte keeps tabs keyed by id, but a move destroys and
/// recreates FileEditorTab); the linger carries the session across
/// the swap so the move costs no resync.
export const DOC_RELEASE_LINGER_MS = 250;

/// Reconnect grace: a socket drop is shown as `reconnecting` for at most
/// this many attempts / this long, after which the session shows as
/// `degraded`. The status is what a person reads; the session keeps the
/// tab's saves in both. Retries continue in the background at capped
/// backoff; a later successful reattach returns to `attached`.
const DOC_RECONNECT_GRACE_ATTEMPTS = 2;
const DOC_RECONNECT_GRACE_MS = 3000;

/// A dial that produces no frame within this window counts as a failed
/// attempt and is dialed again. Without it a hung upgrade would pin the
/// tab in `connecting` on one socket indefinitely.
export const DOC_ATTACH_TIMEOUT_MS = 5000;

/// A socket that awaits the answer to its attach has this long after the
/// hello. Past it the channel counts as dead: the session closes the
/// socket and dials again. Thirty seconds carries about 2 MiB at
/// 0.56 Mbit/s; a snapshot that takes longer on a slower link is never
/// taken, and the tab's saves stay held.
export const DOC_SNAPSHOT_TIMEOUT_MS = 30_000;

/// Quiet window of a save's wait on the session: this long with no frame
/// at all from the server ends the wait. Any frame restarts the window,
/// so the deadline is RTT-agnostic: a slow-but-live channel whose frames
/// keep flowing is waited on, while the window still covers the
/// authority's ~800ms flush debounce with margin. A socket the server
/// had answered, that owes the session a frame and stays silent for the
/// window, is a dead channel and is closed and dialed again.
export const DOC_FLUSH_TIMEOUT_MS = 4000;

/// Absolute ceiling on a save's wait. A session that keeps receiving
/// frames without the flush landing (peer edit storm, a disk that takes
/// its time) ends the wait here, attached, with the save held.
export const DOC_FLUSH_CAP_MS = 30_000;

/// Outbound cursor cadence: trailing-edge throttle on selection moves.
/// The presence field's freshness fade assumes roughly this rate.
const DOC_CURSOR_THROTTLE_MS = 100;

/// Client-side mirror of the server's editable-text write limit
/// (TEXT_WRITE_LIMIT, 2 MiB). Compared against UTF-16 length as a cheap
/// lower bound; a doc that grows past the true byte limit mid-session is
/// rejected loudly by the authority and the session stops for good.
const DOC_MAX_LEN = 2 * 1024 * 1024;

const WAITING_FOR_EDITOR_REASON = DOC_SAVE_SENTENCES.waitingForEditor;
const FIRST_ATTACH_CHOICE_REASON = DOC_SAVE_SENTENCES.choosing;
const FIRST_ATTACH_RECONNECT_REASON = DOC_SAVE_SENTENCES.overwriteOffline;
const FIRST_ATTACH_WAIT_REASON = DOC_SAVE_SENTENCES.overwriteWaiting;
const FIRST_ATTACH_READ_ONLY_REASON = DOC_SAVE_SENTENCES.overwriteReadOnly;
const DISCARDED_PUSH_REASON = DOC_SAVE_SENTENCES.discardedWaiting;
/// How a write error the server reported begins on the save line.
const WRITE_ERROR_PREFIX = "the server could not write it (";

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
/// tabs still attach, they just never send). Whether the layout closed the
/// tab under Hybrid Nav's draft is asked untracked too
/// (`draftHoldsClosedFileTab`).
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
  // A closed tab's text is not sent again, whatever still shows its editor.
  if (draftHoldsClosedFileTab(tab.id)) return false;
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
/// - `other`: both known and different, or exactly one known. Two objects
///   whose numbers mean nothing to each other: an equal number is a
///   coincidence, and nothing kept from the held one may be compared, waited
///   on or resumed. Only a server of this release names its object, so a
///   version one side names and one the other does not come from servers of
///   two releases, which a restart between them always separates.
/// - `unknown`: both absent, as between a page and a server that name no
///   object. Nothing can be told, and the numbers are compared as they are
///   against that server.
///
/// Every comparison of a held version with an answered one goes through
/// here; a caller acts differently only on `other`.
export function versionLineage(
  held: string | null | undefined,
  answered: string | null | undefined,
): "same" | "other" | "unknown" {
  if (held == null && answered == null) return "unknown";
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

/// A text the server held, with the version, the id of the server session
/// object that counts it and the file's time that name it: what a classic
/// write names as its precondition. A null version names none.
type TextBase = { text: string; version: number | null; epoch: string | null; mtimeNs: string | null };

/// The base a tab's text descends from while no editor carries it. Proved
/// where the editor that unbound had taken that shadow in (its collab's
/// synced version was the shadow's), where a push's answer left it current
/// with no editor's collab carrying the text, or where a snapshot ruled out
/// a push by a text the tab's descends from. An unproved one is the last
/// base the tab named, and an editor that binds over it is asked which text
/// to keep unless it shows the server's text already.
type UnboundBase = TextBase & { proved: boolean };

type SentBatch = {
  baseText: string;
  baseVersion: number;
  /// The id of the server session object `baseVersion` counts in.
  baseEpoch: string | null;
  /// The file's time the session last heard when the batch was sent.
  baseMtimeNs: string | null;
  sentText: string;
  updates: WireUpdate[];
  // Per-mount identity without retaining a destroyed view and its DOM.
  slot: Compartment;
  echoed: boolean;
  // Confirmed peer edits already incorporated before unmount are not local edits.
  // Null means teardown could not prove that base, so the next mount must hold.
  remountBase?: TextBase | null;
};

/// The base an editor that did not send `batch` descends from: the shadow
/// the sender's editor had taken in when it unmounted, else the batch's sent
/// text once its echo came, else its base. Null where the unmount could not
/// prove which text that was.
function remountBase(batch: SentBatch): TextBase | null {
  if (batch.remountBase !== undefined) return batch.remountBase;
  return batch.echoed
    ? { text: batch.sentText, version: batch.baseVersion + batch.updates.length, epoch: batch.baseEpoch, mtimeNs: batch.baseMtimeNs }
    : batchBase(batch);
}

/// Whether a server's text `doc` is one the tab's text descends from while
/// `batch` waits for its answer: the tab's own text, the base the unmount
/// proved it took in, or, where the unmount recorded none, the batch's base
/// or the text the batch made of it.
function batchDescendsFrom(batch: SentBatch, doc: string, local: string): boolean {
  if (doc === local) return true;
  if (batch.remountBase !== undefined) return batch.remountBase !== null && doc === batch.remountBase.text;
  return doc === batch.baseText || doc === batch.sentText;
}

/// The base `batch` was sent from.
function batchBase(batch: SentBatch): TextBase {
  return { text: batch.baseText, version: batch.baseVersion, epoch: batch.baseEpoch, mtimeNs: batch.baseMtimeNs };
}

function sameUpdates(a: readonly WireUpdate[], b: readonly WireUpdate[]): boolean {
  return a.length === b.length && a.every((u, i) => u.clientID === b[i]!.clientID &&
    JSON.stringify(u.changes) === JSON.stringify(b[i]!.changes));
}

/// The change from one text to another, as small as a diff of the two can
/// make it, so history mapped through it keeps the person's own edits. It
/// cannot say which characters anyone typed, and no edit is sent from it.
function textChange(from: string, to: string): ChangeSet {
  return ChangeSet.of(diff(from, to).map(c => ({
    from: c.fromA, to: c.toA, insert: to.slice(c.fromB, c.toB),
  })), from.length);
}

/// Distinct lines a line diff tells apart, one UTF-16 code unit each: every
/// unit but the surrogates, which the diff does not cut between.
const LINE_IDS = 0x10000 - 0x800;

/// The runs of lines that differ between `a` and `b`, as line indices: the
/// hunks of a diff of the lines, each line read as one unit, or, where the
/// two texts hold more distinct lines than there are units, the one run
/// between the lines they begin with alike and the lines they end with alike.
function changedLineRuns(a: readonly string[], b: readonly string[]): { fromA: number; toA: number; fromB: number; toB: number }[] {
  const ids = new Map<string, number>();
  const units = (lines: readonly string[]): string | null => {
    let out = "";
    for (const line of lines) {
      let id = ids.get(line);
      if (id === undefined) {
        id = ids.size;
        if (id >= LINE_IDS) return null;
        ids.set(line, id);
      }
      out += String.fromCharCode(id < 0xd800 ? id : id + 0x800);
    }
    return out;
  };
  const unitsA = units(a);
  const unitsB = unitsA === null ? null : units(b);
  if (unitsA !== null && unitsB !== null) return [...diff(unitsA, unitsB)];
  let head = 0;
  while (head < a.length && head < b.length && a[head] === b[head]) head += 1;
  let tail = 0;
  while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) tail += 1;
  return [{ fromA: head, toA: a.length - tail, fromB: head, toB: b.length - tail }];
}

/// The change from one text to another as whole changed lines, the shape
/// chan-server gives a text it learned whole (`synthetic_changes`): each run
/// of changed lines is replaced by the lines that take its place, and the
/// lines both texts hold alike are kept. It is what the session sends
/// wherever it knows an edit only as two texts: Overwrite server text, the
/// tab's text attached over a server text it descends from (`tryAttach`),
/// and an editor's text no collab carried while a push waited
/// (`attachAfterBatch`, a snapshot that rules the push out in `onSnapshot`).
/// A diff of characters keeps every character the two texts share: a line
/// typed above a line that begins alike goes as that line's first
/// characters and the rest, and another window's edit to the old line,
/// mapped over that, lands in the typed line. Here a changed line is sent
/// whole and a line the two texts hold alike is not sent again.
///
/// An edit built this way is still the difference of two texts, so the
/// session maps it under another writer's update only where that update
/// touches none of the lines it replaces (`touchesTextBuiltEdit`).
///
/// A line goes with the newline after it, and a run that reaches the end of
/// the text goes with the newline before each line, as the last line has
/// none after it.
function lineChange(from: string, to: string): ChangeSet {
  const a = from.split("\n");
  const b = to.split("\n");
  const starts: number[] = [0];
  for (const line of a) starts.push(starts[starts.length - 1]! + line.length + 1);
  const specs: { from: number; to: number; insert: string }[] = [];
  for (const run of changedLineRuns(a, b)) {
    if (run.fromA === run.toA && run.fromB === run.toB) continue;
    if (run.toA < a.length) {
      specs.push({ from: starts[run.fromA]!, to: starts[run.toA]!,
        insert: b.slice(run.fromB, run.toB).map((line) => `${line}\n`).join("") });
      continue;
    }
    const added = b.slice(run.fromB);
    specs.push({ from: run.fromA > 0 ? starts[run.fromA]! - 1 : 0, to: from.length,
      insert: added.length === 0 ? "" : (run.fromA > 0 ? "\n" : "") + added.join("\n") });
  }
  return ChangeSet.of(specs, from.length);
}

/// The lines `lineChange(from, to)` takes out of `from`: each line of a run
/// it replaces whose text no line of the run's replacement holds, whole or
/// as part of a longer line (a line the tab's text only adds to is kept).
/// Blank lines are left out, since every text holds them.
function linesTakenOut(from: string, to: string): string[] {
  const a = from.split("\n");
  const b = to.split("\n");
  const out: string[] = [];
  for (const run of changedLineRuns(a, b)) {
    const replaced = a.slice(run.fromA, run.toA).filter((line) => line.trim() !== "");
    const held = linesHeld(replaced, b.slice(run.fromB, run.toB));
    for (const line of replaced) if (!held.has(line)) out.push(line);
  }
  return out;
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
      /// The disk's file time a conflict the snapshot reports holds: null over
      /// a file that is gone. A server of the previous release sends none.
      conflict_disk_mtime_ns?: string | null;
      /// That disk side's name, which tells apart two sides at one time. A
      /// server of the previous release sends none.
      conflict_disk_side?: string;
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
  | { type: "conflict"; active: boolean; disk_mtime_ns?: string | null; disk_side?: string }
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
/// not fit the document, a client id is reserved, the result is past the
/// size limit, the server holds its editors for a storage reset, a move holds
/// the session it wrote for its rename (`moving`: the session dials again,
/// and its attach meets what the move left, a file that went or the session
/// as it was), or the session let its file go and takes no push until a file
/// is back (`removed`). Such a frame on the socket that carries the push in flight
/// is that push's answer. Other reasons say nothing of a push: a frame the
/// server could not parse may have been any frame, and a closed session's
/// refusal follows a `closed` frame that already stopped this one.
const PUSH_REFUSAL_REASONS = new Set([
  "wrong-epoch",
  "bad-changeset",
  "reserved-client-id",
  "doc-too-large",
  "resetting",
  "moving",
  "removed",
]);

export type PeerCursor = {
  w: string;
  anchor: number;
  head: number;
  version: number;
};

/// How a save's wait on the session ended. Only `flushed` saved the tab,
/// and only `stopped` leaves the save to the classic path: after every
/// other outcome the session still keeps the save, holds it and says why.
///
/// - `flushed`: every local edit is confirmed and the server wrote the
///   document to disk: the tab's text is known written, by the session's
///   one test of that.
/// - `conflict`: the server holds a disk conflict and writes nothing until
///   it is resolved. Answered at once: no flush frame is coming.
/// - `write-error`: the server said it could not write the document.
/// - `busy`: frames kept arriving, and the flush had not landed by the
///   total cap. The channel is alive and the session stays attached.
/// - `syncing`: the session has no answered socket to wait on. Either the
///   quiet window passed with its socket down, dialing or not yet answered,
///   or on a socket that owes it nothing; or the session is past its
///   reconnect grace or the snapshot bound, where the wait ends at once.
///   The dial's own timers bound that socket; the save's window closes
///   nothing.
/// - `silent`: the quiet window passed with no frame at all on a socket the
///   server had answered and that owes the session a frame. The channel is
///   dead: the session closed the socket and is dialing again.
/// - `stopped`: the session stopped for good or was released while the
///   save waited.
export type FlushOutcome =
  | "flushed"
  | "conflict"
  | "write-error"
  | "busy"
  | "syncing"
  | "silent"
  | "stopped";

/// A save's wait: `quietTimer` is the restartable no-frame window,
/// `capTimer` the absolute ceiling.
type FlushWaiter = {
  resolve: (outcome: FlushOutcome) => void;
  quietMs: number;
  quietTimer: ReturnType<typeof setTimeout>;
  capTimer: ReturnType<typeof setTimeout>;
};

// ---- session ---------------------------------------------------------------

const registry = new Map<string, DocSession>();

/// The paths a resolution's request to the resolve route (a Reload's or an
/// Overwrite's) is out for, each with the number of such requests. The server
/// discards what its session at the path holds unwritten at a Reload, and
/// writes it at an Overwrite, when the request reaches it, and it can reach
/// it after a push the page sent later: text typed since the choice would be
/// taken, then discarded, and the discard would come back as another
/// writer's change, or would move the session past what the choice named and
/// have it refused. So no session at such a path pushes (`maybePush`),
/// whichever tab it is for and whenever it took its tab; what was typed goes
/// once the answer is in.
const resolutionsOut = new Map<string, number>();

/// A resolution's request for `path` is out, or its answer has been dealt
/// with. The last one in for a path lets the sessions there send again.
function resolutionOutAt(path: string, out: boolean): void {
  const n = (resolutionsOut.get(path) ?? 0) + (out ? 1 : -1);
  if (n > 0) {
    resolutionsOut.set(path, n);
    return;
  }
  resolutionsOut.delete(path);
  for (const session of [...registry.values()]) if (session.path === path) session.resolutionSettled();
}

/// The text a session's last word from the server said was written, by tab
/// id, where the session ended with that word out of date (a socket lost
/// since, and no answer come whole). The tab's unsaved mark stays at that
/// end, since the server may have met a conflict or failed a write since,
/// but over this text the mark holds no doubt the server's next word cannot
/// settle: the next session of the tab reads its saved text as written as of
/// that word, and its first snapshot asks nothing a clean tab's would not.
const writtenBeforeLoss = new Map<string, string>();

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
  /// named none); undefined until that frame. One socket is one object.
  private socketEpoch: string | null | undefined = undefined;
  private shadowMtimeNs: string | null = null;
  private shadowConflicted = false;
  /// The disk side the shadow's conflict holds, as the freshest word of it
  /// named it (a conflict frame, a snapshot, a read): its file time, null
  /// where a frame named none, which is a conflict over a file that is gone,
  /// and its name. Undefined where none named it (`diskConflictAt`).
  private conflictDisk: ConflictDisk | undefined = undefined;
  private haveSnapshot = false;
  private firstAttachChoice = false;
  /// The two texts the person said yes over when asked whether Overwrite
  /// server text may take out text another tab of this page shows: the
  /// server's as the session holds it and the editor's
  /// (`askOverwriteOverOtherTabs`). Only an Overwrite over those same two
  /// texts goes on without asking again.
  private overwriteOverOthersAllowed: { authority: string; text: string } | null = null;
  /// The base the tab named when the person chose Overwrite server text. The
  /// overwrite's edit, built from two texts, is not yet the server's: until
  /// its first echo confirms it, the tab goes on naming that base and not the
  /// server's text the choice was made over (`writeTabBase`), so an overwrite
  /// that never lands (another writer's change asks again, the session ends)
  /// leaves the tab descending from what it held, and a later snapshot or a
  /// classic save over a server text that came back to the one chosen over
  /// meets it as moved and asks.
  private overwriteHeldBase: TextBase | null = null;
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
  /// against the confirmed shadow, so the snapshot carries their edits over
  /// where its text is the shadow's and asks where it is not.
  private awaitingInitialSnapshot = false;
  /// True from a dial made while the session holds the object's id until
  /// the server has answered that attach: a snapshot adopted, or the opening
  /// `updates` frame of a resume judged. A resume's conflict-and-flush pair
  /// with no versioned frame before it answers nothing: a server that names
  /// no object sent it, and the session takes a snapshot of that other
  /// object instead. Until then the socket does not count as up: nothing
  /// promotes the session, resets the backoff or the reconnect grace, or
  /// pushes (the dial sets `awaitingInitialSnapshot` with it), an open
  /// choice does not take Overwrite, and the caret is not relayed. A session
  /// that holds no id never sets it, since a server that names no object
  /// sends a resume no frame to wait for. The snapshot bound closes a socket
  /// that is still unanswered, so no answer is awaited past it.
  private awaitingAnswer = false;
  /// The tab's saved text is held as not known written, and nothing says
  /// the server this session reaches holds it: the tab came to this
  /// session with the unsaved mark an earlier one left. Until a snapshot
  /// has been judged against it, or the person has chosen, the tab is not
  /// clean, and a session that ends before then leaves the mark.
  private savedTextInDoubt = false;
  /// Authority-side dirty flag, tracked from snapshot/updates/flush
  /// frames so `flush()` can resolve immediately when there is nothing
  /// unflushed.
  private serverDirty = false;
  /// The save error this session wrote for a flush the server could not
  /// make, or the one a marked tab came to it with. A flush that lands or a
  /// snapshot that says the server's text is written clears it, and only
  /// it: an error the classic save wrote stays until a save of that path
  /// clears it.
  private flushError: string | null = null;

  private view: EditorView | null = null;
  private slot: Compartment | null = null;
  private collabInstalled = false;
  /// The attach readiness check failed (editor doc had not caught up to
  /// the buffer yet); retry on the next view update.
  private attachQueued = false;
  /// The base the tab's text descends from while no editor carries it with
  /// collab and no push waits for an answer: the shadow an editor had taken
  /// in when it unbound, the one a push's answer left current, or a snapshot
  /// that ruled out a push by a text the tab's descends from; where nothing
  /// proved the text took the shadow in, the base the tab last named. The
  /// tab names it, nothing stamps the shadow over it (an editor carries none),
  /// and the next bind, a hold and the session's end judge from it.
  private unboundBase: UnboundBase | null = null;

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
  /// A resumed answer ends with conflict then flush. The same two frames
  /// later in the socket's life answer no resume and promote nothing.
  private initialConflict = false;
  private resumedAnswerOpen = false;
  /// The server's last word this session heard may be out of date: a socket
  /// was lost, or a dial replaced one, and no answer has come whole on a
  /// socket since (a snapshot, or a resume's closing flush). While no socket
  /// hears the server, a conflict with the disk, a write of the file or a
  /// failed write can happen there, so what the session heard before says
  /// nothing of what the server holds now. Every resume's dial sets it, so
  /// it stands from a resume's first frame to its closing flush, and across
  /// a redial when an answer is cut off with its socket. A silence the
  /// session gives up on (`answerTimedOut`) closes its socket, so it sets it
  /// too. A session's own end does not set it: that end judges from the word
  /// it has just heard.
  private lastWordOutdated = false;
  /// Whether this session has ended: stopped for good, or released.
  private ended = false;
  /// A discarded packet can still land until the authority leaves its base version.
  private discardedVersion: number | null = null;
  /// The session forgot a batch the server never took (answered stale, or
  /// refused), and has sent no other since: its edits never reached the
  /// server's document and are unsent text in the tab.
  private endForgotUnsent = false;
  /// Set while a `removed` waits for the answer to the push in flight on its
  /// socket (`awaitPushThenFileWent`): the bound on that wait.
  private removedTimer: ReturnType<typeof setTimeout> | null = null;
  /// The collab client id under which the bound editor's unconfirmed edits
  /// begin with one the session built from two texts (`tryAttach`): the
  /// difference from the server's text to the editor's, which is not the
  /// edits the person made. It stands until that edit's own echo confirms
  /// it, and while it stands another writer's update is not mapped under the
  /// edit (`holdsTextBuiltEdit`). Null where the unconfirmed edits are all
  /// the editor's own change sets.
  private textBuilt: string | null = null;
  /// The server refused an attach for good (an error frame no redial
  /// changes, which answers no push of this session's). It attached the
  /// page to no session, so none of its is known to hold, or to be about to
  /// write, text this session heard it take: where that text is not known
  /// written the end marks the tab unsaved (`settleMarkAtEnd`). A push
  /// refused for good is another matter: the session that refused it holds
  /// its text and writes it.
  private attachRefused = false;
  /// A rename is taking the tab from this session's path. The server writes
  /// what it took to the file at this path, which is not the file the tab
  /// goes with, so text not known written is not known to be in that file
  /// either: the end marks the tab unsaved (`settleMarkAtEnd`), and the
  /// session at the tab's next path judges its first snapshot from that.
  private leavingPath = false;
  /// The bound on the wait a first attach keeps for the `removed` of a server
  /// object that names no file time (`rejudgeFirstAttach`), and whether that
  /// bound has passed for the snapshot the session holds. A session that
  /// names no file time and never says `removed` holds a file all the same:
  /// past the bound its snapshot is judged as any other.
  private noFileTimer: ReturnType<typeof setTimeout> | null = null;
  private noFileWaited = false;
  /// The server said this session's file went while a move this page asked
  /// for was taking the path away (`leavesByOwnMove`): the word of that
  /// move's own rename, which chan-server says before it answers the move.
  /// The file is where the move put it and the answer takes the tab there, so
  /// nothing is marked and nothing the tab names is dropped. Nothing more is
  /// sent here either, where a push would be refused, and a move that ends
  /// with the tab still at this path has the server asked again
  /// (`ownMoveEnded`).
  private removedHeld = false;

  private cursors = new Map<number, PeerCursor>();
  private cursorTimer: ReturnType<typeof setTimeout> | null = null;

  private flushWaiters: FlushWaiter[] = [];

  constructor(tab: FileTab) {
    this.tabId = tab.id;
    this.path = tab.path;
    this.boundTab = tab;
    // The unsaved mark an earlier session left over text not known to be
    // written (a held save, a write error the server reported) stays on the
    // tab: this session's first snapshot is judged against it, and it ends
    // as any mark does, where the text is known written. The write error it
    // was held for comes with it, and ends the same way. A mark left over a
    // saved text the earlier session's last word said was written, kept only
    // because a socket was lost since, holds no doubt about that text.
    const t = this.tab;
    const written = writtenBeforeLoss.get(this.tabId);
    writtenBeforeLoss.delete(this.tabId);
    if (t.unresolvedLiveSave === true && t.unresolvedLivePush !== true && written !== lf(t.saved)) {
      this.savedTextInDoubt = true;
      if (t.saveError?.startsWith(WRITE_ERROR_PREFIX)) this.flushError = t.saveError;
    }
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
    // Never close until answered or dropped: a push in doubt, and one still in
    // flight whose outcome a snapshot settled, whose answer is on its way.
    if (this.pushInFlight || this.pushOutcomeUnresolved) return;
    this.backoffMs = WS_RECONNECT_BACKOFF_MIN_MS;
    if (this.status === "attached") this.setStatus("reconnecting");
    this.dial(false);
  }

  // ---- public surface ------------------------------------------------------

  /// True until this session stops for good: released by this page, or
  /// stopped by a reason no redial changes (a CRLF document, an attach or
  /// a document the server refuses for good, the server's `closed` frame,
  /// a server without the route). While it is true the session is the
  /// tab's one writer whatever its status and its socket's state, and no
  /// classic write of the tab's text is dispatched: the save delegate
  /// keeps every save, and this is the answer to the save-paused query. A
  /// write of the whole text beside a session that still holds the tab's
  /// edit as unconfirmed would come back to it as another writer's update
  /// and be applied a second time.
  ownsSaves(): boolean {
    return !this.closedByUs && !this.retryStopped;
  }

  /// True while the authority holds state the DISK does not:
  /// unconfirmed local edits, a push on the wire, or confirmed text
  /// awaiting the ~800ms flush debounce. The force-reload prompt keys
  /// on this: for an attached tab, `content === saved` only means
  /// "confirmed by the authority", not "safe on disk". Before a snapshot
  /// has brought the server's text, the buffer is compared with the tab's
  /// saved text, as `holdsUnsentText` does.
  hasUnflushedState(): boolean {
    if (this.firstAttachChoice) return true;
    if (this.serverDirty || this.pushOutcomeUnresolved) return true;
    if (this.view && this.collabInstalled) {
      return sendableUpdates(this.view.state).length > 0;
    }
    return lf(this.tab.content) !== (this.haveSnapshot ? this.shadowText.toString() : lf(this.tab.saved ?? ""));
  }

  /// A first snapshot can arrive between editor mounts. Until collab is
  /// installed, a dirty buffer cannot be pushed, so a save of it is
  /// refused at once with that reason. While the snapshot that judges the
  /// buffer is still awaited there is nothing to push against yet, and a
  /// save waits for it as any save does.
  waitingForEditorAttach(): boolean {
    return this.firstAttachBase !== null && !this.collabInstalled && !this.awaitingInitialSnapshot &&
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
            // The person's own edit, not a change the session brought (a
            // remote update, its own replace or replay at an attach) or the
            // tab's text applied from outside: it is what a resolution's
            // answer asks about (`noteLocalEdit`).
            if (u.transactions.some((tr) => tr.docChanged && tr.annotation(Transaction.remote) !== true &&
                tr.annotation(sessionChange) !== true && tr.annotation(externalValue) !== true)) {
              noteLocalEdit(session.tabId);
            }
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

  /// A save's wait on the session: every local edit confirmed by the
  /// authority and the authority's text written to disk, or one of the
  /// other outcomes of `FlushOutcome`. The wait never ends in a classic
  /// write while the session owns saves: the caller holds the save on
  /// every outcome but `flushed` and `stopped`.
  flush(quietMs: number = DOC_FLUSH_TIMEOUT_MS): Promise<FlushOutcome> {
    if (!this.ownsSaves()) return Promise.resolve("stopped");
    this.maybePush();
    return new Promise<FlushOutcome>((resolve) => {
      const waiter: FlushWaiter = {
        resolve,
        quietMs,
        quietTimer: setTimeout(() => this.expireFlushWaiter(waiter, false), quietMs),
        capTimer: setTimeout(
          () => this.expireFlushWaiter(waiter, true),
          DOC_FLUSH_CAP_MS,
        ),
      };
      this.flushWaiters.push(waiter);
      this.checkFlushWaiters();
    });
  }

  /// A waiter's quiet window (`capped` false) or absolute cap ran out.
  ///
  /// The cap ends a wait whose frames kept arriving: the channel is alive,
  /// so the session stays as it is. The quiet window ends a wait that got
  /// no frame at all, and only one reading of that closes anything: the
  /// socket is open, the server has answered its attach, and the server
  /// owes this session a frame (a push's answer, the broadcasts a stale
  /// answer named, or the flush of text it holds unwritten). That socket
  /// is dead, so it is closed and dialed again. A socket still dialing or
  /// unanswered is bounded by the dial's own timers, and one that is owed
  /// nothing has nothing to be silent about: a tab whose text the session
  /// cannot send yet (no editor bound, a read-only tab) waits on the page.
  private expireFlushWaiter(w: FlushWaiter, capped: boolean): void {
    const i = this.flushWaiters.indexOf(w);
    if (i === -1) return;
    this.flushWaiters.splice(i, 1);
    clearTimeout(w.quietTimer);
    clearTimeout(w.capTimer);
    if (!this.ownsSaves()) {
      w.resolve("stopped");
      return;
    }
    const answered = this.ws !== null && this.ws.readyState === WebSocket.OPEN &&
      !this.awaitingInitialSnapshot;
    if (!answered) {
      w.resolve("syncing");
      return;
    }
    if (capped) {
      w.resolve("busy");
      return;
    }
    const owed = this.pushInFlight || this.staleLatch !== null ||
      (this.serverDirty && !this.shadowConflicted);
    if (!owed) {
      w.resolve("syncing");
      return;
    }
    console.warn("[chan] doc session: no frame while a save waited, redialing", this.path);
    this.answerTimedOut = true;
    this.closeSocket();
    this.onSocketClosed();
    w.resolve("silent");
  }

  /// A frame arrived: the channel is alive, so every waiter's quiet window
  /// starts over. This is what makes a save's deadline RTT-agnostic (see
  /// DOC_FLUSH_TIMEOUT_MS). Presence frames count: a server that relays a
  /// peer's caret is not a dead channel, and the total cap still ends a
  /// wait whose flush never lands.
  private noteFlushProgress(): void {
    for (const w of this.flushWaiters) {
      clearTimeout(w.quietTimer);
      w.quietTimer = setTimeout(() => this.expireFlushWaiter(w, false), w.quietMs);
    }
  }

  /// Resolve and clear every pending waiter.
  private settleFlushWaiters(outcome: FlushOutcome): void {
    for (const w of this.flushWaiters.splice(0)) {
      clearTimeout(w.quietTimer);
      clearTimeout(w.capTimer);
      w.resolve(outcome);
    }
  }

  isHoldingDiscardedBatch(): boolean {
    return this.discardedVersion !== null;
  }

  private batchInDoubt(): boolean {
    return this.pushOutcomeUnresolved || (!this.haveSnapshot && this.tab.unresolvedLivePush === true);
  }

  /// Hold a save whose wait ended with the session still its owner. The
  /// tab reads unsaved and its save line says why, until the text is known
  /// written (`textKnownWritten`), so the dirty mark, the recovery copy and
  /// a close's question stand even where the authority has already
  /// confirmed every edit. The hold marks no push unanswered: that mark is
  /// the socket's to set when a push it carried loses its answer, and it
  /// changes how the next snapshot is judged. A wait the cap ended says
  /// what is unconfirmed: the server's write, or the sent edits.
  holdSave(outcome: Exclude<FlushOutcome, "flushed" | "stopped">): void {
    const reason = outcome === "conflict"
      ? DOC_SAVE_SENTENCES.diskConflict
      : outcome === "write-error" && this.flushError !== null
        ? this.flushError
        : this.unconfirmedReason();
    withholdLiveSave(this.tab, reason);
  }

  /// Whether the tab's text is known written, as far as this session has
  /// heard. This is the one test by which the session ends the tab's
  /// unsaved mark, at a flush, at a snapshot, at a choice and at its own
  /// end: the server's last word says the text the tab shows is written
  /// (`lastWordSaysWritten`), and that word is not out of date: no socket
  /// was lost or replaced since without an answer that came whole on
  /// another. A save is answered `flushed` only where this holds.
  private textKnownWritten(): boolean {
    return !this.lastWordOutdated && this.lastWordSaysWritten();
  }

  /// Whether the server's last word this session heard says the text the
  /// tab shows is written: nothing held unwritten, no write error, no
  /// conflict with the disk, no stale answer whose update is still on its
  /// way, and the server's text is the text the tab shows,
  /// so nothing typed since is unconfirmed; no push is in doubt, no choice is
  /// open, and the saved text did not come to this session in doubt. The
  /// text shown is the editor's where collab is installed on one, and the
  /// tab's otherwise. Before the session's first snapshot the server has
  /// said nothing of its own, so nothing is
  /// written as far as it says: the tab's saved text is what the files route
  /// or an earlier session left there, which may be text the server took and
  /// has not written.
  private lastWordSaysWritten(): boolean {
    if (!this.haveSnapshot) return false;
    // A server that names no file time for its text holds no file: a session
    // whose file went says it is clean with nothing written, in the snapshot
    // or flush an attach's answer opens with, before the `removed` it says
    // again after that answer.
    if (this.shadowMtimeNs === null) return false;
    if (this.savedTextInDoubt || this.firstAttachChoice) return false;
    if (this.pushOutcomeUnresolved || this.tab.unresolvedLivePush === true) return false;
    if (this.serverDirty || this.flushError !== null || this.shadowConflicted) return false;
    if (this.staleLatch !== null) return false;
    const shown = this.view && this.collabInstalled ? this.view.state.doc.toString() : lf(this.tab.content);
    return shown === this.shadowText.toString();
  }

  /// Whether the server object this session last heard holds no file: it
  /// says it is clean, with no conflict, and names no file time, as a
  /// chan-server session does once its file went, which says `removed` after
  /// the answer that says so.
  private holdsNoFile(): boolean {
    return this.haveSnapshot && this.shadowMtimeNs === null && !this.serverDirty && !this.shadowConflicted;
  }

  /// End the unsaved mark where the server's last word says the tab's text
  /// is written: no edit of the tab's is left unsent either.
  private endMarkWhereWritten(): void {
    if (!this.textKnownWritten()) return;
    this.endForgotUnsent = false;
    endUnsavedMark(this.tab, "written");
  }

  /// The unsaved mark where this session ends: a stop for good or a
  /// release. The end itself ends nothing. The mark ends here only where
  /// the session's last word says the tab's text is written, and it is set
  /// for a save that waits on the session: that save goes to the classic
  /// path in the same call, which has not written it yet, so where the
  /// text is not known written the tab reads unsaved until that path's
  /// save is accepted. A reason on the save line (a write error, a disk
  /// conflict) stands; `settleSaveLineAtEnd` says why for a line that
  /// named the live channel or said nothing. Where the last word said the
  /// text was written and only a socket lost since leaves it out of date,
  /// that text is recorded for the tab's next session (`writtenBeforeLoss`).
  /// A session whose attach the server refused for good marks the tab too,
  /// save held or not, where it had heard the server before and the text is
  /// not known written, and so does one a rename takes the tab from.
  private settleMarkAtEnd(): void {
    writtenBeforeLoss.delete(this.tabId);
    if (this.textKnownWritten()) {
      if (this.tab.unresolvedLiveSave === true) endUnsavedMark(this.tab, "written");
      return;
    }
    if (this.lastWordSaysWritten()) writtenBeforeLoss.set(this.tabId, this.shadowText.toString());
    if (this.flushWaiters.length > 0) {
      withholdLiveSave(this.tab, this.tab.saveError ?? DOC_SAVE_SENTENCES.stoppedUnwritten);
    } else if ((this.attachRefused || this.leavingPath) && this.haveSnapshot) {
      // With no save held, a session that ends over text the server has not
      // written leaves that write to the server. One whose attach the server
      // refused for good knows of no server session left to make it, and one
      // a rename takes the tab from leaves that write behind at a path the
      // tab is no longer on: the tab reads unsaved until a session or the
      // files route says its text is in the file it is on.
      withholdLiveSave(this.tab, this.tab.saveError ?? this.endedUnconfirmedReason());
    }
  }

  /// The save line of a tab whose session has ended, stopped or released.
  /// A mark the tab keeps says why it reads unsaved: a push left with no
  /// answer, or a save whose text is not known written, whichever session
  /// left it, and even where a choice that ended with the session had the
  /// line. A sentence about the live channel is never left on a tab with
  /// no session, and a tab that keeps no mark keeps none. That includes
  /// the wait on a batch given up for the server's text, which only a
  /// session that still reads the server's versions sees end, and the wait
  /// for an editor to push from. Another reason (a write error, a disk
  /// conflict) stands.
  private settleSaveLineAtEnd(): void {
    const line = this.tab.saveError ?? null;
    if (line !== null && !line.startsWith("Save unconfirmed:") && line !== DISCARDED_PUSH_REASON &&
        line !== WAITING_FOR_EDITOR_REASON) return;
    this.tab.saveError = this.pushOutcomeUnresolved || this.tab.unresolvedLivePush
      ? DOC_SAVE_SENTENCES.stopped
      : this.tab.unresolvedLiveSave === true
        ? this.endedUnconfirmedReason()
        : null;
  }

  /// Why a session that has ended leaves a save unconfirmed where no push of
  /// its is left unanswered. A tab that shows the text it names holds no
  /// edit of its own past it: the server has not said it wrote that text.
  /// Otherwise the tab holds edits past it that the server has not taken:
  /// the server answered the last sent edits stale or refused them, or, as
  /// far as the page knows, no push the server took carried them.
  private endedUnconfirmedReason(): string {
    if (lf(this.tab.content) === lf(this.tab.saved ?? "")) return DOC_SAVE_SENTENCES.stoppedUnwritten;
    return this.endForgotUnsent ? DOC_SAVE_SENTENCES.stoppedUnsent : DOC_SAVE_SENTENCES.stoppedUnpushed;
  }

  /// Show the session as degraded: it has no working channel past the
  /// reconnect grace or the snapshot bound, or it has stopped for good.
  /// The status alone releases nothing: a degraded session that has not
  /// stopped still owns the tab's saves and goes on dialing.
  private degrade(): void {
    if (this.status === "degraded" || this.status === "off") return;
    this.setStatus("degraded");
  }

  /// Stop for good with the status a person reads for it. Nothing dials
  /// from here, a save that waits on the session is handed to the classic
  /// path in the same call, and that path owns the tab's saves from now
  /// on, except where a push of this session's is still unanswered: the
  /// tab carries that mark and the classic save honours it. A tab whose
  /// text is not known written stays unsaved for that path.
  private stop(status: "degraded" | "off"): void {
    this.retryStopped = true;
    this.endSession();
    if (status === "off") this.setStatus("off");
    else this.degrade();
    this.mirror();
    this.settleSaveLineAtEnd();
    this.settleFlushWaiters("stopped");
  }

  /// The one teardown of a session that ends, whatever ends it: a stop for
  /// good (the server's `closed` frame, an attach or a document refused for
  /// good, a CRLF document, a server without the route) or a release (a
  /// `removed` frame ends the session through the release its missing file
  /// makes). The unsaved mark is settled first, while the session still
  /// knows of an open choice and of a push in doubt, and at the first end
  /// only: a later one (a release after a stop) has heard nothing since,
  /// while the classic path that owns the tab's saves from the first end may
  /// have learned what the session's last word does not say, as a write
  /// refused over a file another program changed. Then the choice ends
  /// and the socket is closed, so nothing the server sends on it afterwards
  /// reaches the editor, a push's answer included, and nothing more is sent
  /// on it. A batch the shadow has already answered is not in doubt, and is
  /// forgotten as `dial` forgets it once the tab's text follows the shadow
  /// (`settleAnsweredBatchAtEnd`). A push still in doubt is left unanswered,
  /// as a lost socket leaves it. The tab carries the unanswered mark from
  /// there: its classic save stays held until a later session's first
  /// snapshot judges the push by text. A reason on the save line that still
  /// holds as the session ends stays over the sentence the push's mark
  /// writes. A tab whose text no editor carried since an unbind names the
  /// base that text descends from (`unboundBase`), once: a session that has
  /// ended keeps no base, so a later end (a release after a stop) names
  /// nothing over the classic save's tokens. Where that text is the server's
  /// text already, it holds nothing of its own past the shadow, and the tab
  /// names the shadow, as a bind over it would.
  private endSession(): void {
    const standing = this.standingReason();
    if (!this.ended) this.settleMarkAtEnd();
    this.ended = true;
    this.endNoFileWait();
    this.endFirstAttachChoice();
    this.closeSocket();
    // An editor still bound takes nothing more from this session: a change
    // of its text attaches nothing.
    this.attachQueued = false;
    this.settleAnsweredBatchAtEnd();
    if (this.unboundBase !== null) {
      const shadow = this.shadowText.toString();
      const isShadow = this.haveSnapshot && lf(this.tab.content) === shadow;
      this.nameBase(isShadow ? this.shadowBase() : this.unboundBase);
      this.unboundBase = null;
    }
    this.clearPushInFlight("unresolved");
    if (standing !== null) this.tab.saveError = standing;
  }

  /// A batch the shadow has already answered, at a session's end. Forgetting
  /// it frees the classic save, which writes the tab's text naming the
  /// version and file time the tab holds. An editor with collab installed
  /// took the shadow's updates as they came, so its text is the shadow with
  /// the tab's own edits on it and the tab already names the shadow. Any
  /// other text (a remounted editor's, the tab's with no editor bound, one
  /// whose base the unmount did not prove, one held for a choice) did not
  /// follow the shadow, and is not mapped onto it: the tab names the base
  /// it descends from (`nameDescentBase`), so a classic save meets another
  /// writer's edit since as a conflict and a later first snapshot asks.
  /// Nothing is changed in the editor, attached or sent.
  private settleAnsweredBatchAtEnd(): void {
    const batch = this.batch;
    if (batch === null || !this.batchAnsweredByShadow()) return;
    if (!this.collabInstalled) this.nameDescentBase(batch);
    this.endForgotUnsent = !batch.echoed;
    this.forgetBatch();
  }

  // ---- the base the tab names ---------------------------------------------
  //
  // The tab names the base its text descends from: the saved text, the
  // version with the server object that counts it, and the file's time. A
  // classic write names them as its precondition and a first snapshot judges
  // the tab's text from them, so a base the text does not descend from lets a
  // later write or bind replace another writer's edit with no question. This
  // module writes them in `writeTabBase` alone, which two doors reach:
  // `stampShadow` names the shadow, and only where an editor carries the
  // tab's text through collab at it; `nameBase` names a base the caller has
  // proved the text descends from (the base an unbind recorded, a sent batch's
  // base, a snapshot that answers a push by a text the tab's descends from, a
  // first attach's judgment, a choice the person made). Where neither holds
  // nothing is written: the tab goes on naming the last base its text was
  // proved to descend from, and the next bind, hold or end judges from that.

  /// The base the tab names now.
  private tabBase(): TextBase {
    return { text: lf(this.tab.saved ?? ""), version: this.tab.authorityVersion ?? null,
      epoch: this.tab.authorityEpoch ?? null, mtimeNs: this.tab.savedMtimeNs ?? null };
  }

  /// Whether an editor carries the tab's text through collab at the shadow:
  /// collab is installed on the bound editor and has taken in every update up
  /// to the shadow's version, so the editor's text is the shadow with the
  /// tab's own edits on it.
  private carriesShadow(): boolean {
    return this.view !== null && this.collabInstalled && this.editorSyncedVersion() === this.shadowVersion;
  }

  /// Name the shadow on the tab where an editor carries the tab's text at it.
  /// Anywhere else this names nothing.
  private stampShadow(): void {
    if (this.carriesShadow()) this.writeTabBase(this.shadowBase());
  }

  /// The shadow's file time or server object changed under text it already
  /// had: the tab takes them where it names the shadow, as one an editor
  /// carries at it does, or one a first attach's judgment proved descends
  /// from the shadow before an editor took it in. A tab that names an older
  /// base keeps it whole.
  private renameShadow(): void {
    if (this.carriesShadow()) {
      this.stampShadow();
      return;
    }
    const judged = this.haveSnapshot && this.firstAttachBase !== null && !this.firstAttachChoice && !this.collabInstalled;
    if (judged && !this.shadowMovedPast(this.tabBase())) this.nameBase(this.shadowBase());
  }

  /// Name on the tab, as the text its own descends from, the base it took in
  /// before `batch`'s answer (`remountBase`), or the batch's own base where
  /// the unmount did not prove one.
  private nameDescentBase(batch: SentBatch): void {
    this.nameBase(remountBase(batch) ?? batchBase(batch));
  }

  /// Name `base`, which the caller has proved the tab's text descends from:
  /// its text as the saved text, its version with the server object that
  /// counts it, and the file's time then. Where that base is the shadow, the
  /// shadow's version and object and the file's time last heard are named. A
  /// base the shadow moved past, or one another server object now serves, is
  /// named whole, never with the shadow's object. A classic save then names
  /// that base, and the server refuses it as a conflict wherever another
  /// writer moved the text since or another object holds it; a first snapshot
  /// finds the server's text past it and asks which text to keep.
  private nameBase(base: TextBase): void {
    this.writeTabBase(this.shadowMovedPast(base) ? base : this.shadowBase());
  }

  /// The one writer of the base the tab names. A tab marked missing is named
  /// nothing: the `removed` frame took its version and time with the file.
  private writeTabBase(base: TextBase): void {
    if (this.tab.fileMissing) return;
    if (this.overwriteHeldBase !== null) base = this.overwriteHeldBase;
    this.tab.saved = base.text;
    this.tab.authorityVersion = base.version;
    this.tab.authorityEpoch = base.version === null ? null : base.epoch;
    this.tab.savedMtimeNs = base.mtimeNs;
    const seconds = base.mtimeNs === null ? NaN : Number(base.mtimeNs) / 1e9;
    this.tab.savedMtime = Number.isFinite(seconds) ? seconds : null;
    // A base with the file's time names the file: a Save here's create only,
    // set while the tab could name no file, ends.
    if (base.mtimeNs !== null) endCreateOnly(this.tabId);
  }

  /// The file went: its version and time go with it, and the tab keeps its
  /// saved text for the classic recovery that takes it from here.
  private forgetFileTokens(): void {
    this.tab.savedMtimeNs = null;
    this.tab.savedMtime = null;
    this.tab.authorityVersion = null;
    this.tab.authorityEpoch = null;
  }

  /// Whether the shadow moved past `base`, a text the tab's own descends
  /// from, or another server object serves the shadow. One object at the same
  /// version holds the same text; another object can repeat the number and
  /// even the text, and its history is not the base's. A session with no
  /// snapshot holds no shadow to name (none yet, or one a reset voided), so
  /// the base is named whole.
  private shadowMovedPast(base: TextBase): boolean {
    if (!this.haveSnapshot) return true;
    return versionLineage(base.epoch, this.shadowEpoch) === "other" ||
      base.version !== this.shadowVersion || base.text !== this.shadowText.toString();
  }

  /// The shadow, as a base a tab's text can descend from.
  private shadowBase(): TextBase {
    return { text: this.shadowText.toString(), version: this.shadowVersion, epoch: this.shadowEpoch, mtimeNs: this.shadowMtimeNs };
  }

  /// Whether an editor that binds over `base`, showing `shown`, has nothing
  /// of the tab's own to keep: the unbind proved the base, the editor shows
  /// it with nothing typed since, the shadow moved past it within the same
  /// server object (so the server's text took the base in), and the tab
  /// carries no unsaved mark and no push in doubt. Another object, or one
  /// not known to be the same, may lack the base's text.
  private holdsNothingPast(base: UnboundBase, shown: string): boolean {
    return base.proved && shown === base.text && versionLineage(base.epoch, this.shadowEpoch) === "same" &&
      this.tab.unresolvedLiveSave !== true && this.tab.unresolvedLivePush !== true && !this.pushOutcomeUnresolved;
  }

  /// The save line's reason when it names a state that outlives the session:
  /// a write error the server reported and has not taken back, or a disk
  /// conflict the server still holds. Either says as truly on a tab with no
  /// session why the file lacks the text.
  private standingReason(): string | null {
    const line = this.tab.saveError ?? null;
    if (line === null) return null;
    if (line === this.flushError) return line;
    const conflicted = this.haveSnapshot ? this.shadowConflicted : this.tab.diskConflicted === true;
    return line === DOC_SAVE_SENTENCES.diskConflict && conflicted ? line : null;
  }

  /// Tear the session down. `linger` keeps the socket + shadow alive for
  /// DOC_RELEASE_LINGER_MS so an editor remount (cross-pane move) can
  /// re-acquire without a resync; an immediate release (tab close,
  /// rename rekey, file discard) detaches now, which also tells the
  /// server to flush promptly (detach sets flush_now server-side).
  release(opts?: { immediate?: boolean; leavingPath?: boolean }): void {
    if (opts?.leavingPath) this.leavingPath = true;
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
    // An editor whose collab took in every update up to the shadow holds the
    // shadow with the tab's own edits on it; nothing else proves which text
    // it descends from. A session that has ended records nothing: the classic
    // save owns the tab's tokens from its end.
    if (this.collabInstalled && this.ownsSaves()) {
      const proved = this.editorSyncedVersion() === this.shadowVersion;
      if (this.batch && this.shadowVersion > this.batch.baseVersion) {
        this.batch.remountBase = proved ? this.shadowBase() : null;
      } else if (!this.batch) {
        // With no push waiting, no editor takes the server's updates in until
        // one binds again. Unproved, the tab goes on naming the last base it
        // named, which nothing newer is stamped over.
        this.unboundBase = { ...(proved ? this.shadowBase() : this.tabBase()), proved };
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

  /// The version the bound editor's collab has taken in, or null where none
  /// is installed on it: a reconfiguration can remove collab before its
  /// plugin is destroyed.
  private editorSyncedVersion(): number | null {
    if (!this.view) return null;
    try {
      return getSyncedVersion(this.view.state);
    } catch {
      return null;
    }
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

  /// The first attach's judgment: hold the tab's text and ask, adopt the
  /// server's text, attach the tab's text as edits to push, or wait, where a
  /// tab whose text is not the server's meets a server object that holds no
  /// file (`holdsNoFile`). That object's text is the one it let go when its
  /// file went, which no file and no record holds, and its answer goes on to
  /// say `removed`. A clean tab's text is the one its base names, which a
  /// file held when the tab named it (Save here's write, a load's or a
  /// resolution's install). A tab that holds edits of its own on the let-go
  /// text would push them: chan-server refuses a push into such a session,
  /// and a server of the previous release takes it and writes the file
  /// again, which nobody chose over the deletion. So either tab
  /// keeps its text, saved text and tokens and the session attaches nothing
  /// and sends nothing, for the bound `awaitRemoved` keeps: a server object
  /// that has said no `removed` by then let no file go, and the tab's text is
  /// judged against its snapshot as against any other. Within the bound
  /// the `removed` that follows marks the tab missing,
  /// where Save here is the person's choice to write the file again, and a
  /// later snapshot is judged afresh.
  private rejudgeFirstAttach(discardViewInput = false): "adopt" | "pending" | "hold" | "wait" {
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
    // The server's text moved from the base where it differs, and also where
    // it came back to the base's text at a later version of the object the
    // tab names: another writer changed it and put it back since, which the
    // tab's own edits were not built over, so they are not sent over it
    // unasked.
    const named = this.tabBase();
    const cameBack = authority === base && named.text === base && named.version !== null &&
      versionLineage(named.epoch, this.shadowEpoch) !== "other" && this.shadowVersion > named.version;
    const hold = this.firstAttachMustHold ||
      (this.firstAttachUnknownPush && buffer !== authority) ||
      (buffer !== authority && buffer !== base && (authority !== base || cameBack));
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
    if (buffer !== authority && this.holdsNoFile() && !this.noFileWaited) {
      this.awaitRemoved();
      return "wait";
    }
    this.firstAttachUnknownPush = false;
    this.savedTextInDoubt = false;
    this.endFirstAttachChoice();
    this.tab.diskConflicted = false;
    // The tab names the server's text from `tryAttach`, once it holds that
    // text or an editor has taken it in.
    if (buffer === authority || buffer === base) {
      this.firstAttachBase = authority;
      // A tab read whole over the files route keeps a file's CRLF line ends,
      // which the editor never shows and the server's text, LF throughout,
      // lacks: a tab whose text is the server's but for them takes the
      // server's, or it would read unsaved over line ends nobody typed.
      if (!this.view || this.view.state.doc.toString() !== buffer ||
          (buffer === authority && this.tab.content !== authority)) {
        this.tab.content = authority;
      }
      this.mirror();
      return "adopt";
    }
    this.mirror();
    return "pending";
  }

  /// The attach algorithm, run against the shadow: on snapshot receipt
  /// and on view rebind. `pendingOverride` carries the edits to send from
  /// the shadow: the editor's unconfirmed change sets where a snapshot left
  /// the shadow's text as it was, or a text's change from a base the shadow
  /// is at; null sends none. When absent, pending is the content diff shadow
  /// -> view doc, the tab's own edits on the text it descends from. That diff
  /// maps over no server change: a tab whose text no editor carried since an
  /// unbind (`unboundBase`) attaches so only where the unbind proved the base
  /// and the shadow is still at it. Where another writer's update moved the
  /// shadow past it, or another server object serves the shadow, the diff
  /// would push the tab's older text back over what the server took, so the
  /// tab names the base, and the session holds its text and asks which to
  /// keep, sending nothing. A tab with nothing of its own to keep (the editor
  /// shows the server's text already, or shows the base with the same object
  /// moved past it and no mark) takes the server's text as a clean first
  /// attach does. An unproved base asks.
  ///
  /// The tab names the shadow once collab is installed on the editor, so an
  /// attach that holds instead (its history cannot be mapped) leaves it naming
  /// the base it named before. A first attach's judgment, which proves the
  /// tab's text is the server's or descends from it, names the shadow at once
  /// where no editor is bound to take it in or the bound one is still filling.
  ///
  /// Every edit this builds from two texts (the content diff, an Overwrite's
  /// whole lines, a `pendingOverride` a caller built the same way) is marked
  /// as one (`textBuilt`). `exactOverride` says `pendingOverride` is the
  /// editor's own unconfirmed change sets, which carry no such mark unless
  /// they began with a marked edit.
  private tryAttach(pendingOverride?: ChangeSet | null, discardViewInput = false, exactOverride = false): void {
    // A session that has ended attaches nothing, whatever editor is bound.
    if (!this.ownsSaves()) return;
    if (!this.haveSnapshot) return;
    if (this.firstAttachChoice || this.judgment !== null) return;
    if (this.batch && this.batch.slot !== this.slot && !discardViewInput) return;
    if (this.awaitingInitialSnapshot && this.firstAttachBase !== null && !discardViewInput) return;
    let judged = false;
    if (!this.collabInstalled && this.firstAttachBase !== null) {
      const decision = this.rejudgeFirstAttach(discardViewInput);
      if (decision === "hold" || decision === "wait") return;
      if (decision === "adopt") pendingOverride = null;
      judged = true;
    }
    if (!this.view || !this.slot) {
      if (judged) this.nameBase(this.shadowBase());
      return;
    }
    if (this.collabInstalled && pendingOverride === undefined) return;
    const view = this.view;
    const before = view.state;
    const D = view.state.doc.toString();
    if (!this.collabInstalled && D !== lf(this.tab.content) && !discardViewInput) {
      // Editor doc has not caught up to the buffer yet (mounted mid
      // load); attach on the fill's update instead of pushing a bogus
      // whole-doc delete at the authority.
      this.attachQueued = true;
      if (judged) this.nameBase(this.shadowBase());
      return;
    }
    this.attachQueued = false;
    // The editor's own change sets, attached again, still begin with an edit
    // built from two texts where they did before.
    const built = !exactOverride || this.holdsTextBuiltEdit();
    const S = this.shadowText.toString();
    if (this.unboundBase !== null) {
      const base = this.unboundBase;
      if (!base.proved || this.shadowMovedPast(base)) {
        if (D !== S && !this.holdsNothingPast(base, D)) {
          this.holdLocalText("combine");
          return;
        }
        pendingOverride = null;
      }
    }

    let pending: ChangeSet | null = null;
    if (D !== S) {
      if (pendingOverride !== undefined) {
        pending =
          pendingOverride !== null && !pendingOverride.empty
            ? pendingOverride
            : null;
      } else {
        // The difference from the server's text to the editor's, whether the
        // person chose the tab's text over the server's or the tab's text
        // descends from it: two texts either way, not the edits made, so
        // whole changed lines go out, none of them kept in part.
        pending = lineChange(S, D);
        if (pending.empty) pending = null;
      }
    }

    // A read-only tab sends nothing (`maybePush`), so no edit is built of its
    // text: one installed and not sent would wait in the editor for another
    // writer's update to meet, for as long as the tab is read-only. The
    // editor stays unattached, the tab keeps its text and the base that text
    // descends from, and the edit is built when the tab can be written
    // (`tabTurnedWritable`), against the text the server holds then.
    if (pending !== null && built && !this.collabInstalled && this.isReadOnlyAttach()) {
      if (judged) this.nameBase(this.shadowBase());
      this.endWaitForEditorLine();
      return;
    }

    let mappedHistory = before.field(historyField, false);
    if (mappedHistory !== undefined && !discardViewInput) {
      try {
        const target = pending === null ? this.shadowText : pending.apply(this.shadowText);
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
        annotations: [Transaction.addToHistory.of(false), sessionChange.of(true)],
      });
    }
    // (3) install collab at the confirmed version with a FRESH clientID
    // per attachment: never per-SPA (split panes on one path would
    // mis-confirm each other's updates) and never window_id (same).
    const clientID = freshClientId();
    const collaboration = collab({ startVersion: this.shadowVersion, clientID });
    view.dispatch({ effects: this.slot.reconfigure(collaboration) });
    this.collabInstalled = true;
    this.unboundBase = null;
    this.firstAttachBase = null;
    this.firstAttachMustHold = false;
    this.textBuilt = pending !== null && built ? clientID : null;
    // An attach that builds no edit leaves nothing for an echo to confirm:
    // the server's text is the tab's, an Overwrite's included where the
    // snapshot already holds it (its push landed and its socket was lost
    // before the echo), so the tab names that text from here and not the
    // base it held before the Overwrite.
    if (this.textBuilt === null) this.overwriteHeldBase = null;
    // An editor carries the tab's text at the shadow from here.
    this.stampShadow();
    this.tab.diskConflicted = this.shadowConflicted;
    // (4) re-dispatch pending as normal edits: they become unconfirmed
    // local updates and push through the pump. With none, the editor holds
    // the server's text: no edit of the tab's is left unsent.
    if (pending !== null) {
      view.dispatch({ changes: pending, annotations: sessionChange.of(true) });
    } else {
      this.endForgotUnsent = false;
    }
    if (mappedHistory !== undefined && !discardViewInput) {
      // Only the net remote change maps history, not the temporary reset and replay.
      const mapped = mappedHistory;
      view.dispatch({ effects: this.slot.reconfigure([collaboration, historyField.init(() => mapped)]) });
    }
    this.promoteIfChannelUp();
    this.maybePush();
    this.endWaitForEditorLine();
  }

  /// An editor is bound and what it held has gone out, or is held for its
  /// own reason (a read-only tab's is not sent): a save held for an editor
  /// waits on what the channel owes it now, and a refusal for it has nothing
  /// left to say.
  private endWaitForEditorLine(): void {
    if (this.tab.saveError === WAITING_FOR_EDITOR_REASON) {
      this.tab.saveError = this.tab.unresolvedLiveSave === true ? this.unconfirmedReason() : null;
    }
  }

  /// Promote to `attached` whenever the shadow is synced and the
  /// channel is genuinely up. Deliberately not keyed on the CURRENT
  /// status: a degraded session whose background retry lands a
  /// snapshot must heal even if the editor binds later (the pump stays
  /// shut while the status reads degraded).
  private promoteIfChannelUp(): void {
    if (this.retryStopped || this.awaitingInitialSnapshot) return;
    if (this.ws === null || this.ws.readyState !== WebSocket.OPEN) return;
    this.setStatus("attached");
  }

  /// Whether the bound editor's unconfirmed edits begin with one the session
  /// built from two texts and the server has not confirmed.
  ///
  /// Such an edit is the difference from the server's text to the editor's.
  /// It is not what the person typed: a difference of two texts cannot say
  /// which characters anyone typed, and one of whole lines says only which
  /// lines differ. Mapped under another writer's update to those lines, it
  /// would put that writer's change where the difference happened to cut, or
  /// send back a line that writer had changed. So where another writer's
  /// update meets it before its own echo and touches the lines it replaces
  /// (`touchesTextBuiltEdit`), the session holds the editor's text and asks
  /// which text to keep, and sends nothing. An update that touches none of
  /// them is taken as any update is, and the edit is sent again on the text
  /// that holds it.
  private holdsTextBuiltEdit(): boolean {
    if (this.textBuilt === null || !this.view || !this.collabInstalled) return false;
    try {
      return getClientID(this.view.state) === this.textBuilt && sendableUpdates(this.view.state).length > 0;
    } catch {
      return false;
    }
  }

  /// Whether `updates`, another writer's on the text the shadow held before
  /// them, touch the edit the session built from two texts: one of them
  /// changes a range that overlaps or abuts a run of lines that edit
  /// replaces. The edit replaces whole lines and keeps whole lines, so an
  /// update that changes text strictly inside lines it keeps commutes with
  /// it: the two are the same two changes in either order, each to its own
  /// lines, and collab's mapping of one under the other loses and doubles
  /// nothing. An update at a replaced line, or at either end of a run, where
  /// its text could belong on either side, is not one the page can place.
  private touchesTextBuiltEdit(updates: readonly { changes: ChangeSet }[]): boolean {
    try {
      const [built] = sendableUpdates(this.view!.state);
      if (!built || updates.length === 0) return true;
      // Each update is judged on its own, against the edit's runs as the
      // updates before it moved them: two that cancel out (a line taken out
      // and put back) compose to a change that may say nothing of the runs,
      // though each touched them.
      let runs: [number, number][] = [];
      built.changes.iterChangedRanges((fromA, toA) => {
        runs.push([fromA, toA]);
      });
      for (const u of updates) {
        let touches = false;
        u.changes.iterChangedRanges((from, to) => {
          for (const [fromA, toA] of runs) if (from <= toA && fromA <= to) touches = true;
        });
        if (touches) return true;
        runs = runs.map(([fromA, toA]) => [u.changes.mapPos(fromA, -1), u.changes.mapPos(toA, 1)]);
      }
      return false;
    } catch {
      return true;
    }
  }

  // ---- pump ------------------------------------------------------------

  private isReadOnlyAttach(): boolean {
    return tabSendsNothing(this.tab);
  }

  /// The tab can be written again: read mode is off and its file takes
  /// writes. What the session held back while it could send nothing goes
  /// now, with no other event to pump it: an edit of the tab's text that was
  /// not built while it could not be sent (`tryAttach`) is built and sent,
  /// and so is what the editor carried unsent from before the tab was
  /// read-only. An Overwrite refused for the tab being read-only can be
  /// chosen again.
  tabTurnedWritable(): void {
    if (this.isReadOnlyAttach() || !this.ownsSaves()) return;
    if (this.firstAttachChoice && this.tab.saveError === FIRST_ATTACH_READ_ONLY_REASON) {
      this.tab.saveError = FIRST_ATTACH_CHOICE_REASON;
    }
    this.tryAttach();
    this.maybePush();
    this.mirror();
    this.checkFlushWaiters();
  }

  private maybePush(): void {
    if (!this.view || !this.collabInstalled) return;
    if (this.awaitingInitialSnapshot || this.firstAttachChoice) return;
    // The session said its file went: nothing more is sent into it.
    if (this.removedTimer !== null || this.removedHeld) return;
    // A resolution's request for this path is on its way to the server.
    if (resolutionsOut.has(this.path)) return;
    // A degraded or off session has no socket the server answered, or has
    // stopped for good with its socket not yet closed by the server:
    // nothing is sent on either. Promotion to `attached` re-opens the pump.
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
      this.batch = { baseText: this.shadowText.toString(), baseVersion: this.shadowVersion, baseEpoch: this.shadowEpoch,
        baseMtimeNs: this.shadowMtimeNs, sentText: sent.toString(), updates: wire, slot: this.slot!, echoed: false };
      this.endForgotUnsent = false;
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

  /// Whether the shadow already answers the batch sent last: its own echo
  /// came, so it landed, or the shadow moved past its base, which takes an
  /// update the server applied before it, so the object it was sent to
  /// answers it stale and it can never land.
  private batchAnsweredByShadow(): boolean {
    return this.batch !== null && (this.batch.echoed || this.shadowVersion > this.batch.baseVersion);
  }

  /// Forget a batch that is no longer in doubt, on the session and on the
  /// tab. Only a discarded batch that can still land keeps a push in doubt.
  private forgetBatch(): void {
    this.batch = null;
    this.pushOutcomeUnresolved = this.discardedVersion !== null;
    this.tab.unresolvedLivePush = this.pushOutcomeUnresolved;
    this.tab.lastLivePushText = undefined;
  }

  /// Only an authority answer settles the push. A socket loss leaves it
  /// unanswered: the tab is marked, and the mark holds the classic save
  /// past the session's end.
  private clearPushInFlight(outcome: PushSettlement): void {
    const settled = outcome === "settled" ? this.batch : null;
    this.pushInFlight = false;
    this.pushSocket = null;
    if (outcome === "settled") {
      this.forgetBatch();
    } else if (this.pushOutcomeUnresolved) {
      withholdUnresolvedLiveSave(this.tab);
      // A session that has stopped sees no version move, so the wait on a
      // given-up batch is not said to end with one.
      if (this.discardedVersion !== null && !this.retryStopped) this.tab.saveError = DISCARDED_PUSH_REASON;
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
    // The editor's text is the tab's where collab carries it or the attach
    // found it holding the tab's text. A bound editor still queued for its
    // attach may not have filled with that text yet, and the tab's stands.
    if (this.view && (this.collabInstalled || !this.attachQueued)) this.tab.content = this.view.state.doc.toString();
    if (this.collabInstalled && this.view && this.slot) {
      this.view.dispatch({ effects: this.slot.reconfigure([]) });
      this.collabInstalled = false;
    }
    // The choice holds the text from here, with the tokens it names now: a
    // tab whose text no editor carried since an unbind names the base that
    // text descends from first.
    if (this.unboundBase !== null) {
      this.nameBase(this.unboundBase);
      this.unboundBase = null;
    }
    this.firstAttachBase ??= this.shadowText.toString();
    this.firstAttachMustHold = true;
    this.tab.unresolvedLiveSave = true;
    this.rejudgeFirstAttach();
  }

  /// The text that waited for `batch`'s answer where collab did not carry
  /// it: a remounted editor's, the tab's with no editor bound, or one held
  /// for a choice. It has no pending log, only a base it descends from
  /// (`remountBase`). Where the shadow is still at that base, the text is the
  /// shadow with the tab's own edits on it, and a bound editor attaches them
  /// as edits to push. Where another writer's update moved the shadow past
  /// it, the text is not mapped over that update, since a diff of two texts
  /// cannot tell which characters the person typed: the tab names the base
  /// its text descends from and the session holds the text and asks which
  /// to keep, unless a choice is open already. A base the unmount did not
  /// prove is met the same way, with the batch's own base named. So is a
  /// stale answer that names a version the shadow has not reached: the update
  /// it was answered for is on its way, and moves the shadow past the base.
  /// A choice open over the text names the base and goes on asking. Otherwise
  /// the shadow is the base the text descends from, recorded and named as one
  /// an unbind proves (`unboundBase`): a bound editor attaches over it, and
  /// one still filling, or the next to bind, is judged against it. So it is,
  /// whatever the base, where the text is the server's text already, as
  /// after another writer made the same edit: the tab holds nothing of its
  /// own past it, no edit is left unsent, and its mark ends where that text
  /// is known written. A stale answer's pending update rules that out too:
  /// the text is the server's only as of a version the server has passed,
  /// so the session holds it and asks.
  private attachAfterBatch(batch: SentBatch | null): void {
    if (!batch || this.collabInstalled) return;
    const base = remountBase(batch);
    // The text that waited, read as a hold reads it: an editor still queued
    // for its attach may not have filled yet, and the tab's text stands.
    const local = this.view && !this.attachQueued ? this.view.state.doc.toString() : lf(this.tab.content);
    const isShadow = local === this.shadowText.toString();
    if ((isShadow || (base !== null && base.version === this.shadowVersion)) && this.staleLatch === null) {
      if (this.firstAttachChoice) {
        this.nameDescentBase(batch);
        return;
      }
      this.unboundBase = { ...this.shadowBase(), proved: true };
      this.nameBase(this.unboundBase);
      if (isShadow) {
        this.endForgotUnsent = false;
        this.endMarkWhereWritten();
      }
      if (!this.view || batch.slot === this.slot) return;
      this.tryAttach(lineChange(this.shadowText.toString(), this.view.state.doc.toString()));
      return;
    }
    this.nameDescentBase(batch);
    if (!this.firstAttachChoice) this.holdLocalText("combine");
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
    // A new socket's answer is what says what the server holds now.
    this.lastWordOutdated = true;
    this.sawFrameOnSocket = false;
    this.needsSnapshot ||= fresh;
    if (this.batchAnsweredByShadow()) {
      this.endForgotUnsent = !this.batch!.echoed;
      this.clearPushInFlight("settled");
    }
    if (this.batch && !this.hasBatchLineage()) this.needsSnapshot = true;
    const version = !this.needsSnapshot && this.haveSnapshot ? this.shadowVersion : undefined;
    this.judgment = version !== undefined && this.batch ? [] : null;
    this.initialConflict = false;
    this.resumedAnswerOpen = version !== undefined;
    // A session that holds the object's id waits for the server's answer
    // on every dial: an incremental resume too, whose socket may be
    // attached to another object than the one the held version counts in.
    this.awaitingAnswer = this.shadowEpoch !== null;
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
      // a fresh redial. `maybePush()` still holds every push until a fresh
      // dial's initial snapshot has been adopted (`awaitingInitialSnapshot`).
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
      // Any frame says the channel is alive to a save that waits on it.
      this.noteFlushProgress();
      if (!this.sawFrameOnSocket) {
        this.sawFrameOnSocket = true;
        serverSupportsDocSync = true;
        this.clearAttachTimer();
        if (!this.batchInDoubt() && !this.awaitingAnswer) this.onChannelUp();
        if (frame.type === "hello" && (version === undefined || this.status !== "attached")) {
          this.attachTimer = setTimeout(() => {
            if (this.ws !== ws) return;
            console.warn("[chan] doc session: no snapshot after the hello, redialing", this.path);
            // A server that greeted the socket and sent no answer by the
            // bound is a dead channel: the socket is closed and dialed
            // again, as a dropped one is, whatever the dial asked for, so
            // no late answer on it promotes the session or pushes. The
            // session keeps the tab's saves through it. A batch in doubt
            // asks the next dial for a snapshot, and so does a resume left
            // unanswered: the catch-up it asked for did not come.
            const doubtful = this.batchInDoubt();
            this.answerTimedOut = true;
            if (doubtful || (this.awaitingAnswer && version !== undefined)) this.needsSnapshot = true;
            this.closeSocket();
            this.degrade();
            this.onSocketClosed();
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
    this.endAnswerTimeout();
    this.endOverwriteOffline();
    // A first-attach judgment held with the pushes while the answer was
    // awaited runs now.
    if (this.firstAttachBase !== null && !this.collabInstalled) this.tryAttach();
    this.promoteIfChannelUp();
    this.maybePush();
    this.checkFlushWaiters();
  }

  /// The server answered after a silence this session had given up on:
  /// the notice and the sentence that said so end here.
  private endAnswerTimeout(): void {
    if (!this.answerTimedOut) return;
    this.answerTimedOut = false;
    this.mirror();
  }

  /// One socket is attached to one server session object, so every
  /// versioned frame on it names the object its first one named, or none
  /// where that one named none. A resume's first versioned frame continues
  /// the shadow, so it must not name another object than the one the
  /// shadow was read from, nor be a frame of a server of the other release:
  /// one that names none over a shadow an object named, or one that names
  /// an object over a shadow none named. A snapshot replaces the shadow and
  /// is compared in `onSnapshot`. False is a protocol error: the caller
  /// resyncs from a snapshot. Passing this check moves nothing the session
  /// holds: the shadow's id follows the socket's where a frame is applied to
  /// the shadow, in `onUpdates` and `onSnapshot`, so a frame that is then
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
    this.lastWordOutdated = true;
    this.clearPushInFlight("unresolved");
    this.staleLatch = null;
    // The socket went before it answered the push a `removed` waited on:
    // the push stays in doubt, and the file is gone all the same.
    if (this.removedTimer !== null) this.fileWent();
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
      this.stop("off");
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
    // A wait for `removed` is for the socket whose snapshot named no file
    // time, and goes with it. Nothing of that snapshot was taken, so the next
    // dial asks for one: a resume would open with an answer that continues
    // it, and the session would attach to the text the server let go before
    // the `removed` that follows.
    if (this.noFileTimer !== null) {
      this.endNoFileWait();
      this.needsSnapshot = true;
    }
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

  /// Take a frame, then route a `removed` that waited for the answer to the
  /// push in flight on its socket, once a frame has answered that push.
  private onFrame(f: ServerFrame): void {
    this.takeFrame(f);
    if (this.removedTimer !== null && !this.pushInFlight) this.fileWent();
  }

  /// The backing file is gone: its version and time go with it, and the tab
  /// is marked missing its file. The acquire/release effect releases this
  /// session on that flip and the classic recovery takes over; the release is
  /// this session's end, and ends an open choice after it has settled the
  /// unsaved mark.
  private fileWent(): void {
    this.clearRemovedTimer();
    // The `removed` a wait was for has come: the bound says nothing more.
    this.endNoFileWait();
    if (leavesByOwnMove(this.path)) {
      this.removedHeld = true;
      return;
    }
    this.forgetFileTokens();
    markTabFileMissing(this.tabId);
  }

  private clearRemovedTimer(): void {
    if (this.removedTimer !== null) clearTimeout(this.removedTimer);
    this.removedTimer = null;
  }

  /// A move of this page's that was taking this session's path away has
  /// ended and left the tab here: refused, failed, or answered where the page
  /// could not hear it. A word that the file went, held meanwhile
  /// (`removedHeld`), was of a moment that has passed, so the session asks
  /// again, for a snapshot: a session whose file did go says so once more,
  /// and the tab is then missing its file; one a failed rename left as it was
  /// answers as before the move, and takes the edits it refused meanwhile.
  ownMoveEnded(): void {
    if (!this.removedHeld) return;
    this.removedHeld = false;
    if (this.ownsSaves()) this.hardResync();
  }

  /// Wait for the `removed` a server object that names no file time says
  /// after its answer, for the bound a dead channel is given and no longer.
  /// chan-server says it at once, so a session that has not said it by then
  /// let no file go: it holds one whose time no token carries. The tab's
  /// text is then judged against its snapshot as at any first attach, and a
  /// save held meanwhile goes on from there. The bound is that socket's: a
  /// socket that goes first takes the wait with it (`closeSocket`), so does
  /// the `removed` itself (`fileWent`), and the bound judges nothing on
  /// another socket.
  private awaitRemoved(): void {
    if (this.noFileTimer !== null) return;
    const socket = this.ws;
    this.noFileTimer = setTimeout(() => {
      this.noFileTimer = null;
      if (socket === null || this.ws !== socket) return;
      this.noFileWaited = true;
      this.tryAttach();
      this.mirror();
      this.checkFlushWaiters();
    }, DOC_FLUSH_TIMEOUT_MS);
  }

  /// The wait above ends with the snapshot it was for: a later snapshot is
  /// judged afresh, and a session that ends waits for nothing.
  private endNoFileWait(): void {
    if (this.noFileTimer !== null) clearTimeout(this.noFileTimer);
    this.noFileTimer = null;
    this.noFileWaited = false;
  }

  /// A `removed` heard while a push is in doubt on its socket. chan-server
  /// answers frames in order, so that push reached the session after it let
  /// its file go, and the server's next word on this socket is the push's
  /// answer: a refusal named `removed` from a server that takes no push into
  /// such a session, which says nothing of it was applied or will be. That
  /// answer is what lets the tab leave with no push in doubt, and a session
  /// that marks the tab missing is released before it could hear it. So the
  /// mark waits for the answer, and nothing more is sent meanwhile
  /// (`maybePush`). A socket lost first, a release, or no answer within the
  /// bound a dead channel is given, leaves the push in doubt as before and
  /// marks the tab missing all the same.
  private awaitPushThenFileWent(): void {
    if (this.removedTimer !== null) return;
    this.removedTimer = setTimeout(() => this.fileWent(), DOC_FLUSH_TIMEOUT_MS);
  }

  private takeFrame(f: ServerFrame): void {
    if (!this.acceptsFrameEpoch(f)) {
      console.warn("[chan] doc frame names another session object, resyncing", this.path);
      this.hardResync();
      return;
    }
    if (this.judgment !== null && this.judgeFrame(f)) return;
    if (f.type === "conflict" && this.resumedAnswerOpen) this.initialConflict = true;
    // A resume's answer ends with conflict then flush. A server that names
    // its object opens that answer with a versioned frame, which answers the
    // attach a session that holds an id waits on. The pair alone is the
    // whole answer of a server that names no object, of the other release:
    // another object, whose catch-up says nothing of the one the shadow was
    // read from, so the session takes its snapshot and judges it as another
    // object's text.
    if (f.type === "flush" && this.resumedAnswerOpen && this.initialConflict &&
        (!this.awaitingInitialSnapshot || this.awaitingAnswer)) {
      this.initialConflict = false;
      if (this.awaitingAnswer) {
        this.hardResync();
        return;
      }
      this.clearAttachTimer();
      this.onChannelUp();
      this.endAnswerTimeout();
      this.promoteIfChannelUp();
      // A resume's answer is the catch-up, the carets, then conflict and
      // flush, sent together before anything else on the socket. It is whole
      // once this frame's own word on what the server holds unwritten is
      // read, below: a save the promotion checked meanwhile waits for that.
      this.resumedAnswerOpen = false;
      this.lastWordOutdated = false;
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
        // The server sends the sender's echo before this answer, so the
        // shadow is at the version it names.
        this.stampShadow();
        this.clearPushInFlight("settled");
        this.maybePush();
        // No push is in flight from here: a held line said while one was is
        // said again.
        this.mirror();
        this.checkFlushWaiters();
        return;
      case "push-stale":
        if (this.ws === null || this.pushSocket !== this.ws) return;
        // A batch a snapshot already settled, or one whose own echo came and
        // so landed, leaves this answer nothing to say of the tab's text.
        if (this.batch !== null && !this.batch.echoed) this.endForgotUnsent = true;
        // The latch is set before the settle, so nothing the settle attaches
        // pushes, or attaches against a shadow the named version passes.
        this.staleLatch = this.shadowVersion < f.version ? f.version : null;
        // An answer that names another writer's update the shadow has not
        // reached says nothing of what that update changes. Nothing is sent
        // until it is heard (the latch), and an edit built from two texts is
        // judged against it then (`onUpdates`).
        this.clearPushInFlight("settled");
        this.maybePush();
        // No push is in flight from here: a held line said while one was is
        // said again, and a save that waited on its answer is checked again.
        this.mirror();
        this.checkFlushWaiters();
        return;
      case "cursor":
        // Carets heard before the server has answered the attach are of an
        // answer not yet judged: a server that names no object sends them
        // ahead of its conflict and flush, and they may be another object's.
        // The snapshot that follows names that object's.
        if (this.awaitingAnswer) return;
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
        // A conflict heard before the server has answered the attach says
        // only that the answer opened with one (`initialConflict`, above): a
        // server that names no object sends it with no versioned frame
        // before it, about an object whose text the session has not judged.
        // Taken as the shadow's, it would read as text the server holds
        // unwritten and make a clean tab ask at that object's snapshot,
        // which says its conflict itself.
        if (this.awaitingAnswer) return;
        // The authority holds retained disk divergence (or just
        // resolved it). Mirror onto the tab; the conflict banner and
        // the resolve flow key on this flag. A server in conflict holds
        // text the disk lacks, and its flush, not the conflict's end, says
        // when the disk holds the server's text again.
        this.shadowConflicted = f.active;
        this.conflictDisk = f.active ? { mtimeNs: f.disk_mtime_ns ?? null, side: f.disk_side } : undefined;
        if (f.active) this.serverDirty = true;
        if (!this.firstAttachChoice && this.firstAttachBase === null) {
          this.tab.diskConflicted = f.active;
        }
        // A save that waits for a flush gets its answer here: none comes
        // while the conflict lasts.
        this.checkFlushWaiters();
        return;
      case "removed":
        // The backing file vanished on disk. Route into the missing-file
        // machinery, once a push in flight on this socket is answered. One
        // the shadow already answers (its echo came, or another writer's
        // update passed its base) is not in doubt, and waits for nothing.
        if (this.pushInFlight && this.ws !== null && this.pushSocket === this.ws && !this.batchAnsweredByShadow()) {
          this.awaitPushThenFileWent();
        } else {
          this.fileWent();
        }
        return;
      case "error": {
        console.warn("[chan] doc session error", this.path, f.reason, f.message);
        const permanent = f.reason !== undefined && PERMANENT_ERROR_REASONS.has(f.reason);
        // An answer to the push in flight on this socket: the server
        // applied none of it, so the batch is refused, not unanswered.
        const refused = this.pushInFlight && this.ws !== null && this.pushSocket === this.ws &&
          f.reason !== undefined && PUSH_REFUSAL_REASONS.has(f.reason);
        // The push is settled first, so that a stop for good below reads a
        // session with no push in doubt and settles its line from that. The
        // refusal answers the push and says nothing of the tab's text: its
        // edits are unsent text, and a save held while it was out keeps the
        // unsaved mark, as nothing has said the text is written. A discarded
        // batch that can still land keeps its own hold. The socket the
        // server is closing is dropped before the settle, which lets an
        // editor remounted since the push attach its edits: nothing more
        // goes out on it. A refusal the session outlives takes the object's
        // text before it sends again. One it does not outlive ends save
        // ownership before the settle, so nothing installs collab on the
        // editor of a session that is stopping.
        if (refused && f.reason === "removed") {
          // The session let its file go and took none of the push, and takes
          // none until a file is back: the edits are unsent text in the tab,
          // nothing is in doubt, and the tab is missing its file, whether
          // `removed` reached this socket before the refusal or the server
          // read the push first. No dial follows: a push sent again would
          // meet the same refusal.
          this.closeSocket();
          this.endForgotUnsent = true;
          this.clearPushInFlight("settled");
          this.fileWent();
          return;
        }
        if (refused) {
          if (!permanent) this.needsSnapshot = true;
          else this.retryStopped = true;
          this.closeSocket();
          this.endForgotUnsent = true;
          this.clearPushInFlight("settled");
        }
        if (permanent) {
          if (!refused) this.attachRefused = true;
          this.stop("degraded");
          // An attach refused for good can be one that found no file.
          if (f.reason === "attach-failed") checkFileAfterRefusedAttach(this.tabId, this.path);
        } else if (refused) {
          this.onSocketClosed();
        }
        // The server closes the socket after an error frame; transient
        // reasons recover through the reconnect + snapshot path.
        return;
      }
      case "closed":
        // Registry-initiated teardown (storage reset, shutdown): stop
        // for good, classic behaviors resume. A batch given up for the
        // server's text cannot land in a session that is gone, so that
        // push is not in doubt any more. Whether the tab's text is written
        // is not this frame's to say: the unsaved mark stays as it is.
        if (this.discardedVersion !== null) {
          this.endFence();
          if (this.tab.saveError === DISCARDED_PUSH_REASON) this.tab.saveError = null;
          if (!this.batch && !this.pushInFlight) {
            this.pushOutcomeUnresolved = false;
            this.tab.unresolvedLivePush = false;
          }
        }
        this.stop("off");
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
    this.endNoFileWait();
    // Whether this snapshot comes from another server session object than
    // the versions it is about to be compared with: the shadow's on a
    // redial, the tab's on a session's first snapshot. Every number kept
    // from that other object is void here. An unanswered batch is judged
    // by text alone, and no wait on a version is kept or started. A tab that
    // holds no version (nothing read from a session) has none to compare.
    const heldVersion = this.haveSnapshot ? this.shadowVersion : this.tab.authorityVersion ?? null;
    const otherObject = heldVersion !== null &&
      versionLineage(this.haveSnapshot ? this.shadowEpoch : this.tab.authorityEpoch, epoch) === "other";
    // A push the tab left in doubt at this path can still land in the object
    // this snapshot is from (`judgePushLeftHere`).
    let leftCanLand = false;
    if (f.doc.indexOf("\r") !== -1) {
      // CodeMirror normalizes CR/CRLF on input, so client-side UTF-16
      // offsets would desync from the authority's exact text. Degrade to
      // the classic path (which has always LF-converted such files on
      // first save) rather than corrupt.
      console.warn("[chan] doc session: CRLF document, degrading", this.path);
      this.stop("degraded");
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
        // A push still in doubt at its own version is judged by its sent
        // text again, by whichever session meets it next.
        if (this.discardedVersion === null) this.tab.lastLivePushText = undefined;
      } else if (this.savedTextInDoubt && f.doc !== this.firstAttachBase) {
        // The saved text a held save left on the tab is judged as an
        // unanswered push's sent text whose base is not known, with no
        // packet left to wait for: the server holding that text says it
        // is there, and any other text is not known, so a buffer that
        // differs from the server's is kept and the person chooses.
        this.firstAttachUnknownPush = true;
      }
      leftCanLand = this.judgePushLeftHere(f.version, epoch);
    }
    const batch = this.batch;
    let keepState = false;
    let hold = this.firstAttachChoice;
    let holdReason: DocChoiceReason = hold ? this.choiceReason : "unconfirmed";
    try { flushTabEdits([this.tab]); } catch { hold = true; holdReason = "commit"; }
    // The editor's text is the tab's where collab carries it or the attach
    // found it holding the tab's text, as for a hold: one still queued for
    // its attach may not have filled yet, and its empty text is no edit.
    const local = this.view && (this.collabInstalled || !this.attachQueued)
      ? this.view.state.doc.toString()
      : lf(this.tab.content);
    // With one authority, a changed base version or text rules out the old batch.
    // Another session object rules it out whatever its version and text:
    // the sent text there means the batch landed, its base text means it
    // did not and no longer can, and anything else is not known.
    const batchBaseChanged = batch !== null &&
      (otherObject || f.version !== batch.baseVersion || f.doc !== batch.baseText);
    const onPushSocket = sameSocket || pushOwnedByThisSocket;
    // Another server object whose text is not the one the first held
    // unwritten may lack text the first took, the tab's own among it.
    const unwrittenLost = this.haveSnapshot && otherObject && f.doc !== this.shadowText.toString() &&
      (this.serverDirty || this.flushError !== null || this.shadowConflicted);
    let pendingOverride: ChangeSet | null | undefined;
    // `pendingOverride` is the editor's own unconfirmed change sets, not a
    // difference of two texts.
    let exactOverride = false;
    // The snapshot leaves the tab's text descending from its own text: it
    // rules out a batch by a text the tab's descends from.
    let descendsFromSnapshot = false;
    // An unanswered batch is judged by text against a snapshot from another
    // socket, and against one on its own socket too where no editor's collab
    // carries the text: nothing else tells which text the tab's descends from.
    // On its own socket a snapshot at the batch's base leaves its answer to
    // come there.
    if (batch && !batch.echoed && (!onPushSocket || !this.collabInstalled)) {
      if (!batchBaseChanged) {
        if (!onPushSocket) {
          keepState = this.hasBatchLineage();
          hold ||= !keepState;
        }
      } else if (batchDescendsFrom(batch, f.doc, local)) {
        pendingOverride = lineChange(f.doc, local);
        descendsFromSnapshot = true;
      } else {
        hold = true;
      }
    } else if (this.haveSnapshot && otherObject && this.tab.unresolvedLiveSave === true &&
        (this.serverDirty || this.flushError !== null || this.shadowConflicted ||
          (this.tab.unresolvedLivePush !== true && !this.pushOutcomeUnresolved)) && f.doc !== lf(this.tab.saved)) {
      // A redial of a session that holds a save over text not known written
      // meets another server object, whose text is not that text: whether
      // that object holds the edits is not known. As at a first attach, the
      // tab keeps its text and the person chooses, and nothing is rebased
      // onto the other object's text. Only a server that names its objects
      // says this is another one. A session that ends with that question
      // open leaves the mark: the question is open, and the tab's text is
      // not that object's. A tab that gave its edits up for the server's
      // text, over a batch that could still land, is held only for doubt
      // about a push, which the other object ends: it takes that object's
      // text, unless the text it gave its edits up for was itself not
      // written (unwritten, a write error, a disk conflict).
      hold = true;
    } else if (this.view && this.collabInstalled) {
      const synced = this.editorSyncedVersion();
      const sameText = f.doc === this.shadowText.toString();
      keepState = !otherObject && sameText && f.version === this.shadowVersion && synced === this.shadowVersion;
      if (!keepState) {
        // The editor's unconfirmed edits, sent or not, go over the snapshot
        // only as the change sets they are, where its text is the shadow's
        // and the editor has taken the shadow in. A change learned as text is
        // not mapped: where the text changed, or the editor is not at the
        // shadow, the edits stay in the editor and the person chooses which
        // text to keep. An editor whose text is the snapshot's already takes
        // it, and so does one with no unconfirmed edit, unless the snapshot is
        // of another object that may lack text the first had not written.
        try {
          if (synced === null) throw new Error("collab is not installed on the editor");
          const pending = sendableUpdates(this.view.state);
          if (local === f.doc || (pending.length === 0 && !unwrittenLost)) {
            pendingOverride = null;
          } else if (pending.length === 0) {
            if (!hold) holdReason = "first_attach";
            hold = true;
          } else if (!sameText || synced !== this.shadowVersion) {
            if (!hold) holdReason = "combine";
            hold = true;
          } else {
            let combined = ChangeSet.empty(this.shadowText.length);
            for (const u of pending) combined = combined.compose(u.changes);
            pendingOverride = combined;
            exactOverride = true;
          }
        } catch (e) {
          console.warn("[chan] doc resync: the editor's edits could not be read, holding them", e);
          hold = true;
          holdReason = "combine";
        }
      }
    } else if (unwrittenLost && local !== f.doc) {
      // No editor carries the tab's text (none is bound, or the bound one is
      // still filling), and another object whose text differs from it may
      // lack text the first held unwritten: as for an editor above, the tab
      // keeps its text and the unsaved mark, and the person chooses. The
      // question is about combining edits where the tab holds text past the
      // base an unbind recorded, or that base was not proved, and a first
      // attach's otherwise.
      const base = this.unboundBase;
      if (!hold) holdReason = base !== null && (!base.proved || local !== base.text) ? "combine" : "first_attach";
      hold = true;
    }
    this.shadowText = Text.of(f.doc.split("\n"));
    this.shadowVersion = f.version;
    this.shadowEpoch = epoch;
    this.shadowMtimeNs = f.mtime_ns ?? null;
    // A conflict the snapshot reports takes the disk side the snapshot names
    // with it, its time and its name; one that names none (a server of the
    // previous release) keeps the side a conflict frame named for it, and a
    // snapshot with no conflict drops it.
    if (f.conflicted !== true) this.conflictDisk = undefined;
    else if (f.conflict_disk_mtime_ns !== undefined) this.conflictDisk = { mtimeNs: f.conflict_disk_mtime_ns, side: f.conflict_disk_side };
    this.shadowConflicted = f.conflicted ?? false;
    this.noteDiskStat(f.mtime_ns, f.size);
    this.haveSnapshot = true;
    this.snapshotSocket = this.ws;
    this.awaitingInitialSnapshot = false;
    this.awaitingAnswer = false;
    this.resumedAnswerOpen = false;
    this.lastWordOutdated = false;
    this.answerTimedOut = false;
    this.needsSnapshot = false;
    this.clearAttachTimer();
    this.onChannelUp();
    // A fence set for a push left at this path is this object's own, whatever
    // object the tab names as its base.
    if (this.discardedVersion !== null && ((otherObject && !leftCanLand) || f.version !== this.discardedVersion)) {
      this.endFence();
      if (!this.batch && !this.pushInFlight) this.pushOutcomeUnresolved = false;
    }
    if (this.discardedVersion === null && this.tab.saveError === DISCARDED_PUSH_REASON) this.tab.saveError = null;
    if (batchBaseChanged) {
      if (onPushSocket) {
        // One socket is one server object, whose versions only move on. A
        // snapshot past the batch's base, on the socket the batch went out on
        // or on one that already sent a snapshot while the batch waited, says
        // the batch cannot land at its version on that object: it is answered
        // stale, if at all. Its outcome is settled, so no end leaves it
        // unanswered and no later session waits on it.
        this.endForgotUnsent = !batch.echoed;
        this.forgetBatch();
      } else {
        this.batch = null;
      }
    }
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
    if (!f.dirty) this.endFlushError();
    this.cursors.clear();
    for (const c of f.cursors) {
      this.cursors.set(c.id, { w: c.w, anchor: c.anchor, head: c.head, version: c.version });
    }
    // A tab whose text is the snapshot's holds no edit of its own the server
    // has not taken.
    if (!hold && local === f.doc) this.endForgotUnsent = false;
    if (hold) {
      // A batch whose text no editor's collab carries names the base that
      // text descends from before the choice holds it.
      if (batch && !this.collabInstalled) this.nameDescentBase(batch);
      this.holdLocalText(holdReason);
    } else if (keepState) {
      this.stampShadow();
      this.tab.diskConflicted = this.shadowConflicted;
      this.promoteIfChannelUp();
      this.maybePush();
    } else if (this.collabInstalled) {
      // The tab names the snapshot once the editor has taken it in. An attach
      // that holds the editor's text instead (its history cannot be mapped)
      // leaves the tab naming the shadow that text descends from.
      this.tryAttach(pendingOverride, false, exactOverride);
    } else if (this.firstAttachBase !== null) {
      this.tryAttach();
    } else {
      // No editor carries the tab's text: it keeps naming the base that text
      // descends from, and the next bind judges from that base. Where this
      // snapshot ruled out a batch by a text the tab's descends from, the
      // snapshot is that base, proved. With neither a batch nor a recorded
      // base, the tab's own is the last one proved, and the bind asks.
      if (this.batch === null && this.unboundBase === null) {
        this.unboundBase = { ...(descendsFromSnapshot ? this.shadowBase() : this.tabBase()), proved: descendsFromSnapshot };
        if (descendsFromSnapshot) this.nameBase(this.unboundBase);
      }
      this.tab.diskConflicted = this.shadowConflicted;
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
    this.endMarkWhereWritten();
    this.checkFlushWaiters();
  }

  /// No resolution's request is out for this session's path any more
  /// (`resolutionsOut`): what was held goes.
  resolutionSettled(): void {
    this.maybePush();
    this.checkFlushWaiters();
  }

  /// The version and server object of the last word this session heard, or
  /// null before its first snapshot, a session that has stopped included:
  /// whether it has heard text from the server that a tab naming no version
  /// of its own has not shown (`chosenOnTab`).
  /// The disk side this session's conflict named, its time and its name,
  /// while the session holds one: what an Overwrite of the disk decides
  /// over. Its time is null where the conflict is over a file that is gone;
  /// undefined with no conflict or one no frame has named.
  diskConflictAt(): ConflictDisk | undefined {
    return this.shadowConflicted ? this.conflictDisk : undefined;
  }

  /// A read of the path named the disk side the server's conflict holds
  /// now. The read can be ahead of the frame that tells the session of a
  /// side the conflict took in, so the freshest word, a frame's or a read's,
  /// is what an Overwrite decides over.
  heardConflictDisk(disk: ConflictDisk): void {
    this.conflictDisk = disk;
  }

  heardAt(): { version: number; epoch: string | null } | null {
    if (!this.haveSnapshot) return null;
    return { version: this.shadowVersion, epoch: this.shadowEpoch };
  }

  /// Resolve the first-snapshot choice through this session's existing
  /// collab channel. The prompt's click is the only path that permits a
  /// pending diff over a changed authority.
  firstAttachChoicePending(): boolean {
    return this.firstAttachChoice;
  }

  /// The tab is about to take the file's text through a conflict's
  /// resolution, which runs no load: the answer of the resolve route
  /// replaces the buffer right after this returns. Whatever this session
  /// held for the text that goes is void, in every state: its shadow is
  /// of a document the server has just replaced, a choice between two
  /// texts has neither left, and what it kept of the old buffer (why a
  /// choice was held, a batch sent from it, a hold or a write error over
  /// it) must not be held against the text the tab takes, except the doubt
  /// over a push that can still land and write its text to the file. So the session
  /// gives all of that up and lets go of the editor before the
  /// replacement, which would otherwise be an edit of this tab's to push
  /// over the text the server took from the disk, and takes a snapshot
  /// afterwards, judged as a first attach from the text the tab then
  /// has. Its last view of the server (the shadow, the dirty flag, the
  /// conflict) is of the document that went, so it is dropped too: until
  /// that snapshot the session knows the server's text as the session
  /// before a first snapshot does, by the tab's saved text, which
  /// `takeResolvedText` names from the resolve route's answer. The redial
  /// runs in the next microtask, after the caller has adopted the answer. A
  /// load resets a session the other way: it releases the session before it
  /// reads.
  resetForDiskText(): void {
    if (!this.ownsSaves()) return;
    this.endFirstAttachChoice();
    // Nothing held for the buffer the person gave up takes part in the
    // judgment of the next snapshot, or of the next session's: not the
    // reasons a choice was held open for, not a batch sent from that
    // buffer, not doubt over its text (doubt that came with the tab
    // included) or a write error. A push that can still land is another
    // matter: the reload moves the document's version only where the disk's
    // text differs from the server's, so a push the shadow has not answered,
    // or one given up before whose fence stands, can land after it and
    // write its text to the file. Its doubt stays, as a fence at the version
    // it can land at, and holds the classic save past this session's end,
    // until the server's version leaves that one: the resolve route's
    // answer, the next snapshot or an update. Landed, it reaches this tab as
    // the server's text, like any other writer's edit.
    const batch = this.batch;
    const landable = this.discardedVersion !== null
      ? { version: this.discardedVersion, epoch: this.shadowEpoch }
      : batch !== null && !this.batchAnsweredByShadow() ? { version: batch.baseVersion, epoch: batch.baseEpoch } : null;
    this.firstAttachMustHold = false;
    this.firstAttachUnknownPush = false;
    this.overwriteHeldBase = null;
    this.choiceReason = "first_attach";
    this.discardedVersion = landable?.version ?? null;
    this.batch = null;
    this.clearPushInFlight("settled");
    // The buffer that held edits no push carried goes, and so does the base
    // it descended from.
    this.endForgotUnsent = false;
    this.unboundBase = null;
    this.flushError = null;
    this.answerTimedOut = false;
    this.savedTextInDoubt = false;
    this.serverDirty = false;
    this.shadowConflicted = false;
    this.conflictDisk = undefined;
    this.shadowText = Text.empty;
    this.haveSnapshot = false;
    this.firstAttachBase = null;
    if (this.view && this.slot && this.collabInstalled) {
      this.view.dispatch({ effects: this.slot.reconfigure([]) });
      this.collabInstalled = false;
    }
    queueMicrotask(() => {
      if (!this.ownsSaves() || registry.get(this.tabId) !== this) return;
      // The answer names the version the reload left the server at. Another
      // object, or a version past the one the push can land at, says it
      // cannot land there any more.
      if (landable !== null && this.discardedVersion === landable.version) {
        const version = this.tab.authorityVersion ?? null;
        if (versionLineage(landable.epoch, this.tab.authorityEpoch) === "other" ||
            (version !== null && version !== landable.version)) {
          this.endFence();
          if (!this.batch && !this.pushInFlight) {
            this.pushOutcomeUnresolved = false;
            this.tab.unresolvedLivePush = false;
          }
        }
      }
      this.firstAttachBase = lf(this.tab.saved);
      this.hardResync();
    });
  }

  /// The answer of a disk conflict's resolution, which kept the text `took`
  /// names. The disk's reaches the tab only from here: `resetForDiskText`
  /// took collab off the editor first, so no frame of this session brings it
  /// and the replacement is no edit of the tab's to send. The answer is the
  /// text the person chose, so it is the base the tab's text descends from,
  /// named through the one gate, and the snapshot `resetForDiskText` takes is
  /// judged from it; it is the file's text, so the mark of the buffer it
  /// replaces ends, as at a load's install. So does the tab's mark of a push
  /// that buffer sent: `resetForDiskText` kept the doubt over one that can
  /// still land as this session's fence, which this session judges and its
  /// end writes back to the tab, and the tab's own mark is what a session
  /// that has not had its first snapshot reads as a push of an earlier
  /// session's, so left standing it would hold this session's own push
  /// against the snapshot that reset asked for. The server's own text needs
  /// neither: where an editor carries the tab's text through collab, the
  /// session's frames bring that text, the editor's unconfirmed edits stay on
  /// it and are sent, and the shadow is named as it moves; where none does,
  /// the tab goes on naming the base its text descends from, which the next
  /// bind judges. The tab keeps its own text then, so its mark ends only
  /// where the session knows that text written, as a choice's does, and
  /// otherwise at the flush or snapshot that says so; a push in doubt stays
  /// in doubt for the next snapshot to judge.
  takeResolvedText(answer: ResolvedText, took: ResolutionTook): void {
    if (took === "server") {
      // The answer says what the server held when it resolved, and it can
      // reach the page after frames the server sent later: another conflict
      // with the disk at the version the answer names, or one a later server
      // object holds. A session that has heard the server knows its conflict
      // from the socket, which says the resolution's end too, so the tab's
      // conflict is the session's word and never the answer's. That word is
      // on the tab only once the first attach is judged, as a `conflict`
      // frame's is.
      if (this.haveSnapshot) {
        this.tab.diskConflicted = !this.firstAttachChoice && this.firstAttachBase === null && this.shadowConflicted;
      }
      if (this.textKnownWritten()) endUnsavedMark(this.tab, "chosen");
      return;
    }
    this.tab.content = answer.content;
    this.nameBase({ text: lf(answer.content), version: answer.version, epoch: answer.epoch, mtimeNs: answer.mtimeNs });
    endUnsavedMark(this.tab, "chosen");
    this.tab.unresolvedLivePush = false;
  }

  chooseFirstAttach(action: "reload" | "overwrite"): boolean {
    if (!this.firstAttachChoice) return false;
    // A read-only tab sends nothing, so it cannot put its text over the
    // server's: the question stays open, and says why.
    if (action === "overwrite" && this.isReadOnlyAttach()) {
      this.tab.saveError = FIRST_ATTACH_READ_ONLY_REASON;
      showFirstAttachConflict(this.tab);
      return true;
    }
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
    if (action === "overwrite" && this.overwriteTakesOthersText(authority)) return true;
    if (action === "reload") {
      this.batch = null;
      this.clearPushInFlight("settled");
      // The tab takes the server's text: no edit of its own is left unsent.
      this.endForgotUnsent = false;
    }
    this.endFirstAttachChoice();
    this.firstAttachBase = authority;
    this.firstAttachMustHold = false;
    this.firstAttachUnknownPush = false;
    // The attach names the server's text, and only once it holds: an
    // Overwrite whose editor commit or history fails leaves the question open
    // over the base the tab named before it.
    if (action === "reload") {
      this.overwriteHeldBase = null;
      this.tab.content = authority;
      // Reload discards pending editor input, including a commit hook that
      // throws. Replace the view from the authority without reading it first.
      this.tryAttach(null, true);
    } else {
      this.overwriteHeldBase = this.tabBase();
      this.tryAttach();
      // An overwrite that built no edit (the tab's text is the server's) has
      // nothing to confirm, and the tab names the server's text at once.
      if (this.textBuilt === null || !this.collabInstalled) {
        this.overwriteHeldBase = null;
        this.stampShadow();
      }
    }
    // Overwrite over a text equal to the server's leaves no edit unsent: the
    // edits a stale or refused push left in the tab are the server's text.
    if (action === "overwrite" && !this.holdsUnsentText()) this.endForgotUnsent = false;
    // The text chosen, the server's or the tab's own, ends the mark where it
    // is known written: Overwrite over a text equal to the server's sends
    // nothing and gets no flush frame. Otherwise the server's flush ends it.
    if (this.textKnownWritten()) endUnsavedMark(this.tab, "chosen");
    if (this.discardedVersion !== null) {
      withholdUnresolvedLiveSave(this.tab);
      this.tab.saveError = DISCARDED_PUSH_REASON;
    }
    if (!this.view) this.promoteIfChannelUp();
    return true;
  }

  /// Whether Overwrite server text, over `authority`, waits for the person's
  /// answer to a question of its own, which this asks. The overwrite takes
  /// out every line of the server's text the tab's text lacks, and the
  /// choice's words call those other people's edits. Where another tab of
  /// this page at the path shows such a line, it can be the person's own,
  /// typed there and taken by the server and not yet written: the overwrite
  /// takes it out of the document, and that tab's session takes it out of
  /// that tab, so nothing keeps it. So the person is asked first, naming
  /// that, and a yes holds only over the two texts it was asked over: one
  /// that has moved since asks again.
  private overwriteTakesOthersText(authority: string): boolean {
    const text = this.view ? this.view.state.doc.toString() : lf(this.tab.content);
    const allowed = this.overwriteOverOthersAllowed;
    this.overwriteOverOthersAllowed = null;
    if (allowed !== null && allowed.authority === authority && allowed.text === text) return false;
    const taken = linesTakenOut(authority, text);
    if (taken.length === 0) return false;
    const shown = new Set<string>();
    for (const { tabId } of tabsForPath(this.path)) {
      if (tabId === this.tabId) continue;
      const other = liveFileTabById(tabId);
      if (other) for (const line of lf(other.content).split("\n")) shown.add(line);
    }
    if (!taken.some((line) => shown.has(line))) return false;
    void this.askOverwriteOverOtherTabs(authority, text);
    return true;
  }

  /// Ask whether Overwrite server text may take out text another tab of this
  /// page shows, and on a yes make the choice again, over the same two texts.
  /// A no, or a choice that ended meanwhile, sends nothing; the question the
  /// choice asks stays open where it still stands.
  private async askOverwriteOverOtherTabs(authority: string, text: string): Promise<void> {
    const ok = await uiConfirm({
      title: "Overwrite server text?",
      message: "The live document holds text that another tab of this file shows, and Overwrite server text takes it out of both. That text may not be saved anywhere else.",
      confirmLabel: "Overwrite server text (remove that text)",
      destructive: true,
    });
    if (registry.get(this.tabId) !== this || !this.firstAttachChoice) return;
    if (!ok) {
      showFirstAttachConflict(this.tab);
      return;
    }
    this.overwriteOverOthersAllowed = { authority, text };
    this.chooseFirstAttach("overwrite");
  }

  /// Judge, at this session's first snapshot, a push the tab left in doubt at
  /// this path before a rename took it away (`pushesLeftBehind`), and say
  /// whether it can still land. The session the tab had at the path it went
  /// to met another server object and ended the tab's own mark of the push,
  /// which could not land there. The object it was sent to stayed here. Where
  /// this snapshot is from that object, still at the version the push can
  /// land at, the push may arrive yet, so a tab that holds text past its base
  /// attaches none of it: its text holds the edit the push carries, and sent
  /// again beside a push that then lands the edit would be in the document
  /// twice. The tab keeps its text and asks, with the wait on that version a
  /// push in doubt at its own version has (`discardedVersion`), and names the
  /// push's text again for whichever session meets it next. Any other answer
  /// ends the record: an object past that version answers the push stale if
  /// it arrives, another object means the first is gone, and a tab that holds
  /// nothing past its base takes the server's text and has nothing of the
  /// push's to send.
  private judgePushLeftHere(version: number, epoch: string | null): boolean {
    const left = this.tab.pushesLeftBehind?.find((p) => p.path === this.path);
    if (left === undefined) return false;
    if (versionLineage(left.epoch, epoch) !== "other" && version === left.version &&
        lf(this.tab.content) !== this.firstAttachBase) {
      this.firstAttachMustHold = true;
      if (this.choiceReason !== "commit") this.choiceReason = "unconfirmed";
      this.discardedVersion = left.version;
      this.tab.lastLivePushText = left.sent;
      return true;
    }
    const others = this.tab.pushesLeftBehind!.filter((p) => p !== left);
    this.tab.pushesLeftBehind = others.length > 0 ? others : undefined;
    return false;
  }

  /// End the wait on a discarded push that could still land: the server's
  /// document left the version it could land at, another object serves the
  /// path, or the session's object is gone. The push is answered, so the
  /// record a rename left of it at this path ends too: left on the tab, a
  /// later session here would read it again, and against a server that names
  /// no object it would match a session built again at that number.
  private endFence(): void {
    this.discardedVersion = null;
    const left = this.tab.pushesLeftBehind;
    if (left === undefined) return;
    const others = left.filter((p) => p.path !== this.path);
    if (others.length !== left.length) this.tab.pushesLeftBehind = others.length > 0 ? others : undefined;
  }

  private endFirstAttachChoice(): void {
    if (!this.firstAttachChoice) return;
    this.firstAttachChoice = false;
    this.overwriteOverOthersAllowed = null;
    this.answerTimedOut = false;
    // A write error the server reported while the choice was open stands
    // past it, and is the line from here.
    if (this.tab.saveError === FIRST_ATTACH_CHOICE_REASON ||
        this.tab.saveError === FIRST_ATTACH_RECONNECT_REASON ||
        this.tab.saveError === FIRST_ATTACH_READ_ONLY_REASON ||
        this.tab.saveError === FIRST_ATTACH_WAIT_REASON) {
      this.tab.saveError = this.flushError;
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
      this.endFence();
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
    const judging = this.firstAttachBase !== null && !this.collabInstalled;
    if (judging) this.tryAttach();
    if (this.view && hadCollab && this.collabInstalled && !this.firstAttachChoice) {
      if (parsed.length > 0 && parsed[0]!.clientID !== this.textBuilt && this.holdsTextBuiltEdit() &&
          this.touchesTextBuiltEdit(parsed)) {
        // Another writer's update, before the echo of an edit built from two
        // texts, to the lines that edit replaces: the editor takes none of
        // it, since taking it would map the edit under it.
        if (this.view.state.doc.toString() === this.shadowText.toString()) {
          // The update made the server's text the editor's, as the tab's own
          // write of that text over the files route does when it lands after
          // the attach: the editor holds nothing of its own past it, so it
          // attaches at the shadow with nothing to send and nothing asked.
          this.tryAttach(null);
        } else {
          // The shadow has moved, the tab goes on naming the text the edit
          // was built from, and the person chooses. That text is the shadow
          // the editor had taken in: the push's own base, or a later one
          // where updates that touched nothing of the edit came first. The
          // push's answer names it as the base the text descends from.
          if (this.batch && this.batch.remountBase === undefined) this.batch.remountBase = this.tabBase();
          this.holdLocalText("combine");
        }
      } else {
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
        // The server confirms a client's updates in the order it sent them,
        // so the first echo confirms the edit built from two texts.
        if (this.textBuilt !== null && parsed.some((u) => u.clientID === this.textBuilt)) {
          this.textBuilt = null;
          // The overwrite's edit is the server's now: the tab names the text
          // it took from here (`stampShadow` below).
          this.overwriteHeldBase = null;
        }
      }
    }
    // The tab names the shadow as its saved text once the editor that
    // carries its text has taken the update in, so an update the editor
    // could not take leaves the tab naming the last text it did. A tab whose
    // text no editor carries keeps naming the base that text descends from,
    // as a choice's does.
    this.stampShadow();
    if (this.staleLatch !== null && this.shadowVersion >= this.staleLatch) {
      this.staleLatch = null;
      this.maybePush();
    }
    this.checkFlushWaiters();
    return true;
  }

  /// The server says its text is written: a write error it reported, or
  /// one a held save came to this session with, is over.
  private endFlushError(): void {
    if (this.flushError !== null && this.tab.saveError === this.flushError) {
      this.tab.saveError = null;
    }
    this.flushError = null;
  }

  private onFlush(f: Extract<ServerFrame, { type: "flush" }>): void {
    if (f.error !== undefined) {
      // Repeated flush failure server-side; the session stays alive
      // (data safe in memory and on every client), so the editor stays
      // and the save line says the file lacks it. The server holds text
      // it could not write, whatever the page last heard of its dirty
      // flag, and the tab is marked unsaved whether or not a save waits:
      // a session that ends from here leaves it unsaved, and only a write
      // known to land, the person's choice or an accepted save over the
      // files route ends the mark. A save that waits is held with this
      // reason: the session stays attached and keeps it.
      this.flushError = `${WRITE_ERROR_PREFIX}${f.error})`;
      if (f.dirty) this.serverDirty = true;
      // An open choice keeps its line, as the server writes nothing of the
      // tab's text until the person chooses (an attach's answer says a
      // standing error again right after the snapshot that opened it); the
      // error is the line once the choice ends (`endFirstAttachChoice`).
      withholdLiveSave(this.tab, this.firstAttachChoice ? this.tab.saveError ?? this.flushError : this.flushError);
      this.settleFlushWaiters("write-error");
      return;
    }
    this.endFlushError();
    this.serverDirty = f.dirty;
    if (f.mtime_ns !== undefined) {
      this.shadowMtimeNs = f.mtime_ns;
      // The time of the server's write is the file's time for the server's
      // text, which a tab no editor carries, or one held for a choice, does
      // not name: it goes on naming the time of the base its text descends
      // from.
      this.renameShadow();
      this.noteDiskStat(f.mtime_ns, f.size);
    } else if (!f.dirty) {
      // chan-server leaves the time out where it holds none: a clean word
      // with no file time is a session whose file went (`removed` follows,
      // said again after an attach's answer), which writes nothing.
      this.shadowMtimeNs = null;
    }
    this.endMarkWhereWritten();
    this.checkFlushWaiters();
  }

  // ---- state mirroring -----------------------------------------------------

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

  /// The sentence for a save this session has not confirmed, from the
  /// state of its channel now.
  unconfirmedReason(): string {
    return this.retryStopped
      // A push of this session's that got no answer, or edits the server
      // answered stale, or the write of text the server did take.
      ? this.pushOutcomeUnresolved || this.tab.unresolvedLivePush
        ? DOC_SAVE_SENTENCES.stopped
        : this.endedUnconfirmedReason()
      // Nothing of a read-only tab's text is sent, whatever the channel.
      : this.isReadOnlyAttach() && !this.pushOutcomeUnresolved && this.holdsUnsentText()
        ? DOC_SAVE_SENTENCES.readOnlyUnsent
      // Text no push carries, on an open socket the server has answered,
      // goes out only from an editor collab is installed on, and none is.
      : !this.pushOutcomeUnresolved && !this.firstAttachChoice && this.haveSnapshot && !this.awaitingInitialSnapshot &&
          this.ws !== null && this.ws.readyState === WebSocket.OPEN &&
          !(this.view && this.collabInstalled) && this.holdsUnsentText()
        ? DOC_SAVE_SENTENCES.waitingForEditor
      : this.answerTimedOut
        ? DOC_SAVE_SENTENCES.timedOut
        // A socket that has not opened is still the redial, whatever the dial
        // waits for: a resume against a server that names no object waits for
        // no answer. A push in doubt is said to be checked meanwhile.
        : this.ws === null || (this.ws.readyState !== WebSocket.OPEN && !this.pushOutcomeUnresolved)
          ? DOC_SAVE_SENTENCES.disconnected
          : this.serverDirty && !this.pushOutcomeUnresolved && !this.awaitingInitialSnapshot
            ? DOC_SAVE_SENTENCES.waitingForDisk
            : this.awaitingInitialSnapshot && !this.pushOutcomeUnresolved
              ? DOC_SAVE_SENTENCES.disconnected
              : DOC_SAVE_SENTENCES.checking;
  }

  private mirror(): void {
    if (this.closedByUs) return;
    const saveUnconfirmedReason = this.unconfirmedReason();
    setTabDocState(this.tab, {
      state: this.status,
      peers: this.peers(),
      firstAttachChoice: this.firstAttachChoice,
      choiceReason: this.firstAttachChoice ? this.choiceReason : undefined,
      answerTimedOut: this.answerTimedOut && !this.retryStopped,
      saveUnconfirmedReason,
    });
    // A held save's line follows the channel: the wait for an editor too,
    // which a lost socket turns into a wait for the redial.
    const line = this.tab.saveError;
    if (line?.startsWith("Save unconfirmed:") || (line === WAITING_FOR_EDITOR_REASON && this.tab.unresolvedLiveSave === true)) {
      this.tab.saveError = saveUnconfirmedReason;
    }
  }

  /// Text in the tab that no push carries yet. With no editor attached it
  /// is the buffer against the server's text, and against the tab's saved
  /// text until a first snapshot has brought the server's: the shadow is
  /// empty before that, and a buffer equal to its saved text holds
  /// nothing of its own.
  private holdsUnsentText(): boolean {
    if (this.pushInFlight) return false;
    if (this.view && this.collabInstalled) return sendableUpdates(this.view.state).length > 0;
    const base = this.haveSnapshot ? this.shadowText.toString() : lf(this.tab.saved);
    return lf(this.tab.content) !== base;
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
      // Stopped for good mid-wait: the save is the classic path's now.
      this.settleFlushWaiters("stopped");
      return;
    }
    if (this.status === "degraded") {
      // Past the reconnect grace or the snapshot bound there is no channel
      // a save could expect an answer on within its window. The save is
      // held now, and the redial that is still running completes it.
      this.settleFlushWaiters("syncing");
      return;
    }
    if (this.status !== "attached" || this.awaitingInitialSnapshot) return;
    if (this.shadowConflicted) {
      // The server writes nothing while it holds a disk conflict, so no
      // flush frame will answer this wait. What the tab has not sent
      // still goes to the authority, which takes pushes through one.
      this.maybePush();
      this.settleFlushWaiters("conflict");
      return;
    }
    if (!this.allLocalConfirmed() || this.serverDirty) {
      this.maybePush();
      return;
    }
    // A write error the server reported answers the save, whatever its last
    // dirty flag said.
    if (this.flushError !== null) {
      this.settleFlushWaiters("write-error");
      return;
    }
    // Flushed ends the unsaved mark as a text known written, so it is
    // answered only by the one test of that: a push still in doubt, with no
    // editor bound to count it, waits for its answer, and a save across a
    // lost socket waits for the answer to come whole, which says what the
    // server holds now: a socket that opened, or the answer's first frame,
    // says nothing of a conflict or a write since the last socket was lost.
    if (!this.textKnownWritten()) return;
    this.settleFlushWaiters("flushed");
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
    this.disposeWake?.();
    this.disposeWake = null;
    this.disposeTransportReplaced?.();
    this.disposeTransportReplaced = null;
    if (this.releaseTimer !== null) clearTimeout(this.releaseTimer);
    this.releaseTimer = null;
    this.clearReconnectTimer();
    this.clearAttachTimer();
    this.clearCursorTimer();
    // A release ends the wait of a `removed` for its push's answer: the file
    // is gone all the same, and the end names nothing on a missing tab.
    if (this.removedTimer !== null) this.fileWent();
    this.endSession();
    // A save that waits on a released session is the classic path's.
    this.settleFlushWaiters("stopped");
    this.view = null;
    this.slot = null;
    this.collabInstalled = false;
    this.cursors.clear();
    registry.delete(this.tabId);
    this.settleSaveLineAtEnd();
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
  // A tab the layout closed takes no session, whoever asks for one.
  if (draftHoldsClosedFileTab(tab.id)) return null;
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
  // A classic conflict's question is about a write the tab can no longer
  // make: from here the session is the tab's one writer, and its first
  // snapshot judges the tab's text against the server's. The dialog does
  // not outlive the change, or its Overwrite would adopt a token for a
  // write beside the session.
  if (conflictDialog.open && conflictDialog.kind === "classic" && conflictDialog.tabId === tab.id) {
    dismissConflict();
  }
  const session = new DocSession(tab);
  registry.set(tab.id, session);
  return session;
}

/// Release the session for `tabId`. Lingers by default (editor remount);
/// immediate for tab close, rename rekey, and file discard.
export function releaseDocSession(
  tabId: string,
  opts?: { immediate?: boolean; leavingPath?: boolean },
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
  resolutionsOut.clear();
  writtenBeforeLoss.clear();
  serverSupportsDocSync = null;
}

// ---- tabs.svelte.ts hooks ---------------------------------------------------
// Registered at module load (FileEditorTab imports this module with the
// app); the classic save path runs unhooked until then, which is correct
// because no session can exist before this module loads.

/// Refuse a save the session cannot take to the server as things stand,
/// with the reason on the save line: a choice between two texts is open, a
/// first attach waits for an editor to push from, or a discarded batch can
/// still land. True when the save was refused. A refused save is held as
/// any save the session keeps is: the tab is marked unsaved until its text
/// is known written, the person chooses, or a save over the files route
/// lands, so undoing the edits that were to be saved does not make it read
/// saved over a file that may lack its text.
function refuseSave(session: DocSession, t: FileTab): boolean {
  // The object handed in can be one a move has since replaced in the
  // layout: the reason goes where it is shown and kept.
  const live = liveFileTabById(t.id) ?? t;
  if (session.firstAttachChoicePending()) {
    withholdLiveSave(live, FIRST_ATTACH_CHOICE_REASON);
    showFirstAttachConflict(live);
    return true;
  }
  if (session.waitingForEditorAttach()) {
    // The session's own sentence for the wait: for an editor to push from
    // on an open socket, for the redial on a lost one.
    withholdLiveSave(live, session.unconfirmedReason());
    return true;
  }
  if (session.isHoldingDiscardedBatch()) {
    withholdUnresolvedLiveSave(live);
    live.saveError = DISCARDED_PUSH_REASON;
    return true;
  }
  return false;
}

registerLiveSessionKind({
  async save(t: FileTab) {
    const session = registry.get(t.id);
    // No session, or one that has stopped for good: the classic path's.
    if (!session || !session.ownsSaves()) return "classic";
    if (refuseSave(session, t)) return "refused";
    const outcome = await session.flush();
    if (outcome === "flushed") return "saved";
    // The session stopped for good or was released while the save waited:
    // the classic path takes this save in the same call.
    if (outcome === "stopped" || !session.ownsSaves()) return "classic";
    // The wait can take seconds, and a move in it replaces the tab object.
    const live = liveFileTabById(t.id) ?? t;
    // What refuses a save before the wait refuses one that met it during
    // the wait.
    if (refuseSave(session, live)) return "refused";
    // Every other outcome leaves the session the tab's one writer: the
    // save is held, with its reason, and nothing is written another way.
    session.holdSave(outcome);
    return "held";
  },
  release(tabId: string, immediate: boolean, leavingPath?: boolean) {
    releaseDocSession(tabId, { immediate, leavingPath });
  },
  resolving(path: string, out: boolean) {
    resolutionOutAt(path, out);
  },
  ownMoveEnded(source: string) {
    for (const session of [...registry.values()]) if (isAtOrUnder(session.path, source)) session.ownMoveEnded();
  },
  heard(tabId: string) {
    return registry.get(tabId)?.heardAt() ?? null;
  },
  diskConflictAt(tabId: string) {
    return registry.get(tabId)?.diskConflictAt();
  },
  readConflictDisk(path: string, disk: ConflictDisk) {
    for (const session of registry.values()) if (session.path === path) session.heardConflictDisk(disk);
  },
  // True in every state of a session that has not stopped for good,
  // whatever its socket's state.
  savePaused(tabId: string) {
    return registry.get(tabId)?.ownsSaves() ?? false;
  },
  unflushed(tabId: string) {
    return registry.get(tabId)?.hasUnflushedState() ?? false;
  },
  // No classic write of the tab's text lands while a document session
  // lives, so there is none for it to recover from.
  fallbackSaved() {},
  // A document session holds nothing of the buffer outside the editor,
  // whose text the resolution's answer replaces; what it holds of the
  // document that went is reset.
  tookDisk(tabId: string) {
    registry.get(tabId)?.resetForDiskText();
  },
  // A session that holds the tab's saves is its one writer, and the base a
  // tab names is written only by its gate.
  tookResolution(tabId: string, answer: ResolvedText, took: ResolutionTook) {
    const session = registry.get(tabId);
    if (!session || !session.ownsSaves()) return false;
    session.takeResolvedText(answer, took);
    return true;
  },
  firstAttachChoice(tabId: string, action: "reload" | "overwrite") {
    return registry.get(tabId)?.chooseFirstAttach(action) ?? false;
  },
});
