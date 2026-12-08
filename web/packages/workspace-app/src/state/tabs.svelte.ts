// Tab + pane state.
//
// The layout is a binary split tree of panes. Each pane holds an ordered list
// of tabs and an active tab id. Splits can be horizontal or vertical and
// nested arbitrarily.

import { flushSync, untrack } from "svelte";
import { SvelteMap, SvelteSet } from "svelte/reactivity";
import { privacy } from "@chan/web-shared/privacy";
import { programSummary, programVisual, type ProgramStatus } from "./programStatus";
import type { TmuxConsent } from "./tmuxConsent";
import type { TmuxPaneRef } from "./tmux";
import type { TerminalProgram } from "./terminalProgram";
import { api, sessionWindowId, usesStandaloneFiles, type ChosenOver, type ConflictDisk } from "../api/client";
import { ApiError, apiErrorCode, errorText } from "../api/errors";
import {
  clientPathOf,
  displayPath,
  isDraftClientPath,
  persistedPath,
  revivedPath,
} from "../api/fileIdentity";
import type {
  DraftPromoteResponse,
  FileResponse,
  FileWriteResponse,
  TerminalRosterEntry,
} from "../api/types";
import type { FindRange } from "../editor/find";
import {
  renderedCaretForSourceCaret,
  sourceCaretForRenderedCaret,
} from "../editor/caret_mapping";
import { stripTrailingWhitespaceText } from "../editor/tools";
import { parseSlidesSpec } from "../editor/slides";
import { forgetLinkKinds } from "../editor/widgets/wikilink";
import { dirsAbove } from "../graph/indexingSpine";
import { openedForPath, selectionOfScope } from "../graph/selectionView";
import { uiConfirm } from "./confirm.svelte";
import { windowCaps } from "./windowCaps";
import { filesContext } from "./fileContext.svelte";
import { editorToolsPrefs } from "./editorTools.svelte";
import { classifyPath, isCsv, isEditableText, isExcalidraw, isJson } from "./fileTypes";
import { basename } from "./format";
import type { FileKind } from "./kinds";
import {
  createTerminalKeyboardProtocolState,
  resetTerminalKeyboardProtocolState,
  restoreKeyboardProtocolState,
  serializeKeyboardProtocolState,
  type SerializedKeyboardProtocolState,
  type TerminalKeyboardProtocolState,
} from "../terminal/keymap";
import { isMobileTouchHost } from "../terminal/mobileKeyboard";
import type { SubmitAgent } from "../terminal/submitMode";
import { notify, statusShows } from "./notify.svelte";
import {
  isRichPromptToolbarOpen,
  isRichPromptVisible,
  setRichPromptToolbarOpen,
  showRichPromptForTab,
} from "./richPrompt.svelte";
import {
  defaultTeamConfig,
  type TeamDialogConfig,
  type TeamDialogRequest,
} from "./teamDialog.svelte";
// `isDraftPath` comes from the side-effect-free `workspace.svelte`
// leaf module (NOT store.svelte), so importing it here doesn't trigger
// store's eager draft-promotion-sink registration. See the cycle note
// below.
import { isDraftPath } from "./workspace.svelte";
import { decidingStale, DraftGoneError, draftGone, noteDraftBorn, onDraftsListed, refreshDrafts } from "./drafts.svelte";
import { reportUncertainOutcome } from "./mutationReport";
import { flushPendingBufferWrites, readEditorBuffer } from "./editorBuffer";
import {
  clearCaretsUnder,
  readCaret,
  recordCaret,
  rekeyCaret,
} from "./caretIndex";
// `uiPathPrompt` lives in store.svelte, which has a TOP-LEVEL side
// effect (`registerDraftPromotionSink(...)`) that calls back into THIS
// module. A static `import { uiPathPrompt } from "./store.svelte"`
// here would force store's module body to run during tabs' own
// module-eval (whenever a file imports tabs first), and store's eager
// sink registration would touch `draftPromotionSinks` before it is
// initialised -> a fatal init-order crash in every tabs-first test.
// So we import it LAZILY inside `saveDraftTabToWorkspace` (a dynamic
// import resolved at user-action time, long after both modules have
// finished initialising). This is the correct way to consume a
// cyclic dependency whose other side has an eager side effect.

let nextId = 1;
function id(prefix: string): string {
  return `${prefix}-${nextId++}`;
}

/// Render mode for a file tab.
///   - `wysiwyg`: markdown-class only. Live rendering of markdown
///     via the custom CodeMirror Wysiwyg extension.
///   - `source`: raw source text in a CodeMirror editor. Available
///     on every tab as the lowest-common-denominator surface.
///   - `pretty`: collapsible-tree renderer. JSON only today.
///   - `table`: tabular renderer with click-to-edit cells. CSV /
///     TSV only today.
///   - `canvas`: interactive Excalidraw whiteboard. `.excalidraw`
///     only; source mode exposes the raw scene JSON.
export type Mode = "wysiwyg" | "source" | "pretty" | "table" | "canvas";
export type EditorSelection = { from: number; to: number };
export type OpenFileOptions = {
  focus?: boolean;
  initialSelection?: EditorSelection;
  side?: PaneSide;
  /// Force the caret to document top, overriding any persisted/restored
  /// position. Set by explicit user-driven opens (File-Tree click, File
  /// Browser open, create, duplicate, `cs open`); omitted by implicit opens
  /// (search, wiki/mention links, backlink navigation) so they keep their
  /// jump target or last-known caret.
  landAtTop?: boolean;
  /// The view a tab moved from another window had there: its mode, taken
  /// when it is valid for the path, and whether its Details and its Outline
  /// were open. A new tab takes them; a tab already open for the path keeps
  /// its own.
  mode?: Mode;
  inspectorOpen?: boolean;
  outlineOpen?: boolean;
};

/// Default mode for a freshly opened file. Excalidraw scenes land in
/// "canvas" (the interactive board); JSON tabs land in "pretty";
/// CSV/TSV tabs land in "table"; markdown-class tabs stay on
/// "wysiwyg"; everything else (other text formats) opens in source
/// mode because that's the only mode they have.
function defaultModeForPath(path: string, fileKind: FileKind): Mode {
  if (isExcalidraw(path)) return "canvas";
  if (isJson(path)) return "pretty";
  if (isCsv(path)) return "table";
  return fileKind === "text" ? "source" : "wysiwyg";
}

/// Whether `mode` is a valid pair for the given path + file kind.
/// Workspaces the session-restore guard: a stale URL hash that pairs an
/// incompatible (path, mode) falls back to the default for that path.
function isModeValidForPath(
  mode: Mode,
  path: string,
  fileKind: FileKind,
): boolean {
  if (mode === "pretty") return isJson(path);
  if (mode === "table") return isCsv(path);
  if (mode === "canvas") return isExcalidraw(path);
  if (mode === "wysiwyg") return fileKind !== "text";
  // source is valid on every tab.
  return mode === "source";
}

function validateRestoredMode(
  persisted: Mode | undefined,
  path: string,
  fileKind: FileKind,
): Mode {
  if (persisted && isModeValidForPath(persisted, path, fileKind)) {
    return persisted;
  }
  return defaultModeForPath(path, fileKind);
}

/// Outline lists headings for document tabs in either editor mode.
export function tabHasOutline(tab: Pick<FileTab, "path" | "fileKind">): boolean {
  return (tab.fileKind === "document" || tab.fileKind === "contact") &&
    classifyPath(tab.path) === "document";
}

/// The style toolbar belongs to a rendered editor and its source counterpart.
export function tabHasStyleToolbar(
  tab: Pick<FileTab, "path" | "fileKind" | "mode">,
): boolean {
  if (isExcalidraw(tab.path)) return false;
  return tab.mode === "wysiwyg" ||
    (tab.mode === "source" &&
      (tab.fileKind !== "text" || isJson(tab.path) || isCsv(tab.path)));
}

/// Whether the tab shows its style toolbar: the user's choice when they
/// made one, else this device's default, which is on for a phone or tablet,
/// where the toolbar stands in for the keyboard's own bar, and off elsewhere.
export function styleToolbarShown(
  tab: Pick<FileTab, "path" | "fileKind" | "mode" | "styleToolbarOpen">,
): boolean {
  return tabHasStyleToolbar(tab) && (tab.styleToolbarOpen ?? isMobileTouchHost());
}

/// Per-tab find-on-page state. Lives only while the bar is open
/// (cleared on close); intentionally not serialized through
/// SerTab so a session restore doesn't re-open the bar with a
/// stale query.
export type FindState = {
  open: boolean;
  query: string;
  caseSensitive: boolean;
  matches: FindRange[];
  /// -1 when there are no matches; otherwise an index into
  /// `matches`. The active match gets the .find-match--current
  /// decoration; prev/next rotate this index modulo `matches.length`.
  currentIndex: number;
  /// True iff `matches.length` hit MAX_FIND_MATCHES on the last
  /// scan. The counter reads "10000+" instead of "N of M" when
  /// this is set so users know they're seeing a truncated count.
  truncated: boolean;
  /// Bumped every time app.find.open targets this tab. Lets an
  /// already-mounted FindBar re-focus its input instead of treating
  /// the command as a no-op.
  focusNonce: number;
};

export function makeFindState(): FindState {
  return {
    open: false,
    query: "",
    caseSensitive: false,
    matches: [],
    currentIndex: -1,
    truncated: false,
    focusNonce: 0,
  };
}

export type SlidePreviewMode = "preview" | "play";
export type SlidePreviewTabState = {
  open: boolean;
  index: number;
  mode: SlidePreviewMode;
};

/// Connection state of a tab's live session, a document's (see
/// state/docSync.svelte.ts) or a drawing's (state/sceneSync.svelte.ts):
///   - `connecting`: the session has not attached yet. It owns the tab's
///     saves from its creation, so the classic autosave is quiet in this
///     state as in the next two (`isDocAttached`).
///   - `attached`: the server authority owns the document; saves flush
///     through the session and the classic PUT path is suppressed.
///   - `reconnecting`: transient socket loss inside the grace window;
///     autosave stays suppressed so a blip cannot race the authority's
///     flush with a CAS PUT.
///   - `degraded`: the session has no working channel past the reconnect
///     grace or the post-hello snapshot bound, or the server answered a
///     permanent error. A document session that is still dialing keeps the
///     tab's saves, as it does in every state until it stops for good: a
///     save is held and nothing is written by the classic path. One the
///     server stopped for good leaves the tab to the classic autosave+CAS,
///     which runs against the last authority-flushed mtime token unless a
///     push of the session's is still unanswered. A drawing's session also
///     reaches this state when a save's flush fails, and leaves the tab to
///     the classic path in it but for two waits: a push whose outcome is
///     unknown, and a socket that is down and still being redialed
///     (`isDocSavePaused`).
///   - `off`: the session has stopped for good and the classic paths run.
///     The page's first dial of the session's kind closed with no frame,
///     which reads as a server without the route and turns that kind of
///     sync off for the page, or the server closed the session. For a
///     document that close is the server's: a dial the session's own
///     attach timeout closed proves nothing of the server and is dialed
///     again. For a drawing it is any close, that timeout's included. A
///     tab with sync disabled, or one that is ineligible, has no session
///     and so no state.
///
/// One save is refused in `degraded` and in `off` alike, where the classic
/// path would otherwise run: a drawing's whose session has no board bound.
/// Its buffer is the text of its load, and writing it would delete what
/// the authority holds beyond it (`refusesFallback` in sceneSync).
export type DocSyncStatus =
  | "connecting"
  | "attached"
  | "reconnecting"
  | "degraded"
  | "off";

export type DocChoiceReason = "first_attach" | "unconfirmed" | "combine" | "commit";

/// Complete save sentences are shared by their producers and every wrapper.
export const DOC_SAVE_SENTENCES = {
  waitingForEditor: "Waiting for this editor to attach before saving.",
  choosing: "Saving paused: choose which text to keep.",
  overwriteOffline: "Saving paused: reconnect before overwriting the server text.",
  overwriteReadOnly: "Saving paused: this tab is read-only, so its text is not sent over the server's. Make the tab writable before overwriting the server text, or choose Use server text.",
  // The two waits on a version of one session object name what ends them.
  // A packet whose socket died is never answered, so neither waits on an
  // answer: both end when the document's version moves on the server.
  // Overwrite's tab sends nothing while its choice is open, so the sent
  // edits arriving or another writer's edit ends it and its own typing
  // does not: with no other writer and the edits lost, nothing does, and
  // Use server text is the way on. After Use server text the tab's own
  // next edit ends the wait too.
  overwriteWaiting: "Overwrite waits for the server's document to change: the last sent edits may still arrive. Those edits or another writer's edit end the wait; this tab's typing does not. With no other writer it may never end: choose Use server text to go on.",
  discardedWaiting: "Saving resumes when the server's document changes: your next edit, another writer's edit or the last sent edits arriving ends the wait.",
  checking: "Save unconfirmed: checking whether the last sent edits reached the server.",
  disconnected: "Save unconfirmed: reconnecting. Your text is still in this tab.",
  timedOut: "Save unconfirmed: reconnecting after the server did not answer.",
  stopped: "Save unconfirmed: live editing stopped before the server confirmed the last sent edits. Your text is still in this tab.",
  stoppedUnwritten: "Save unconfirmed: live editing stopped before the server confirmed it wrote the document to disk. Your text is still in this tab.",
  stoppedUnsent: "Save unconfirmed: the server did not take the last sent edits before live editing stopped. Your text is still in this tab.",
  stoppedUnpushed: "Save unconfirmed: live editing stopped before the server confirmed the last edits. Your text is still in this tab.",
  readOnlyUnsent: "Save unconfirmed: nothing was sent, because the tab or its file is read-only. Your text is still in this tab.",
  waitingForDisk: "Save unconfirmed: waiting for the server to write the document to disk.",
  diskConflict: "Not saved to disk: the live document conflicts with the disk file.",
  classicRefusal: "Not saved: the file changed before this save.",
} as const;
const completeSaveSentences = new Set<string>(Object.values(DOC_SAVE_SENTENCES));

export function formatSaveErrorLine(reason: string): string {
  if (completeSaveSentences.has(reason)) return reason;
  const prefix = reason.startsWith("the server could not write it (") ? "Not saved to disk" : "Not saved";
  return `${prefix}: ${reason}`;
}

export const DOC_CHOICE_COPY = {
  first_attach: {
    banner: "Your text differs from the server text. Automatic saving is paused.",
    body: "This tab and the server contain different edits.",
  },
  unconfirmed: {
    banner: "Save confirmation is missing. Your text is still in this tab; automatic saving is paused.",
    body: "It is not known whether your last sent edits reached the server. Your text is still in this tab.",
  },
  combine: {
    banner: "Automatic syncing could not combine these edits. Your text is still in this tab.",
    body: "Automatic syncing could not combine these edits. Your text is still in this tab.",
  },
  commit: {
    banner: "The editor could not prepare your text for syncing. Your text is still in this tab. Try again before overwriting the server text.",
    body: "The editor could not prepare your text for syncing. Your text is still in this tab. Try again before overwriting the server text.",
  },
} satisfies Record<DocChoiceReason, { banner: string; body: string }>;

/// Why a choice's Overwrite server text is not offered on a tab that sends
/// nothing (`tabSendsNothing`).
export const DOC_OVERWRITE_READ_ONLY = "This tab is read-only: its text cannot be sent over the server's.";

/// Whether a live session sends nothing of `t`'s text: the tab is in read
/// mode, or its file refuses writes.
export function tabSendsNothing(t: FileTab): boolean {
  return t.readMode || !t.fsWritable;
}

export const DOC_RECOVERY_UNAVAILABLE = "No recovery copy is available. Copy this tab's text somewhere safe before reloading the page or choosing Use server text.";
export const DOC_DISK_CONFLICT_BODY = "Use disk text replaces the shared live document, including other people's live edits, with the file on disk. Overwrite disk writes the server's live document over the external disk changes. Text in this tab that has not reached the server is not included in that write.";

/// Presentation only: a stale or unreadable entry cannot back a copy claim.
export function hasCurrentRecoveryCopy(path: string, content: string): boolean {
  try {
    const entry = readEditorBuffer(path);
    return entry?.path === path && entry.content === content;
  } catch {
    return false;
  }
}

/// Live doc-session presence mirrored onto a FileTab (`FileTab.doc`).
export type DocTabState = {
  state: DocSyncStatus;
  /// The live answer cannot reconcile this tab's edits. The session
  /// keeps save authority while the user chooses what to keep.
  firstAttachChoice?: boolean;
  /// Presentation only; these fields do not grant or release save ownership.
  choiceReason?: DocChoiceReason;
  answerTimedOut?: boolean;
  saveUnconfirmedReason?: string;
  /// Number of distinct OTHER WINDOWS with a live cursor on the same
  /// path. Self-window attaches are excluded and a peer's split panes
  /// collapse to one: the badge counts people, not editor mounts.
  /// > 0 means a peer badge is warranted.
  peers: number;
};

/// File-content tab: holds the editable buffer for any text-class
/// file (markdown documents, contact notes, and arbitrary source /
/// config text like .py, .json, .yaml).
export type FileTab = {
  kind: "file";
  /// File-kind discriminator inside the tab. Mirrors the wire kind
  /// in `TreeEntry.kind` and the unified taxonomy in `./kinds.ts`:
  ///   - `document`: markdown-class, wysiwyg + source available.
  ///   - `contact`: same as document with contact frontmatter; the
  ///     tab UX is identical, but downstream surfaces (inspector,
  ///     graph) treat it as a contact.
  ///   - `text`: any other editable text file. Source-mode only;
  ///     the wysiwyg toggle is hidden in the tab menu.
  /// Initialized from `classifyPath` on open (path-based; we don't
  /// have the wire kind in tabs.svelte without a circular import
  /// on store). Contact files therefore start out tagged as
  /// `document` and stay that way for the tab's lifetime; the
  /// inspector and tree continue to read the live wire kind so the
  /// "contact" identity surfaces everywhere it matters.
  fileKind: FileKind;
  id: string;
  path: string;
  /// In-memory buffer; flushed on save.
  content: string;
  /// Last persisted content (for dirty detection).
  saved: string;
  /// Mtime returned by the last successful read or save. The
  /// nanosecond form is the CAS token on subsequent saves so an
  /// external edit between reads is detected as a 409 conflict
  /// rather than silently overwriting the disk-side change.
  /// Null when the file didn't exist yet (saved-from-empty); the
  /// server treats Some(None) as "expecting a fresh file".
  savedMtime: number | null;
  savedMtimeNs?: string | null;
  /// Version of the live doc/scene authority observed with the saved
  /// bytes. Required alongside the disk token for fallback PUTs while
  /// an attached authority still exists.
  authorityVersion?: number | null;
  /// The id of the server's document session object `authorityVersion`
  /// counts in, when that object named itself. The two are one statement:
  /// every writer of the version writes this with it, and a write echoes
  /// both, so the server never reads the number against another object.
  /// Null with a drawing's version, with a server that names no object,
  /// and wherever the version is null. Not persisted: a reload reads both
  /// again.
  authorityEpoch?: string | null;
  /// The live authority has retained divergent disk state and requires
  /// explicit conflict resolution.
  diskConflicted?: boolean;
  /// The disk's file time that conflict holds, as the last read or answer
  /// that said `diskConflicted` named it: null over a file that is gone,
  /// absent where none named it. What Overwrite disk decides over where the
  /// tab's session names none (`conflictDiskOf`). Not persisted.
  diskConflictMtimeNs?: string | null;
  /// That disk side's name, which the same read or answer named with its
  /// time (`takeConflictDisk`): absent where none named it. Not persisted.
  diskConflictSide?: string;
  mode: Mode;
  loading: boolean;
  loadProgress?: { loadedBytes: number; totalBytes: number | null };
  /// A failed load leaves no complete buffer to edit, so the file tab shows
  /// this in place of its editor.
  error: string | null;
  /// Why a save wrote nothing while its buffer stays in the editor. A
  /// drawing parse error follows the buffer; a failed classic request stays
  /// until a later request settles; an unresolved live push remains until an
  /// authority answer or fresh reconciliation permits a writer to save.
  /// Kept apart from `error`, which replaces the editor.
  saveError?: string | null;
  /// A live push whose outcome is unknown must not race a classic PUT.
  /// Kept on the tab across a session release until an ack or a fresh
  /// authority reconciliation establishes the outcome.
  unresolvedLivePush?: boolean;
  /// A save was withheld for that push. Keep the dirty dot and close
  /// warning until a confirmed live flush or a classic PUT writes it.
  unresolvedLiveSave?: boolean;
  /// A text the save refused has not been written since. While set, the tab
  /// takes no live session, so its saves stay with the classic path and the
  /// tokens of its load, and the write of the text meets the conflict check
  /// rather than a session's newer base. Cleared by a write that lands, a
  /// load, or the buffer returning to the file's text; not by the check
  /// passing or by a rename, since neither writes the text.
  refusedUnwritten?: boolean;
  /// The tab's writes create only (`if_absent`): Save here on a missing file
  /// writes the tab's text back to its path and never over a file another
  /// program put there, which the server then refuses as the write conflict
  /// and the person meets as one. Save here sets it where the file is gone,
  /// and where its read finds a file the tab holds no token to name by; any
  /// other classic write that holds no token sets it too, missing or not,
  /// except one that names a live session's version, by which the tab names
  /// its base with the hash of its text. It stands in for the token the tab
  /// lacks, so it goes with the tab to another path (a rename, a rename back,
  /// a promotion, a re-open): the file there is one the tab holds no token
  /// for either. A tab that holds a token beside it (a Save here the gate
  /// held keeps its tokens) names the file by that token and its base, and
  /// its writes do not create only. It stays through a Save here the gate
  /// holds or refuses and through any answer that names no file time. It ends
  /// only where the tab takes a token for the file (an accepted write, a
  /// load's install, a resolution's adoption, a live session's base with the
  /// file's time), where a 503 `write_unflushed` names the version a session
  /// holds the tab's text at, or where the person chooses Overwrite of a
  /// refusal that names the file's time, which its write then names. Not
  /// persisted.
  createOnly?: boolean;
  /// Structured recovery state for an open file whose backing path
  /// disappeared. Kept separate from `error` so the UI can offer
  /// Re-open / Find / Close instead of showing a raw OS error.
  fileMissing: FileMissingState | null;
  /// Whether the right-side inspector panel (file info: tags,
  /// backlinks, refs) is shown alongside the editor. Toggleable
  /// per tab; persisted in the URL hash.
  inspectorOpen: boolean;
  /// Whether the left-side outline pane is shown alongside the
  /// editor. Toggleable per tab; persisted in the URL hash.
  outlineOpen: boolean;
  /// Per-tab slides preview state. Stored on the tab so a reload can
  /// restore both "in preview" and the slide currently on screen.
  slidePreview?: SlidePreviewTabState;
  /// User-toggled "read mode" for this tab (the lamp in
  /// WikiStatusBar). Per-tab so multi-pane layouts can mix
  /// read/write without panes fighting over a global flag.
  /// Ephemeral; not serialized into the URL hash or session.json.
  readMode: boolean;
  /// Filesystem-level writability, sourced from the file response's
  /// `writable` field on each read. `false` forces the tab into
  /// read-only mode regardless of `readMode` and disables the lamp
  /// toggle so the user can't try to write a file the OS won't
  /// accept. The watcher refreshes this when permissions change.
  fsWritable: boolean;
  /// An external (non-self) write to this file's path landed on disk
  /// while the tab is open. The editor shows a dismissable "changed on
  /// disk" banner and does NOT auto-reload, so the caret never jumps to
  /// 1:1 mid-edit. Set by `flagExternalChange` from the watcher; cleared
  /// on reload (loadTabContent) or dismiss.
  /// Ephemeral - not serialized into the URL hash / session.json.
  externalChange?: boolean;
  /// Live doc-session sync state for this tab, mirrored from
  /// state/docSync.svelte.ts while the tab is attached to the server's
  /// document authority. `state` drives save/autosave routing and the
  /// editor's degraded-mode affordances; `peers` (other live attaches
  /// on the same path) drives the tab-strip presence badge. Undefined
  /// when doc sync is off or the tab is ineligible. Ephemeral - never
  /// serialized into the URL hash / session.json.
  doc?: DocTabState;
  /// Text of the last unconfirmed document push across a session release.
  /// The next first snapshot can distinguish our own landed edit from a
  /// different writer without guessing from an acknowledgement timeout.
  lastLivePushText?: string;
  /// The pushes this tab's document sessions left in doubt at paths a rename
  /// has since taken the tab from, one a path (`leavePushBehind`). Not
  /// persisted.
  pushesLeftBehind?: PushLeftBehind[];
  /// Whether the floating style toolbar (top-left of the editor
  /// canvas) is mounted for this tab. The user's explicit show /
  /// hide preference from the tab menu (a layer above the hover-
  /// to-expand behavior), or null until they make one: the device's
  /// default then decides (`styleToolbarShown`). Per-tab so a "reading"
  /// tab can keep the chrome hidden while an adjacent editing tab shows it.
  styleToolbarOpen: boolean | null;
  /// Per-tab find-on-page state. Undefined until the first
  /// app.find.open command lands on the tab so tabs that never
  /// use Find stay free of the extra object. Persists across the
  /// Wysiwyg <-> Source mode toggle (same backing text); cleared
  /// on tab close along with the tab itself.
  find?: FindState;
  /// User-toggled syntax highlighting in source mode. Default true.
  /// Only meaningful when the tab is in source mode (markdown's
  /// wysiwyg surface does its own syntax painting). For text-kind
  /// tabs whose extension has no registered CodeMirror language
  /// pack the toggle is still surfaced but is effectively a no-op.
  /// Per-tab so a "reading" tab can read code with plain text and
  /// an adjacent "editing" tab can keep syntax on.
  syntaxHighlight: boolean;
  /// Visualize trailing spaces and tabs in the mounted editor. Per-tab
  /// because it is an inspection aid, not a document property.
  highlightTrailingWhitespace: boolean;
  /// Whether the user last asked this tab to collapse fenced code
  /// blocks. The mounted editor performs the actual folds.
  codeBlocksCollapsed: boolean;
  /// Last known caret position (doc offsets), persisted across the
  /// Wysiwyg <-> Source mode toggle and across page reloads via
  /// the URL-hash session. The active editor pushes updates here
  /// on every selection change; the editor that mounts next reads
  /// it once on first content apply to restore the caret.
  caret?: { from: number; to: number };
  /// Transient imperative caret command. A mounted editor snapshots
  /// `initialCaret` once and latches, so re-opening a kept-alive tab can't
  /// move the caret through the prop. `openInPane` sets a fresh object here
  /// on an explicit open; the FileEditorTab effect drives the live editor to
  /// it via `resetCaret`. Kept separate from `caret` (the live position
  /// written on every keystroke) so the consuming effect does not re-fire
  /// while typing. Never serialized (see serializeTab's field allowlist).
  caretCommand?: { from: number; to: number };
  /// Whether the file held no text at all, not even whitespace, when its
  /// content last loaded or a resolution took the disk's. Drives the
  /// empty-file auto-discard on close: an editable file is deleted on close
  /// only when it opened empty and the tab is clean and empty now, so a file
  /// that merely failed to load (non-empty on disk, shown blank) is never
  /// deleted. Set by loadTabContent; transient, never serialized.
  openedEmpty?: boolean;
  /// Per-tab inspector and outline widths so two file tabs side by
  /// side carry independent inspector/outline sizes. Fall back to
  /// `paneWidths.inspector` / `paneWidths.outline` when unset.
  inspectorWidth?: number;
  outlineWidth?: number;
};

export type FileMissingState = {
  path: string;
  fragment: string | null;
  /// Best guess at where the file moved to, populated by the
  /// missing-file suggest-reopen lookup. Set when a basename
  /// search returns a unique match at a different path; null
  /// when the lookup ran and found 0 or 2+ candidates (ambiguous
  /// - let the user use Find).
  suggestedPath?: string | null;
};

export type TerminalMetadata = {
  name: string;
  group: string;
};

export type TerminalSessionMetadata = TerminalMetadata & {
  spawnName: string | null;
  spawnGroup: string | null;
};

export type TerminalTab = {
  kind: "terminal";
  id: string;
  title: string;
  createdAt: number;
  broadcastEnabled: boolean;
  broadcastTargetIds: string[];
  /// Immutable spawn provenance from the authoritative attach prelude.
  /// Absence means the server genuinely does not know the value or this tab
  /// has not received an attach prelude yet.
  terminalEnvTabName?: string;
  terminalEnvTabGroup?: string;
  terminalEnvNamePromptDismissed?: boolean;
  terminalEnvPromptDismissedFor?: string;
  /// One local name/group draft and at most one proposal awaiting a server
  /// acknowledgement. Neither value is authoritative and neither is persisted.
  terminalMetadataDraft?: TerminalMetadata;
  terminalMetadataPending?: TerminalMetadata;
  terminalMetadataError?: string;
  terminalSessionId?: string;
  /// Private history-entry state. The CLI-open bit stays with this tab even
  /// after attach; restore uses the session id to decide whether to show a
  /// notice. Neither field enters a shared layout.
  cliCommandPending?: boolean;
  cliReloadNotice?: boolean;
  /// Spawn-derived submit identity from the server's latest `session` frame.
  /// Transient and replaced, including with `undefined`, on every attach so a
  /// restart or old server cannot leave stale agent identity on the tab.
  submitAgent?: SubmitAgent;
  controlledTerminal?: boolean;
  terminalActivity?: boolean;
  /// Refines terminalActivity. True while output is actively ARRIVING at
  /// this unfocused terminal (the unseen-output dot PULSES); flips false
  /// once output stops but is still unseen (the dot goes SOLID). Cleared
  /// with terminalActivity when the user sees it.
  terminalActivityPulsing?: boolean;
  /// MESSAGE depth of this session's server-side write queue (Rich Prompt
  /// messages + `cs terminal write` teammate pokes share one FIFO; a gemini
  /// text+chord pair counts once). Drives the tab-strip badge and the idle
  /// prompt label. 0 is stored as undefined (truthiness renders like
  /// terminalActivity); never persisted -- every (re)attach re-syncs it from
  /// the WS `session` frame.
  queueDepth?: number;
  /// Terminal Details visibility and width, retained across reloads.
  inspectorOpen?: boolean;
  inspectorWidth?: number;
  /// Current server snapshot for this attached page. Never serialized.
  programStatus?: ProgramStatus;
  /// What runs in this terminal, as the server reads it: the `session` frame
  /// sets it for each attachment, a `program` frame of the same session and
  /// generation replaces it, and it is gone when the session ends. Never
  /// serialized.
  terminalProgram?: TerminalProgram;
  /// The tmux control-mode question the server has open on this session,
  /// shown as a banner over the terminal. Server-owned and never
  /// serialized: the `session` frame replaces it for each attachment.
  tmuxConsent?: TmuxConsent;
  /// The tmux pane this terminal shows, when its session is a pane of a
  /// tmux connection; from the `session` frame, never serialized. A window
  /// holding such a tab is a tmux window: Cmd+T asks tmux for a window and
  /// the close prompt offers Detach.
  tmuxPane?: TmuxPaneRef;
  /// The grid this tmux pane's host box can show, measured by its renderer
  /// and folded with the others over tmux's layout into the window size the
  /// page asks tmux for. Local to this window and never serialized.
  tmuxHostGrid?: { cols: number; rows: number };
  /// This terminal's own secret-masking choice: seeded from the preference
  /// and the window kind each time its shell spawns, then flipped by its
  /// toggle. Local to this window and never serialized, so a new terminal
  /// reads the rule again.
  secretMasking?: boolean;
  /// Set when this terminal's masker stopped working. Masking then stays off
  /// whatever asks for it, Privacy mode included, until its toggle is used
  /// again. The mark is that masker's: the component is drawn once however
  /// its tab moves, so a clone carries the mark to the same masker, and a
  /// terminal built again seeds it away with the masker it replaces. Local
  /// to this window and never serialized.
  secretMaskingFailed?: boolean;
  /// The ONE in-flight Rich Prompt message (submit is a no-op while set).
  /// Lives on the TAB, not the bubble component, so hiding/showing the
  /// bubble mid-pending keeps the state machine running. phase: "sent"
  /// (frame out, no ack yet) -> "queued" (server ack; depth = the ack's
  /// 1-based position) -> "delivered" (last write hit the PTY) | "rejected"
  /// (queue full) | "failed" (WS close / ack timeout / session end). Cancel/
  /// recall locks the composer in "recalling" until cancellation answers,
  /// the prompt is rejected, or delivery becomes uncertain ("failed"). A
  /// rejection preserves the saved text; queue and delivery frames leave
  /// recall pending. Cancellation adds two terminal phases the bubble
  /// consumes: "recalled" (the `prompt-cancelled` ack removed a still-queued
  /// message -- unlock + keep the
  /// draft text to edit + resubmit) | "drained" (the cancel raced a drain; the
  /// message already hit the PTY -- surface it, don't silently re-edit). The
  /// bubble's $effect consumes terminal phases and clears this field.
  pendingPrompt?: {
    id: string;
    phase: "sent" | "queued" | "recalling" | "delivered" | "rejected" | "failed" | "recalled" | "drained";
    depth?: number;
    /// Retained separately because recall may start from an empty composer.
    recallText?: string;
  };
  cwd?: string;
  seedInput?: string;
  /// One-shot fresh-session spawn overrides from `cs terminal new`. They are
  /// never serialized, and are cleared after the attach prelude establishes
  /// the server-owned session identity (env values may be sensitive).
  spawnCommand?: string;
  spawnEnv?: Record<string, string>;
  /// Shell profile id this tab was opened with (`GET /api/terminal/shells`).
  /// Unlike `spawnCommand` above this IS persisted: reopening a window must
  /// restore the tab on the shell the user picked, not silently fall back to
  /// the default profile. Absent means "the server's default".
  profile?: string;
  /// Transient marker for a freshly-created unnamed terminal's provisional
  /// `Terminal-N` label. The registry settlement returned by the attach
  /// prelude is authoritative. Never persisted.
  pendingGlobalName?: boolean;
  /// Rich Prompt per-terminal draft path (`<draftsDir>/<name>/draft.md`) backing
  /// the bubble: the draft.md IS the prompt text and the folder holds pasted
  /// media. Created lazily on first open; discarded on terminal close.
  /// Persisted (SerTab.rpd) so a window reload rebinds + the close cleanup
  /// targets the right draft (no leak).
  richPromptDraftPath?: string;
  /// Rich Prompt composer caret (doc offsets in the draft). The bubble's
  /// editor pushes updates here on every selection change; the editor that
  /// mounts next reads it once on first content apply (same restore dance
  /// as `FileTab.caret`). Persisted (SerTab.rpc) so a reload or a
  /// cross-window restore reopens the composer with the caret where the
  /// user left it.
  richPromptCaret?: { from: number; to: number };
  /// Rich Prompt bubble height in px from the user's drag-resize; unset is
  /// the default auto height. Persisted (SerTab.rph) so a restored bubble
  /// reopens at the size the user left it.
  richPromptHeight?: number;
  /// Broadcast group label. A group is a plain string, not an allocated
  /// resource: it "exists" iff >=1 terminal references it, and is
  /// implicitly destroyed when the last member closes. Defaults to
  /// "default" (via `terminalTabGroup`); change requires a restart so the
  /// SPA group and the server's per-session `tab_group` (set at spawn from
  /// the same value) never diverge. Scopes the Cmd+Shift+I client
  /// broadcast: input fans out only to same-group terminals.
  group?: string;
  /// Keyboard-protocol negotiation state (xterm modifyOtherKeys / kitty
  /// flags) the running program announced. Lives on the TAB, not the
  /// TerminalTab component, so it survives a component remount: a remount
  /// on reattach to a long-lived PTY would otherwise reset it to zero,
  /// and a long-lived agent never re-announces its protocol after the
  /// reconnect, so modified-Enter (Shift+Enter -> newline) falls through
  /// to a plain submit. A fresh answer validates the source generation;
  /// unknown or mismatched provenance resets the state before replay.
  /// A compact snapshot is serialized to the session hash (`kp`) so the
  /// state ALSO survives a page reload reattaching to a long-lived agent
  /// whose original negotiation has scrolled out of the reattach replay
  /// ring (the heap is gone on a reload, so the in-memory copy cannot
  /// help; the replay would only re-establish a still-recent negotiation).
  keyboardProtocol?: TerminalKeyboardProtocolState;
  /// Session generation that owns the snapshot, paired with terminalSessionId.
  keyboardProtocolGeneration?: number;
  /// Set iff this is a Team Work LEAD terminal with the spawn-agents dialog
  /// open over it (New team, pre-Bootstrap). Holds the live config draft so a
  /// window reload reopens the dialog over the restored lead terminal with
  /// exactly what the user was editing. Seeded in `createTeamWorkLeadTerminal`,
  /// mirrored from the dialog on every edit, cleared on Bootstrap (the terminal
  /// becomes a committed lead), and gone with the tab on Cancel. Serialized as
  /// `SerTab.twk` in the per-window session payload ONLY (never the shareable
  /// URL hash) since a member's `env` can carry secrets.
  teamWorkPending?: TeamDialogConfig;
};

export type GraphFilters = {
  link: boolean;
  tag: boolean;
  mention: boolean;
  language: boolean;
  img: boolean;
  folder: boolean;
  /// FileBucket toggles: the markdown and source chips hide the file
  /// nodes the shared `fileBucket` (state/kinds.ts) puts in each bucket.
  markdown: boolean;
  source: boolean;
};

export type GraphTab = {
  kind: "graph";
  id: string;
  title: string;
  /// Hops of references the selected file, tag, mention or contact
  /// reveals. A selected directory's depth is not kept here: it is how far
  /// `expanded` opens the tree below it.
  depth: number;
  /// The directories that are opened, by workspace-relative path
  /// (double-click a directory, or move the depth with one selected); the
  /// root ("") is always opened. Serialized so the tree survives a window
  /// reload (File Browser parity).
  expanded: Record<string, boolean>;
  filters: GraphFilters;
  inspectorOpen: boolean;
  pendingSelectId: string | null;
  /// Live selection state. `selectedNodeId` is the graph node id the
  /// user clicked (kept here, not just in `GraphPanel.svelte`'s component
  /// state, so the tab title can peek it from outside the panel).
  /// `selectedNodeLabel` is the human-readable label cached at click time
  /// so the tab strip can render the title before graph data finishes
  /// reloading on restore.
  selectedNodeId?: string | null;
  selectedNodeLabel?: string | null;
  /// Per-tab inspector width. Falls back to `paneWidths.graph` when unset.
  inspectorWidth?: number;
};

export type BrowserTab = {
  directory?: string;
  browserSort?: "name" | "kind" | "size" | "modified";
  browserDescending?: boolean;
  kind: "browser";
  id: string;
  title: string;
  inspectorOpen: boolean;
  /// Per-tab view state so two File Browser tabs in the same pane don't
  /// share selection / scroll / expansion via module-level singletons.
  /// Populated by `FileBrowserSurface.svelte` on tab activate and
  /// snapshot-back on deactivate.
  selected?: string | null;
  /// Multi-selection set (FB capabilities: shift/cmd-click, shift+arrows,
  /// cmd+A, rubber-band). Per-tab alongside `selected` (the active
  /// cursor) so selecting in one File Browser tab does not leak into
  /// another. Unset / empty means a single-entry (or no) selection.
  selectedPaths?: string[];
  showWorkspace?: boolean;
  expanded?: string[];
  scroll?: number;
  /// Per-tab inspector width so two FB tabs can carry different inspector
  /// sizes. Falls back to `paneWidths.browser` when unset.
  inspectorWidth?: number;
};

/// Dashboard surface and its persisted carousel/inspector state.
export type DashboardTab = {
  /// The selected indexing directory opens Details; null means closed.
  indexingSelectedId?: string | null;
  /// The directories opened on the Search slide, which draws the root's
  /// level and each opened directory's. Workspace-relative; the root is
  /// always open and never listed. Absent when nothing below it is open.
  indexingExpanded?: string[];
  inspectorWidth?: number;
  kind: "dashboard";
  id: string;
  title: string;
  /// Persisted carousel slide index so a reload restores the user to the
  /// slide they were last on. 0 is Workspace; 1 is Search (the Indexing
  /// graph); 2 is About; 3 is Metrics. These stable ids match
  /// `DASHBOARD_SLOT_LABELS`; display order is `DASHBOARD_SLOT_ORDER`.
  /// The carousel's play/pause is server-persisted so the auto-rotate
  /// preference survives a reload independently.
  carouselSlide?: number;
  /// Slide indices the user switched off via the Dashboard tab's
  /// right-click menu. Disabled slots are skipped in auto-rotation and
  /// hidden from the pagination dots. Absent / empty means all slots are
  /// enabled (the default); at least one slot always stays enabled
  /// (enforced in `toggleDashboardSlot`).
  disabledSlots?: number[];
  /// Whether this tab's carousel auto-rotates. Absent / true = on (the
  /// default); `cs dashboard --carousel-off` creates the tab with this
  /// false. Distinct from the global `empty_pane_carousel_cycling`
  /// preference: a per-tab opt-out so one static dashboard does not stop
  /// every dashboard from rotating.
  autoRotate?: boolean;
};

/// Local extension surface. The authenticated entry URL deliberately does not
/// live on the tab: URL hashes and session blobs persist this object, while the
/// credential stays only in the process-fetched extension catalog.
export type ExtensionTab = {
  kind: "extension";
  id: string;
  title: string;
  extensionId: string;
};

/// Stable slot ids are persisted in layouts and accepted by cs. Display order
/// is separate so inserting a page does not reinterpret saved cursors.
export const DASHBOARD_SLOT_LABELS = ["Workspace", "Search", "About", "Metrics"] as const;
export const DASHBOARD_SLOT_ORDER = [3, 0, 1, 2] as const;
export const DASHBOARD_METRICS_SLIDE = 3;
export const DASHBOARD_SLOT_COUNT = DASHBOARD_SLOT_LABELS.length;
export const DASHBOARD_MAX_RESTORED_DIRECTORIES = 256;
const DASHBOARD_RESTORED_DIRECTORY_BYTES = 1024;
const DASHBOARD_RESTORED_QUERY_BYTES = 32 * 1024;

type DashboardSlotSet = { readonly disabledSlots?: readonly number[] };

export function dashboardSlotAvailable(i: number): boolean {
  return i >= 0 && i < DASHBOARD_SLOT_COUNT && (windowCaps.workspace || i >= 2);
}

export function dashboardSlotEnabled(slots: DashboardSlotSet, i: number): boolean {
  return dashboardSlotAvailable(i) && !(slots.disabledSlots ?? []).includes(i);
}

export function toggleDashboardSlot(tab: DashboardTab, i: number): void {
  if (!dashboardSlotAvailable(i)) return;
  const disabled = new Set(tab.disabledSlots ?? []);
  if (disabled.has(i)) {
    disabled.delete(i);
  } else {
    if (DASHBOARD_SLOT_ORDER.filter((slot) => dashboardSlotEnabled(tab, slot)).length <= 1) return;
    disabled.add(i);
  }
  const next = [...disabled].sort((a, b) => a - b);
  tab.disabledSlots = next.length > 0 ? next : undefined;
}

export function firstEnabledSlot(slots: DashboardSlotSet): number {
  return DASHBOARD_SLOT_ORDER.find((i) => dashboardSlotEnabled(slots, i)) ?? DASHBOARD_METRICS_SLIDE;
}

function walkDashboardSlot(slots: DashboardSlotSet, from: number, direction: number): number {
  const start = DASHBOARD_SLOT_ORDER.indexOf(from as (typeof DASHBOARD_SLOT_ORDER)[number]);
  for (let step = 1; step <= DASHBOARD_SLOT_COUNT; step++) {
    const i = DASHBOARD_SLOT_ORDER[(start + direction * step + DASHBOARD_SLOT_COUNT * 2) % DASHBOARD_SLOT_COUNT];
    if (dashboardSlotEnabled(slots, i)) return i;
  }
  return firstEnabledSlot(slots);
}

export function nextEnabledSlot(slots: DashboardSlotSet, from: number): number {
  return walkDashboardSlot(slots, from, 1);
}

export function prevEnabledSlot(slots: DashboardSlotSet, from: number): number {
  return walkDashboardSlot(slots, from, -1);
}

export type Tab =
  | FileTab
  | TerminalTab
  | GraphTab
  | BrowserTab
  | DashboardTab
  | ExtensionTab;

type ClosedTab = {
  paneId: string;
  side: PaneSide;
  tab: Tab;
  /// The close left this draft's file where it was, because the buffer was
  /// not the file or because the close ran no draft flow, so the reopen opens
  /// that draft rather than a new one.
  keptDraft: boolean;
  /// The tab's last read had failed, so its buffer holds at most the bytes
  /// that had arrived. The copy kept here cannot say so: the failure is kept
  /// beside the tab, and the close clears it.
  readFailed: boolean;
};

/// Middle-elision for tab strip titles. Targets a 15-code-point cap as
/// `head[..]tail` (6 + 4 + 5). The bias toward the tail keeps extensions
/// visible for the common cases (`.md`, `.ts`, `.svelte`, `.json`).
///
/// Counts code points via `Array.from` so a surrogate pair never splits
/// in the middle (emoji, CJK supplementary, etc.). Strings <= 15 code
/// points render as-is; the dirty marker (filled circle) lives outside
/// the label string in the tab strip render so the rule applies cleanly
/// to the visible name only.
///
/// Callers that present the truncated label should keep the full
/// untruncated value in the surrounding `title="..."` HTML attribute
/// (typically via `tabTooltip()`) so hover reveals it.
export const TAB_TITLE_MAX_LENGTH = 15;
const TAB_TITLE_HEAD = 6;
const TAB_TITLE_TAIL = 5;
const TAB_TITLE_ELLIPSIS = "[..]";

export function truncateTabTitle(label: string): string {
  const chars = Array.from(label);
  if (chars.length <= TAB_TITLE_MAX_LENGTH) return label;
  const head = chars.slice(0, TAB_TITLE_HEAD).join("");
  const tail = chars.slice(-TAB_TITLE_TAIL).join("");
  return `${head}${TAB_TITLE_ELLIPSIS}${tail}`;
}

/// Title for a Graph tab: the selected node's label (basename for files
/// and directories, `#tag` for tags, `@@name` for mentions) after the
/// title's `path=` prefix, and `tab.title` itself with nothing selected.
/// A title without an `=` renders the bare label.
export function graphTabLabel(t: GraphTab): string {
  const label = t.selectedNodeLabel?.trim();
  if (!label) return t.title;
  const equalsAt = t.title.indexOf("=");
  if (equalsAt <= 0) return label;
  return `${t.title.slice(0, equalsAt)}=${label}`;
}

/// Optional context for `browserTabLabel`. `workspaceName` is the
/// display name to render when the tab points at the workspace root
/// (no selection, or a file directly under root). `selectedIsDir`
/// disambiguates "the user clicked a directory row" vs "the user
/// clicked a file row" when the path string alone is ambiguous;
/// when omitted, a trailing slash on `selected` is the fallback
/// signal.
export type BrowserLabelCtx = {
  workspaceName?: string;
  selectedIsDir?: boolean;
};

/// Short display label for a tab - the file's basename so the tab
/// strip stays scannable even when paths are deeply nested. The
/// full path is reachable via `tabTooltip` for disambiguation.
export function tabLabel(t: Tab, ctx?: BrowserLabelCtx): string {
  if (t.kind === "terminal") return tmuxPaneName(t) ?? terminalTabName(t);
  if (t.kind === "graph") return graphTabLabel(t);
  if (t.kind === "browser") return browserTabLabel(t, ctx);
  if (t.kind === "dashboard") return t.title;
  if (t.kind === "extension") return t.title;
  const p = t.path;
  if (!p) return p;
  return basename(p);
}

/// Files tab title is always a directory. File selection shows the
/// parent dir; directory selection shows that dir; no selection or
/// selection at workspace root shows the workspace display name.
/// Trailing slash is always rendered so the tab strip is unambiguous.
/// `ctx.workspaceName` is the display name for the workspace root
/// case; when absent, falls back to the tab's own `title` (default
/// `Files`) so unit tests that don't wire workspace context still work.
export function browserTabLabel(t: BrowserTab, ctx?: BrowserLabelCtx): string {
  const workspaceName = ctx?.workspaceName?.trim();
  const rootName = workspaceName || t.title;
  if (t.directory !== undefined) {
    const name = t.directory.split("/").filter(Boolean).at(-1);
    return `${name || rootName}/`;
  }
  const selected = t.selected?.trim();
  if (!selected) return `${rootName}/`;
  const trailing = selected.endsWith("/");
  const cleaned = selected.replace(/\/+$/, "");
  if (!cleaned) return `${rootName}/`;
  const isDir = ctx?.selectedIsDir ?? trailing;
  const lastSlash = cleaned.lastIndexOf("/");
  if (isDir) {
    const dirName = lastSlash < 0 ? cleaned : cleaned.slice(lastSlash + 1);
    return `${dirName}/`;
  }
  if (lastSlash < 0) return `${rootName}/`;
  const parent = cleaned.slice(0, lastSlash);
  const parentSlash = parent.lastIndexOf("/");
  const parentName = parentSlash < 0 ? parent : parent.slice(parentSlash + 1);
  return `${parentName}/`;
}

/// Pane-local display label. Most tabs keep the basename. Duplicate
/// basenames collapse the group's shared prefix/suffix directories
/// and show only the shortest divergent ancestor; deeper divergent
/// tails render as `x/[...]/foo.md` to preserve tab-strip width.
export function tabLabelInPane(
  t: Tab,
  siblings: Tab[],
  ctx?: BrowserLabelCtx,
): string {
  if (t.kind !== "file") return tabLabel(t, ctx);
  const base = tabLabel(t);
  const duplicates = siblings.filter(
    (candidate): candidate is FileTab =>
      candidate.kind === "file" && tabLabel(candidate) === base,
  );
  if (duplicates.length <= 1) return base;

  const dirsById = new Map(
    // The directories as a person reads them: a draft's own component holds
    // its mark and lifetime id.
    duplicates.map((d) => [d.id, displayPath(d.path).split("/").slice(0, -1)]),
  );
  const dirGroups = [...dirsById.values()];
  const prefixLen = commonPrefixLength(dirGroups);
  const suffixLen = commonSuffixLength(
    dirGroups.map((dirs) => dirs.slice(prefixLen)),
  );
  const targetDirs = dirsById.get(t.id) ?? [];
  const end = suffixLen > 0 ? targetDirs.length - suffixLen : targetDirs.length;
  const unique = targetDirs.slice(prefixLen, end);
  if (unique.length === 0) return displayPath(t.path);
  if (unique.length === 1) return `${unique[0]}/${base}`;
  return `${unique[0]}/[...]/${base}`;
}

function commonPrefixLength(groups: string[][]): number {
  if (groups.length === 0) return 0;
  const max = Math.min(...groups.map((g) => g.length));
  let i = 0;
  for (; i < max; i++) {
    const value = groups[0]![i];
    if (!groups.every((g) => g[i] === value)) break;
  }
  return i;
}

function commonSuffixLength(groups: string[][]): number {
  if (groups.length === 0) return 0;
  const max = Math.min(...groups.map((g) => g.length));
  let i = 0;
  for (; i < max; i++) {
    const value = groups[0]![groups[0]!.length - 1 - i];
    if (!groups.every((g) => g[g.length - 1 - i] === value)) break;
  }
  return i;
}

/// Full path for a tab. Used as the tab's title attribute so two
/// files with the same basename in different directories can still be
/// told apart on hover.
export function tabTooltip(t: Tab): string {
  if (t.kind === "terminal") {
    const name = terminalTabName(t);
    const status = t.programStatus;
    if (!status) return name;
    const winner = programVisual(status).attention ?? [...status.records].sort((a, b) => b.update_order - a.update_order)[0];
    return winner ? `${name}: ${programSummary(winner, status)}` : name;
  }
  if (t.kind === "graph") {
    // Surface the selected node's id, so hover disambiguates two Graph
    // tabs whose labels collide (`index.md` in different directories).
    return t.selectedNodeId ? `Graph: ${t.selectedNodeId}` : "Graph: workspace";
  }
  if (t.kind === "browser") {
    // Surface the per-tab selection so hover disambiguates two Files
    // tabs whose basenames collide (e.g. `index.md` in different dirs).
    return t.selected ? `File Browser: ${t.selected}` : "File Browser";
  }
  if (t.kind === "dashboard") return t.title;
  if (t.kind === "extension") return `${t.title} (${t.extensionId})`;
  // A draft's tab is named as a person reads it, never by its client path.
  return displayPath(t.path);
}

export function terminalTabName(t: TerminalTab): string {
  return t.title.trim() || "Terminal";
}

/// What tmux calls the pane a terminal tab shows, which is how a tmux pane is
/// labelled: its foreground command, never a title its shell set. The
/// tab's own name is the session's tab name, which the server keeps unique,
/// so two panes tmux calls the same differ there by a suffix that says
/// nothing about either pane. Null for any other tab, and for a pane the
/// roster has not named.
export function tmuxPaneName(t: TerminalTab): string | null {
  if (!t.tmuxPane || !t.terminalSessionId) return null;
  const entry = terminalRoster.find((e) => e.id === t.terminalSessionId);
  return entry?.tmux_name?.trim() || null;
}

export const DEFAULT_TERMINAL_GROUP = "default";

/// The tab's broadcast group, normalized. An empty / unset group is
/// "default", so a brand-new terminal always belongs to a group and the
/// `"default"` string is never special-cased in code.
export function terminalTabGroup(t: TerminalTab): string {
  return t.group?.trim() || DEFAULT_TERMINAL_GROUP;
}

export function normalizeTerminalMetadata(
  name: string,
  group: string | null | undefined,
): TerminalMetadata {
  return {
    name: name.trim() || "Terminal",
    group: group?.trim() || DEFAULT_TERMINAL_GROUP,
  };
}

export function currentTerminalMetadata(tab: TerminalTab): TerminalMetadata {
  return {
    name: terminalTabName(tab),
    group: terminalTabGroup(tab),
  };
}

export function terminalMetadataDraft(tab: TerminalTab): TerminalMetadata {
  return tab.terminalMetadataDraft ?? currentTerminalMetadata(tab);
}

export function setTerminalMetadataDraft(
  tab: TerminalTab,
  name: string,
  group: string | null | undefined,
): void {
  tab.terminalMetadataDraft = { name, group: group ?? "" };
  tab.terminalMetadataError = undefined;
}

export function resetTerminalMetadataDraft(tab: TerminalTab): void {
  tab.terminalMetadataDraft = undefined;
  tab.terminalMetadataError = undefined;
}

/// Apply an authoritative broadcast group to the tab mirror. A blank value
/// normalizes to `default` so every local broadcast decision has a group.
export function setTerminalGroup(t: TerminalTab, group: string): void {
  t.group = group.trim() || DEFAULT_TERMINAL_GROUP;
}

const exitedTerminalIdentities = new WeakMap<TerminalTab, readonly [string, number | undefined]>();

/// Native close compares the same exited slot before and after its Exit frame.
/// Only that exact tab's recorded incarnation survives the clear; it is not a
/// live session and is never serialized or used to reconnect. A restored tab
/// can exit before its Session prelude; its absent generation stays absent.
export function terminalCloseIdentity(tab: TerminalTab): readonly [string | undefined, number | undefined] {
  if (tab.terminalSessionId === undefined && tab.keyboardProtocolGeneration === undefined) {
    const exited = exitedTerminalIdentities.get(tab);
    if (exited) return exited;
  }
  return [tab.terminalSessionId, tab.keyboardProtocolGeneration];
}

/// Return the tab's keyboard-protocol state, lazily creating it on first
/// use. `fresh` resets it in place and drops its generation when the caller
/// cannot prove it belongs to the current session. A proven reattach keeps
/// the program's negotiated modes across a component remount. See the
/// `keyboardProtocol` field on `TerminalTab`.
export function ensureTerminalKeyboardProtocol(
  tab: TerminalTab,
  fresh: boolean,
): TerminalKeyboardProtocolState {
  if (fresh || !tab.keyboardProtocol) {
    exitedTerminalIdentities.delete(tab);
    tab.keyboardProtocolGeneration = undefined;
  }
  if (!tab.keyboardProtocol) {
    tab.keyboardProtocol = createTerminalKeyboardProtocolState();
  } else if (fresh) {
    resetTerminalKeyboardProtocolState(tab.keyboardProtocol);
  }
  return tab.keyboardProtocol;
}

/// Whether a cached keyboard generation is exactly representable and nonnegative.
export function isTerminalKeyboardProtocolGeneration(generation: unknown): generation is number {
  return typeof generation === "number" && Number.isSafeInteger(generation) && generation >= 0;
}

/// Bind the keyboard snapshot to the generation confirmed by a session answer.
export function setTerminalKeyboardProtocolGeneration(tab: TerminalTab, generation: number): void {
  exitedTerminalIdentities.delete(tab);
  tab.keyboardProtocolGeneration = isTerminalKeyboardProtocolGeneration(generation)
    ? generation : undefined;
}

/// Walks `state.nodes` defensively because this runs from component teardown
/// too: `registerTerminalMetadataSink`'s unregister fires inside the Svelte
/// batch that a split commits, and Svelte serves a torn-down branch the
/// PRE-batch value of every source. A node added by the same batch (the new
/// pane and its split) therefore reads back as `undefined` while `ownKeys`
/// still lists it, so `Object.values` hands out holes. Skipping them observes
/// the layout as it was when the effect was alive, which is what the teardown
/// wants; throwing on the hole aborts the flush mid-render and wedges the
/// window.
function terminalTabsIn(state: LayoutState): TerminalTab[] {
  const out: TerminalTab[] = [];
  for (const node of Object.values(state.nodes)) {
    if (!node || node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "terminal") out.push(tab);
    }
  }
  return out;
}

function nextTerminalTitle(state: LayoutState = layout): string {
  let max = 0;
  for (const tab of terminalTabsIn(state)) {
    const title = terminalTabName(tab);
    const match = /^Terminal(?:-(\d+))?$/.exec(title);
    if (!match) continue;
    const n = match[1] ? Number(match[1]) : 1;
    if (Number.isInteger(n) && n > max) max = n;
  }
  return `Terminal-${max + 1}`;
}

/// Replace a local creation placeholder with a server-provided proposal. The
/// terminal registry still settles the final name and the attach prelude
/// replaces this value. A failed fetch leaves the placeholder in place.
export async function applyGlobalTerminalName(tab: TerminalTab): Promise<void> {
  try {
    const name = (await api.terminalNextName()).trim();
    if (!name) return;
    // Mutate the tab from the layout on screen, NOT the passed reference. A
    // tab object pushed into `$state` is only reactive through its Svelte
    // proxy; writing `tab.title` on the original (pre-push) object updates
    // the data but never re-renders the name. Re-find the proxy by id (this
    // also covers the tab being closed / moved out mid-fetch -> not found ->
    // skip). While Hybrid Nav is up the screen shows its draft, the only tree
    // that holds a staged terminal.
    const shown = terminalTabsIn(activeLayout()).find((t) => t.id === tab.id);
    if (!shown) return;
    shown.title = name;
  } catch {
    // Keep the local placeholder name; the global counter is a nicety, not a
    // correctness requirement.
  }
}

/// Each pane (Hybrid in user-facing copy) has two tab sides. Side A
/// uses `tabs` / `activeTabId` fields; side B uses
/// `bTabs` / `bActiveTabId`. `side` selects which tab strip and active
/// content the user is currently looking at.
export type HybridTheme = "dark" | "light";
export type PaneSide = "a" | "b";
export type TabDestination = {
  paneId?: string | null;
  side?: PaneSide | null;
};
export type ResolvedTabDestination = {
  paneId: string;
  side: PaneSide;
};

export type Pane = {
  id: string;
  tabs: Tab[];
  activeTabId: string | null;
  bTabs?: Tab[];
  bActiveTabId?: string | null;
  side?: PaneSide;
  /// Visible-side theme override (`undefined` = follow global).
  theme?: HybridTheme;
};

export function paneSide(p: Pane): PaneSide {
  return p.side === "b" ? "b" : "a";
}

export function oppositePaneSide(side: PaneSide): PaneSide {
  return side === "a" ? "b" : "a";
}

export function paneTabs(p: Pane, side: PaneSide = paneSide(p)): Tab[] {
  return side === "b" ? (p.bTabs ?? []) : p.tabs;
}

function mutablePaneTabs(p: Pane, side: PaneSide = paneSide(p)): Tab[] {
  if (side === "b") {
    if (!p.bTabs) p.bTabs = [];
    return p.bTabs;
  }
  return p.tabs;
}

export function paneActiveTabId(
  p: Pane,
  side: PaneSide = paneSide(p),
): string | null {
  return side === "b" ? (p.bActiveTabId ?? null) : p.activeTabId;
}

function setPaneActiveTabId(
  p: Pane,
  tabId: string | null,
  side: PaneSide = paneSide(p),
): void {
  if (side === "b") p.bActiveTabId = tabId;
  else p.activeTabId = tabId;
}

function placeCreatedTab(p: Pane, side: PaneSide, tabId: string, focus = true): void {
  if (focus) {
    setPaneActiveTabId(p, tabId, side);
    p.side = side;
    layout.activePaneId = p.id;
  } else if (!paneActiveTabId(p, side)) {
    setPaneActiveTabId(p, tabId, side);
    if (!paneActiveTabId(p, paneSide(p))) p.side = side;
  }
}

export function activeTabInPane(p: Pane, side: PaneSide = paneSide(p)): Tab | null {
  const activeId = paneActiveTabId(p, side);
  if (!activeId) return null;
  return paneTabs(p, side).find((tab) => tab.id === activeId) ?? null;
}

export function allPaneTabs(p: Pane): Tab[] {
  return [...p.tabs, ...(p.bTabs ?? [])];
}

type PaneTabOrderEntry = {
  side: PaneSide;
  tab: Tab;
};

/// Stable whole-Hybrid tab order: side A in strip order, then side B in strip
/// order. Tab rotation wraps across this combined list.
function paneTabOrder(p: Pane): PaneTabOrderEntry[] {
  return [
    ...paneTabs(p, "a").map((tab) => ({ side: "a" as const, tab })),
    ...paneTabs(p, "b").map((tab) => ({ side: "b" as const, tab })),
  ];
}

function paneHasAnyTabs(p: Pane): boolean {
  return p.tabs.length > 0 || (p.bTabs?.length ?? 0) > 0;
}

function findTabInPane(
  p: Pane,
  tabId: string,
  side?: PaneSide,
): { side: PaneSide; tabs: Tab[]; index: number; tab: Tab } | null {
  if (!side || side === "a") {
    const aIndex = p.tabs.findIndex((tab) => tab.id === tabId);
    if (aIndex >= 0) {
      return { side: "a", tabs: p.tabs, index: aIndex, tab: p.tabs[aIndex]! };
    }
  }
  if (!side || side === "b") {
    const bTabs = p.bTabs ?? [];
    const bIndex = bTabs.findIndex((tab) => tab.id === tabId);
    if (bIndex >= 0) {
      return { side: "b", tabs: bTabs, index: bIndex, tab: bTabs[bIndex]! };
    }
  }
  return null;
}

export type FocusColor = "blue" | "orange" | "green" | "pink" | "grey";

export type Split = {
  id: string;
  kind: "split";
  direction: "row" | "column";
  /// children IDs from `nodes` map.
  a: string;
  b: string;
  /// Fraction of the split's main-axis length given to child `a`.
  /// Range (0..1); 0.5 is even. Updated live by the divider drag in
  /// Workspace.svelte and persisted in the URL hash.
  ratio: number;
};

export type LeafNode = Pane & { kind: "leaf" };
export type SplitNode = Split;
export type Node = LeafNode | SplitNode;

export const layout = $state<{
  rootId: string;
  nodes: Record<string, Node>;
  activePaneId: string;
  focusColor: FocusColor;
}>(
  (() => {
    const pane: LeafNode = {
      kind: "leaf",
      id: id("pane"),
      tabs: [],
      activeTabId: null,
    };
    return {
      rootId: pane.id,
      nodes: { [pane.id]: pane },
      activePaneId: pane.id,
      focusColor: "blue",
    };
  })(),
);

export type LayoutState = typeof layout;

/// Resolve an optional tab destination against the live layout. An omitted
/// pane or side uses the current active context. An explicit pane that is not
/// a live leaf refuses instead of redirecting the tab to the active pane.
export function resolveTabDestination(
  destination: TabDestination = {},
): ResolvedTabDestination | null {
  const paneId = destination.paneId ?? layout.activePaneId;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  return {
    paneId,
    side: destination.side ?? paneSide(node),
  };
}

/// Staged spawn intent for Hybrid Nav spawn keys. The intent queues
/// here so the pane-mode "Enter commit / Esc discard" contract holds
/// for every keystroke; `commitPaneMode()` materializes it as part of
/// the seal. A second staging overwrites the first; Esc clears it
/// without spawning.
export type PaneModeSpawnKind = "terminal" | "browser" | "graph" | "dashboard";
export type PaneModeSpawnIntent = {
  kind: PaneModeSpawnKind;
  ctx: SpawnContext;
};
export type PaneModeDraftEditorKind = "draft" | "diagram";
export interface PaneModeStagedDraftEditor {
  id: string;
  paneId: string;
  side: PaneSide;
  kind: PaneModeDraftEditorKind;
}

/// What a transaction in a tmux window asks tmux for on Enter. tmux owns that
/// window's layout, so the draft only previews it: a split adds an empty pane
/// to the draft, and the commit leaves the live tree to the layout tmux
/// answers with.
export interface PaneModeTmux {
  /// The staged splits in order: the tmux pane each splits, and the session
  /// of the tab that shows it.
  splits: { sessionId: string; pane: string; horizontal: boolean }[];
  /// Draft splits whose divider moved.
  resized: string[];
}

export const paneMode = $state<{
  active: boolean;
  draft: LayoutState | null;
  spawnIntent: PaneModeSpawnIntent | null;
  stale: boolean;
  entryLayout: SerNode | null;
  pendingRemoteLayout: SerNode | null;
  /// Queue of "new draft editor" intents staged during the current
  /// pane-mode session. Materialized on Enter (commit); discarded on
  /// Esc (cancel). Each entry pins the target paneId at press time so
  /// later focus changes don't redirect materialization.
  stagedDraftEditors: PaneModeStagedDraftEditor[];
  /// Set when the mode was entered in a tmux window.
  tmux: PaneModeTmux | null;
}>({
  active: false,
  draft: null,
  spawnIntent: null,
  stale: false,
  entryLayout: null,
  pendingRemoteLayout: null,
  stagedDraftEditors: [],
  tmux: null,
});

type PaneModeSettledSink = (pendingRemoteLayout: SerNode | null) => void;
const paneModeSettledSinks = new Set<PaneModeSettledSink>();

/// Register work that must run only after Hybrid Nav's draft has either
/// committed or been discarded (entered, too: `enterPaneMode` also notifies,
/// since it replaces any prior draft). Returns the unregister function.
export function registerPaneModeSettledSink(
  sink: PaneModeSettledSink,
): () => void {
  paneModeSettledSinks.add(sink);
  return () => {
    paneModeSettledSinks.delete(sink);
  };
}

function notifyPaneModeSettled(pendingRemoteLayout: SerNode | null = null): void {
  for (const sink of paneModeSettledSinks) sink(pendingRemoteLayout);
}

/// Single-fire wobble bus. Each pane's entry holds a monotonic
/// counter; bumping it on a structural event (split / close /
/// pane-move) lets the Pane component re-trigger its CSS
/// animation by toggling the wobble class. Counters never reset
/// because the consumer only cares about the change, not the
/// value.
export const paneWobble = $state<{ versions: Record<string, number> }>({
  versions: {},
});

export function requestPaneWobble(paneId: string): void {
  if (!paneId) return;
  paneWobble.versions[paneId] = (paneWobble.versions[paneId] ?? 0) + 1;
}

/// Single-fire attention flash for the A/B side-toggle button. A close
/// shortcut on an empty visible side flips to the populated opposite side,
/// while the flash explains why the pane/window stays open.
export const paneSideToggleFlash = $state<{ versions: Record<string, number> }>({
  versions: {},
});

export function requestPaneSideToggleFlash(paneId: string): void {
  if (!paneId) return;
  paneSideToggleFlash.versions[paneId] =
    (paneSideToggleFlash.versions[paneId] ?? 0) + 1;
}

export function activeLayout(): LayoutState {
  return paneMode.active && paneMode.draft ? paneMode.draft : layout;
}

function pane(id: string): LeafNode {
  const n = layout.nodes[id];
  if (!n || n.kind !== "leaf") throw new Error(`not a pane: ${id}`);
  return n;
}

function leafPaneFrom(state: LayoutState, paneId: string): LeafNode | null {
  const n = state.nodes[paneId];
  return n && n.kind === "leaf" ? n : null;
}

/// The layout's pane `id` for a gesture that names the pane it was made in,
/// or null for a pane only Hybrid Nav's draft has: the window drew it, but
/// it is no pane of the layout's and holds nothing there to act on. Any
/// other id that is no pane throws, as `pane` does.
function paneUnlessDraftOnly(id: string): LeafNode | null {
  const draft = paneMode.active ? paneMode.draft : null;
  if (draft && leafPaneFrom(draft, id) && !leafPaneFrom(layout, id)) return null;
  return pane(id);
}

export function activePane(): LeafNode {
  const current = activeLayout();
  const n = current.nodes[current.activePaneId];
  if (!n || n.kind !== "leaf") throw new Error(`not a pane: ${current.activePaneId}`);
  return n;
}

const CLOSED_TAB_LIMIT = 20;
const recentlyClosedTabs = $state<ClosedTab[]>([]);
const localTabDrops = new Set<string>();

function tabDropKey(paneId: string, tabId: string, side?: PaneSide): string {
  return `${paneId}:${side ?? "*"}:${tabId}`;
}

export function markLocalTabDrop(
  fromPaneId: string,
  tabId: string,
  side?: PaneSide,
): void {
  localTabDrops.add(tabDropKey(fromPaneId, tabId, side));
}

function consumeLocalTabDrop(paneId: string, tabId: string, side?: PaneSide): boolean {
  const exact = side ? tabDropKey(paneId, tabId, side) : null;
  if (exact && localTabDrops.delete(exact)) return true;
  return localTabDrops.delete(tabDropKey(paneId, tabId));
}

export function shouldCloseTabAfterDragEnd(
  paneId: string,
  tabId: string,
  dropEffect: string | undefined,
  side?: PaneSide,
): boolean {
  // A cross-window drop that a target accepted (dropEffect === "move") leaves
  // the source tab still in this pane: remove it so the visual matches the
  // cross-window result. This applies to terminals: all standalone
  // terminal windows share one `/terminal` tenant (one PTY registry), so the
  // target window re-attached to this SAME live PTY by id - a true MOVE. The
  // source close is made PTY-preserving by the drag-end's `markTerminalMovingOut`
  // (the close-sink then skips the WS `close` frame), so the terminal leaves
  // here with its shell + history intact and reappears in the target with no
  // duplicate. If the source pane then becomes empty, the close-on-last-tab
  // watcher closes the window - correct (no empty terminal window).
  if (dropEffect !== "move") return false;
  const localDrop = consumeLocalTabDrop(paneId, tabId, side);
  // The pane is the one the drag began in, which the window drew: the
  // draft's while Hybrid Nav is up.
  const stillHere = tabNamedInPane(paneId, tabId, side) !== null;
  return stillHere && !localDrop;
}

/// Whether a closed tab can be reopened now: one is remembered, and Hybrid
/// Nav is not up (see `reopenClosedTab`).
export function canReopenClosedTab(): boolean {
  return recentlyClosedTabs.length > 0 && !paneMode.active;
}

export function clearRecentlyClosedTabsForTest(): void {
  recentlyClosedTabs.length = 0;
  localTabDrops.clear();
}

/// The local drops a source's dragend has not yet consumed, for tests.
export function localTabDropKeysForTest(): string[] {
  return [...localTabDrops];
}

function rememberClosedTab(
  paneId: string,
  side: PaneSide,
  tab: Tab,
  keptDraft: boolean,
): void {
  recentlyClosedTabs.push({
    paneId,
    side,
    tab: cloneTab(tab),
    keptDraft,
    readFailed: tab.kind === "file" && tabLoadFailures.has(tab.id),
  });
  if (recentlyClosedTabs.length > CLOSED_TAB_LIMIT) {
    const evicted = recentlyClosedTabs.splice(0, recentlyClosedTabs.length - CLOSED_TAB_LIMIT);
    for (const entry of evicted) forgetClosedTab(entry.tab.id);
  }
}

/// A closed tab that leaves the recently-closed stack is not coming back
/// under its id, unless it is open again or still in the stack: what the
/// page counted for it by id goes (`localEdits`, `renameCounts`).
function forgetClosedTab(tabId: string): void {
  if (tabIdExists(tabId) || recentlyClosedTabs.some((entry) => entry.tab.id === tabId)) return;
  localEdits.delete(tabId);
  renameCounts.delete(tabId);
}

/// Reopen the tab closed last, where it was. Refused while Hybrid Nav is up,
/// with the closed tab still remembered for a reopen after the mode: the tab
/// would enter the layout under a draft that does not place it, so Enter
/// would drop it again with no close, or, where the layout has lost the
/// closed tab's pane, it would go into the draft's own pane and vanish with
/// the draft at Escape, its record already spent.
export function reopenClosedTab(): boolean {
  if (paneMode.active) return false;
  const entry = recentlyClosedTabs.pop();
  if (!entry) return false;
  const targetNode = layout.nodes[entry.paneId];
  const target =
    targetNode && targetNode.kind === "leaf" ? targetNode : activePane();
  // A draft whose close discarded or promoted it, found its file missing or
  // followed the delete of its path has no file left there, so re-adding that
  // path would open a missing-file tab pointing at the just-deleted draft.
  // Mint a fresh draft and carry the closed buffer's content into it instead,
  // so a reopen restores the user's text. A draft the close kept still has
  // its file, and reopens by its path like any other file.
  if (isDraftTab(entry.tab) && !entry.keptDraft) {
    void recoverClosedDraft(target.id, entry.side, entry.tab, entry.readFailed);
    return true;
  }
  const tab = tabForReopen(entry.tab);
  if (tabIdExists(tab.id)) {
    tab.id = id(tab.kind === "terminal" ? "term" : "tab");
  }
  const side = entry.side;
  mutablePaneTabs(target, side).push(tab);
  setPaneActiveTabId(target, tab.id, side);
  target.side = side;
  layout.activePaneId = target.id;
  // The close retired the load that was running (`endTabLoad`), so a tab
  // whose load never finished starts a new one. So does a kept draft whose
  // last read failed: its buffer holds only the bytes that had arrived. A
  // kept draft whose buffer was the file is replayed as it closed, unsaved
  // text included, as any other file's tab is.
  if (tab.kind === "file" && (tab.loading || (entry.keptDraft && entry.readFailed))) {
    void loadTabContent(tab.id, tab.path);
  }
  return true;
}

/// Reopen a closed draft as a fresh draft. The original draft file no
/// longer exists (discarded or promoted during the close, or deleted before
/// it), so mint a new draft of the same kind (markdown or diagram) and seed
/// it with the closed buffer's content when that content is more than the
/// default seed and was the file: a load that had not finished and a read
/// that had failed (`readFailed`) each leave only the bytes that had
/// arrived. A drawing's text that does not parse is text the save refuses,
/// so no write carries it here either: it goes back as the new draft's
/// unsaved buffer, and the save's own check then says on the save line why
/// it is not written, so the draft's close asks before the text is thrown
/// away. Async: draft creation is a server round-trip, so reopenClosedTab
/// fires this and returns.
async function recoverClosedDraft(
  paneId: string,
  side: PaneSide,
  closed: FileTab,
  readFailed: boolean,
): Promise<void> {
  try {
    const diagram = isExcalidraw(closed.path);
    const { path } = diagram
      ? await api.createDiagram()
      : await api.createDraft();
    const seed = diagram ? NEW_DIAGRAM_SEED : NEW_DRAFT_SEED;
    const wasFile = !closed.loading && !readFailed;
    const carried = wasFile && closed.content.trim().length > 0 && closed.content !== seed;
    const unsavable = carried && diagram && validateJsonBuffer(closed.content) !== null;
    if (carried && !unsavable) {
      await api.write(path, closed.content);
    }
    // Lazy import to break the eager cyclic dependency with store.svelte
    // (see the import-site comment at the top of this module).
    const { noteDraftCreated } = await import("./store.svelte");
    await noteDraftCreated(path);
    const node = layout.nodes[paneId];
    const openPaneId = node && node.kind === "leaf" ? paneId : activePane().id;
    await openInPane(openPaneId, path, {
      side,
    });
    if (unsavable) {
      const at = tabsForPath(path)[0];
      const reopened = at ? liveFileTabById(at.tabId) : null;
      // Only over a load that gave the new draft's file: a tab that failed to
      // load holds no buffer to put the text over.
      if (reopened && !reopened.loading && !reopened.error) {
        reopened.content = closed.content;
        await performSave(reopened);
      }
    }
  } catch (err) {
    console.warn("[chan] reopen closed draft failed", err);
    notify(
      reportUncertainOutcome("Reopen draft", err, refreshDrafts) ??
        `Reopen draft failed: ${(err as Error).message}`,
    );
  }
}

function tabIdExists(tabId: string): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.id === tabId),
  );
}

/// A reopened tab is a NEW session over the same identity, so everything the
/// clone carries that belongs to the session that ended is stripped here.
/// The terminal's Rich Prompt draft folder is deleted by the close itself, so
/// carrying its path would rebind the bubble to a folder that is gone.
function tabForReopen(src: Tab): Tab {
  const tab = cloneTab(src);
  if (tab.kind === "terminal") {
    tab.cliCommandPending = undefined;
    tab.cliReloadNotice = undefined;
    tab.terminalSessionId = undefined;
    tab.keyboardProtocol = undefined;
    tab.keyboardProtocolGeneration = undefined;
    tab.submitAgent = undefined;
    tab.controlledTerminal = undefined;
    tab.terminalEnvTabName = undefined;
    tab.terminalEnvTabGroup = undefined;
    tab.terminalEnvNamePromptDismissed = undefined;
    tab.terminalEnvPromptDismissedFor = undefined;
    tab.terminalMetadataDraft = undefined;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = undefined;
    tab.richPromptDraftPath = undefined;
    tab.richPromptCaret = undefined;
    tab.tmuxConsent = undefined;
    tab.tmuxPane = undefined;
    tab.tmuxHostGrid = undefined;
    tab.secretMasking = undefined;
    tab.secretMaskingFailed = undefined;
    tab.pendingPrompt = undefined;
    tab.queueDepth = undefined;
    tab.programStatus = undefined;
    tab.terminalProgram = undefined;
    tab.terminalActivity = undefined;
    tab.terminalActivityPulsing = undefined;
    tab.teamWorkPending = undefined;
  }
  if (tab.kind === "file") {
    tab.doc = undefined;
    tab.externalChange = undefined;
    // `openedEmpty` is a claim about what a load found on disk. A reopened
    // tab whose load had finished reads nothing: it replays the buffer the
    // close kept, and carrying the marker would let the next close delete a
    // file this tab never read, which after an auto-discard is a file
    // something else recreated. A reopened tab whose load had not finished
    // loads again, and that load sets the marker from what it finds.
    tab.openedEmpty = undefined;
    // `loading` stays as the close found it. A finished load's buffer is
    // replayed as it is; a load that never finished left only the bytes that
    // had arrived, which are not the file, so `reopenClosedTab` loads the
    // file again.
  }
  return tab;
}

/// Ensure the named tab has a FindState attached and open it.
/// Called by the chan:command "app.find.open" handler. Idempotent:
/// reopening a bar that's already open just refocuses the input
/// (FindBar's mount effect handles that side).
export function openFind(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found) return;
  // Canvas mode has no text host for the find bar to mount into; the
  // whiteboard owns its own search. Opening find would set invisible
  // state, so no-op (source mode of the same file still finds).
  if (found.tab.mode === "canvas") return;
  if (!found.tab.find) found.tab.find = makeFindState();
  found.tab.find.open = true;
  found.tab.find.focusNonce += 1;
}

/// Close the find bar for the named tab. Leaves the query string
/// in place so reopening picks up where the user left off; the
/// matches array is cleared (FindBar's onDestroy already clears
/// the editor decorations).
export function closeFind(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found || !found.tab.find) return;
  found.tab.find.open = false;
  found.tab.find.matches = [];
  found.tab.find.currentIndex = -1;
  found.tab.find.truncated = false;
}

/// The find bar's writes to the tab's find state. The bar computes each value
/// (the rescan, the re-anchored index, the stepping) but the state is the
/// tab's, so it lands here rather than on the bar's prop.
export function setFindQuery(find: FindState, query: string): void {
  find.query = query;
}
export function setFindCaseSensitive(find: FindState, on: boolean): void {
  find.caseSensitive = on;
}
export function setFindResults(
  find: FindState,
  matches: FindRange[],
  currentIndex: number,
  truncated: boolean,
): void {
  find.matches = matches;
  find.currentIndex = currentIndex;
  find.truncated = truncated;
}
export function setFindCurrentIndex(find: FindState, index: number): void {
  find.currentIndex = index;
}

/// Active file tab of the focused pane, or null if the pane is
/// empty / its active tab isn't a file tab. Used by the host-
/// driven command bridge (App.svelte runCommand) so app.find.*
/// can target whichever tab the user is currently looking at
/// without each call site re-deriving the lookup.
export function activeFileTab(): FileTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "file") return null;
  return t;
}

export function activeTerminalTab(): TerminalTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "terminal") return null;
  return t;
}

export function activeGraphTab(): GraphTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "graph") return null;
  return t;
}

export function activeBrowserTab(): BrowserTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "browser") return null;
  return t;
}

export function activeDashboardTab(): DashboardTab | null {
  const p = activePane();
  const t = activeTabInPane(p);
  if (!t || t.kind !== "dashboard") return null;
  return t;
}

/// Flip `Group broadcast` for the active terminal: what the command and its
/// chord run, as the tab menu's row does on its own tab. No-op when the
/// active tab isn't a terminal.
export function toggleActiveTerminalBroadcastSelectAll(): void {
  const tab = activeTerminalTab();
  if (tab) toggleTerminalGroupBroadcast(tab);
}

/// Select-all / deselect-all for a terminal's whole broadcast GROUP, spanning
/// every window of the tenant (not just the local layout). Local same-group
/// tabs flip directly (self via broadcastEnabled, others via targets);
/// same-group terminals in OTHER windows flip via the server, which routes a
/// `terminal_broadcast` command to their owning window. "All on" is computed
/// across both so one click consistently fills or clears the group. Members
/// whose window no page holds are left out (see `crossWindowBroadcastMembers`):
/// nothing would flip them, so counting them would leave the group impossible
/// to clear. Backs the menu button and the Cmd+Shift+I chord.
export function toggleTerminalGroupBroadcast(tab: TerminalTab): void {
  const group = terminalTabGroup(tab);
  const localTargets = allTerminalTabs().filter(
    (t) => terminalTabGroup(t) === group,
  );
  const crossMembers = crossWindowBroadcastMembers(tab);
  if (localTargets.length === 0 && crossMembers.length === 0) return;
  const selected = new Set(terminalBroadcastMemberIds(tab));
  const localAllOn = localTargets.every((t) =>
    t.id === tab.id ? tab.broadcastEnabled : selected.has(t.id),
  );
  const crossAllOn = crossMembers.every((m) => m.broadcast);
  const select = !(localAllOn && crossAllOn);
  for (const target of localTargets) {
    if (target.id === tab.id) {
      setTerminalBroadcastEnabled(tab, select);
    } else {
      setTerminalBroadcastTarget(tab, target.id, select);
    }
  }
  for (const member of crossMembers) {
    void api.setTerminalSessionBroadcast(member.id, select);
  }
}

/// Set a local terminal's broadcast toggle by its live session id. This is
/// the `terminal_broadcast` window-command entry point: another window's
/// `Group broadcast` or per-row toggle reaches the owning window here, which
/// flips the matching tab so the normal `set-broadcast` sync + sign + fan run
/// unchanged. No-op when no local tab hosts that session.
export function setTerminalBroadcastBySession(sessionId: string, on: boolean): void {
  const tab = allTerminalTabs().find((t) => t.terminalSessionId === sessionId);
  if (tab) setTerminalBroadcastEnabled(tab, on);
}

/// Team Work lead-terminal factory. Spawns a fresh (normal) terminal in the
/// active pane and returns it. The New team flow uses the returned handle so the
/// Team dialog can delete the just-spawned terminal if the user cancels before
/// committing; the orchestrator delivers the lead's identity prompt through the
/// write queue (the lead is a normal terminal - no bubble).
export function createTeamWorkLeadTerminal(
  opts: OpenTerminalOptions = {},
): TerminalTab | null {
  const p = activePane();
  const tab = openTerminalInPane(p.id, opts);
  // Mark it as a pending Team Work lead carrying the dialog's initial config.
  // The dialog edits this draft in place (and a reload reopens the dialog from
  // it); see `TerminalTab.teamWorkPending`.
  if (tab) tab.teamWorkPending = defaultTeamConfig();
  return tab;
}

/// Locate the open Team Work spawn-agents dialog's lead terminal, if any: the
/// single terminal tab still flagged `teamWorkPending`. Returns the
/// `{leadTabId, leadPaneId}` the dialog reopens against, or null when no team
/// setup is in flight. Used on reload by `store.svelte.ts` to reopen the dialog
/// over the restored lead terminal (the tab ids regenerate on restore, so the
/// per-tab flag is the bridge back to the right pane + tab).
export function findTeamWorkPendingLead(): TeamDialogRequest | null {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind === "terminal" && tab.teamWorkPending) {
        return { leadTabId: tab.id, leadPaneId: node.id };
      }
    }
  }
  return null;
}

/// Read the live config draft for a Team Work lead terminal (the dialog seeds
/// its form from this on open / reload). Null when the request no longer maps
/// to a pending lead terminal.
export function teamWorkPendingConfig(
  req: TeamDialogRequest,
): TeamDialogConfig | null {
  return teamWorkLeadTab(req)?.teamWorkPending ?? null;
}

/// Mirror the dialog's live config draft onto its lead terminal so it rides the
/// session payload (`SerTab.twk`) and survives a reload. The dialog calls this
/// on every edit; the caller also schedules a session save.
export function setTeamWorkPendingConfig(
  req: TeamDialogRequest,
  config: TeamDialogConfig,
): void {
  const tab = teamWorkLeadTab(req);
  if (tab) tab.teamWorkPending = config;
}

/// Clear the pending-dialog flag once Team Work has bootstrapped: the lead
/// terminal becomes a committed lead and must no longer reopen the dialog on a
/// subsequent reload.
export function clearTeamWorkPending(req: TeamDialogRequest): void {
  const tab = teamWorkLeadTab(req);
  if (tab) tab.teamWorkPending = undefined;
}

/// Resolve a dialog request to its lead TerminalTab, or null if the pane/tab no
/// longer exists or isn't a terminal.
function teamWorkLeadTab(req: TeamDialogRequest): TerminalTab | null {
  const node = layout.nodes[req.leadPaneId];
  if (!node || node.kind !== "leaf") return null;
  const found = findTabInPane(node, req.leadTabId);
  return found?.tab.kind === "terminal" ? found.tab : null;
}

export type OpenTerminalOptions = {
  focus?: boolean;
  cwd?: string;
  seedInput?: string;
  spawnCommand?: string;
  spawnEnv?: Record<string, string>;
  title?: string;
  sessionId?: string;
  controlledTerminal?: boolean;
  group?: string;
  side?: PaneSide;
  /// Shell profile id for the new tab. Absent uses the server's default.
  profile?: string;
};

export function openTerminalInActivePane(opts: OpenTerminalOptions = {}): TerminalTab | null {
  return openTerminalInPane(activePane().id, opts);
}

export function openTerminalInPane(
  paneId: string,
  opts: OpenTerminalOptions = {},
): TerminalTab | null {
  const p = layout.nodes[paneId];
  if (!p || p.kind !== "leaf") return null;
  const side = opts.side ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const cwd = opts.cwd?.trim();
  const seedInput = opts.seedInput?.trim();
  const spawnCommand = opts.spawnCommand?.trim();
  const spawnEnv =
    opts.spawnEnv && Object.keys(opts.spawnEnv).length > 0
      ? { ...opts.spawnEnv }
      : undefined;
  const title = opts.title?.trim();
  const group = opts.group?.trim();
  const tab: TerminalTab = {
    kind: "terminal",
    id: id("term"),
    // This is a creation proposal only. The attach prelude replaces it with
    // the registry-settled name before it becomes authoritative UI state.
    title: title || nextTerminalTitle(),
    createdAt: Date.now(),
    broadcastEnabled: false,
    broadcastTargetIds: [],
    terminalSessionId: opts.sessionId?.trim() || undefined,
    controlledTerminal: opts.controlledTerminal || undefined,
    cwd: cwd || undefined,
    seedInput: seedInput || undefined,
    spawnCommand: spawnCommand || undefined,
    spawnEnv,
    profile: opts.profile?.trim() || undefined,
    group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
  };
  if (lastMovedOut?.session === null) lastMovedOut = null;
  tabs.push(tab);
  placeCreatedTab(p, side, tab.id, opts.focus);
  // Mark an unnamed creation label as provisional. The server registry
  // settles it atomically with creation and the attach prelude replaces it.
  if (!title) {
    tab.pendingGlobalName = true;
  }
  return tab;
}

/// Re-attach payload for a session-preserving cross-window terminal MOVE.
/// Carried in the cross-window drag (CROSS_TAB_MIME) and consumed by
/// `reattachTerminalInPane`. All standalone terminal windows share one
/// `/terminal` tenant (one PTY registry), so the target window can attach to
/// this SAME live PTY by `terminalSessionId` instead of spawning a fresh
/// shell. The target's fresh terminal is empty, so its attach always replays
/// the session's full ring (like a reload); only the echo-dedupe cursor
/// travels with the move.
export type TerminalMovePayload = {
  terminalSessionId: string;
  title?: string;
  /// The moved shell's real CHAN_TAB_NAME (the source tab's env-name snapshot),
  /// so the target can tell whether a conflict-forced `-N` rename leaves the
  /// env stale and must surface the restart warning.
  terminalEnvTabName?: string;
  group?: string;
  cwd?: string;
  /// The source tab's session snapshot (`crossWindowTerminalSnapshot`), which
  /// carries everything a reload restores. Optional because the sending window
  /// may be an older build; absent, the fields above rebuild the shell alone.
  ser?: SerTab;
};

/// Re-attach a MOVED terminal to its existing live PTY in the target window's
/// pane. Distinct from `openTerminalInPane({ sessionId })`: this preserves the
/// moved terminal's NAME verbatim (NO renumber - it's the same terminal, just
/// in a new window). The source tab is removed WITHOUT killing
/// the PTY, so the net effect is the terminal
/// leaving the source and appearing here with the same shell + history and no
/// duplicate. The PTY lives in the shared registry, so the attach succeeds.
///
/// The tab is rebuilt from the payload's session snapshot, by the same code a
/// reload runs, so a moved terminal arrives with the state a reload of it
/// would restore and a field added to the session payload is taught to one
/// mapping rather than two that drift. A payload without a snapshot, or with
/// one this build does not read as a terminal, comes from a window on another
/// version: the shell still arrives on the wire's common fields.
export function reattachTerminalInPane(
  paneId: string,
  payload: TerminalMovePayload,
): TerminalTab | null {
  const p = layout.nodes[paneId];
  if (!p || p.kind !== "leaf") return null;
  const sessionId = payload.terminalSessionId?.trim();
  if (!sessionId) return null;
  const snapshot = payload.ser?.k === "t" ? payload.ser : undefined;
  const group = payload.group?.trim();
  const tab: TerminalTab = snapshot
    ? restoreTerminalTabFromSer(snapshot)
    : {
        kind: "terminal",
        id: id("term"),
        // Preserve the last rendered value until the authoritative attach
        // prelude returns the live pair for this existing session.
        title: payload.title?.trim() || "Terminal",
        createdAt: Date.now(),
        broadcastEnabled: false,
        broadcastTargetIds: [],
        group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
      };
  // The three a session snapshot has no slot for. The live session is what
  // makes this a move rather than a fresh spawn; the environment provenance is
  // immutable and carried until the same session's attach prelude refreshes
  // it; the working directory mirrors the source so the re-attach replays from
  // where that window left off.
  if (tab.terminalSessionId !== sessionId) ensureTerminalKeyboardProtocol(tab, true);
  tab.terminalSessionId = sessionId;
  tab.terminalEnvTabName = payload.terminalEnvTabName;
  tab.cwd = payload.cwd?.trim() || undefined;
  placeMovedTerminal(p, tab, snapshot);
  return tab;
}

/// What a terminal with no session carries to another window to rebuild it:
/// its session snapshot, which holds no session, and the working directory
/// beside it. A window on an older build sends the kind and the title alone,
/// so every field is optional.
export type MovedTerminalPayload = {
  title?: string;
  group?: string;
  cwd?: string;
  ser?: SerTab;
};

/// Open a terminal moved here from another window with no session to
/// re-attach: its shell exited, or it never started. The tab is rebuilt from
/// the payload's snapshot as a reload rebuilds it and starts a new shell, so it
/// keeps nothing that belongs to a running session: no session id, no keyboard
/// protocol a session negotiated, and no controlled flag, which travels only
/// with a live session, as the start command and environment it describes do
/// not travel. This build's snapshot of a tab with no session holds none of
/// them; another build's might.
export function openMovedTerminalInPane(
  paneId: string,
  payload: MovedTerminalPayload,
): TerminalTab | null {
  const p = layout.nodes[paneId];
  if (!p || p.kind !== "leaf") return null;
  const snapshot = payload.ser?.k === "t" ? payload.ser : undefined;
  const group = payload.group?.trim();
  const tab: TerminalTab = snapshot
    ? restoreTerminalTabFromSer(snapshot)
    : {
        kind: "terminal",
        id: id("term"),
        title: payload.title?.trim() || "Terminal",
        createdAt: Date.now(),
        broadcastEnabled: false,
        broadcastTargetIds: [],
        group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
      };
  tab.terminalSessionId = undefined;
  tab.keyboardProtocol = undefined;
  tab.keyboardProtocolGeneration = undefined;
  tab.controlledTerminal = undefined;
  // A session snapshot has no slot for the working directory; the payload
  // carries it beside the snapshot, as a re-attach's does.
  tab.cwd = payload.cwd?.trim() || undefined;
  placeMovedTerminal(p, tab, snapshot);
  return tab;
}

/// The status a window shows for a terminal moved here with no session: it
/// opened a new shell, and what did not move, named and never valued. `left`
/// is the payload's list; the session is named whatever it holds, since it
/// never moves.
export function movedTerminalStatus(title: string, left: unknown): string {
  const named = Array.isArray(left) ? left : [];
  const stayed = [
    "session",
    ...(named.includes("command") ? ["start command"] : []),
    ...(named.includes("environment") ? ["environment"] : []),
  ];
  const list =
    stayed.length === 1 ? stayed[0] : `${stayed.slice(0, -1).join(", ")} and ${stayed.at(-1)}`;
  return `Moved terminal ${title} opened a new shell here; its ${list} did not move`;
}

/// Put a terminal moved here from another window in its pane, active.
function placeMovedTerminal(p: LeafNode, tab: TerminalTab, snapshot: SerTab | undefined): void {
  const side = paneSide(p);
  mutablePaneTabs(p, side).push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
  layout.activePaneId = p.id;
  // Bubble visibility is per-window UI state keyed by tab id, not a tab field,
  // so it does not ride the snapshot into the rebuilt tab. A prompt still in
  // the queue is only actionable with the bubble open, which is why a reload
  // reopens it and why a move does too.
  if (snapshot?.rpv) showRichPromptForTab(tab.id);
  if (snapshot?.rpt) setRichPromptToolbarOpen(tab.id, true);
  // Pull keyboard focus to the just-dropped terminal: making it the active
  // tab isn't enough on its own (the terminal's focus effect only grabs the
  // terminal on a focus pulse), so fire the same pulse a chord-driven tab
  // switch uses.
  bumpTabFocusPulse();
}

export type OpenGraphOptions = Partial<
  Pick<GraphTab, "depth" | "expanded" | "pendingSelectId" | "title" | "filters">
> & {
  side?: PaneSide;
  focus?: boolean;
};

/// What every graph tab is titled until a node is selected.
export const GRAPH_TAB_TITLE = "path=workspace";

/// A graph tab is the one graph of the whole workspace: a tag, a mention,
/// a contact, a language, a file or a directory is a selection in it. A
/// saved tab or a link from when a tab carried a scope of its own (`dir:`,
/// `file:`, `tag:`, `mention:`, `contact:`, `language:`) therefore reads
/// as the workspace with that node selected, and a directory scope's path
/// opened. A selection the tab or link names wins over the one its scope
/// implies.
function oneGraphOf(
  scopeId: string,
  select: string | null,
  expanded: Record<string, boolean>,
): { select: string | null; expanded: Record<string, boolean> } {
  const scoped = selectionOfScope(scopeId);
  if (!scoped) return { select, expanded };
  return {
    select: select ?? scoped.select,
    expanded: scoped.dir === null ? expanded : { ...openedForPath(scoped.dir), ...expanded },
  };
}

export const DEFAULT_GRAPH_FILTERS: GraphFilters = {
  link: true,
  tag: true,
  mention: true,
  language: true,
  img: true,
  folder: true,
  markdown: true,
  source: true,
};

export function openGraphInActivePane(opts: OpenGraphOptions = {}): GraphTab {
  return openGraphInPane(layout.activePaneId, opts);
}

export function openGraphInPane(paneId: string, opts: OpenGraphOptions = {}): GraphTab {
  const p = pane(paneId);
  const side = opts.side ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  // No dedup on spawn. Each invocation creates a fresh graph tab with
  // its own selection, filters and opened directories so the user can
  // compare two views side-by-side. Callers that want "activate the
  // existing one" can find it on `pane.tabs` and set `activeTabId`.
  const tab: GraphTab = {
    kind: "graph",
    id: id("graph"),
    title: opts.title ?? GRAPH_TAB_TITLE,
    depth: opts.depth ?? 1,
    expanded: { ...opts.expanded, "": true },
    filters: opts.filters ? { ...opts.filters } : { ...DEFAULT_GRAPH_FILTERS },
    inspectorOpen: false,
    // The graph opens on a node: the one the caller names, or the
    // workspace's own (id "", the server's directory_node_id("")), so
    // focus-on-select spotlights it and the inspector opens on it through
    // the pending-selection path.
    pendingSelectId: opts.pendingSelectId ?? "",
  };
  tabs.push(tab);
  placeCreatedTab(p, side, tab.id, opts.focus);
  return tab;
}

export type OpenBrowserOptions = {
  select?: string | null;
  side?: PaneSide;
  focus?: boolean;
};

export function openBrowserInActivePane(opts: OpenBrowserOptions = {}): BrowserTab {
  return openBrowserInPane(layout.activePaneId, opts);
}

export function openBrowserInPane(
  paneId: string,
  opts: OpenBrowserOptions = {},
): BrowserTab {
  const p = pane(paneId);
  const side = opts.side ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  // No dedup. Each press spawns a new browser tab with its own current
  // dir and inspector state.
  const tab: BrowserTab = {
    kind: "browser",
    id: id("browser"),
    title: nextBrowserTitle(),
    inspectorOpen: defaultBrowserInspectorOpen(),
    ...(opts.select ? { selected: opts.select } : {}),
  };
  tabs.push(tab);
  placeCreatedTab(p, side, tab.id, opts.focus);
  return tab;
}

/// Mirrors `nextTerminalTitle`: walk every existing browser tab,
/// find the highest "Files" / "Files N" number, return next. The
/// title is what `browserTabLabel`'s fallback path uses when the
/// workspace context isn't wired (unit tests, edge surfaces) AND it
/// also matters when two unselected FB tabs sit side-by-side - /// numbering disambiguates them in the tab strip.
function nextBrowserTitle(): string {
  let max = 0;
  let hasUnnumbered = false;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tab of allPaneTabs(node)) {
      if (tab.kind !== "browser") continue;
      const match = /^Files(?: (\d+))?$/.exec(tab.title);
      if (!match) continue;
      if (match[1] === undefined) {
        hasUnnumbered = true;
      } else {
        const n = Number(match[1]);
        if (Number.isInteger(n) && n > max) max = n;
      }
    }
  }
  if (!hasUnnumbered) return "Files";
  return `Files ${Math.max(max + 1, 2)}`;
}

/// The narrowest window laid out as a desktop's rather than a phone's: wide
/// enough to float a tab's side cards beside its content.
const WIDE_SCREEN_MIN_PX = 768;

/// Whether this screen is not a phone's, the rule the tabs' default side
/// cards follow. True with no window.
export function wideScreen(): boolean {
  if (typeof window === "undefined") return true;
  return window.innerWidth >= WIDE_SCREEN_MIN_PX;
}

export function defaultBrowserInspectorOpen(): boolean {
  return wideScreen();
}

type TerminalMetadataSink = (metadata: TerminalMetadata) => boolean;
const terminalMetadataSinks = new Map<string, TerminalMetadataSink>();

function terminalMetadataDivergenceKey(tab: TerminalTab): string | null {
  const stale = terminalStaleEnvironmentVariables(tab);
  if (stale.length === 0) return null;
  return JSON.stringify([
    terminalTabName(tab),
    terminalTabGroup(tab),
    tab.terminalEnvTabName,
    tab.terminalEnvTabGroup,
  ]);
}

function applyTerminalLiveMetadata(
  tab: TerminalTab,
  name: string,
  group: string | null | undefined,
): TerminalMetadata {
  const settled = normalizeTerminalMetadata(name, group);
  const current = currentTerminalMetadata(tab);
  const draft = tab.terminalMetadataDraft;
  const draftIsClean =
    !tab.terminalMetadataPending &&
    !tab.terminalMetadataError &&
    (!draft || (draft.name === current.name && draft.group === current.group));
  const changed = current.name !== settled.name || current.group !== settled.group;
  tab.title = settled.name;
  setTerminalGroup(tab, settled.group);
  if (draftIsClean) tab.terminalMetadataDraft = settled;
  if (changed) {
    tab.terminalEnvNamePromptDismissed = false;
    tab.terminalEnvPromptDismissedFor = undefined;
    paneModeMarkStaleForAuthoritativeMetadata(tab);
  }
  return settled;
}

export function registerTerminalMetadataSink(
  sessionId: string,
  sink: TerminalMetadataSink,
): () => void {
  terminalMetadataSinks.set(sessionId, sink);
  return () => {
    if (terminalMetadataSinks.get(sessionId) !== sink) return;
    terminalMetadataSinks.delete(sessionId);
    failTerminalMetadataRename(
      sessionId,
      "Connection closed before the metadata update was confirmed.",
    );
  };
}

/// Submit one atomic name/group proposal through the mounted terminal socket.
/// The tab and roster stay authoritative until a `renamed` frame settles it.
export function proposeTerminalMetadata(
  tab: TerminalTab,
  name: string,
  group: string | null | undefined,
): boolean {
  if (tab.terminalMetadataPending) return false;
  const proposal = normalizeTerminalMetadata(name, group);
  tab.terminalMetadataDraft = { name, group: group ?? "" };
  tab.terminalMetadataError = undefined;

  const sessionId = tab.terminalSessionId;
  const sink = sessionId ? terminalMetadataSinks.get(sessionId) : undefined;
  if (!sessionId || !sink) {
    tab.terminalMetadataError = "Terminal is disconnected.";
    return false;
  }

  tab.terminalMetadataPending = proposal;
  let sent = false;
  try {
    sent = sink(proposal);
  } catch {
    sent = false;
  }
  if (!sent) {
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = "Terminal is disconnected.";
    return false;
  }
  return true;
}

export function renameTerminalTab(
  tab: TerminalTab,
  title: string,
  group = terminalMetadataDraft(tab).group,
): boolean {
  return proposeTerminalMetadata(tab, title, group);
}

/// Apply a successful `renamed` acknowledgement to every local copy of the
/// terminal session. The server's complete settled pair replaces the draft.
export function resolveTerminalMetadataRename(
  sessionId: string,
  name: string,
  group: string | null | undefined,
): void {
  const settled = normalizeTerminalMetadata(name, group);
  for (const tab of terminalTabsBySession(sessionId)) {
    applyTerminalLiveMetadata(tab, settled.name, settled.group);
    tab.terminalMetadataDraft = settled;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = undefined;
  }
}

/// Resolve a nonfatal `rename_failed` frame. The authoritative pair remains
/// unchanged and the submitted draft stays available for correction.
export function failTerminalMetadataRename(sessionId: string, message: string): void {
  for (const tab of terminalTabsBySession(sessionId)) {
    if (!tab.terminalMetadataPending) continue;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = message.trim() || "Terminal metadata update failed.";
  }
}

/// Apply the authoritative attach prelude. A reconnect cancels any unconfirmed
/// proposal and never resubmits it; the server snapshot wins in full.
export function applyTerminalSessionMetadata(
  tab: TerminalTab,
  metadata: TerminalSessionMetadata,
): void {
  const previousDivergence = terminalMetadataDivergenceKey(tab);
  const live = applyTerminalLiveMetadata(tab, metadata.name, metadata.group);
  tab.terminalEnvTabName = metadata.spawnName ?? undefined;
  tab.terminalEnvTabGroup = metadata.spawnGroup ?? undefined;
  tab.terminalMetadataDraft = live;
  tab.terminalMetadataPending = undefined;
  tab.terminalMetadataError = undefined;
  if (previousDivergence !== terminalMetadataDivergenceKey(tab)) {
    tab.terminalEnvNamePromptDismissed = false;
    tab.terminalEnvPromptDismissedFor = undefined;
  }
}

export type TerminalEnvironmentVariable = "$CHAN_TAB_NAME" | "$CHAN_TAB_GROUP";

export function terminalStaleEnvironmentVariables(
  tab: TerminalTab,
): TerminalEnvironmentVariable[] {
  if (!tab.terminalSessionId) return [];
  const stale: TerminalEnvironmentVariable[] = [];
  if (
    tab.terminalEnvTabName != null &&
    terminalTabName(tab) !== tab.terminalEnvTabName
  ) {
    stale.push("$CHAN_TAB_NAME");
  }
  if (
    tab.terminalEnvTabGroup != null &&
    terminalTabGroup(tab) !== (tab.terminalEnvTabGroup.trim() || DEFAULT_TERMINAL_GROUP)
  ) {
    stale.push("$CHAN_TAB_GROUP");
  }
  return stale;
}

export function terminalEnvTabNameStale(tab: TerminalTab): boolean {
  return terminalStaleEnvironmentVariables(tab).includes("$CHAN_TAB_NAME");
}

export function terminalEnvironmentPromptDismissed(tab: TerminalTab): boolean {
  const key = terminalMetadataDivergenceKey(tab);
  return key !== null && tab.terminalEnvPromptDismissedFor === key;
}

export function dismissTerminalEnvironmentPrompt(tab: TerminalTab): void {
  const key = terminalMetadataDivergenceKey(tab);
  if (!key) return;
  tab.terminalEnvPromptDismissedFor = key;
  tab.terminalEnvNamePromptDismissed = true;
}

export function markTerminalEnvironmentRestarted(tab: TerminalTab): void {
  tab.terminalEnvTabName = terminalTabName(tab);
  tab.terminalEnvTabGroup = terminalTabGroup(tab);
  tab.terminalEnvNamePromptDismissed = false;
  tab.terminalEnvPromptDismissedFor = undefined;
}

export function setTerminalBroadcastEnabled(tab: TerminalTab, enabled: boolean): void {
  const members = terminalBroadcastGroupIds();
  if (enabled) {
    members.add(tab.id);
  } else {
    members.delete(tab.id);
  }
  applyTerminalBroadcastMembers(members);
}

export function toggleActiveTerminalBroadcast(): void {
  const tab = activeTerminalTab();
  if (!tab) return;
  setTerminalBroadcastEnabled(tab, !tab.broadcastEnabled);
}

export function setTerminalBroadcastTarget(
  tab: TerminalTab,
  targetId: string,
  enabled: boolean,
): void {
  void tab;
  const next = terminalBroadcastGroupIds();
  if (enabled) next.add(targetId);
  else next.delete(targetId);
  applyTerminalBroadcastMembers(next);
}

export function terminalBroadcastMemberIds(tab: TerminalTab): string[] {
  // Broadcast is scoped to the source's group: only same-group terminals
  // are ever members. A single-member group has no targets (no-op).
  const group = terminalTabGroup(tab);
  const inGroup = new Set(
    allTerminalTabs()
      .filter((t) => terminalTabGroup(t) === group)
      .map((t) => t.id),
  );
  return [...terminalBroadcastGroupIds()].filter((id) => inGroup.has(id));
}

export function removeTerminalFromBroadcastGroup(tab: TerminalTab, memberId: string): void {
  void tab;
  const next = terminalBroadcastGroupIds();
  next.delete(memberId);
  applyTerminalBroadcastMembers(next);
}

function terminalBroadcastGroupIds(): Set<string> {
  const validIds = new Set(allTerminalTabs().map((tab) => tab.id));
  const ids = new Set<string>();
  for (const tab of allTerminalTabs()) {
    if (tab.broadcastEnabled) ids.add(tab.id);
    for (const targetId of tab.broadcastTargetIds) ids.add(targetId);
  }
  return new Set([...ids].filter((id) => validIds.has(id)));
}

function applyTerminalBroadcastMembers(members: Set<string>): void {
  const next = new Set(members);
  for (const tab of allTerminalTabs()) {
    if (!next.has(tab.id)) {
      tab.broadcastEnabled = false;
      tab.broadcastTargetIds = [];
      continue;
    }
    tab.broadcastEnabled = true;
    tab.broadcastTargetIds = [...next].filter((id) => id !== tab.id);
  }
}

// --- Cross-window terminal roster ---
// `allTerminalTabs()` is this window's local layout only. The roster carries
// every live session across ALL windows of the tenant (all standalone
// terminal windows, or all windows of one workspace), so a window can see
// same-group terminals it does not host. Seeded from `api.terminalRoster()`
// on `/ws` (re)connect and refreshed by `terminal_roster` `/ws` frames.
let terminalRoster = $state<TerminalRosterEntry[]>([]);

/// Replace the roster wholesale (the server pushes full snapshots, so there
/// is no delta to reconcile). Called by the `/ws` `terminal_roster` handler
/// and the reconnect seed.
export function applyTerminalRoster(entries: TerminalRosterEntry[]): void {
  terminalRoster = entries;
  reconcileLocalMetadataFromRoster(entries);
}

/// Align every local copy with the server's atomic live name/group pair. A
/// component draft remains separate, so a roster update cannot be overwritten
/// merely by repainting the controls.
function reconcileLocalMetadataFromRoster(entries: TerminalRosterEntry[]): void {
  for (const entry of entries) {
    for (const tab of terminalTabsBySession(entry.id)) {
      applyTerminalLiveMetadata(
        tab,
        entry.tab_name ?? terminalTabName(tab),
        entry.tab_group,
      );
    }
  }
}

/// Same-group sessions in OTHER windows of this tenant that a page holds. The
/// broadcast menu lists these under other windows, the `Group broadcast`
/// toggle and its check count them, and the indicator counts the ones that
/// have opted in. Sessions with no `window_id` are skipped: they cannot be
/// attributed to a window, and this window's own sessions are excluded
/// (already shown as local tabs). So is a session whose window no page holds
/// (`window_live` false): only its window's page flips its broadcast flag, so
/// a toggle routed there changes nothing, and a group toggle that waited for
/// it to join could never clear the group. It rejoins with its own flag once
/// a page holds its window again. A roster without `window_live` comes from
/// an older server and reads every member as live.
export function crossWindowBroadcastMembers(tab: TerminalTab): TerminalRosterEntry[] {
  const group = terminalTabGroup(tab);
  const myWindow = sessionWindowId();
  return terminalRoster.filter(
    (e) =>
      e.tab_group === group &&
      e.window_id != null &&
      e.window_id !== myWindow &&
      e.window_live !== false,
  );
}

/// How many OTHER terminals this terminal's broadcast input reaches: local
/// same-window targets plus same-group cross-window members that have opted
/// in (broadcast on). Mirrors the server's cross-window fan gate, which only
/// delivers to members with their own broadcast toggle on, over the live
/// group: a member whose window no page holds is not counted, though the
/// server still fans input to it while its own toggle is on. Drives the
/// broadcast indicator's count.
export function terminalBroadcastReachCount(tab: TerminalTab): number {
  // Input fans out to the source's group only (terminalBroadcastMemberIds),
  // while the targets are the window-wide union.
  const inGroup = new Set(terminalBroadcastMemberIds(tab));
  const local = tab.broadcastTargetIds.filter((id) => inGroup.has(id)).length;
  const cross = crossWindowBroadcastMembers(tab).filter((e) => e.broadcast).length;
  return local + cross;
}

/// One terminal a terminal's broadcast list offers: the terminal itself, a
/// terminal of its group in this window, or a member of the group in another
/// window that a page holds.
export type TerminalBroadcastTarget = {
  /// The tab id of a terminal in this window, the session id of a member in
  /// another.
  id: string;
  name: string;
  /// The terminal itself, whose entry turns its own broadcast on or off.
  self: boolean;
  /// A member in another window, which flips through the server.
  otherWindow: boolean;
  on: boolean;
  /// Turn the target on or off. For a member in another window the promise
  /// settles when the server has taken the request; the roster then carries
  /// the member's new state.
  set: (on: boolean) => void | Promise<void>;
};

/// A terminal's broadcast list in the order it is shown: the terminal
/// itself, the other terminals of its group in this window, then the group's
/// members in other windows. The terminal's menu and the launcher's choice
/// both list these, so they offer the same terminals with the same state.
export function terminalBroadcastTargets(tab: TerminalTab): TerminalBroadcastTarget[] {
  const group = terminalTabGroup(tab);
  const selected = new Set(terminalBroadcastMemberIds(tab));
  const local = allTerminalTabs()
    .filter((t) => terminalTabGroup(t) === group)
    .sort((a, b) => {
      if (a.id === tab.id) return -1;
      if (b.id === tab.id) return 1;
      return 0;
    })
    .map((target): TerminalBroadcastTarget => {
      const self = target.id === tab.id;
      return {
        id: target.id,
        name: terminalTabName(target),
        self,
        otherWindow: false,
        on: self ? tab.broadcastEnabled : selected.has(target.id),
        set: (on) =>
          self
            ? setTerminalBroadcastEnabled(tab, on)
            : setTerminalBroadcastTarget(tab, target.id, on),
      };
    });
  const cross = crossWindowBroadcastMembers(tab).map(
    (member): TerminalBroadcastTarget => ({
      id: member.id,
      name: member.tab_name ?? "terminal",
      self: false,
      otherWindow: true,
      on: member.broadcast,
      set: (on) => api.setTerminalSessionBroadcast(member.id, on),
    }),
  );
  return [...local, ...cross];
}

export function setTerminalSession(tab: TerminalTab, sessionId: string): void {
  exitedTerminalIdentities.delete(tab);
  const wasFresh = !tab.terminalSessionId || tab.terminalSessionId !== sessionId;
  if (tab.terminalSessionId !== sessionId) ensureTerminalKeyboardProtocol(tab, true);
  tab.terminalSessionId = sessionId;
  // The session prelude is authoritative even when this was a known-session
  // reattach. Drop one-shot spawn data promptly; env values may be sensitive.
  tab.spawnCommand = undefined;
  tab.spawnEnv = undefined;
  if (wasFresh) {
    tab.submitAgent = undefined;
    tab.terminalEnvTabName = undefined;
    tab.terminalEnvTabGroup = undefined;
    tab.terminalEnvNamePromptDismissed = false;
    tab.terminalEnvPromptDismissedFor = undefined;
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError = undefined;
  }
}

export function setTerminalSubmitAgent(
  tab: TerminalTab,
  submitAgent: SubmitAgent | undefined,
): void {
  tab.submitAgent = submitAgent;
}

export function setTerminalActivity(tab: TerminalTab, active: boolean): void {
  tab.terminalActivity = active || undefined;
  // Seeing the terminal (active=false) clears the pulse too: the dot is
  // gone entirely, not left mid-pulse.
  if (!active) tab.terminalActivityPulsing = undefined;
}

/// Drive the unseen-output dot's pulse. True while output is actively
/// arriving; false once it stops (the dot goes solid while unseen).
export function setTerminalActivityPulsing(tab: TerminalTab, pulsing: boolean): void {
  tab.terminalActivityPulsing = pulsing || undefined;
}

/// MESSAGE depth of this terminal's server-side write queue. 0 collapses to
/// undefined so badges/labels render on truthiness like terminalActivity.
export function setTerminalQueueDepth(tab: TerminalTab, depth: number): void {
  tab.queueDepth = depth > 0 ? depth : undefined;
}

export function setTerminalProgramStatus(tab: TerminalTab, status: ProgramStatus): void {
  tab.programStatus = status;
}

/// Replace what the terminal is known to run; undefined when the server sent
/// no reading.
export function setTerminalProgram(tab: TerminalTab, program: TerminalProgram | undefined): void {
  tab.terminalProgram = program;
}

/// Set a terminal's own secret-masking choice as the tab starts its
/// terminal, and drop the mark an earlier masker left when it failed: each
/// start builds a new terminal with its own masker, and a failure is the
/// masker's that had it.
export function seedTerminalSecretMasking(tab: TerminalTab, enabled: boolean): void {
  tab.secretMasking = enabled;
  tab.secretMaskingFailed = undefined;
}

/// Record that a terminal's masker stopped working. Its own choice goes off
/// with it, so the toggle reads what the screen shows.
export function failTerminalSecretMasking(tab: TerminalTab): void {
  tab.secretMasking = false;
  tab.secretMaskingFailed = true;
}

/// Whether Privacy mode masks secrets in every terminal, over each one's own
/// choice.
function privacyMasksTerminalSecrets(): boolean {
  return privacy.enabled && privacy.mask_terminal_secrets;
}

/// Whether secret masking is in effect on a terminal: by its own choice or by
/// Privacy mode, and by neither once its masker has failed.
export function terminalSecretMaskingOn(tab: TerminalTab): boolean {
  return !tab.secretMaskingFailed && (tab.secretMasking === true || privacyMasksTerminalSecrets());
}

/// Flip a terminal's own secret-masking choice and say so on the status
/// line. Privacy mode holds masking on, so under it the choice stays as it is
/// and the status says why; a masker that failed is tried again. Returns
/// whether the choice changed.
export function toggleTerminalSecretMasking(tab: TerminalTab): boolean {
  if (privacyMasksTerminalSecrets() && !tab.secretMaskingFailed) {
    notify("Secret masking is enabled by Privacy mode");
    return false;
  }
  tab.secretMaskingFailed = false;
  tab.secretMasking = !tab.secretMasking;
  notify(`Secret masking ${tab.secretMasking ? "enabled" : "disabled"} for this terminal`);
  return true;
}

/// The server's tmux consent state for the attached page, applied for the
/// `session` frame of each attachment and for a later snapshot with a
/// greater revision.
export function setTerminalTmuxConsent(tab: TerminalTab, consent: TmuxConsent, attach = false): void {
  if (attach || !tab.tmuxConsent || consent.revision > tab.tmuxConsent.revision) tab.tmuxConsent = consent;
}

/// Record whether the attached session shows a tmux pane; each `session`
/// frame says, so a fresh shell in the same tab clears it.
export function setTerminalTmuxPane(tab: TerminalTab, pane: TmuxPaneRef | null): void {
  tab.tmuxPane = pane ?? undefined;
}

/// Record the grid a tmux pane's host box can show, as its renderer measured
/// it; the window grid asked of tmux folds these over the layout.
export function setTerminalTmuxHostGrid(
  tab: TerminalTab,
  grid: { cols: number; rows: number } | null,
): void {
  const current = tab.tmuxHostGrid;
  if (!grid) {
    if (current) tab.tmuxHostGrid = undefined;
    return;
  }
  if (current && current.cols === grid.cols && current.rows === grid.rows) return;
  tab.tmuxHostGrid = { cols: grid.cols, rows: grid.rows };
}

/// The terminal tabs of this window that show tmux panes.
export function tmuxPaneTabs(): TerminalTab[] {
  return allTerminalTabs().filter((tab) => tab.tmuxPane && tab.terminalSessionId);
}

/// Whether this window's panes have A and B sides. A tmux window's do not:
/// each pane shows one tmux pane, and tmux has nothing to put on a second
/// side.
export function panesHaveSides(): boolean {
  return tmuxPaneTabs().length === 0;
}

/// The terminal tab a tmux request of this window rides: the active tab when
/// it shows a tmux pane (so a window mixing tmux and plain tabs still asks
/// tmux), else the first pane tab. Null when the window shows no tmux pane,
/// and nothing is to be asked: a control window asks nothing of tmux, since
/// the launcher's card for the connection is its console.
export function tmuxRequestCarrier(): TerminalTab | null {
  const active = activeTabInPane(activePane());
  if (active?.kind === "terminal" && active.tmuxPane && active.terminalSessionId) return active;
  return tmuxPaneTabs()[0] ?? null;
}

/// Whether a fresh terminal still waits for the server's next name before it
/// dials. The terminal clears it before the fetch, so a reconnect during the
/// fetch does not fetch again.
export function setTerminalPendingGlobalName(tab: TerminalTab, pending: boolean): void {
  tab.pendingGlobalName = pending;
}

/// Drop a terminal's seed when its send is scheduled, before the delayed write
/// types it. Every connect that starts a fresh session types the seed the tab
/// still holds, so a later fresh session in the same tab would type it again.
export function clearTerminalSeedInput(tab: TerminalTab): void {
  tab.seedInput = undefined;
}

/// Start tracking an in-flight Rich Prompt message: phase "sent" (the
/// `prompt` frame went out on an open socket; no ack yet).
export function beginPendingPrompt(tab: TerminalTab, id: string): void {
  tab.pendingPrompt = { id, phase: "sent" };
}

/// Keep the message and its text until cancellation answers. The empty
/// composer must remain empty while the server still owns the queued text.
export function beginPromptRecall(tab: TerminalTab, id: string, text: string): void {
  tab.pendingPrompt = { id, phase: "recalling", recallText: text };
}

/// Resolve the in-flight prompt by id. Stale/foreign ids no-op: every
/// attached socket sees every `prompt-delivered`, so a second window (or a
/// reattach replay) must not flip a pending message it does not own.
export function resolvePendingPrompt(
  tab: TerminalTab,
  id: string,
  phase: "queued" | "delivered" | "rejected",
  depth?: number,
): void {
  const pending = tab.pendingPrompt;
  if (!pending || pending.id !== id) return;
  // A refusal proves this message was never queued and returns its text.
  // Queue and delivery frames leave the cancellation outcome to its ack.
  if (pending.phase === "recalling" && phase !== "rejected") return;
  tab.pendingPrompt = { ...pending, phase, ...(depth !== undefined ? { depth } : {}) };
}

/// Resolve a `prompt-cancelled` ack (the recall round-trip). `removed:true`
/// means the still-queued message was pulled from the queue before it hit the
/// PTY → phase "recalled" (the bubble unlocks + keeps the draft text so the
/// user edits and resubmits with a fresh id, no double-delivery). `removed:
/// false` means it raced a drain and already delivered → phase "drained" (the
/// bubble surfaces "already sent" rather than letting the user silently
/// re-edit a delivered message). Stale/foreign ids no-op (same guard as
/// `resolvePendingPrompt` -- every attached socket sees acks it doesn't own).
///
/// The ack moves a prompt that is still in flight and no other. A terminal
/// phase stands on the tab until the bubble consumes it, which it does only
/// once its draft is loaded, so the ack can arrive over one: over a refusal
/// it would read "already sent" and clear a text that was never queued.
export function resolvePromptCancelled(tab: TerminalTab, id: string, removed: boolean): void {
  const pending = tab.pendingPrompt;
  if (!pending || pending.id !== id) return;
  if (pending.phase !== "sent" && pending.phase !== "queued" && pending.phase !== "recalling") return;
  tab.pendingPrompt = { ...pending, phase: removed ? "recalled" : "drained" };
}

/// On (re)attach, re-prove a RESTORED pending Rich Prompt message against the
/// server's authoritative `queued_prompt_ids` (FIFO order) so a queued message
/// survives a window reload (GAP 2 / the reload contract). If the restored id
/// is still in the queue, re-lock + re-show it with its position (index + 1);
/// if it's gone (drained/delivered before the reload) clear it so the editor
/// unlocks. Only acts on a restored in-flight phase ("queued"/"sent"); a
/// terminal phase is left for the bubble's own resolution. Mutates outside any
/// `$derived` (caller is the WS `session`-frame handler).
export function reproveRestoredPrompt(tab: TerminalTab, queuedIds: string[]): void {
  const pending = tab.pendingPrompt;
  if (!pending) return;
  // Only re-prove a "queued" message (the persisted/acked state). A live "sent"
  // (just submitted, pre-ack) is the ack flow's to resolve -- a reattach session
  // frame must not race-clear it before its prompt-ack arrives.
  if (pending.phase !== "queued") return;
  const idx = queuedIds.indexOf(pending.id);
  if (idx >= 0) {
    tab.pendingPrompt = { ...pending, phase: "queued", depth: idx + 1 };
  } else {
    tab.pendingPrompt = undefined;
  }
}

/// Fail the in-flight prompt unconditionally (WS close / session end / ack
/// timeout -- paths with no message id in hand). The bubble unlocks, keeps
/// the text, and labels honestly: the message may still be queued
/// server-side, but this client can no longer observe its delivery.
export function failPendingPrompt(tab: TerminalTab): void {
  const pending = tab.pendingPrompt;
  if (!pending) return;
  tab.pendingPrompt = { ...pending, phase: "failed" };
}

/// Stop tracking the prompt: the composer consumed its final phase, or the
/// user took the text back to edit it.
export function clearPendingPrompt(tab: TerminalTab): void {
  tab.pendingPrompt = undefined;
}

export function clearTerminalSession(tab: TerminalTab, retainProgramStatus = false): void {
  const [session, generation] = terminalCloseIdentity(tab);
  if (tab.terminalMetadataPending) {
    tab.terminalMetadataPending = undefined;
    tab.terminalMetadataError =
      "Connection closed before the metadata update was confirmed.";
  }
  tab.terminalSessionId = undefined;
  ensureTerminalKeyboardProtocol(tab, true);
  if (retainProgramStatus && session && (generation === undefined || isTerminalKeyboardProtocolGeneration(generation))) {
    exitedTerminalIdentities.set(tab, [session, generation]);
  }
  tab.cliCommandPending = undefined;
  if (!retainProgramStatus) tab.programStatus = undefined;
  // Unlike the final status, the reading never outlives the session: nothing
  // runs in an ended one.
  tab.terminalProgram = undefined;
  tab.tmuxConsent = undefined;
  tab.tmuxPane = undefined;
  tab.submitAgent = undefined;
  tab.terminalActivity = undefined;
  tab.terminalActivityPulsing = undefined;
  tab.terminalEnvTabName = undefined;
  tab.terminalEnvTabGroup = undefined;
  tab.terminalEnvNamePromptDismissed = false;
  tab.terminalEnvPromptDismissedFor = undefined;
}

export function allTerminalTabs(): TerminalTab[] {
  return terminalTabsIn(layout);
}

/// Find a TerminalTab by its chan-server session id. Used by the team
/// orchestrator to locate the tab and populate its team-work buffer.
/// Returns null when no matching tab is open; the orchestrator silently
/// skips the lead-prompt step in that case.
export function findTerminalBySession(sessionId: string): TerminalTab | null {
  return terminalTabsBySession(sessionId)[0] ?? null;
}

function terminalTabsBySession(sessionId: string): TerminalTab[] {
  if (!sessionId) return [];
  return allTerminalTabs().filter((tab) => tab.terminalSessionId === sessionId);
}

/// True when this window holds at least one tab of any kind. A window with no
/// tabs is a single empty leaf (the `serializeLayout` null case) or an all-empty
/// split; both serialize to nothing worth recording. The desktop red-dot close
/// uses this to close an empty window straight away (never recording it) versus
/// prompting Hide / Close / Cancel for a window with real tabs.
export function hasAnyTab(): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && paneHasAnyTabs(node),
  );
}

export function hasGraphTab(): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.kind === "graph"),
  );
}

export function hasBrowserTab(): boolean {
  return Object.values(layout.nodes).some(
    (node) => node.kind === "leaf" && allPaneTabs(node).some((tab) => tab.kind === "browser"),
  );
}

/// `interrupt` marks input from an interrupt key press, which does not wait
/// behind a terminal's held input.
type TerminalInputSink = (data: string, binary?: boolean, interrupt?: boolean) => void;
const terminalInputSinks = new Map<string, TerminalInputSink>();
type TerminalCloseSink = () => boolean | void | Promise<boolean | void>;
const terminalCloseSinks = new Map<string, TerminalCloseSink>();

/// Tab ids that are LEAVING this window via a session-preserving cross-window
/// move. When `closeTab` tears such a tab down, the terminal close-sink
/// (`closeTerminalForTab` in TerminalTab.svelte) consults this set and SKIPS
/// the WS `close` frame, so the PTY stays alive in the shared `/terminal`
/// registry for the target window to re-attach to. The Rich Prompt draft stays
/// too, since the moved tab names it in its new window; the bubble's entries
/// are window-local and go - the tab really is gone from THIS window. A tab
/// with no session is marked as well, for its draft. The set carries this
/// state because the close-sink takes no args; it is drained on consult (see
/// `isTerminalMoving`) so a normal later close of a re-created tab with a
/// colliding id still kills its PTY.
const terminalsMovingOut = new Set<string>();

/// Mark a terminal tab as moving to another window (its PTY, if it has one,
/// and its Rich Prompt draft kept) for the duration of the drag-end close.
/// Called by the source pane's drag-end before `closeTab`.
export function markTerminalMovingOut(tabId: string): void {
  terminalsMovingOut.add(tabId);
}

/// Whether `tabId` is leaving via a move to another window; consumes the flag
/// (one-shot) so it can't leak into a later real close. The terminal
/// close-sink calls this to decide whether to send the WS `close` frame and
/// discard the Rich Prompt draft.
export function isTerminalMoving(tabId: string): boolean {
  return terminalsMovingOut.delete(tabId);
}

/// A terminal a cross-window MOVE carried away: `session` is its session id,
/// or null when the tab had none, having moved before its session frame gave
/// it one or after its shell exited.
export type MovedOutTerminal = { session: string | null };

/// What the most recent tab close carried away: a moved terminal, or null for a
/// real close or a non-terminal tab. `closeTab` sets it just before it removes
/// the tab -- so the empty-window discard guard, which fires reactively right
/// after, reads the LAST close's intent deterministically (set before the
/// mutation, no effect-vs-teardown ordering race). A non-move close clears it.
let lastMovedOut: MovedOutTerminal | null = null;

/// One-shot read for the window-discard guard: the terminal the close that just
/// emptied this window moved out, if any. The source's discard then DELETEs its
/// blob as a move-out naming that session, so the server spares it -- the moved
/// PTY lives on, re-bound to the target window -- and reaps anything else still
/// bound here. A move-out with no session id spares the whole window.
///
/// A window that outlives its terminals (one holding a browser or an editor
/// after its last shell moved away) does not need this flag to stay set: the
/// server's reap is window-scoped (`close_for_window` matches a session's
/// CURRENT window id) and the target's attach re-binds the moved session long
/// before the user closes the remaining tab. The flag exists for the race the
/// move itself opens, where the source's DELETE can beat that attach.
export function consumeLastMovedOutSession(): MovedOutTerminal | null {
  const v = lastMovedOut;
  lastMovedOut = null;
  return v;
}

/// A close question must keep the moved session protected if it is cancelled.
export function peekLastMovedOutSession(): MovedOutTerminal | null {
  return lastMovedOut;
}

export function registerTerminalInputSink(tabId: string, sink: TerminalInputSink): () => void {
  terminalInputSinks.set(tabId, sink);
  return () => {
    if (terminalInputSinks.get(tabId) === sink) terminalInputSinks.delete(tabId);
  };
}

// Rich Prompt sender. Mirrors the input-sink registry but feeds the terminal
// WS `prompt` frame (NOT the raw `input` keystroke path): each TerminalTab
// registers a sink that enqueues into THIS session's server-side write queue,
// where it shares one FIFO with `cs terminal write` and auto-submits in order.
// Keeping it a separate registry lets the Rich Prompt bubble reach the active
// terminal without touching TerminalTab internals. The sink returns whether the
// frame actually went out (the WS was open) so callers can retry a freshly-
// spawned terminal whose socket has not connected yet (the team lead bootstrap).
type TerminalPromptSink = (data: string, agent?: string, id?: string) => boolean;
const terminalPromptSinks = new Map<string, TerminalPromptSink>();

export function registerTerminalPromptSink(
  tabId: string,
  sink: TerminalPromptSink,
): () => void {
  terminalPromptSinks.set(tabId, sink);
  return () => {
    if (terminalPromptSinks.get(tabId) === sink) terminalPromptSinks.delete(tabId);
  };
}

/// Send a prompt to a SPECIFIC terminal's write queue via its WS `prompt`
/// frame. Returns false when that terminal has no live prompt sink OR its WS
/// is not open yet (so the caller can retry). The team orchestrator uses this
/// to auto-deliver the lead's identity prompt to the freshly-spawned lead
/// terminal once its socket connects. The lead is a normal terminal, so its
/// identity arrives through the same queue as every prompt.
/// `id` tags the message for queue-visibility tracking (prompt-ack /
/// prompt-delivered frames). Omitted = fire-and-forget -- the team
/// orchestrator's lead-identity prompt stays untagged on purpose.
export function sendPromptToTerminal(
  tabId: string,
  data: string,
  agent?: string,
  id?: string,
): boolean {
  const sink = terminalPromptSinks.get(tabId);
  if (!sink) return false;
  return sink(data, agent, id);
}

/// Cancel/recall sink: send a `cancel-prompt` frame on a SPECIFIC terminal's
/// WS so the server removes a still-queued message by its `prompt_id`. Mirrors
/// the prompt sink so RichPrompt can reach the terminal's socket without owning
/// it. Returns false when the terminal has no live sink / its WS is closed.
type TerminalCancelSink = (id: string) => boolean;
const terminalCancelSinks = new Map<string, TerminalCancelSink>();

export function registerTerminalCancelSink(
  tabId: string,
  sink: TerminalCancelSink,
): () => void {
  terminalCancelSinks.set(tabId, sink);
  return () => {
    if (terminalCancelSinks.get(tabId) === sink) terminalCancelSinks.delete(tabId);
  };
}

export function sendCancelToTerminal(tabId: string, id: string): boolean {
  const sink = terminalCancelSinks.get(tabId);
  if (!sink) return false;
  return sink(id);
}

const pendingEditFlushes = new Map<string, () => void>();

/// Commit a mounted editor's buffered input before close inspects the file.
export function registerPendingEditFlush(tabId: string, flush: () => void): () => void {
  pendingEditFlushes.set(tabId, flush);
  return () => {
    if (pendingEditFlushes.get(tabId) === flush) pendingEditFlushes.delete(tabId);
  };
}

/// Commit the buffered input of each of `tabs` that has a mounted editor,
/// for a caller about to read their buffers. A commit that throws is not
/// caught: it stops the caller before the caller reads a buffer that lacks
/// the input, so a scripted pane close answers with the error and a move
/// copies nothing, where a caught throw would let either go on without it.
/// Not called from an effect or a derived, since a commit writes its tab's
/// buffer.
export function flushTabEdits(tabs: readonly Tab[]): void {
  for (const tab of tabs) if (tab.kind === "file") pendingEditFlushes.get(tab.id)?.();
}

/// Put every tab's unsaved input in its recovery buffer now, for a window
/// that goes without closing its tabs: a hide or a close of the window runs
/// none of a tab's closes, and an unload runs no component teardown and may
/// not come at all when a desktop webview is destroyed. Each mounted editor
/// commits its buffered input, the effects that queue a recovery write for a
/// buffer run, and the queued writes are written. It never throws, since its
/// callers are an unload handler and a window's hide or close, all of which
/// must finish: a failure is logged and what did commit is still written. Not
/// called from an effect or a derived: it runs svelte's flush, which an
/// effect already runs inside, and each commit writes a tab's buffer.
export function flushEditsToRecovery(): void {
  for (const flush of pendingEditFlushes.values()) {
    try {
      flush();
    } catch (err) {
      console.error("[chan] committing an editor's input before the window goes failed", err);
    }
  }
  try {
    flushSync();
  } catch (err) {
    console.error("[chan] running effects before the window goes failed", err);
  }
  flushPendingBufferWrites();
}

export function registerTerminalCloseSink(tabId: string, sink: TerminalCloseSink): () => void {
  terminalCloseSinks.set(tabId, sink);
  return () => {
    if (terminalCloseSinks.get(tabId) === sink) terminalCloseSinks.delete(tabId);
  };
}

async function runTerminalCloseSink(tab: TerminalTab): Promise<boolean> {
  const sink = terminalCloseSinks.get(tab.id);
  if (sink) {
    const result = await sink();
    return result !== false;
  }
  // No sink means the component that owns this terminal's socket is not
  // mounted, which a render boundary catching a throw from that tab is
  // enough to cause. The WS `close` frame rides that socket, so the route
  // is the only way left to tell the server, and answering true without it
  // would leave a session with no tab referencing it. A session-preserving
  // move is the one close that must keep the PTY alive.
  // Consult the move marker first, whatever the tab carries: it is a one-shot
  // that `isTerminalMoving` drains, and leaving it behind would make a later
  // close of a re-created tab with the same id skip the kill it needs.
  const moving = isTerminalMoving(tab.id);
  if (tab.terminalSessionId && !moving) {
    try {
      await api.closeTerminal(tab.terminalSessionId);
    } catch {
      // Best effort: the tab goes either way, and a session whose window is
      // gone is reaped by the roster.
    }
  }
  return true;
}

async function runTerminalCloseSinks(tabs: Tab[]): Promise<boolean> {
  for (const tab of tabs) {
    if (tab.kind === "terminal" && !(await runTerminalCloseSink(tab))) {
      return false;
    }
  }
  return true;
}

/// Broadcast input is deliberately window-scoped. The target ids in
/// `broadcastTargetIds` are resolved only through this JS window's
/// `layout` registry (`allTerminalTabs()`), even though terminal
/// session data is persisted per `w=<window-label>` and multiple
/// windows can share a chan-server. A sink whose id is not present
/// in the current layout is skipped silently; do not fan out by sink
/// id alone or via a server-side bus without preserving this boundary.
export function broadcastTerminalInput(
  sourceTab: TerminalTab,
  data: string,
  binary = false,
  interrupt = false,
): void {
  if (!sourceTab.broadcastEnabled) return;
  // `terminalBroadcastMemberIds` already scopes to the source's group;
  // the group re-check below is defensive (a member could change group
  // between resolution and fan-out, though group change requires restart).
  const targets = new Set(terminalBroadcastMemberIds(sourceTab));
  if (targets.size === 0) return;
  const group = terminalTabGroup(sourceTab);
  for (const tab of allTerminalTabs()) {
    if (tab.id === sourceTab.id || !targets.has(tab.id)) continue;
    if (terminalTabGroup(tab) !== group) continue;
    terminalInputSinks.get(tab.id)?.(data, binary, interrupt);
  }
}

type CloseTabsOptions = {
  force?: boolean;
};

type ClosePaneOptions = CloseTabsOptions & {
  /// With `force`, leave each file tab's live session to its host's lingering
  /// release, as a close that is not forced does. For a caller that has made
  /// its own check and forces the close only so nothing asks twice: what an
  /// editor takes after that check still reaches its authority.
  linger?: boolean;
};

type CloseTabOptions = CloseTabsOptions & {
  /// What the caller of a forced close knows of the tab's file, which a
  /// draft's reopen follows. Left out, the file is where it was, since a
  /// forced close runs no draft flow. `gone`: the path was deleted, so the
  /// reopen mints a new draft. `moved`: the tab went to another window, which
  /// holds the draft now, so this window did not close it and keeps nothing
  /// of it to reopen.
  file?: "gone" | "moved";
};

type DraftCloseDecision =
  | { action: "cancel" }
  | { action: "discard" }
  | { action: "save"; target: string };
type DraftPromotionSink = (path: string) => void | Promise<void>;

const draftPromotionSinks = new Set<DraftPromotionSink>();

export function registerDraftPromotionSink(
  sink: DraftPromotionSink,
): () => void {
  draftPromotionSinks.add(sink);
  return () => {
    draftPromotionSinks.delete(sink);
  };
}

function notifyDraftPromoted(path: string): void {
  for (const sink of draftPromotionSinks) {
    void sink(path);
  }
}

// The draft-CLOSE modal (close a draft tab: name a destination + Save,
// or Discard). This modal is the close path only; the explicit
// "Save to Workspace" action uses `saveDraftTabToWorkspace` via
// PathPromptModal instead.
export const draftCloseState = $state<{
  open: boolean;
  path: string;
  name: string;
  target: string;
  targetKind: "file" | "folder";
  hasAttachments: boolean;
  /// Why the draft's unsaved text cannot be saved, when it cannot. The
  /// dialog then names no destination and offers Discard and Cancel alone.
  unsavable: string | null;
  error: string | null;
  resolve: ((value: DraftCloseDecision) => void) | null;
}>({
  open: false,
  path: "",
  name: "",
  target: "",
  targetKind: "file",
  hasAttachments: false,
  unsavable: null,
  error: null,
  resolve: null,
});

function uiDraftClose(opts: {
  path: string;
  name: string;
  target: string;
  targetKind: "file" | "folder";
  hasAttachments: boolean;
  unsavable: string | null;
}): Promise<DraftCloseDecision> {
  return new Promise((resolve) => {
    draftCloseState.resolve?.({ action: "cancel" });
    draftCloseState.path = opts.path;
    draftCloseState.name = opts.name;
    draftCloseState.target = opts.target;
    draftCloseState.targetKind = opts.targetKind;
    draftCloseState.hasAttachments = opts.hasAttachments;
    draftCloseState.unsavable = opts.unsavable;
    draftCloseState.error = null;
    draftCloseState.resolve = resolve;
    draftCloseState.open = true;
  });
}

export function resolveDraftClose(action: "cancel" | "discard" | "save"): void {
  const r = draftCloseState.resolve;
  if (!r) return;
  const target = draftCloseState.target.trim();
  if (action === "save" && target.length === 0) {
    draftCloseState.error = "Choose a destination path";
    return;
  }
  if (action === "save") {
    void resolveDraftSave(r, target);
    return;
  }
  draftCloseState.resolve = null;
  draftCloseState.open = false;
  draftCloseState.error = null;
  r({ action });
}

/// Answer the Close Draft dialog with its destination once the backslash rule
/// has passed it: the promotion creates the destination, so its typed path is
/// held to the rule as a path typed anywhere else is. The rule reads the
/// tree, which lives in the store, and may wait for a listing; the dialog
/// stays open meanwhile, and a refusal shows in it. An answer given while the
/// rule waited stands.
async function resolveDraftSave(
  r: (value: DraftCloseDecision) => void,
  target: string,
): Promise<void> {
  // Lazy import to break the eager cyclic dependency with store.svelte.
  const { backslashRefusal } = await import("./store.svelte");
  const refusal = await backslashRefusal(target);
  if (draftCloseState.resolve !== r) return;
  if (refusal) {
    draftCloseState.error = refusal;
    return;
  }
  draftCloseState.resolve = null;
  draftCloseState.open = false;
  draftCloseState.error = null;
  r({ action: "save", target });
}

/// A terminal whose close kills a running session: both kill paths, the
/// mounted tab's `close` frame and the close route for a tab with no mounted
/// component, key on the session id, so the confirm asks exactly for those. A
/// tab whose shell exited, or that never started, holds no session id and
/// runs nothing.
function isLiveTerminal(t: Tab): boolean {
  return t.kind === "terminal" && !!t.terminalSessionId;
}

function isDraftTab(t: Tab): t is FileTab {
  return t.kind === "file" && isDraftPath(t.path);
}

/// Directory prefix for promote-target defaults: "" in a workspace window
/// (targets resolve at the workspace root, as they always have) and the
/// home dir in a standalone window, whose targets are wire paths over the
/// machine root where "" would mean `/`.
function promoteDefaultPrefix(): string {
  if (windowCaps.workspace) return "";
  const home = filesContext.current?.homeWire ?? "";
  return home ? `${home}/` : "";
}

/// User-facing name of the place a promoted draft lands: the workspace in
/// a workspace window, the plain disk in a standalone one. Workspace copy
/// must stay byte-identical.
function promoteDestinationNoun(): string {
  return windowCaps.workspace ? "workspace" : "disk";
}

/// Whether a draft is saved by naming the folder it goes into. A workspace's
/// server takes a file path for every draft: a draft with attachments goes
/// into a folder it names after that file's stem. A standalone window's
/// server takes the folder itself for such a draft.
function promotesByFolder(info: { has_attachments: boolean }): boolean {
  return info.has_attachments && !windowCaps.workspace;
}

function draftDefaultTarget(
  info: { name: string; has_attachments: boolean },
  sourcePath: string,
): string {
  if (promotesByFolder(info)) return info.name;
  // Keep the draft's own extension so a diagram promotes to
  // `<name>.excalidraw`, not a mis-extensioned `.md` holding scene JSON.
  // Default to `.md` when the primary file carries no extension.
  const dot = sourcePath.lastIndexOf(".");
  const slash = sourcePath.lastIndexOf("/");
  const ext = dot > slash ? sourcePath.slice(dot) : ".md";
  return `${info.name}${ext}`;
}

/// The file the editor follows after a promotion. A workspace's server names
/// the primary it wrote, whatever that file is called. On the path-only wire
/// a directory promotion answers the directory, whose primary is its
/// `draft.md`.
function promotedEditorPath(promoted: DraftPromoteResponse): string {
  if (promoted.primary) return clientPathOf(promoted.primary);
  if (promoted.mode === "file") return promoted.path;
  const dir = promoted.path.replace(/\/+$/, "");
  return dir ? `${dir}/draft.md` : "draft.md";
}

/// Where a promotion landed, as a person reads it: the file, or the
/// directory a draft with attachments was saved into.
function promotedDestination(promoted: DraftPromoteResponse): string {
  return promoted.target ?? promoted.path;
}

/// Move a tab that holds text past its base, or the unsaved mark, to `path`,
/// where its draft was saved, keeping that text: nothing is read over it, and
/// its next save meets the file that is there now. A Reload still reading the
/// draft ends here (`endLoadKeepingText`).
function followKeepingText(t: FileTab, path: string): void {
  if (t.loading) endLoadKeepingText(t, `Reload of ${t.path} ended: the draft was saved to ${path}. The tab keeps its text.`);
  t.path = path;
  t.fileMissing = null;
  t.error = null;
}

/// End the load running on `t`, a tab that holds text past its base or the
/// unsaved mark and is leaving the path the load reads: the install would
/// put that path's text over text the file is not known to have, and name
/// that file on a tab no longer on it. The tab keeps its text, saved text,
/// marks and tokens, as after a read that failed, and the status line says
/// `why`.
function endLoadKeepingText(t: FileTab, why: string): void {
  endTabLoad(t.id);
  // A choice of Overwrite made while the load ran ends where the load
  // does, as the load's own end would have ended it.
  overwritePending.delete(t.id);
  t.loading = false;
  t.loadProgress = undefined;
  // A save asked for while it read said the file is still loading.
  t.error = null;
  notify(why);
}

/// Follow a promoted draft's tab to `path`, the file the draft became: a
/// clean buffer is read again from there, and one that holds unsaved text,
/// loading or not, moves with that text (`followKeepingText`). The test runs
/// before the first await, so a caller that loops over tabs decides each
/// one as it calls.
async function reloadPromotedDraftTab(tab: FileTab, path: string): Promise<void> {
  const found = findFileTabById(tab.id);
  if (!found) return;
  if (holdsUnsavedText(found.tab)) {
    followKeepingText(found.tab, path);
    return;
  }
  const pathKind = classifyPath(path);
  found.tab.fileKind =
    pathKind === "document" || pathKind === "text" ? pathKind : "document";
  found.tab.path = path;
  found.tab.mode = defaultModeForPath(path, found.tab.fileKind);
  found.tab.loading = true;
  found.tab.error = null;
  found.tab.fileMissing = null;
  found.tab.fsWritable = true;
  await loadTabContent(found.tab.id, path);
}

function closeRisk(t: Tab): "live-terminal" | null {
  if (isLiveTerminal(t)) return "live-terminal";
  return null;
}

function namedSaveError(t: FileTab, reason: string | null | undefined): string {
  return typeof reason === "string" && completeSaveSentences.has(reason)
    ? `${tabLabel(t)}: ${reason}`
    : `${tabLabel(t)} was not saved because ${reason}.`;
}

/// What a close tells the user of the tabs whose save was refused, file
/// names first, one reason when there is one tab.
function notSavedSentence(refused: FileTab[]): string {
  if (refused.length === 1) {
    const t = refused[0]!;
    const reason = t.loading
      ? "it is still loading from disk"
      : t.fileMissing ? "its file was moved or deleted" : t.saveError;
    return `${namedSaveError(t, reason)} Its changes will be lost.`;
  }
  const names = refused.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${refused.length} files were not saved: ${names.join(", ")} and ${last}. Their changes will be lost.`;
}

/// What a close tells the user of the tabs whose file went while they hold
/// text they read saved: each may hold the only copy of that text.
function onlyCopySentence(tabs: FileTab[]): string {
  if (tabs.length === 1) {
    return `${tabLabel(tabs[0]!)} may hold the only copy of its text: its file was moved or deleted. Its text will be lost.`;
  }
  const names = tabs.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${tabs.length} files were moved or deleted: ${names.join(", ")} and ${last}. Their tabs may hold the only copy of their text, which will be lost.`;
}

/// What a close tells the user of the tabs whose file a check has not
/// answered for while they hold text they read saved: the file may be gone,
/// and each may hold the only copy of that text.
function uncheckedSentence(tabs: FileTab[]): string {
  if (tabs.length === 1) {
    return `${tabLabel(tabs[0]!)} may hold the only copy of its text: its file may be gone, and the check could not read it. Its text will be lost.`;
  }
  const names = tabs.map((t) => tabLabel(t));
  const last = names.pop()!;
  return `${tabs.length} files may be gone, and the check could not read them: ${names.join(", ")} and ${last}. Their tabs may hold the only copy of their text, which will be lost.`;
}

/// Ask whether to throw away the text of tabs whose save left them unsaved.
function confirmCloseWithoutSaving(refused: FileTab[]): Promise<boolean> {
  return confirmCloseLosing(notSavedSentence(refused));
}

/// Ask whether to close tabs and lose the text `message` names.
function confirmCloseLosing(message: string): Promise<boolean> {
  return uiConfirm({
    title: "Close without saving?",
    message,
    confirmLabel: "Close without saving",
    cancelLabel: "Keep editing",
    destructive: true,
  });
}

const CLASSIC_SAVE_FAILURE_PREFIX = "the save request failed (";
const DRAWING_PARSE_FAILURE_PREFIX = "the drawing does not parse (";

function classicSaveFailure(error: unknown): string {
  return `${CLASSIC_SAVE_FAILURE_PREFIX}${(error as Error).message})`;
}

async function confirmCloseTabs(
  tabs: Tab[],
  opts?: CloseTabsOptions,
): Promise<boolean> {
  if (opts?.force) return true;
  if (tabs.some(isDraftTab)) {
    notify("Close Drafts individually to save or discard them");
    return false;
  }
  // Tabs whose save refused their buffer. Whether that buffer is thrown
  // away is the user's answer, asked once for all of them below.
  const refused: FileTab[] = [];
  // Tabs whose file went that hold text they read saved, which may be its
  // only copy (`holdsMissingFileText`), and tabs whose file a check has not
  // answered for (`holdsUncheckedFileText`): asked about in the same
  // question.
  const onlyCopy: FileTab[] = [];
  const unchecked: FileTab[] = [];
  for (const tab of tabs) {
    if (tab.kind !== "file") continue;
    pendingEditFlushes.get(tab.id)?.();
    // A load reads into a buffer of its own, so a loading tab still holds
    // its text until the install, and a read that fails leaves it there. It
    // runs no save, since a save over a load writes nothing, and its close
    // asks as for a save that left the tab unsaved.
    if (tab.loading) {
      if (holdsUnsavedText(tab)) refused.push(tab);
      else if (holdsMissingFileText(tab)) onlyCopy.push(tab);
      else if (holdsUncheckedFileText(tab)) unchecked.push(tab);
      continue;
    }
    if (!isDirty(tab)) {
      if (holdsMissingFileText(tab)) onlyCopy.push(tab);
      else if (holdsUncheckedFileText(tab)) unchecked.push(tab);
      continue;
    }
    // The save takes a turn or more, so `tab` is not necessarily the object
    // the layout holds afterwards: a message written on the old one is never
    // shown, and the dirtiness re-read asks a copy the save never stamped.
    try {
      await performSave(tab);
    } catch (e) {
      const live = liveFileTabById(tab.id) ?? tab;
      live.saveError = classicSaveFailure(e);
    }
    const live = liveFileTabById(tab.id) ?? tab;
    // A load that began while the save waited holds the tab's text until its
    // install, as one that was reading before the close does, and reads as
    // not dirty meanwhile: the close asks of it the same way.
    if (live.loading && holdsUnsavedText(live)) {
      refused.push(live);
      continue;
    }
    if (!isDirty(live)) {
      if (holdsMissingFileText(live)) onlyCopy.push(live);
      else if (holdsUncheckedFileText(live)) unchecked.push(live);
      continue;
    }
    // Still dirty with no refusal once the tab's save has ended: a conflict
    // opened its own dialog, a live session refused the buffer and wrote no
    // reason, the save was paused by an outage, or an edit landed during the
    // write. The close is refused, as for any tab a save leaves dirty. A tab
    // whose file is gone has nowhere to save to, which the question names.
    if (!live.saveError && !live.fileMissing) return false;
    refused.push(live);
  }
  const lost = [
    ...(refused.length > 0 ? [notSavedSentence(refused)] : []),
    ...(onlyCopy.length > 0 ? [onlyCopySentence(onlyCopy)] : []),
    ...(unchecked.length > 0 ? [uncheckedSentence(unchecked)] : []),
  ];
  const risky = tabs.filter((t) => closeRisk(t) !== null);
  if (risky.length === 0 && lost.length === 0) return true;
  const terminals = risky.filter((t) => closeRisk(t) === "live-terminal");
  const parts: string[] = [];
  if (terminals.length > 0) {
    parts.push(
      terminals.length === 1
        ? `${terminalTabName(terminals[0] as TerminalTab)} is still running`
        : `${terminals.length} live terminals are still running`,
    );
  }
  if (lost.length > 0 && parts.length > 0) {
    // Two kinds of thing end here, so the title and the buttons name
    // neither; the message says both.
    return uiConfirm({
      title: "Close tabs?",
      message: [...lost, ...parts.map((part) => `${part}.`)].join(" "),
      confirmLabel: "Close",
      destructive: true,
    });
  }
  if (lost.length > 0) return confirmCloseLosing(lost.join(" "));
  return uiConfirm({
    title: "Close tab?",
    message: `${parts.join(" and ")}. Close anyway?`,
    confirmLabel: "Close",
    destructive: false,
  });
}

/// Fetch a file tab's content from disk and write it into the
/// (proxied) pane state. Resolves the proxied reference each time it
/// touches the tab: in Svelte 5, mutations through the original
/// object literal don't propagate to the array element.
const tabLoadVersions = new Map<string, number>();
const tabLoadControllers = new Map<string, AbortController>();
/// Tabs whose last read failed for a reason other than a missing file while
/// they held no buffer, as a first open does. Such a tab's buffer is not the
/// file; its `error` replaces the editor until a complete load gives it a
/// buffer to show.
const tabLoadFailures = new Set<string>();
/// The file a running re-open by a pick reads, by tab id: what ends that
/// load names it, where the tab's own path says nothing of it.
const tabLoadReopens = new Map<string, string>();

/// Whether `t` holds a buffer that a load must not touch before its read is
/// whole: text, a saved text, a file token, the unsaved mark, a missing
/// state or the text of a load it installed, empty as that may be. A tab
/// opened to load (a first open, a restored layout) holds none of these until
/// its load installs them.
function holdsBuffer(t: FileTab): boolean {
  return t.content !== "" || t.saved !== "" || t.savedMtimeNs != null || t.savedMtime != null ||
    t.authorityVersion != null || t.unresolvedLiveSave === true || t.fileMissing !== null ||
    t.openedEmpty !== undefined;
}

/// Whether `t` holds text the file is not known to have: text past the base
/// it names, or the unsaved mark. `isDirty` asks this of a tab that is not
/// loading. A loading tab holds its buffer until the load's install, so what
/// would remove a tab or put a read over its text asks this too, loading or
/// not: a close (a draft's included), a move to another window, a layout
/// reconcile, a draft's promotion, a rename, a replace's reload, and the
/// missing panel's choice between Save here and the re-opens.
export function holdsUnsavedText(t: FileTab): boolean {
  return t.content !== t.saved || t.unresolvedLiveSave === true;
}

/// How a load ended: it installed the file's text, found the file gone,
/// failed another way with the tab left as it was, found the tab's text
/// edited while it read and installed nothing, found a file back at the path
/// of a missing tab whose text may be its only copy and other text in it,
/// and kept the tab's (`fileBackUnderText`), or was ended by a newer load or
/// the tab's close.
export type LoadEnd = "installed" | "missing" | "failed" | "edited" | "kept" | "ended";

/// A streamed read that receives nothing (no meta, no chunk) for this long
/// is aborted and fails as a failed read, so a load whose server or link
/// went silent ends with the tab's text kept and editable. A large file that
/// keeps arriving is not cut off.
export const TAB_LOAD_STALL_MS = 30_000;

/// A load that re-opens a missing file's tab on another file, the one a pick
/// chose: the path it reads is not the tab's own until its install moves the
/// tab there, with this kind and mode.
type LoadReopen = { fileKind: FileKind; mode: Mode };

/// End the load running for `tabId`: its tab has left the layout, or has
/// left the path the load reads while it holds text the load's install would
/// replace (`endLoadKeepingText`).
///
/// The load cannot decide this itself. It finds out that its tab is gone on
/// its next callback, which is whenever the server sends the next chunk and
/// may be never, so a read parked mid-stream outlives the close: it holds a
/// connection nobody is waiting for, and a reopen puts the same tab id back
/// within reach of it. The completion then writes a download the user
/// cancelled over whatever that id holds now. A tab that moved is still
/// there, so nothing the load sees tells it that its read is of another path
/// than the tab's.
///
/// Retiring the generation is what closes that second door, and it moves
/// forward rather than being deleted: a later load for the same id counts up
/// from here, so it can never land on the number a parked read is still
/// carrying.
function endTabLoad(tabId: string): void {
  tabLoadControllers.get(tabId)?.abort();
  tabLoadControllers.delete(tabId);
  tabLoadFailures.delete(tabId);
  tabLoadReopens.delete(tabId);
  tabLoadVersions.set(tabId, (tabLoadVersions.get(tabId) ?? 0) + 1);
}

/// What the save line says of a tab whose file came back with other text.
const FILE_BACK_REASON = "a file is back at this path with other text; a save meets it as a conflict";

/// A load found a file back at `path`, where a tab missing it holds text that
/// may be its only copy (`holdsOnlyCopyText`), and other text in that file,
/// and the person had not chosen the file's text over the tab's. The tab is
/// no longer missing its file and keeps its text, base and tokens, marked
/// unsaved: a save meets the file as the write conflict, a session that
/// takes the tab asks which text to keep, and a close asks.
function fileBackUnderText(t: FileTab, path: string): void {
  t.fileMissing = null;
  t.error = null;
  withholdLiveSave(t, FILE_BACK_REASON);
  notify(`${path} is back with other text. The tab keeps its text, unsaved.`);
}

/// The read goes into a buffer of the load's own, never into the tab: the
/// text, the saved text, the tokens and the marks are installed in one step,
/// and only once the read is whole. A read that fails, ends before its last
/// line or is cut off installs nothing, so a Reload that does not complete
/// leaves the tab's text, saved text, unsaved mark, tokens and recovery copy
/// as they were, and a later save sends the text the tab showed under the
/// token it had, never a part of the file. While it reads, the tab is
/// loading: its editor is read-only and shows progress over the text it
/// had, and a first open shows progress over no text. A read that receives
/// nothing for `TAB_LOAD_STALL_MS` fails the same way. A tab whose text
/// changed while it read, to text past the base it names, takes nothing
/// either: that text descends from the tab's base, not from the read.
///
/// A re-open (`reopen`) reads another path than the tab's: the tab keeps its
/// own path, kind, mode and missing state while it reads, and the install
/// moves it to `path` in the same step as the text, so a load that
/// supersedes this one reads the tab's own path, and one that installs
/// nothing leaves the tab where it was.
///
/// `askedOver` is the text the load was asked over where that is not the
/// tab's text as the load begins: a Reload that first asked the resolve
/// route left the editor writable while that request was out, and what was
/// typed then is text past the tab's base, which this load's install must
/// not replace.
///
/// A load that finds a file back at the path of a tab missing it, whose text
/// may be its only copy (`holdsOnlyCopyText`), and other text in that file,
/// installs nothing unless the person chose the file's text over the tab's
/// (`replacesOnlyCopy`: a Reload or a re-open the person was asked about):
/// the tab keeps its text (`fileBackUnderText`). One that finds the tab's own
/// text there installs it, as any load does.
///
/// A load reads the path its tab is at. One asked for a path the tab has left
/// (a Reload whose request to the resolve route was out across a rename, and
/// which then falls back to a load) is over before it begins: the file at
/// that path is not the tab's, so its text is not installed, its absence
/// marks nothing, and nothing of the tab is touched, neither its session nor
/// a load that is reading the tab's own path.
async function loadTabContent(
  tabId: string,
  path: string,
  reopen?: LoadReopen,
  askedOver?: string,
  replacesOnlyCopy = false,
): Promise<LoadEnd> {
  if (!reopen) {
    const at = locateTab(tabId)?.tab;
    if (at?.kind === "file" && at.path !== path) return "ended";
  }
  const loadVersion = (tabLoadVersions.get(tabId) ?? 0) + 1;
  tabLoadVersions.set(tabId, loadVersion);
  tabLoadControllers.get(tabId)?.abort();
  const controller = new AbortController();
  tabLoadControllers.set(tabId, controller);
  tabLoadFailures.delete(tabId);
  if (reopen) tabLoadReopens.set(tabId, path);
  else tabLoadReopens.delete(tabId);
  // The load replaces the token an Overwrite adopted and the text it would
  // have written over, so a choice made before it ends here. One made while
  // it runs ends where the load does.
  overwritePending.delete(tabId);
  // Resolve by id across the whole layout, the way the close path does, so a
  // tab finishes its load wherever it now is.
  //
  // Every touch has to re-resolve: a Svelte 5 mutation through the object the
  // load started with does not reach the array element, and moving a tab to
  // another pane or to the other side each replaces that element. Only a
  // pane holds a tab loosely enough to lose it,
  // so a pane is the one thing this must not resolve through. A tab id is
  // unique across the layout and has nothing for a pane to disambiguate.
  //
  // Absence here means the tab is gone for good, not merely elsewhere, and the
  // generation guard is what makes that true: a removal retires it, so a read
  // parked from before cannot resolve whatever holds that id next.
  const live = (): FileTab | undefined => {
    if (tabLoadVersions.get(tabId) !== loadVersion) return undefined;
    const found = locateTab(tabId);
    return found?.tab.kind === "file" ? found.tab : undefined;
  };
  // Whether the tab held a buffer when the load began: a read that does not
  // complete then leaves it and says so, where a tab with none shows the
  // error in place of the editor.
  let kept = false;
  // The text the load was asked over: the tab's when the load began, or the
  // earlier text its caller names.
  let began: string | undefined;
  // What the status line calls this load.
  const verb = reopen ? "Re-open" : "Reload";
  // Set once this load has ended, whichever way. A transport that ignores
  // the abort goes on calling back after that, as it does after a newer load
  // superseded this one (which `live` refuses): those calls write nothing
  // and start no bound, so the bound, cleared at the end, never fires for a
  // load that is over.
  let over = false;
  // The stall bound fails the load itself rather than waiting for the abort
  // to end the read, which a transport that ignores the signal never does.
  let stallTimer: ReturnType<typeof setTimeout> | undefined;
  let stalled: (reason: Error) => void = () => {};
  const stall = new Promise<never>((_, reject) => {
    stalled = reject;
  });
  const progressed = (): void => {
    clearTimeout(stallTimer);
    stallTimer = setTimeout(() => {
      controller.abort();
      stalled(new Error(`the server sent nothing for ${TAB_LOAD_STALL_MS / 1000} s`));
    }, TAB_LOAD_STALL_MS);
  };
  try {
    const start = live();
    if (start) {
      // A document session that has the tab is released before the read, so
      // what its end leaves on the tab (the marks of a push it sent, the text
      // that push carried, its line) is what a read that fails leaves, and
      // what the install replaces; nothing re-marks the text the load brings.
      // A drawing's session is released by its mount, with the linger.
      if (!isExcalidraw(start.path)) releaseDocSessionForTab(tabId, true);
      kept = holdsBuffer(start);
      began = askedOver ?? start.content;
      start.loading = true;
      start.loadProgress = { loadedBytes: 0, totalBytes: null };
      start.error = null;
    }
    progressed();
    // A stale answer to a draft's read is decided by the drafts list: a
    // lifetime that is gone fails here as a missing file, one that is alive
    // is read once more.
    const r = await Promise.race([stall, decidingStale(path, () => api.readStream(path, {
      signal: controller.signal,
      onMeta(meta) {
        const t = over ? undefined : live();
        if (!t) {
          controller.abort();
          return;
        }
        progressed();
        t.loadProgress = {
          loadedBytes: 0,
          totalBytes: meta.size ?? null,
        };
      },
      onChunk(_chunk, progress) {
        const t = over ? undefined : live();
        if (!t) {
          controller.abort();
          return;
        }
        progressed();
        t.loadProgress = progress;
      },
    }))]);
    const t = live();
    if (!t) return "ended";
    if (began !== undefined && t.content !== began && t.content !== t.saved) {
      // Text past the tab's base reached it while the read ran. It descends
      // from that base, not from the read, so nothing is installed: the tab
      // keeps its text and base, the banner says the file changed where the
      // read found other text, and the next save meets that file as a write
      // or a conflict. A re-open read another file than the tab's, which
      // says nothing of the tab's own. A save asked for during the read
      // ("file is still loading") left nothing to say once it ends.
      if (!reopen && r.content !== t.saved) t.externalChange = true;
      t.error = null;
      notify(`${verb} of ${path} was not applied: the tab was edited while it read. The tab keeps its text.`);
      return "edited";
    }
    if (!reopen && !replacesOnlyCopy && t.fileMissing !== null && holdsOnlyCopyText(t) && r.content !== t.content) {
      fileBackUnderText(t, path);
      return "kept";
    }
    if (reopen) {
      t.path = path;
      t.fileKind = reopen.fileKind;
      t.mode = reopen.mode;
    }
    t.content = r.content;
    t.saved = r.content;
    t.openedEmpty = r.content === "";
    t.savedMtime = r.mtime ?? null;
    t.savedMtimeNs = r.mtime_ns ?? null;
    t.authorityVersion = r.authority_version ?? null;
    t.authorityEpoch = r.authority_epoch ?? null;
    t.diskConflicted = r.disk_conflicted ?? false;
    takeConflictDisk(t, r);
    t.error = null;
    t.fileMissing = null;
    t.fsWritable = r.writable;
    t.refusedUnwritten = false;
    t.unresolvedLivePush = false;
    t.lastLivePushText = undefined;
    // A push left in doubt at another path carried an edit of the buffer this
    // install replaces.
    t.pushesLeftBehind = undefined;
    // A read that names the file's time gives the tab a token, so a Save
    // here's create only ends, on the tab's own path or a re-open's.
    if (namesFileTime(r)) t.createOnly = false;
    // The person chose the file's text: the mark of the buffer it replaces
    // ends with it.
    endUnsavedMark(t, "chosen");
    // The buffer now matches disk; clear any pending external-change
    // banner (this load IS the reload the user opted into, or a
    // user-initiated replace).
    t.externalChange = false;
    return "installed";
  } catch (e) {
    if (controller.signal.aborted && tabLoadVersions.get(tabId) !== loadVersion) {
      return "ended";
    }
    const t = live();
    if (!t) return "ended";
    if (isMissingFileError(e)) {
      // The file a re-open picked is gone too; the tab is missing its own
      // already, and stays as it was, with nothing left of a save's word
      // that the file is still loading.
      if (reopen) {
        t.error = null;
        notify(`Re-open of ${path} failed: not found. The tab keeps the text it had.`);
      } else if (leavesByOwnMove(path)) {
        // The page's own move took the file from this path before the read
        // reached the server: the file is where the move put it. Nothing is
        // marked, and the tab is read there once the page has followed the
        // move's answer (`rekeyTabsForRename`), or asked about here where
        // the move ends without taking it (`ownMoveIsOut`).
        t.error = null;
        loadsCutByOwnMove.add(tabId);
        return "ended";
      } else {
        markFileMissing(t);
      }
      return "missing";
    }
    const reason = (e as Error).message;
    if (kept) {
      // The editor goes on showing the text the tab had, and a save during
      // the read ("file is still loading") left nothing to say once it ends.
      t.error = null;
      notify(`${verb} of ${path} failed: ${reason}. The tab keeps the text it had.`);
    } else {
      t.error = reason;
      tabLoadFailures.add(tabId);
    }
    return "failed";
  } finally {
    over = true;
    clearTimeout(stallTimer);
    if (tabLoadVersions.get(tabId) === loadVersion) {
      tabLoadControllers.delete(tabId);
      tabLoadReopens.delete(tabId);
      // An Overwrite clicked while the load ran marked a tab whose save
      // builds no write, and the text it chose to write over may not be what
      // the tab holds: the file's text, or a missing file. However the load
      // ended, the tab's next save names what the load left, and so asks
      // again where the file moved on.
      overwritePending.delete(tabId);
      const t = live();
      if (t) {
        t.loading = false;
        t.loadProgress = undefined;
      }
    }
  }
}

/// Peek whether `path` opens as text without downloading it whole. Reuses the
/// server's content gate (`read_text_with_stat`, shared with `cs open`): the
/// stream read emits its meta for a plaintext file -- we abort right after -- and
/// fails with a 415 for a binary one. "error" (a real read failure, e.g. a
/// missing file) lets the caller fall through to a normal open so the editor tab
/// surfaces the actual cause.
async function probeOpenableAsText(
  path: string,
): Promise<"openable" | "binary" | "error"> {
  const controller = new AbortController();
  try {
    await api.readStream(path, {
      signal: controller.signal,
      onMeta() {
        // The server accepted it as text; stop the download here -- the real
        // load re-reads it into the tab.
        controller.abort();
      },
    });
    return "openable"; // a small file finished before the abort landed
  } catch (e) {
    if (controller.signal.aborted) return "openable"; // aborted after meta = text
    if (e instanceof ApiError && e.status === 415) return "binary";
    return "error";
  }
}

/// Open a file in a specific pane. If already open there, just focus.
export async function openInPane(
  paneId: string,
  path: string,
  opts: OpenFileOptions = {},
): Promise<void> {
  const requestedDestination: TabDestination = { paneId, side: opts.side };
  if (!resolveTabDestination(requestedDestination)) return;
  // The extension may not be editable, but the file can still be plaintext (an
  // odd suffix, no extension). Peek the content and let the server's gate
  // decide -- matching `cs open`. Editable-by-extension files skip the peek.
  // A binary file is refused (it stays view-only in the browser/inspector); a
  // real read error falls through to a normal open so the tab shows the cause.
  if (!isEditableText(path) && (await probeOpenableAsText(path)) === "binary") {
    // Says what happened, not what the file failed to be. "is not a text file"
    // reads as a complaint about the user's file; the editor simply cannot
    // open it, and the browser and inspector still can.
    notify(`'${path}' cannot be opened in the editor`);
    return;
  }
  const destination = resolveTabDestination(requestedDestination);
  if (!destination) return;
  const p = pane(destination.paneId);
  const side = destination.side;
  const tabs = mutablePaneTabs(p, side);
  // A pick the user left, its instruction dismissed or replaced by another
  // status, is over: the file opens beside the missing tab.
  if (pendingMissingFileReopen?.by === "pick" && !missingFileReopenInstructionShows()) {
    pendingMissingFileReopen = null;
  }
  const pendingTabId = pendingMissingFileReopen?.tabId ?? null;
  let pendingReopen =
    pendingTabId === null
      ? undefined
      : tabs.find(
          (t): t is FileTab =>
            t.kind === "file" &&
            t.id === pendingTabId &&
            t.fileMissing !== null,
        );
  if (pendingReopen) {
    const consented = pendingMissingFileReopen?.consented === true;
    pendingMissingFileReopen = null;
    // The install replaces the tab's text, which may be its only copy: the
    // person is asked first, unless the re-open was armed after asking. The
    // question takes a turn, so the tab is looked up again, still missing.
    if (!consented && holdsOnlyCopyText(pendingReopen)) {
      const id = pendingReopen.id;
      if (!(await askReopenOverText(id))) return;
      pendingReopen = mutablePaneTabs(p, side).find(
        (t): t is FileTab => t.kind === "file" && t.id === id && t.fileMissing !== null,
      );
      if (!pendingReopen) return;
    }
    // The tab's buffer is the only copy of the missing file's text, and its
    // path is where that text belongs, so the re-open leaves both to the
    // load: the tab stays on its own path, missing, while the picked file is
    // read, and the install moves it to the picked file with that file's
    // text in one step. A load that supersedes this one reads the tab's own
    // path, and a read that installs nothing leaves the tab as it was.
    const pathKind = classifyPath(path);
    // A non-extension-editable file that passed the content peek is source-like
    // (an odd suffix, not markdown), so it opens in source mode, not wysiwyg.
    const fileKind: FileKind = pathKind === "document" || pathKind === "text" ? pathKind : "text";
    pendingReopen.loading = true;
    pendingReopen.error = null;
    if (opts.landAtTop) issueCaretCommand(pendingReopen, 0, 0);
    else if (opts.initialSelection)
      pendingReopen.caret = { ...opts.initialSelection };
    if (opts.focus !== false) {
      setPaneActiveTabId(p, pendingReopen.id, side);
      p.side = side;
      layout.activePaneId = paneId;
      bumpTabFocusPulse();
    }
    await loadTabContent(pendingReopen.id, path, { fileKind, mode: defaultModeForPath(path, fileKind) });
    return;
  }
  const existing = tabs.find(
    (t): t is FileTab => t.kind === "file" && t.path === path,
  );
  if (existing) {
    // The tab is kept alive and its editor has latched its mount-time caret,
    // so a reopen must re-drive the caret imperatively (an explicit open lands
    // at top; a search/link reopen jumps to its selection). A plain refocus
    // with no caret intent leaves the caret where the user left it.
    if (opts.focus !== false && opts.landAtTop) issueCaretCommand(existing, 0, 0);
    else if (opts.focus !== false && opts.initialSelection)
      issueCaretCommand(
        existing,
        opts.initialSelection.from,
        opts.initialSelection.to,
      );
    if (opts.focus !== false) {
      setPaneActiveTabId(p, existing.id, side);
      p.side = side;
      layout.activePaneId = paneId;
      bumpTabFocusPulse();
    }
    return;
  }
  // Path-based classification picks the initial mode: markdown-class
  // files start in wysiwyg (the wisp of formatting they carry is
  // worth rendering); arbitrary source / config text starts in source
  // mode (wysiwyg would just render the raw bytes with no visible
  // benefit, plus the menu hides the toggle for text-kind tabs).
  const pathKind = classifyPath(path);
  // A non-extension-editable file that passed the content peek is source-like
  // (an odd suffix, not markdown), so it opens in source mode, not wysiwyg.
  const fileKind: FileKind =
    pathKind === "document" || pathKind === "text" ? pathKind : "text";
  const newTab: FileTab = {
    kind: "file",
    fileKind,
    id: id("tab"),
    path,
    content: "",
    saved: "",
    savedMtime: null,
    savedMtimeNs: null,
    authorityVersion: null,
    authorityEpoch: null,
    diskConflicted: false,
    mode:
      opts.mode !== undefined && isModeValidForPath(opts.mode, path, fileKind)
        ? opts.mode
        : defaultModeForPath(path, fileKind),
    loading: true,
    error: null,
    fileMissing: null,
    // A new editor tab opens its available cards on a wide screen; a moved
    // tab keeps its chosen card visibility.
    inspectorOpen: opts.inspectorOpen ?? wideScreen(),
    outlineOpen: opts.outlineOpen ?? (wideScreen() && tabHasOutline({ path, fileKind })),
    slidePreview: { open: false, index: 0, mode: "preview" },
    readMode: false,
    fsWritable: true,
    styleToolbarOpen: null,
    syntaxHighlight: true,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
  };
  // A brand-new tab mounts its editor fresh, so `initialCaret` (seeded from
  // `caret`) lands the position with no imperative command needed. landAtTop
  // forces top, overriding any restored position.
  if (opts.landAtTop) newTab.caret = { from: 0, to: 0 };
  else if (opts.initialSelection) newTab.caret = { ...opts.initialSelection };
  tabs.push(newTab);
  placeCreatedTab(p, side, newTab.id, opts.focus);
  // Pull keyboard focus to the just-opened editor: making it the active tab
  // isn't enough on its own (the editor's focus effect only grabs the live
  // ref on a focus pulse, and the prior terminal keeps DOM focus).
  // This is the `cs open {path}` path too (handleWindowCommand -> openInPane).
  if (opts.focus !== false) bumpTabFocusPulse();
  await loadTabContent(newTab.id, path);
  // A deck moved from another window keeps the Outline it had there.
  if (opts.outlineOpen === undefined) maybeAutoOpenSlidesOutline(paneId, newTab.id);
  restoreSavedCaretAfterLoad(paneId, newTab.id, path, opts);
}

/// A freshly opened slides file auto-opens the Outline once. Slide-ness is
/// only knowable after the content loads (a `chan:` frontmatter block with
/// `kind: slides`, parsed client-side), and the Outline is where the slide
/// Preview / Present controls live, so a first open surfaces them.
///
/// Re-fetch the live tab by id: `loadTabContent` mutates the $state proxy
/// stored by `p.tabs.push`, not the pre-push `newTab` reference, whose
/// `content` is still "" after the await. This fires only on a first open
/// through `openInPane` that names no Outline (a tab moved from another
/// window names the one it had); session restore, reload-from-disk,
/// duplication, and refocus of an existing tab all bypass this spot, so a
/// user who closes the Outline (persisted as the `ol` bit) keeps it closed on
/// the next reload.
function maybeAutoOpenSlidesOutline(paneId: string, tabId: string): void {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return;
  const found = findTabInPane(node, tabId);
  const t = found?.tab.kind === "file" ? found.tab : undefined;
  if (!t || t.error || t.fileMissing || t.outlineOpen) return;
  if (parseSlidesSpec(t.content) === null) return;
  setTabOutlineOpen(t, true);
}

/// Once a fresh open finishes streaming, settle the caret and pull focus into
/// the editor:
///   - an explicit top-open (landAtTop, e.g. `cs open <file>`) issues a caret
///     command at the document start so the editor re-claims focus once the
///     content lands. An empty new file otherwise never grabs focus: the
///     editor's own caret-restore bails on a zero-length doc.
///   - an implicit open (a link / mention / reopen of a closed file) lands the
///     per-file SAVED caret, and only while the caret is still parked at top,
///     so it never overrides a caret the user moved while the file streamed in.
///   - an open-at-selection (initialSelection) set its caret at open time and
///     is skipped here.
/// Running AFTER the load lands on the FULL doc (the large-file park), never
/// clamped to a partial stream.
function restoreSavedCaretAfterLoad(
  paneId: string,
  tabId: string,
  path: string,
  opts: OpenFileOptions,
): void {
  if (opts.initialSelection) return;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return;
  const found = findTabInPane(node, tabId);
  const t = found?.tab.kind === "file" ? found.tab : undefined;
  if (!t || t.error || t.fileMissing) return;
  // Explicit top-open: re-claim focus at the doc start regardless of any
  // saved caret (so this never consults readCaret).
  if (opts.landAtTop) {
    issueCaretCommand(t, 0, 0);
    return;
  }
  const saved = readCaret(path);
  if (!saved) return;
  if (t.caret && (t.caret.from !== 0 || t.caret.to !== 0)) return;
  issueCaretCommand(t, saved.from, saved.to);
}

export function openInActivePane(
  path: string,
  opts: OpenFileOptions = {},
): Promise<void> {
  return openInPane(layout.activePaneId, path, opts);
}

/// Resolve a wiki / markdown-link stem before opening, since the file read
/// route takes a path verbatim. Only a confirmed missing link falls back to
/// the raw target and its missing-file banner; other failures leave tabs alone.
export async function openLinkTarget(
  target: string,
  opts: OpenFileOptions = {},
): Promise<void> {
  let path = target;
  try {
    const res = await api.resolveLink(target);
    // A link to a directory opens the file browser at that folder rather
    // than the text editor (which would reject it as "not a text file").
    if (res.is_dir) {
      openBrowserInActivePane({ select: res.path });
      return;
    }
    path = res.path;
  } catch (e) {
    if (!(e instanceof ApiError && e.status === 404 && apiErrorCode(e) === "link_not_found")) {
      notify(errorText(e));
      return;
    }
  }
  await openInActivePane(path, opts);
}

/// Move the active pane's selection through side A's tabs followed by side
/// B's tabs. Previous wraps from side A's first tab to side B's last tab;
/// next wraps from side B's last tab to side A's first tab. A one-sided pane
/// therefore cycles within that side. If the visible side has no valid active
/// tab, next enters the first tab and previous enters the last tab in the
/// combined order.
///
/// Chord-driven tab switches need to also move keyboard focus to the
/// new active surface; otherwise the next keystroke lands in the prior
/// tab. Mouse-click tab switch already works because terminal tabs have
/// a `$effect` that fires on the `focused` prop flip, but some tab
/// kinds don't have an equivalent path and the chord-fired switch
/// leaves the previously-focused contenteditable holding OS focus until
/// something explicitly takes it.
///
/// Mechanism: a global $state counter bumped here. Tab-kind components
/// subscribe via $effect; when the pulse increments AND the tab is
/// focused, the component re-runs its focus routine in a microtask.
export const tabFocusPulse = $state({ value: 0 });
export function bumpTabFocusPulse(): void {
  tabFocusPulse.value += 1;
  // Blur the currently-focused element after bumping. The chord keydown
  // was synchronously dispatched while the prior tab's input had DOM
  // focus; even if the active tab changes, the prior element retains
  // `document.activeElement` until something explicitly takes focus.
  // Blurring parks focus on `<body>` so the new tab's pulse-triggered
  // focus call can land cleanly without racing the contenteditable.
  // SSR-safe; skips `<body>` so we don't blur the default focus owner.
  if (typeof document === "undefined") return;
  const el = document.activeElement;
  if (el instanceof HTMLElement && el !== document.body) {
    // A dialog, a survey or a cover holds the keyboard through its own
    // surface: a pulse fired while one is open leaves focus where it is
    // instead of dropping its field to the body. The covers (the screen
    // lock's PIN, the reconnect and session-ended cards) carry no owner tag,
    // so the dialog roles, not the tag, are what this reads. The command
    // deck's own input counts too: it is the surface holding the keyboard
    // while it is open.
    if (el.closest('[role="dialog"], [role="alertdialog"]')) return;
    el.blur();
  }
}

export function selectPrevTabInActivePane(): void {
  const p = activePane();
  const side = paneSide(p);
  const tabs = paneTabOrder(p);
  const activeId = paneActiveTabId(p, side);
  if (tabs.length === 0) return;
  const idx = tabs.findIndex((entry) => entry.side === side && entry.tab.id === activeId);
  const target =
    idx < 0 ? tabs[tabs.length - 1]! : tabs[(idx - 1 + tabs.length) % tabs.length]!;
  setPaneActiveTabId(p, target.tab.id, target.side);
  p.side = target.side;
  bumpTabFocusPulse();
}

export function selectNextTabInActivePane(): void {
  const p = activePane();
  const side = paneSide(p);
  const tabs = paneTabOrder(p);
  const activeId = paneActiveTabId(p, side);
  if (tabs.length === 0) return;
  const idx = tabs.findIndex((entry) => entry.side === side && entry.tab.id === activeId);
  const target = idx < 0 ? tabs[0]! : tabs[(idx + 1) % tabs.length]!;
  setPaneActiveTabId(p, target.tab.id, target.side);
  p.side = target.side;
  bumpTabFocusPulse();
}

/// Select the Nth tab in the active pane (0-indexed). Silent no-op
/// when the index is out of range, matching the browser behavior of
/// Cmd+9 jumping to the last tab only when nine or more exist.
export function selectTabAtIndexInActivePane(index: number): void {
  const p = activePane();
  const side = paneSide(p);
  const tabs = paneTabs(p, side);
  if (index < 0 || index >= tabs.length) return;
  setPaneActiveTabId(p, tabs[index].id, side);
  bumpTabFocusPulse();
}

function leafIdsInOrder(
  nodeId: string,
  out: string[] = [],
  state: LayoutState = activeLayout(),
): string[] {
  const n = state.nodes[nodeId];
  if (!n) return out;
  if (n.kind === "leaf") {
    out.push(n.id);
    return out;
  }
  leafIdsInOrder(n.a, out, state);
  leafIdsInOrder(n.b, out, state);
  return out;
}

export function selectPrevPane(): void {
  const current = activeLayout();
  const panes = leafIdsInOrder(current.rootId, [], current);
  if (panes.length < 2) return;
  const idx = panes.indexOf(current.activePaneId);
  if (idx < 0) return;
  current.activePaneId = panes[(idx - 1 + panes.length) % panes.length]!;
}

export function selectNextPane(): void {
  const current = activeLayout();
  const panes = leafIdsInOrder(current.rootId, [], current);
  if (panes.length < 2) return;
  const idx = panes.indexOf(current.activePaneId);
  if (idx < 0) return;
  current.activePaneId = panes[(idx + 1) % panes.length]!;
}

export function focusColorForWindow(): FocusColor {
  return layout.focusColor ?? "blue";
}

export function setWindowFocusColor(color: FocusColor): void {
  layout.focusColor = color;
  if (paneMode.draft) paneMode.draft.focusColor = color;
}

/// Locate a tab anywhere in the layout: the pane holding it, the side it sits
/// on, the mutable array it lives in and its index.
///
/// `closeTabAsync` and `dropTabsById` resolve through this AFTER their last
/// await. A close waits on a draft prompt, a close confirm and the terminal
/// close sink, and the layout is free to change while it waits: the user can
/// reorder a pane, drag the tab to the other side of a split or to another
/// pane, a peer's layout can arrive, a Hybrid Nav commit can replace every
/// node with a clone, and a second close can land. A pane object or an index
/// captured before those awaits then belongs to a tree nobody is looking at.
function locateTab(tabId: string): {
  paneId: string;
  pane: Pane;
  side: PaneSide;
  tabs: Tab[];
  index: number;
  tab: Tab;
} | null {
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (!found) continue;
    return {
      paneId,
      pane: node,
      side: found.side,
      tabs: found.tabs,
      index: found.index,
      tab: found.tab,
    };
  }
  return null;
}

/// The tab a close names, as the layout holds it, or null when pane `paneId`
/// does not show it.
///
/// A caller names the pane it draws the tab in, and Hybrid Nav draws the
/// draft: its panes place the layout's tabs elsewhere, some in panes the
/// layout lacks. A pane of the draft that shows the tab therefore names it as
/// the layout's own pane does, and the tab closed is the one the layout holds
/// under that id. A tab only the draft holds is not the layout's to close.
/// `side` asks for the tab on that side of the pane alone.
function tabNamedByClose(paneId: string, tabId: string, side?: PaneSide): Tab | null {
  const draft = paneMode.active ? paneMode.draft : null;
  const drawn = draft ? leafPaneFrom(draft, paneId) : null;
  if (drawn && findTabInPane(drawn, tabId, side)) return locateTab(tabId)?.tab ?? null;
  // A pane only the draft has holds nothing of the layout's.
  if (drawn && !leafPaneFrom(layout, paneId)) return null;
  return findTabInPane(pane(paneId), tabId, side)?.tab ?? null;
}

/// The tab pane `paneId` names as `tabId`, read as a close reads it
/// (`tabNamedByClose`), or null where no pane of the layout or of the draft
/// has that id. What follows a tab's drag to another window asks through
/// here: the drag began in a pane the window drew, and the save and the close
/// that let the tab go must find the tab that pane showed.
export function tabNamedInPane(paneId: string, tabId: string, side?: PaneSide): Tab | null {
  if (!leafPaneFrom(layout, paneId) && !leafPaneFrom(activeLayout(), paneId)) return null;
  return tabNamedByClose(paneId, tabId, side);
}

/// Remove `ids` from wherever each one sits now, and only from there.
///
/// Per id this does what the end of `closeTabAsync` does for its one tab:
/// resolve it where it is now, remember it against the pane and side it
/// ended on, splice it out and fix that side's active tab if it was the one
/// removed. It does not set that function's move-out flag for a cross-window
/// terminal drag. An id nobody holds any more was closed or discarded while
/// the prompt was open, so it is skipped rather than chased. Everything not in
/// the set is untouched, which is what leaves an arrival alone. It runs no
/// draft flow either, so a draft it closes keeps its file and is remembered
/// as kept.
///
/// A file tab's live session is left to its host's lingering release, so what
/// an editor commits as it is torn down still reaches the authority.
/// `detachSessions` releases each one before its tab goes instead, as a tab's
/// close does: a forced close commits nothing, and a session that lingered
/// would take the stroke a board hands over at its teardown.
function dropTabsById(ids: ReadonlySet<string>, detachSessions = false): void {
  for (const id of ids) {
    const found = locateTab(id);
    if (!found) continue;
    // Match closeTabOnce: detach before rememberClosedTab so teardown clears
    // any hold-only save gate while preserving a real unresolved-push claim
    // (preventing a competing classic PUT if reopened before a new session).
    if (found.tab.kind === "file" && detachSessions) {
      releaseDocSessionForTab(id, true);
    }
    rememberClosedTab(found.paneId, found.side, found.tab, draftFileStays(found.tab));
    if (found.tab.kind === "file") {
      endTabLoad(id);
    }
    found.tabs.splice(found.index, 1);
    if (paneActiveTabId(found.pane, found.side) === id) {
      setPaneActiveTabId(
        found.pane,
        found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
        found.side,
      );
    }
    if (found.tab.kind === "file") draftLetsGoOfClosedFileTab(id);
  }
}

export function closeTab(
  paneId: string,
  tabId: string,
  opts?: CloseTabOptions,
): Promise<void> {
  return closeTabAsync(paneId, tabId, opts);
}

/// Tabs whose close is in flight.
///
/// A close awaits a draft prompt, a confirm and the terminal close sink before
/// it removes anything, and a second close raised for the same tab inside that
/// window would run the sink again. The WS close frame survives that, since
/// `explicitCloseSession` is guarded by the session id the first call clears,
/// but the Rich Prompt draft discard beside it is not: it would issue a second
/// delete for a folder that is already going, fire and forget with no catch on
/// either call. One close per tab at a time instead.
const closingTabIds = new Set<string>();

async function closeTabAsync(
  paneId: string,
  tabId: string,
  opts?: CloseTabOptions,
): Promise<void> {
  if (closingTabIds.has(tabId)) return;
  closingTabIds.add(tabId);
  try {
    await closeTabOnce(paneId, tabId, opts);
  } finally {
    closingTabIds.delete(tabId);
  }
}

async function closeTabOnce(
  paneId: string,
  tabId: string,
  opts?: CloseTabOptions,
): Promise<void> {
  const tab = tabNamedByClose(paneId, tabId);
  if (!tab) return;
  // Capture move-out intent NOW, before the terminal close-sink below consumes
  // `terminalsMovingOut`. A cross-window MOVE marks the tab moving-out
  // (Pane.svelte drag-end) right before this call. The session id is captured
  // with it because on a move the sink (TerminalTab's `closeTerminalForTab`)
  // clears the tab's session binding before the record below is built.
  const movingOut = tab.kind === "terminal" && terminalsMovingOut.has(tabId);
  const movedSession = tab.kind === "terminal" ? (tab.terminalSessionId ?? null) : null;
  let discarded = false;
  let emptyDiscard: EmptyFileDiscard = "failed";
  // Draft and empty-file closes inspect the buffer before the save funnel.
  if (tab.kind === "file" && !opts?.force) pendingEditFlushes.get(tab.id)?.();
  // A forced close runs no draft flow, so the draft's file is where it was
  // unless the caller says the path was deleted.
  const keptDraft = opts?.force
    ? draftFileStays(tab) && opts.file !== "gone"
    : isDraftTab(tab) && closeKeepsDraftFile(tab);
  if (isDraftTab(tab) && !opts?.force) {
    if (keptDraft) {
      // The draft's file stays, so the draft flow has nothing to decide. A
      // load reading over text the tab has not saved holds that text until
      // its install, and a save over a load writes nothing: the close asks
      // as it does of any loading tab that holds unsaved text.
      if (tab.loading && holdsUnsavedText(tab) && !(await confirmCloseWithoutSaving([tab]))) return;
    } else if (!(await handleDraftTabClose(tab))) return;
  } else if (
    !opts?.force &&
    shouldDiscardEmptyFileOnClose(tab) &&
    (emptyDiscard = await discardEmptyFileOnClose(tab)) !== "failed"
  ) {
    // An empty editable file was auto-discarded, or kept because it is not
    // empty; fall through to remove its tab. Skipping confirmCloseTabs is
    // deliberate: it autosaves dirty tabs, which would write the empty buffer
    // to disk before the close. The sync predicate short-circuits non-files
    // so their close timing is unchanged. A kept file can be reopened.
    discarded = emptyDiscard === "deleted";
  } else if (!(await confirmCloseTabs([tab], opts))) {
    return;
  }
  if (tab.kind === "terminal") {
    if (!(await runTerminalCloseSink(tab))) return;
  }
  // Everything below acts on where the tab is NOW. A tab that is gone by this
  // point was closed by someone else while this run waited, so this one has
  // nothing left to do.
  const now = locateTab(tabId);
  if (!now) return;
  // Record the close's moved terminal for the empty-window discard guard. Set
  // unconditionally (null for a real close) so a prior move-out can't leak into
  // a later genuine discard, and set right before the splice so the reactive
  // empty-window `$effect` reads it deterministically.
  lastMovedOut = movingOut && now.tab.kind === "terminal" ? { session: movedSession } : null;
  // A discarded file has nothing to reopen: the close deleted it, and every
  // claim the record would carry about disk (`saved`, the mtime token, the
  // authority version, `openedEmpty`) belongs to a load that ended. Replaying
  // one onto a path something else has since recreated is how a later close
  // deletes a file this tab never read. A draft that moved to another window
  // was not closed: that window holds it now.
  const movedDraft = opts?.file === "moved" && isDraftTab(now.tab);
  // Close releases the doc session NOW (no remount linger): any dirty
  // buffer was flushed through the save funnel above, and the immediate
  // detach asks the server for a prompt flush of anything residual.
  // Release before recording the closed tab so a hold-only save gate cleared
  // by teardown does not leak into the reopen record, while a forced close
  // with an in-flight push still records its real unresolved-push claim so a
  // reopened tab withholds classic PUT until a new session reconciles it
  // (endTabLoad still runs after rememberClosedTab so readFailed is captured).
  if (now.tab.kind === "file") {
    releaseDocSessionForTab(tabId, true);
  }
  if (!discarded && !movedDraft) rememberClosedTab(now.paneId, now.side, now.tab, keptDraft);
  if (now.tab.kind === "file") {
    // Past every prompt, so a close the user cancelled or a draft flow that
    // refused has already returned above and left its load running.
    endTabLoad(tabId);
  }
  now.tabs.splice(now.index, 1);
  if (paneActiveTabId(now.pane, now.side) === tabId) {
    setPaneActiveTabId(
      now.pane,
      now.tabs[Math.max(0, now.index - 1)]?.id ?? null,
      now.side,
    );
  }
  if (now.tab.kind === "file") draftLetsGoOfClosedFileTab(tabId);
  // Do NOT auto-collapse an empty Hybrid pane. Closing the last tab
  // should leave the pane in place rendering the empty landing so the
  // Hybrid structure survives a transient empty state. Use the explicit
  // `closePane` action to dismiss the pane.
}

/// Remove a terminal tab whose session was EXPLICITLY closed server-side
/// (the user / another window / `cs terminal close` deleted it -- the
/// `closed{reason:"explicit"}` frame in TerminalTab.svelte). Unlike
/// `closeTab`, this skips the confirm prompt and the WS close sink: the
/// session is already gone, so there is nothing to confirm or to tell the
/// server. Drops the dead tab from its pane with the same active-tab /
/// empty-pane bookkeeping as `closeTab` (no pane auto-collapse, not added to
/// the reopen-closed list -- the session can't be reattached). Under Option A
/// a terminal-only window is ephemeral, so once the dead tab is gone the
/// debounced session save deletes the window's blob if no durable content
/// remains. No-op if the tab is no longer in the layout.
export function removeExplicitlyClosedTerminalTab(tabId: string): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (!found) continue;
    found.tabs.splice(found.index, 1);
    if (paneActiveTabId(node, found.side) === tabId) {
      setPaneActiveTabId(
        node,
        found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
        found.side,
      );
    }
    return;
  }
}

/// Server-side seed for a brand-new draft (see
/// `crates/chan-server/src/routes/drafts.rs::NEW_DRAFT_CONTENT`).
/// A draft whose buffer matches this string and is clean against disk
/// has not been edited since creation. Treat it as empty so the close
/// path skips the "Close Draft" modal for pristine drafts.
const NEW_DRAFT_SEED = "# Draft\n";

/// Server-side seed for a brand-new diagram (see
/// `crates/chan-server/src/routes/drafts.rs::NEW_DIAGRAM_CONTENT`). A
/// diagram whose buffer still matches this and is clean has not been
/// drawn on; discard it on close like a pristine markdown draft. Fires
/// only when the canvas leaves the buffer byte-identical to the seed on
/// mount; if it re-serializes to an equivalent-but-different form the
/// check simply does not match and the normal close path runs.
const NEW_DIAGRAM_SEED =
  '{"type":"excalidraw","version":2,"source":"chan","elements":[],"appState":{},"files":{}}';

/// Whether a draft's close leaves its file as it is: its load is running, or
/// its last read failed and nothing has been typed over what arrived. Either
/// way the buffer is not known to be the file (a load's tab holds what it
/// held before the read, or nothing on a first open), so an empty buffer is
/// not an empty draft, and a discard or a promote decided from it would act
/// on text the user has not seen. A loading tab is never dirty, and its
/// editor is read-only; one that holds unsaved text is asked about by the
/// close. A failed read's tab takes typing only once a sibling's save has
/// replaced its buffer, and the ordinary close saves that typing.
function closeKeepsDraftFile(tab: FileTab): boolean {
  return tab.loading || (tabLoadFailures.has(tab.id) && !holdsUnsavedText(tab));
}

/// Whether a close that runs no draft flow leaves a draft's file behind
/// `tab`: it does unless the file was already found missing.
function draftFileStays(tab: Tab): boolean {
  return isDraftTab(tab) && !tab.fileMissing;
}

/// Whether a draft's tab holds text that is not a new draft's: some text
/// other than the seed chan-server writes into a new draft, which a close
/// discards with nothing asked. Whitespace is text, as it is for the close
/// that discards an empty file: spaces and line ends are what the tab holds.
function holdsDraftText(t: FileTab): boolean {
  return t.content.length > 0 && t.content !== NEW_DRAFT_SEED && t.content !== NEW_DIAGRAM_SEED;
}

/// Whether `t` is a draft's tab that is missing its file and holds text that
/// is not a new draft's (`holdsDraftText`). The draft was the file of that
/// text, so the tab holds the only copy, whether it reads saved or not. While
/// this holds, the tab's recovery record is kept as an unsaved tab's is, and
/// its missing state shows the text and offers Save as new draft
/// (`saveGoneDraftAsNewDraft`).
export function holdsGoneDraftText(t: FileTab): boolean {
  return t.fileMissing !== null && isDraftTab(t) && holdsDraftText(t);
}

/// Whether `t` is the tab of a file other than a draft that is missing its
/// file and holds text, saved or not. The file was deleted, or moved where the
/// tab does not follow, so the tab may hold the only copy of that text. Any
/// text counts, whitespace too, as for the close that discards an empty file.
/// While this holds, the tab's recovery record is kept as an unsaved tab's
/// is, its close asks before it drops the text, and its missing state offers
/// Save here, which writes the text to the tab's path again.
export function holdsMissingFileText(t: FileTab): boolean {
  return t.fileMissing !== null && !isDraftPath(t.path) && t.content.length > 0;
}

/// Whether `t` is the tab of a file other than a draft that holds text, saved
/// or not, while a check of whether its file is there has had no answer
/// (`fileChecksUnanswered`), or while the watcher's word that the file was
/// removed waits for the live session that holds the tab (`removalsHeard`).
/// Its file may be gone, so the tab may hold the only copy of that text: its
/// close asks before it drops the text, as a missing file's does.
export function holdsUncheckedFileText(t: FileTab): boolean {
  return t.fileMissing === null && !isDraftPath(t.path) && t.content.length > 0 &&
    (fileChecksUnanswered.has(t.id) || removalsHeard.has(t.id));
}

/// Whether `t` holds text that may be its only copy: text the file is not
/// known to have (`holdsUnsavedText`), a missing file's text
/// (`holdsMissingFileText`), a gone draft's (`holdsGoneDraftText`), or the
/// text of a file a check has not answered for (`holdsUncheckedFileText`).
/// Nothing replaces or drops such text unasked: a re-open of the tab asks
/// first (`askReopenOverText`), a load that finds a file back at its path
/// with other text keeps it (`fileBackUnderText`), and a layout from another
/// window keeps the tab (`reconcileProtectedTab`).
export function holdsOnlyCopyText(t: FileTab): boolean {
  return holdsUnsavedText(t) || holdsMissingFileText(t) || holdsGoneDraftText(t) || holdsUncheckedFileText(t);
}

/// Ask before a re-open replaces the text of a missing file's tab that may
/// be its only copy (`holdsOnlyCopyText`): true where the tab holds none, or
/// the person agrees.
export async function askReopenOverText(tabId: string): Promise<boolean> {
  const t = liveFileTabById(tabId);
  if (!t) return false;
  if (!holdsOnlyCopyText(t)) return true;
  return uiConfirm({
    title: "Re-open?",
    message: "Re-open replaces this tab's text, which may be its only copy.",
    confirmLabel: "Re-open (replace this tab's text)",
    destructive: true,
  });
}

/// Whether the close of a tab whose draft is gone goes on. The draft was the
/// file of the tab's text, so once it is gone the tab holds the only copy of
/// that text, whether it reads saved or not. The close asks before it drops
/// text the tab has not saved, with the question the close of a workspace
/// file's missing tab asks, and before it drops saved text that is not a new
/// draft's seed, which it says is the only copy. A tab that holds nothing
/// unsaved and no text but that seed closes. All of it is read from the tab
/// the layout holds, which a move during the close's awaits can replace.
async function closeGoneDraftTab(tab: FileTab): Promise<boolean> {
  const live = liveFileTabById(tab.id) ?? tab;
  if (holdsUnsavedText(live)) return confirmCloseWithoutSaving([live]);
  if (!holdsDraftText(live)) return true;
  return uiConfirm({
    title: "Close without saving?",
    message: `${tabLabel(live)} holds the only copy of its text: its draft was moved or deleted. Its text will be lost.`,
    confirmLabel: "Close without saving",
    cancelLabel: "Keep editing",
    destructive: true,
  });
}

async function handleDraftTabClose(tab: FileTab): Promise<boolean> {
  // A draft whose backing file vanished (the user moved or deleted it
  // on disk) has nothing to inspect, save, or discard. Close it like
  // any missing-file tab instead of 404-ing on inspectDraft and
  // trapping the tab open (no Cmd+W / Ctrl+D / X would dismiss it):
  // at once where the tab holds nothing but a new draft's seed, and
  // after a question where it holds text, saved or not, since no draft
  // flow can save that text and the tab holds its only copy.
  if (tab.fileMissing) return closeGoneDraftTab(tab);
  try {
    const contentIsEmpty = tab.content.trim().length === 0;
    const isPristineSeed =
      !isDirty(tab) &&
      (tab.content === NEW_DRAFT_SEED || tab.content === NEW_DIAGRAM_SEED);
    const unsaved = !contentIsEmpty && isDirty(tab);
    // A drawing's unsaved text that does not parse is one the save refuses,
    // so the close runs no save and its dialog offers none: the draft can
    // still be discarded, where a refused save would keep the tab open.
    const unsavable =
      unsaved && isExcalidraw(tab.path) ? validateJsonBuffer(tab.content) : null;
    if (unsaved && unsavable === null) {
      if (!(await saveTabEdits(tab))) return false;
    }
    const info = await decidingStale(tab.path, () => api.inspectDraft(tab.path));
    if ((contentIsEmpty || isPristineSeed) && !info.has_attachments) {
      await decidingStale(tab.path, () => api.discardDraft(tab.path));
      notify("Draft discarded");
      return true;
    }
    const decision = await uiDraftClose({
      path: tab.path,
      name: info.name,
      target: promoteDefaultPrefix() + draftDefaultTarget(info, tab.path),
      targetKind: promotesByFolder(info) ? "folder" : "file",
      hasAttachments: info.has_attachments,
      unsavable,
    });
    if (decision.action === "cancel") return false;
    if (decision.action === "discard") {
      await decidingStale(tab.path, () => api.discardDraft(tab.path));
      notify("Draft discarded");
      return true;
    }
    if (isDirty(tab)) {
      if (!(await saveTabEdits(tab))) return false;
    }
    const promoted = await decidingStale(tab.path, () =>
      api.promoteDraft(tab.path, decision.target),
    );
    notifyDraftPromoted(promoted.path);
    notify(`Draft saved to ${promotedDestination(promoted)}`);
    return true;
  } catch (e) {
    // The draft is gone, so there is nothing left to inspect, save or
    // discard: the tab closes as one whose file vanished does. Its text,
    // saved into the draft or not, is then the only copy, so the close asks
    // first.
    if (e instanceof DraftGoneError) {
      markFileMissing(liveFileTabById(tab.id) ?? tab);
      return closeGoneDraftTab(tab);
    }
    notify(
      reportUncertainOutcome("Draft close", e, refreshAfterDraftChange) ??
        `Draft close failed: ${(e as Error).message}`,
    );
    return false;
  }
}

/// What a draft's close or save lists again when its discard or promotion
/// got no answer: the drafts, and the tree a promotion lands in.
function refreshAfterDraftChange(): Promise<unknown> {
  // Lazy import to break the eager cyclic dependency with store.svelte
  // (see the import-site comment at the top of this module).
  return Promise.all([refreshDrafts(), import("./store.svelte").then((m) => m.refreshTree())]);
}

/// Save the tab's unsaved text, wait for the save and answer whether the tab
/// is saved. For a caller that must not go on with text the server lacks: a
/// draft's close and its promotion, which keep an unsaved draft open instead
/// of joining the ordinary close dialog, and a download or an export of an
/// open draft, which read the server's copy. A tab left unsaved gets one
/// notice: the reason on its save line where there is one, and otherwise
/// what held the save.
export async function saveTabEdits(tab: FileTab): Promise<boolean> {
  let held: SaveHold = null;
  try {
    held = await performSave(tab);
  } catch (e) {
    const live = liveFileTabById(tab.id) ?? tab;
    live.saveError = classicSaveFailure(e);
  }
  const live = liveFileTabById(tab.id) ?? tab;
  if (!isDirty(live)) return true;
  if (live.saveError) notify(namedSaveError(live, live.saveError));
  else notify(`${tabLabel(live)} was not saved because ${unsavedReason(held)}.`);
  return false;
}

/// What held a save that left its tab unsaved with no reason on the tab's
/// save line. A live session's unanswered push writes its reason there.
function unsavedReason(held: SaveHold): string {
  if (held === "refused") return "its live session refused the save";
  if (held === "paused") return "the connection to the server is down";
  return "its save did not finish";
}

/// Whether closing `tab` should auto-discard it as an empty editable file: a
/// tab that never held text, one that opened empty and is clean and empty
/// now, so its saved text and its text are both the empty string. Whitespace
/// is text: a file of spaces or line ends did not open empty, and a tab that
/// holds only them is not empty. A tab the person
/// emptied holds text the file is not known to have, empty as it is: it is
/// dirty, and its close saves it as any dirty tab's does, so a file another
/// writer changed since meets that save as the write conflict and is never
/// deleted under a buffer that does not name it. A file that is mid-load,
/// failed to load, or is missing is excluded (it may be non-empty on disk and
/// merely shown blank). Synchronous so a terminal / non-empty file short-
/// circuits in the close branch BEFORE any await, preserving the same-tick
/// confirm-dialog timing the close path relies on.
function shouldDiscardEmptyFileOnClose(tab: Tab): tab is FileTab {
  return (
    tab.kind === "file" &&
    !tab.loading &&
    !tab.error &&
    !tab.fileMissing &&
    tab.openedEmpty === true &&
    tab.content === "" &&
    !holdsUnsavedText(tab)
  );
}

/// How the close's discard of an empty file ended: the file deleted (or gone
/// already), kept (it is not empty, or the server removed nothing while the
/// workspace's editors close), or the delete failed.
type EmptyFileDiscard = "deleted" | "kept" | "failed";

/// Delete an empty editable file on close -- the generalization of the draft
/// empty-discard above -- silently (no confirm prompt, a brief toast). Deletes
/// via `api.remove` directly, not fileOps.remove (which prompts and recursively
/// closes path-matching tabs). The delete asks for an empty file, so the files
/// route keeps a file another writer filled since the tab read it empty, and
/// the close deletes no one's text; the tab closes all the same and the
/// status line says the file was kept.
/// Answers "deleted" or "kept" -- the caller then skips confirmCloseTabs and
/// removes the tab, a deleted file leaving nothing to reopen -- or "failed",
/// so the close falls back to a normal path and the tab is not trapped.
async function discardEmptyFileOnClose(tab: FileTab): Promise<EmptyFileDiscard> {
  // Detach the doc session BEFORE the remove: a live session's detach
  // flush racing the delete could resurrect the file (the server's
  // reconciler stops the flush clock on Removed, but only if the detach
  // has landed by then).
  releaseDocSessionForTab(tab.id, true);
  const name = basename(tab.path);
  try {
    await api.remove(tab.path, { ifEmpty: true });
  } catch (e) {
    if (e instanceof ApiError && e.status === 409 && apiErrorCode(e) === "file_not_empty") {
      // The route judges the file after moving it aside, so a file filled
      // meanwhile whose name another file took is kept beside that name,
      // at the root-relative path the refusal names: the tab's path now
      // holds the other file, and the line says where this one went.
      const data = e.data as { kept_as?: string | null } | null;
      notify(
        typeof data?.kept_as === "string"
          ? `Closed ${name} without deleting the file: it is not empty, and another file took its name, so it is kept as ${data.kept_as}`
          : `Closed ${name} without deleting the file: it is not empty`,
      );
      return "kept";
    }
    // While a close of the workspace's editors is under way (a removal's or
    // a turn-off's hold, a reset, an import, a stop) the route removes
    // nothing and answers 503, as every 503 of this route removes nothing:
    // the file is kept and the tab still closes. The delete is not sent
    // again, since the file was empty and keeping it loses nothing.
    if (e instanceof ApiError && e.status === 503) {
      notify(`Closed ${name} without deleting the file: the workspace is closing or being reset`);
      return "kept";
    }
    // A file already gone is as discarded.
    if (!(e instanceof ApiError && e.status === 404)) return "failed";
  }
  clearCaretsUnder(tab.path);
  forgetLinkKinds();
  notify(`Discarded empty file ${name}`);
  return "deleted";
}

export async function saveDraftTabToWorkspace(tab: FileTab): Promise<boolean> {
  if (!isDraftTab(tab)) return false;
  try {
    // Lazy import to break the eager cyclic dependency with
    // store.svelte (see the import-site comment at the top of this
    // module). Resolved at user-action time, never at module-eval.
    const { uiPathPrompt } = await import("./store.svelte");
    if (isDirty(tab)) {
      if (!(await saveTabEdits(tab))) return false;
    }
    const info = await decidingStale(tab.path, () => api.inspectDraft(tab.path));
    // The draft Save reuses PathPromptModal (autocomplete, live status
    // row, pre-flight validation). The dialog asks for what the window's
    // server takes as the target:
    //   - a FILE path (`.md` auto-append + the editable-text check) for a
    //     lone draft, and in a workspace window for every draft: its
    //     server puts a draft with attachments (pasted images, files
    //     written into the draft) into a folder it names after the
    //     chosen file's stem, which the notice says.
    //   - a DIRECTORY (modal's `folder` Dir-only mode: no `.md` append,
    //     trailing `/` allowed) for a draft with attachments in a
    //     standalone window, whose server takes the folder itself.
    const target = promotesByFolder(info)
      ? await uiPathPrompt({
          title: `save draft to ${promoteDestinationNoun()} (directory)`,
          defaultValue: info.name
            ? `${promoteDefaultPrefix()}${info.name}/`
            : promoteDefaultPrefix(),
          kind: "folder",
          mode: "create",
          notice:
            "This draft has attachments, so the whole draft directory " +
            "is saved as a directory at the path below.",
        })
      : await uiPathPrompt({
          title: `save draft to ${promoteDestinationNoun()} (.md added if no extension)`,
          defaultValue: promoteDefaultPrefix() + draftDefaultTarget(info, tab.path),
          kind: "file",
          mode: "create",
          // Same editable-text gate as `fileOps.createFile`: reject
          // non-editable targets in the dialog so the error surfaces
          // before the close instead of after.
          validate: (path) =>
            isEditableText(path)
              ? null
              : `'${path}' is not an editable text file (only .md and .txt)`,
          ...(info.has_attachments
            ? {
                notice:
                  "This draft has attachments, so it is saved as a folder named " +
                  "after the file below, with the draft and its attachments inside.",
              }
            : {}),
        });
    if (target === null) return false;
    // The modal resolved and validated the path (`.md` append for the
    // file case, trailing-slash folder for the dir case). `promoteDraft`
    // takes it verbatim.
    if (isDirty(tab)) {
      if (!(await saveTabEdits(tab))) return false;
    }
    const promoted = await decidingStale(tab.path, () => api.promoteDraft(tab.path, target));
    notifyDraftPromoted(promoted.path);
    await reloadPromotedDraftTab(tab, promotedEditorPath(promoted));
    notify(`Draft saved to ${promotedDestination(promoted)}`);
    return true;
  } catch (e) {
    if (e instanceof DraftGoneError) markFileMissing(liveFileTabById(tab.id) ?? tab);
    notify(
      reportUncertainOutcome("Draft save", e, refreshAfterDraftChange) ??
        `Draft save failed: ${(e as Error).message}`,
    );
    return false;
  }
}

/// The tabs whose Save as new draft is out: a second ask of one makes no
/// second draft.
const savingAsNewDraft = new Set<string>();

/// A draft a Save as new draft made for a tab and did not move the tab onto,
/// since its write failed or got no answer: `from` is the gone draft it was
/// made for, and `sent` each text an ask of the tab sent it, any of which may
/// have been written with no answer heard.
interface DraftMadeForGoneTab {
  from: string;
  path: string;
  name: string;
  sent: string[];
}

/// Those drafts by the id of their tab, kept for the tab's next ask, which
/// writes into the one it made instead of making another.
const draftsMadeForGoneTabs = new Map<string, DraftMadeForGoneTab>();

/// Let go of the drafts kept for tabs that have closed: no ask of theirs
/// comes for them.
function letGoOfDraftsMadeForClosedTabs(): void {
  for (const id of [...draftsMadeForGoneTabs.keys()]) {
    if (liveFileTabById(id) === null) draftsMadeForGoneTabs.delete(id);
  }
}

/// Take the draft kept for `tabId`, a tab on the gone draft `from`, out of
/// the kept ones: the ask that takes it keeps it again only if it fails, so
/// none is kept for a tab that moved onto its draft. One made for another
/// gone draft than the tab is on now is let go, since it may hold that
/// draft's text.
function takeDraftMadeFor(tabId: string, from: string): DraftMadeForGoneTab | null {
  const made = draftsMadeForGoneTabs.get(tabId) ?? null;
  draftsMadeForGoneTabs.delete(tabId);
  return made !== null && made.from === from ? made : null;
}

/// Read a draft kept for a tab, to write into it again. Answers the read
/// where the draft holds what the tab's asks left in it: the seed it was made
/// with, or a text one of them sent. Answers null where the draft is gone, or
/// holds any other text: another tab, window or program wrote there since,
/// so it is no longer this tab's to write into. A read that fails another
/// way throws, since it says nothing of the draft.
async function readDraftMadeFor(made: DraftMadeForGoneTab): Promise<FileResponse | null> {
  let back: FileResponse;
  try {
    back = await decidingStale(made.path, () => api.read(made.path));
  } catch (e) {
    if (isMissingFileError(e)) return null;
    throw e;
  }
  const seed = isExcalidraw(made.path) ? NEW_DIAGRAM_SEED : NEW_DRAFT_SEED;
  return back.content === seed || made.sent.includes(back.content) ? back : null;
}

/// Save the text of a tab whose draft is gone as a new draft and move the tab
/// to it: the missing state's Save as new draft. Answers whether the text was
/// written.
///
/// The draft that is gone has nothing left to inspect, save or promote, so
/// nothing is asked of it. A new draft is made, a drawing's for a drawing,
/// and the tab's text is written into it whole, whitespace and line ends as
/// the tab holds them. Only then does the tab move: it takes the new draft's
/// path and the write's answer as its base (the text written as its saved
/// text, the file's time as its token), so it is no longer missing its file
/// and reads saved, and what it held of the file that went ends as it does at
/// an accepted save. It keeps its mode where the new draft's file has it. A
/// load still reading the gone draft ends there: its answer would mark the
/// tab missing on the draft the tab is on by then. A tab that left the gone
/// draft while the requests were out (closed, or moved to the file its draft
/// was saved as) is left as it is, and the new draft holds a copy of its
/// text.
///
/// A step that fails leaves the tab as it was, missing its file with its
/// text, and the status line says why. So does a drawing's text that does
/// not parse, which no save writes: a board opened over it could replace it.
///
/// A draft made before its write failed or got no answer is kept for the
/// tab, so the tab's next ask makes no second draft, which could hold the
/// text twice where the first write landed. That ask reads the draft it
/// made. Where it holds the seed it was made with, or a text the tab sent
/// it, the ask writes the tab's text into it again, naming what it read, so
/// a change another writer makes after the read is met as the write conflict
/// and not replaced. Where it is gone or holds other text, it is let go and
/// a new draft is made. A draft whose making got no answer in time is one
/// the page cannot name: the server may have made it, holding only a new
/// draft's seed, and the next ask makes another. A workspace's window lists
/// its drafts again after either failure, so such a draft shows with the
/// others.
export async function saveGoneDraftAsNewDraft(tabId: string): Promise<boolean> {
  letGoOfDraftsMadeForClosedTabs();
  const tab = liveFileTabById(tabId);
  if (!tab || !holdsGoneDraftText(tab) || savingAsNewDraft.has(tabId)) return false;
  const from = tab.path;
  const content = tab.content;
  const drawing = isExcalidraw(from);
  const unparsed = drawing ? validateJsonBuffer(content) : null;
  if (unparsed !== null) {
    notify(`Save as new draft failed: ${DRAWING_PARSE_FAILURE_PREFIX}${unparsed})`);
    return false;
  }
  savingAsNewDraft.add(tabId);
  let made = takeDraftMadeFor(tabId, from);
  let written: FileWriteResponse;
  try {
    let base: FileResponse | null = null;
    if (made !== null) {
      base = await readDraftMadeFor(made);
      if (base === null) made = null;
    }
    if (made === null) {
      const created = drawing ? await api.createDiagram() : await api.createDraft();
      made = { from, path: created.path, name: created.name, sent: [] };
      // This window knows of the draft from here: a list asked for before
      // the draft existed does not have it, and is not read as saying it is
      // gone once the tab is on it.
      noteDraftBorn(made.path);
    }
    // Noted before the write goes out, which can land with no answer heard.
    if (!made.sent.includes(content)) made.sent.push(content);
    written = base === null
      ? await api.write(made.path, content)
      : await api.write(made.path, content, base.mtime_ns ?? null, base.mtime ?? null,
          base.authority_version ?? null, base.content, base.authority_epoch ?? null);
  } catch (e) {
    // The text is not known to be written, whatever became of the draft. One
    // that was made is kept for the tab's next ask. A workspace's window
    // lists its drafts again, which shows that draft, or one whose making
    // got no answer in time if it is there. A standalone tenant serves no
    // list: its window's tree shows a draft when it next lists the drafts
    // directory.
    const relist = isDraftClientPath(from) ? refreshDrafts : null;
    if (made) {
      draftsMadeForGoneTabs.set(tabId, made);
      void relist?.();
    }
    const why = reportUncertainOutcome("making the new draft", e, relist) ?? (e as Error).message;
    notify(`Save as new draft failed: ${why}`);
    return false;
  } finally {
    savingAsNewDraft.delete(tabId);
  }
  const live = liveFileTabById(tabId);
  if (live && live.fileMissing !== null && live.path === from) {
    if (live.loading) {
      endLoadKeepingText(live, `Reload of ${tabLabel(live)} ended: its text was saved as the new draft ${made.name}.`);
    }
    const pathKind = classifyPath(made.path);
    live.path = made.path;
    live.fileKind = pathKind === "document" || pathKind === "text" ? pathKind : "document";
    if (!isModeValidForPath(live.mode, live.path, live.fileKind)) {
      live.mode = defaultModeForPath(live.path, live.fileKind);
    }
    live.saved = content;
    live.openedEmpty = false;
    live.savedMtime = written.mtime ?? null;
    live.savedMtimeNs = written.mtime_ns ?? null;
    live.authorityVersion = written.authority_version ?? null;
    live.authorityEpoch = written.authority_epoch ?? null;
    live.diskConflicted = written.disk_conflicted ?? false;
    live.error = null;
    live.fileMissing = null;
    live.fsWritable = true;
    live.externalChange = false;
    live.refusedUnwritten = false;
    live.unresolvedLivePush = false;
    endUnsavedMark(live, "classic-save");
    overwritePending.delete(live.id);
    // An answer that names the file's time gives the tab a token.
    if (namesFileTime(written)) live.createOnly = false;
  }
  notify(`Saved as new draft ${made.name}`);
  try {
    // Lazy import to break the eager cyclic dependency with store.svelte
    // (see the import-site comment at the top of this module).
    const { noteDraftCreated } = await import("./store.svelte");
    await noteDraftCreated(made.path);
  } catch (e) {
    console.warn("[chan] listing the new draft failed", e);
  }
  return true;
}

export async function closeTabsInPane(
  paneId: string,
  opts?: CloseTabsOptions,
): Promise<boolean> {
  const p = pane(paneId);
  const side = paneSide(p);
  const closing = [...mutablePaneTabs(p, side)];
  if (!(await confirmCloseTabs(closing, opts))) return false;
  if (!(await runTerminalCloseSinks(closing))) return false;
  dropTabsById(new Set(closing.map((t) => t.id)));
  return true;
}

/// Run pane-close consent without ending sessions or removing tabs. A native
/// window close owns that cleanup only after its separate admission succeeds.
export async function confirmPaneClose(paneId: string, opts?: CloseTabsOptions): Promise<boolean> {
  const p = pane(paneId);
  return confirmCloseTabs([...paneTabs(p, "a"), ...paneTabs(p, "b")], opts);
}

/// "Close pane" button. Closes the tabs the pane held when the button was
/// pressed, wherever they are by the time the prompt resolves, and then:
///   - non-root: collapses the pane if it ended up empty, and the sibling
///     takes the parent split's place. A tab that arrived while the prompt
///     was open keeps the pane on screen.
///   - root pane: there must always be at least one pane on screen, so it
///     stays and shows the empty "no file open" state.
/// A forced close detaches each file tab's live session before the tab goes,
/// so a live board's waiting stroke is dropped as a forced tab close drops it,
/// and a text tab's edit still queued behind a push with it. `linger` keeps
/// the release an unforced close makes.
export async function closePane(
  paneId: string,
  opts?: ClosePaneOptions,
): Promise<boolean> {
  const p = pane(paneId);
  const closing = [...paneTabs(p, "a"), ...paneTabs(p, "b")];
  if (!(await confirmCloseTabs(closing, opts))) return false;
  if (!(await runTerminalCloseSinks(closing))) return false;
  dropTabsById(new Set(closing.map((tab) => tab.id)), opts?.force === true && !opts.linger);
  // Emptiness is read from the node the layout holds now, not from the object
  // captured before the awaits. A tab that arrived while the prompt was open
  // keeps the pane alive, so the collapse is conditional.
  const live = layout.nodes[paneId];
  if (live?.kind === "leaf" && !paneHasAnyTabs(live)) {
    live.side = "a";
    if (paneId !== layout.rootId) {
      collapseEmptyPane(paneId);
    }
  }
  return true;
}

/// Reorder a tab within its pane. `toIndex` is the destination index
/// in the post-removal array (so e.g. moving tab 0 to index 2 in a
/// list of 4 tabs lands the tab as the new index 2). `onSide` is the side
/// reordered, the pane's visible one unless given. A pane only Hybrid Nav's
/// draft has holds no tab of the layout's, so nothing is reordered there.
export function reorderTab(
  paneId: string,
  tabId: string,
  toIndex: number,
  onSide?: PaneSide,
): void {
  const p = paneUnlessDraftOnly(paneId);
  if (!p) return;
  const side = onSide ?? paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const from = tabs.findIndex((t) => t.id === tabId);
  if (from < 0) return;
  const clamped = Math.max(0, Math.min(toIndex, tabs.length - 1));
  if (from === clamped) return;
  // Snapshot the tab before splicing so the proxied entry doesn't get
  // re-wrapped in a way that confuses callers (see moveTab below).
  const src = tabs[from]!;
  // The pane keeps the board and hands it the copy, and a board whose buffer
  // is not its own last serialization seeds again from the copy's buffer, so
  // the copy takes its input first.
  flushTabEdits([src]);
  const moved = cloneTab(src);
  tabs.splice(from, 1);
  tabs.splice(clamped, 0, moved);
  setPaneActiveTabId(p, moved.id, side);
  draftFollowsMove(moved);
}

/// Keys of every member of a union, rather than the keys they share.
type KeysOfUnion<T> = T extends unknown ? keyof T : never;

type TabFieldName = KeysOfUnion<Tab>;

/// Every field any tab kind declares, each marked carry or drop. The mapped
/// type is the point: a field added to any `Tab` type without a line here does
/// not compile, so the decision has to be written down. The clone itself is a
/// spread, so an undecided field would be carried in silence; what this table
/// removes is the silence, not the carry. Cloning runs on every reorder and
/// cross-pane move, and on every tab that is not a file tab at Hybrid Nav's
/// entry and commit, and it also builds the reopen record, so one wrong line
/// here reaches live state and the per-window session blob together.
///
/// Two things it does not decide. It is keyed by field name across the whole
/// union rather than by kind and field, so the first kind to declare a name
/// settles it for every kind that later reuses it, and several names are
/// shared already. A per-kind table would catch that, at the cost of one line
/// per kind that declares a field instead of one per name. And it chooses
/// carry or drop, not depth: how deep a carried container is copied is decided
/// by the per-kind block in `cloneTab`.
const TAB_CLONE_DECISIONS: Record<TabFieldName, "carry" | "drop"> = {
  authorityEpoch: "carry",
  authorityVersion: "carry",
  autoRotate: "carry",
  broadcastEnabled: "carry",
  broadcastTargetIds: "carry",
  caret: "carry",
  carouselSlide: "carry",
  cliCommandPending: "carry",
  cliReloadNotice: "carry",
  codeBlocksCollapsed: "carry",
  content: "carry",
  controlledTerminal: "carry",
  createOnly: "carry",
  createdAt: "carry",
  cwd: "carry",
  depth: "carry",
  disabledSlots: "carry",
  diskConflicted: "carry",
  diskConflictMtimeNs: "carry",
  diskConflictSide: "carry",
  doc: "carry",
  error: "carry",
  expanded: "carry",
  extensionId: "carry",
  externalChange: "carry",
  fileKind: "carry",
  fileMissing: "carry",
  lastLivePushText: "carry",
  pushesLeftBehind: "carry",
  filters: "carry",
  fsWritable: "carry",
  group: "carry",
  highlightTrailingWhitespace: "carry",
  id: "carry",
  inspectorOpen: "carry",
  inspectorWidth: "carry",
  indexingSelectedId: "carry",
  indexingExpanded: "carry",
  keyboardProtocol: "carry",
  keyboardProtocolGeneration: "carry",
  kind: "carry",
  loading: "carry",
  mode: "carry",
  openedEmpty: "carry",
  outlineOpen: "carry",
  outlineWidth: "carry",
  path: "carry",
  pendingGlobalName: "carry",
  pendingPrompt: "carry",
  pendingSelectId: "carry",
  profile: "carry",
  queueDepth: "carry",
  programStatus: "carry",
  terminalProgram: "carry",
  tmuxConsent: "carry",
  tmuxPane: "carry",
  tmuxHostGrid: "carry",
  secretMasking: "carry",
  secretMaskingFailed: "carry",
  readMode: "carry",
  refusedUnwritten: "carry",
  unresolvedLivePush: "carry",
  unresolvedLiveSave: "carry",
  richPromptCaret: "carry",
  richPromptDraftPath: "carry",
  richPromptHeight: "carry",
  saveError: "carry",
  saved: "carry",
  savedMtime: "carry",
  savedMtimeNs: "carry",
  scroll: "carry",
  seedInput: "carry",
  selected: "carry",
  selectedNodeId: "carry",
  selectedNodeLabel: "carry",
  selectedPaths: "carry",
  directory: "carry",
  browserSort: "carry",
  browserDescending: "carry",
  showWorkspace: "carry",
  slidePreview: "carry",
  spawnCommand: "carry",
  spawnEnv: "carry",
  styleToolbarOpen: "carry",
  submitAgent: "carry",
  syntaxHighlight: "carry",
  teamWorkPending: "carry",
  terminalActivity: "carry",
  terminalActivityPulsing: "carry",
  terminalEnvNamePromptDismissed: "carry",
  terminalEnvPromptDismissedFor: "carry",
  terminalEnvTabGroup: "carry",
  terminalEnvTabName: "carry",
  terminalMetadataDraft: "carry",
  terminalMetadataError: "carry",
  terminalMetadataPending: "carry",
  terminalSessionId: "carry",
  title: "carry",
  // Dropped on purpose, each for its own reason. A clone is also the reopen
  // record, and `tabForReopen` clears neither of these, so carrying the
  // find state would restore a bar holding a match
  // list scanned against a document that has moved on; the next
  // `app.find.open` rebuilds it. The caret command is a one-shot the
  // mounting editor latches and consumes. A running load re-resolves its tab
  // from the layout on every chunk and writes the progress itself, and aborts
  // when that lookup misses, so a carried number is either about to be
  // overwritten or frozen for good.
  find: "drop",
  caretCommand: "drop",
  loadProgress: "drop",
};

const TAB_CLONE_DROPPED_FIELDS: readonly TabFieldName[] = (
  Object.entries(TAB_CLONE_DECISIONS) as [TabFieldName, "carry" | "drop"][]
)
  .filter(([, decision]) => decision === "drop")
  .map(([field]) => field);

/// Plain-data copy of a tab. The deep proxy that wraps `Tab` array elements
/// doesn't survive splice + insert cleanly across panes, so the clone is a
/// fresh object.
///
/// Everything is carried except the fields marked `drop` above. The containers
/// a tab holds directly are copied, so a clone held elsewhere (the reopen
/// record, a Hybrid Nav draft) does not share them with the live tab. The copy
/// stops there: a container nested inside one of those, such as the team
/// config's `realEstate.slots` and `realEstate.grid`, is still shared. That is
/// safe only because the team dialog replaces `realEstate` wholesale on every
/// edit instead of mutating it in place.
///
/// `keyboardProtocol` is the deliberate exception. The terminal's key handlers
/// capture that object at mount and the running program's negotiation is
/// written into it, while every reader takes `tab.keyboardProtocol` from the
/// tab the layout holds. A by-value copy puts the writer and the readers on
/// different objects.
function cloneTab(src: Tab): Tab {
  const clone = { ...src };
  for (const field of TAB_CLONE_DROPPED_FIELDS) {
    delete (clone as Record<string, unknown>)[field];
  }
  if (clone.kind === "terminal") {
    clone.broadcastTargetIds = [...clone.broadcastTargetIds];
    if (clone.programStatus) {
      clone.programStatus = { ...clone.programStatus, records: clone.programStatus.records.map((record) => ({ ...record })) };
    }
    if (clone.terminalProgram) clone.terminalProgram = { ...clone.terminalProgram };
    if (clone.tmuxHostGrid) clone.tmuxHostGrid = { ...clone.tmuxHostGrid };
    if (clone.tmuxConsent) {
      clone.tmuxConsent = {
        ...clone.tmuxConsent,
        ...(clone.tmuxConsent.question ? { question: { ...clone.tmuxConsent.question } } : {}),
      };
    }
    if (clone.tmuxPane) clone.tmuxPane = { ...clone.tmuxPane };
    if (clone.terminalMetadataDraft) {
      clone.terminalMetadataDraft = { ...clone.terminalMetadataDraft };
    }
    if (clone.terminalMetadataPending) {
      clone.terminalMetadataPending = { ...clone.terminalMetadataPending };
    }
    if (clone.spawnEnv) clone.spawnEnv = { ...clone.spawnEnv };
    if (clone.pendingPrompt) clone.pendingPrompt = { ...clone.pendingPrompt };
    if (clone.richPromptCaret) {
      clone.richPromptCaret = { ...clone.richPromptCaret };
    }
    if (clone.teamWorkPending) {
      clone.teamWorkPending = {
        ...clone.teamWorkPending,
        members: clone.teamWorkPending.members.map((m) => ({ ...m })),
        realEstate: { ...clone.teamWorkPending.realEstate },
      };
    }
    return clone;
  }
  if (clone.kind === "graph") {
    clone.expanded = { ...clone.expanded };
    clone.filters = { ...clone.filters };
    return clone;
  }
  if (clone.kind === "browser") {
    if (clone.selectedPaths) clone.selectedPaths = [...clone.selectedPaths];
    if (clone.expanded) clone.expanded = [...clone.expanded];
    return clone;
  }
  if (clone.kind === "dashboard") {
    if (clone.disabledSlots) clone.disabledSlots = [...clone.disabledSlots];
    if (clone.indexingExpanded) clone.indexingExpanded = [...clone.indexingExpanded];
    return clone;
  }
  if (clone.kind === "extension") return clone;
  if (clone.fileMissing) clone.fileMissing = { ...clone.fileMissing };
  if (clone.slidePreview) clone.slidePreview = { ...clone.slidePreview };
  if (clone.caret) clone.caret = { ...clone.caret };
  if (clone.doc) clone.doc = { ...clone.doc };
  if (clone.pushesLeftBehind) clone.pushesLeftBehind = clone.pushesLeftBehind.map((p) => ({ ...p }));
  return clone;
}

function cloneNode(src: Node, place: (tab: Tab) => Tab): Node {
  if (src.kind === "split") {
    return {
      kind: "split",
      id: src.id,
      direction: src.direction,
      a: src.a,
      b: src.b,
      ratio: src.ratio,
    };
  }
  return {
    kind: "leaf",
    id: src.id,
    tabs: src.tabs.map((tab) => place(tab)),
    activeTabId: src.activeTabId,
    ...(src.bTabs ? { bTabs: src.bTabs.map((tab) => place(tab)) } : {}),
    ...(src.bActiveTabId !== undefined ? { bActiveTabId: src.bActiveTabId } : {}),
    ...(src.side ? { side: src.side } : {}),
    ...(src.theme ? { theme: src.theme } : {}),
  };
}

/// A copy of a layout's panes and splits, each tab placed by `place`.
function cloneLayoutState(src: LayoutState, place: (tab: Tab) => Tab): LayoutState {
  const nodes: Record<string, Node> = {};
  for (const [id, node] of Object.entries(src.nodes)) {
    nodes[id] = cloneNode(node, place);
  }
  return {
    rootId: src.rootId,
    nodes,
    activePaneId: src.activePaneId,
    focusColor: src.focusColor,
  } as LayoutState;
}

function flushLayoutEdits(src: LayoutState): void {
  for (const node of Object.values(src.nodes)) {
    if (node.kind === "leaf") flushTabEdits(allPaneTabs(node));
  }
}

export function enterPaneMode(): void {
  if (paneMode.active) return;
  flushLayoutEdits(layout);
  paneMode.draft = cloneLayoutState(layout, draftTab);
  paneModeEntryTabs = layoutTabIds();
  paneMode.active = true;
  paneMode.spawnIntent = null;
  paneMode.stale = false;
  paneMode.entryLayout = serializeLayout({ terminalSessions: true });
  paneMode.pendingRemoteLayout = null;
  paneMode.stagedDraftEditors = [];
  paneMode.tmux = tmuxPaneTabs().length > 0 ? { splits: [], resized: [] } : null;
  notifyPaneModeSettled();
}

// Hybrid Nav's draft places tabs. It copies none of a file tab.
//
// A file tab is one object whichever tree shows it. The layout holds it, the
// draft's panes hold that same object, and the commit puts it where the draft
// placed it. Everything that writes a tab's text or the base that text
// descends from (an editor, a document session, a load's install, a
// resolution's answer, a save's answer, a rename) resolves the tab through
// the layout and writes that object, and the editor the mode keeps mounted
// was handed it too. So the text and its base are in one place for the whole
// mode, no writer chooses between two copies, and nothing is carried from
// one to the other when the mode ends: Escape drops the draft's placement
// and Enter applies it, and the tab is as its writers left it either way.
//
// Three things keep it so. The draft is built with the layout's own file
// tabs (`draftTab`). A move in the layout, which puts a copy in the tab's
// new place, hands the draft that copy in the place of the object it held
// (`draftFollowsMove`), and a move inside the draft moves the object. And the
// commit resolves each file tab by id to the object the layout holds
// (`committedTab`), so even a draft left with an object of its own could not
// put it in the layout. A tab of any other kind is the draft's own copy, as
// a terminal's staged name must be until the commit.

/// What the draft holds for a tab of the layout: the tab itself where it is
/// a file tab, a copy otherwise.
function draftTab(tab: Tab): Tab {
  return tab.kind === "file" ? tab : cloneTab(tab);
}

/// What the committed layout holds for a tab the draft placed: the object
/// the layout holds for a file tab, whatever the draft holds for it, and a
/// copy of the draft's otherwise.
function committedTab(tab: Tab): Tab {
  return tab.kind === "file" ? liveFileTabById(tab.id) ?? tab : cloneTab(tab);
}

/// A move within the layout put a copy of `moved` in the tab's new place. A
/// draft that is up holds the layout's file tabs, so it takes the object the
/// layout holds now where it held the one the move replaced. That object is
/// read back from the layout: a tree's state wraps what is put in it, and a
/// copy handed to both trees would be wrapped apart, one text read two ways.
function draftFollowsMove(moved: Tab): void {
  const draft = paneMode.active ? paneMode.draft : null;
  if (moved.kind !== "file" || !draft) return;
  const held = liveFileTabById(moved.id);
  if (!held) return;
  for (const node of Object.values(draft.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const tabs of [node.tabs, node.bTabs]) {
      const at = tabs?.findIndex((t) => t.kind === "file" && t.id === moved.id) ?? -1;
      if (tabs && at >= 0 && tabs[at] !== held) tabs[at] = held;
    }
  }
}

/// A close took file tab `tabId` out of the layout. A draft that is up holds
/// the layout's file tabs, so it lets go of this one too: its pane stops
/// drawing the tab and the tab's editor is unmounted, as a close outside the
/// mode unmounts it. Left in the draft, the tab would keep an editor mounted
/// over text the person closed, and a swap would mount that editor anew.
function draftLetsGoOfClosedFileTab(tabId: string): void {
  const draft = paneMode.active ? paneMode.draft : null;
  if (!draft) return;
  for (const node of Object.values(draft.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (found?.tab.kind !== "file") continue;
    found.tabs.splice(found.index, 1);
    if (paneActiveTabId(node, found.side) === tabId) {
      setPaneActiveTabId(node, found.tabs[Math.max(0, found.index - 1)]?.id ?? null, found.side);
    }
  }
}

/// The ids of the tabs the layout held when the mode was entered, of every
/// kind. The draft places exactly these and what it stages, so a layout that
/// has since gained or lost one (a close, a terminal that ended, a move to
/// another window, a tab opened from outside the mode) is not the layout the
/// draft arranged: the commit would put back a tab that was closed, a
/// terminal with its session gone, or drop one that was opened, so the
/// draft is stale and only Escape ends the mode. A tab the draft staged is
/// in no pane of the layout before the commit, so it is never counted here.
let paneModeEntryTabs = new Set<string>();

function layoutTabIds(): Set<string> {
  const ids = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) ids.add(t.id);
  }
  return ids;
}

function layoutTabsMoved(): boolean {
  const now = layoutTabIds();
  if (now.size !== paneModeEntryTabs.size) return true;
  for (const id of now) if (!paneModeEntryTabs.has(id)) return true;
  return false;
}

/// Seal the draft. In a tmux window the live tree stays tmux's: the caller
/// sends what the draft staged (`paneMode.tmux`, read before this call) and
/// tmux's next layout shows it, so only the focus moves, to the draft's pane
/// when tmux still shows it. A draft whose layout gained or lost a tab
/// during the mode is stale and is not sealed.
///
/// A draft that is not sealed stays up, stale, until Escape, so the mode
/// still being up after this call says the commit was refused. What a caller
/// does after a commit (create the files of staged editors, save the
/// session, toggle a dock) it does only where the mode has ended.
export function commitPaneMode(): void {
  if (!paneMode.active || !paneMode.draft || paneMode.stale) return;
  if (paneMode.tmux) {
    if (layout.nodes[paneMode.draft.activePaneId]?.kind === "leaf") {
      layout.activePaneId = paneMode.draft.activePaneId;
    }
  } else {
    if (layoutTabsMoved()) {
      markPaneModeStale();
      return;
    }
    // Apply any staged spawn intent into the draft before sealing so the
    // new tab lands as part of the same transaction. Callers that prime
    // side effects for a staged spawn (e.g. `revealAndSelect` for a
    // browser intent) should peek `paneMode.spawnIntent` before calling.
    if (paneMode.spawnIntent) {
      const { kind, ctx } = paneMode.spawnIntent;
      if (kind === "terminal") paneModeOpenTerminal(ctx);
      else if (kind === "browser") paneModeOpenBrowser(ctx);
      else if (kind === "graph") paneModeOpenGraph(ctx);
      else if (kind === "dashboard") paneModeOpenDashboard();
    }
    flushLayoutEdits(paneMode.draft);
    const next = cloneLayoutState(paneMode.draft, committedTab);
    layout.rootId = next.rootId;
    layout.nodes = next.nodes;
    layout.activePaneId = next.activePaneId;
  }
  paneMode.active = false;
  paneMode.draft = null;
  paneMode.spawnIntent = null;
  paneMode.stale = false;
  paneMode.entryLayout = null;
  paneMode.pendingRemoteLayout = null;
  paneMode.stagedDraftEditors = [];
  paneMode.tmux = null;
  notifyPaneModeSettled();
}

/// Drop the draft and keep the layout.
export function cancelPaneMode(): void {
  killStagedTerminalSessions();
  const pendingRemoteLayout = paneMode.pendingRemoteLayout;
  paneMode.active = false;
  paneMode.draft = null;
  paneMode.spawnIntent = null;
  paneMode.stale = false;
  paneMode.entryLayout = null;
  paneMode.pendingRemoteLayout = null;
  paneMode.stagedDraftEditors = [];
  paneMode.tmux = null;
  notifyPaneModeSettled(pendingRemoteLayout);
}

/// Kill the PTYs of terminals that exist ONLY in the draft. Staged
/// panes RENDER, so a staged terminal's component mounts for real and
/// spawns a shell (in terminal-only windows every staged split gets
/// one automatically); just dropping the draft on Esc orphaned that
/// shell in the registry until idle-prune. Run each staged terminal's
/// registered close sink -- the same explicit-close path `closeTab`
/// uses (kills the session, discards the Rich Prompt draft) -- BEFORE
/// the draft stops rendering, while the components and their sinks are
/// still mounted. Committed tabs share ids with the live layout and
/// are never staged, so moves/clones are naturally excluded.
function killStagedTerminalSessions(): void {
  const draft = paneMode.draft;
  if (!paneMode.active || !draft) return;
  const staged = paneModeStagedTabIds();
  if (staged.size === 0) return;
  for (const node of Object.values(draft.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "terminal" && staged.has(t.id)) {
        void runTerminalCloseSink(t);
      }
    }
  }
}

export function clearPaneModeSpawnIntent(): void {
  if (paneMode.stale) return;
  paneMode.spawnIntent = null;
}

type Direction = "left" | "right" | "up" | "down";

function draftLayout(): LayoutState | null {
  return paneMode.active && !paneMode.stale ? paneMode.draft : null;
}

/// The draft for an edit only chan's own panes take: a staged tab or a tile
/// swap. None in a tmux window, whose panes show tmux's panes alone and are
/// placed by tmux.
function ownDraftLayout(): LayoutState | null {
  return paneMode.tmux ? null : draftLayout();
}

function parentOf(state: LayoutState, childId: string): SplitNode | null {
  for (const node of Object.values(state.nodes)) {
    if (node.kind === "split" && (node.a === childId || node.b === childId)) {
      return node;
    }
  }
  return null;
}

function containsLeaf(state: LayoutState, nodeId: string, leafId: string): boolean {
  const node = state.nodes[nodeId];
  if (!node) return false;
  if (node.kind === "leaf") return node.id === leafId;
  return containsLeaf(state, node.a, leafId) || containsLeaf(state, node.b, leafId);
}

function extremeLeaf(state: LayoutState, nodeId: string, direction: Direction): string | null {
  const node = state.nodes[nodeId];
  if (!node) return null;
  if (node.kind === "leaf") return node.id;
  if (direction === "left") return extremeLeaf(state, node.b, direction);
  if (direction === "right") return extremeLeaf(state, node.a, direction);
  if (direction === "up") return extremeLeaf(state, node.b, direction);
  return extremeLeaf(state, node.a, direction);
}

function neighbourLeaf(state: LayoutState, leafId: string, direction: Direction): string | null {
  const wantAxis: SplitNode["direction"] =
    direction === "left" || direction === "right" ? "row" : "column";
  let current = leafId;
  let parent = parentOf(state, current);
  while (parent) {
    const inA = containsLeaf(state, parent.a, leafId);
    if (parent.direction === wantAxis) {
      if ((direction === "left" || direction === "up") && !inA) {
        return extremeLeaf(state, parent.a, direction);
      }
      if ((direction === "right" || direction === "down") && inA) {
        return extremeLeaf(state, parent.b, direction);
      }
    }
    current = parent.id;
    parent = parentOf(state, current);
  }
  return null;
}

export function paneModeMoveFocus(direction: Direction): void {
  const draft = draftLayout();
  if (!draft) return;
  const next = neighbourLeaf(draft, draft.activePaneId, direction);
  if (next) draft.activePaneId = next;
}

export function paneModeSwap(direction: Direction): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const nextId = neighbourLeaf(draft, draft.activePaneId, direction);
  if (!nextId) return;
  paneModeSwapWith(draft.activePaneId, nextId);
}

/// Swap two arbitrary panes' contents by id. The directional
/// `paneModeSwap` reduces to this once the neighbour resolves. Focus
/// follows the content that held it.
export function paneModeSwapWith(sourceId: string, targetId: string): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  swapPaneContentsIn(draft, sourceId, targetId);
}

function swapPaneContentsIn(
  state: LayoutState,
  sourcePaneId: string,
  otherPaneId: string,
): boolean {
  if (sourcePaneId === otherPaneId) return false;
  const a = state.nodes[sourcePaneId];
  const b = state.nodes[otherPaneId];
  if (!a || a.kind !== "leaf" || !b || b.kind !== "leaf") return false;
  const aTabs = a.tabs;
  const aActive = a.activeTabId;
  const aBTabs = a.bTabs;
  const aBActive = a.bActiveTabId;
  const aSide = a.side;
  const aTheme = a.theme;
  a.tabs = b.tabs;
  a.activeTabId = b.activeTabId;
  a.bTabs = b.bTabs;
  a.bActiveTabId = b.bActiveTabId;
  a.side = b.side;
  a.theme = b.theme;
  b.tabs = aTabs;
  b.activeTabId = aActive;
  b.bTabs = aBTabs;
  b.bActiveTabId = aBActive;
  b.side = aSide;
  b.theme = aTheme;
  if (state.activePaneId === a.id) state.activePaneId = b.id;
  else if (state.activePaneId === b.id) state.activePaneId = a.id;
  // Both panes had their content swapped, so both should
  // wobble so the user's eye tracks where their content
  // landed and which slot now holds whatever was displaced.
  requestPaneWobble(a.id);
  requestPaneWobble(b.id);
  return true;
}

/// The split whose divider a step moves for the pane `leafId` along `axis`:
/// the nearest one that holds the pane and is laid out on that axis. `state`
/// is the live layout or Hybrid Nav's draft.
export function dividerSplit(
  state: LayoutState,
  leafId: string,
  axis: SplitNode["direction"],
): SplitNode | null {
  let current = leafId;
  let parent = parentOf(state, current);
  while (parent) {
    if (parent.direction === axis) return parent;
    current = parent.id;
    parent = parentOf(state, current);
  }
  return null;
}

/// The share of a split one step moves its divider by.
const DIVIDER_STEP = 0.02;
/// The share a pane keeps at either end of its split, so its divider stays
/// within reach of a pointer.
const DIVIDER_MARGIN = 0.05;

/// Move `split`'s divider to `ratio`, the share of the split its left or top
/// child takes, held within the share a pane keeps. A drag, a Hybrid Nav
/// resize key and a divider command all move a divider through here, so they
/// stop at one bound. `tmuxOwned` lifts the bound for a split of a tmux
/// window: tmux holds a pane to its own minimum, and its next layout shows
/// where the divider landed.
export function moveDivider(split: SplitNode, ratio: number, tmuxOwned = false): void {
  const margin = tmuxOwned ? 0 : DIVIDER_MARGIN;
  split.ratio = Math.max(margin, Math.min(1 - margin, ratio));
}

/// Move `split`'s divider one step: toward the right or the bottom when
/// `forward`, toward the left or the top otherwise, whichever side of the
/// split the focused pane sits on.
export function stepDivider(split: SplitNode, forward: boolean, tmuxOwned = false): void {
  moveDivider(split, split.ratio + (forward ? DIVIDER_STEP : -DIVIDER_STEP), tmuxOwned);
}

/// Hybrid Nav resize: one step of the focused pane's divider along `axis`,
/// staged in the mode's draft. A bracket moves the divider the way it points.
export function paneModeResize(axis: SplitNode["direction"], positive: boolean): void {
  const draft = draftLayout();
  if (!draft) return;
  const split = dividerSplit(draft, draft.activePaneId, axis);
  if (!split || !noteTmuxResize(split)) return;
  stepDivider(split, positive, paneMode.tmux !== null);
}

export function paneModeEqualize(): void {
  const draft = draftLayout();
  if (!draft) return;
  const split = parentOf(draft, draft.activePaneId);
  if (split && !noteTmuxResize(split)) return;
  equalizePaneIn(draft, draft.activePaneId);
}

/// Whether the draft may move `split`'s divider. tmux shows only the splits
/// the live tree has, so in a tmux window a split staged in the same
/// transaction keeps the half tmux gives its new pane.
export function paneModeMayResize(split: SplitNode): boolean {
  return !paneMode.tmux || layout.nodes[split.id]?.kind === "split";
}

/// Whether the draft may move `split`'s divider, noting the move for a tmux
/// window's commit.
export function noteTmuxResize(split: SplitNode): boolean {
  if (!paneModeMayResize(split)) return false;
  const tmux = paneMode.tmux;
  if (tmux && !tmux.resized.includes(split.id)) tmux.resized.push(split.id);
  return true;
}

function equalizePaneIn(state: LayoutState, paneId: string): boolean {
  const node = state.nodes[paneId];
  if (!node || node.kind !== "leaf") return false;
  const split = parentOf(state, paneId);
  if (split) split.ratio = 0.5;
  return true;
}

/// Insert `newPane` next to `originalId` inside a layout state. Same
/// shape as the live-layout `insertSiblingPane` helper, but operates
/// on any LayoutState so it works for the Hybrid Nav draft.
function insertSiblingPaneIn(
  state: LayoutState,
  originalId: string,
  newPane: LeafNode,
  direction: SplitNode["direction"],
  placement: "before" | "after",
): void {
  const original = state.nodes[originalId];
  if (!original || original.kind !== "leaf") return;
  const entries = Object.values(state.nodes);
  const parent = entries.find(
    (n): n is SplitNode =>
      n.kind === "split" && (n.a === original.id || n.b === original.id),
  );
  const split: SplitNode = {
    kind: "split",
    id: id("split"),
    direction,
    a: placement === "before" ? newPane.id : original.id,
    b: placement === "before" ? original.id : newPane.id,
    ratio: 0.5,
  };
  state.nodes[newPane.id] = newPane;
  state.nodes[split.id] = split;
  if (parent) {
    if (parent.a === original.id) parent.a = split.id;
    else parent.b = split.id;
  } else {
    state.rootId = split.id;
  }
}

/// Hybrid Nav `/` and `?` keybinds. Splits the focused pane in the
/// draft tree only; Enter seals the split and any tabs spawned during
/// the mode, Esc rolls everything back. Structural actions are
/// constrained to right + down. In a tmux window the split is staged for
/// tmux, so only a pane tmux shows can be split: a pane staged in the same
/// transaction has no tmux pane yet.
export function paneModeSplit(direction: "row" | "column"): void {
  const draft = draftLayout();
  if (!draft) return;
  const original = draft.nodes[draft.activePaneId];
  if (!original || original.kind !== "leaf") return;
  if (paneMode.tmux) {
    const tab = activeTabInPane(original);
    if (tab?.kind !== "terminal" || !tab.tmuxPane || !tab.terminalSessionId) return;
    paneMode.tmux.splits.push({
      sessionId: tab.terminalSessionId,
      pane: tab.tmuxPane.pane,
      horizontal: direction === "row",
    });
  }
  const newPane: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [],
    activeTabId: null,
  };
  insertSiblingPaneIn(draft, original.id, newPane, direction, "after");
  draft.activePaneId = newPane.id;
  // A window with no workspace never sits on an empty pane: there is no
  // welcome surface to fill it, so a split lands a terminal. In a tmux
  // window the empty pane stands for the one tmux adds on the commit.
  if (!windowCaps.workspace) paneModeOpenTerminal();
}

/// Context for a Hybrid Nav spawn key. The in-mode spawn handlers
/// resolve the focused tab into this shape before calling the spawn
/// helpers, so a new terminal lands on the source file's parent
/// directory and a new Graph tab can scope to (and pre-select) the
/// source node.
///
/// `dir` is the directory the spawn anchors to (terminal cwd, new-file
/// parent, graph dir-scope, file-browser fallback). `""` means root.
///
/// `file` is the file the source tab points at, when applicable.
/// File-Browser and Graph spawns prefer it for "select this exact node";
/// terminal / new-file always fall back to `dir`.
export type SpawnContext = {
  dir: string;
  file?: string;
};

/// Hybrid Nav `t`. Spawn a new terminal tab inside the draft's focused
/// pane. The draft renders, so the staged tab mounts and starts its shell at
/// once; an Esc rollback kills it (`killStagedTerminalSessions`).
export function paneModeOpenTerminal(ctx?: SpawnContext): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const cwd = ctx?.dir?.trim();
  const tab: TerminalTab = {
    kind: "terminal",
    id: id("term"),
    title: nextTerminalTitle(draft),
    createdAt: Date.now(),
    broadcastEnabled: false,
    broadcastTargetIds: [],
    terminalSessionId: undefined,
    controlledTerminal: undefined,
    cwd: cwd || undefined,
    seedInput: undefined,
  };
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
  // Number from the per-tenant counter (see applyGlobalTerminalName). A
  // pane-mode spawn never carries an explicit title, so every split-spawn is
  // server-numbered; the name resolves in `connect()` before the WS opens.
  tab.pendingGlobalName = true;
}

/// Hybrid Nav `o`. Spawn a fresh File Browser tab inside the draft's
/// focused pane. Every press is a new tab so the user can pile up
/// multiple browser views. When `ctx` carries a file or dir, the
/// inspector opens so the auto-selected node lands with its info pane
/// already visible.
export function paneModeOpenBrowser(ctx?: SpawnContext): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const hasCtx = !!(ctx?.file || ctx?.dir);
  const tab: BrowserTab = {
    kind: "browser",
    id: id("browser"),
    title: "Files",
    inspectorOpen: hasCtx ? true : defaultBrowserInspectorOpen(),
  };
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
}

/// Hybrid Nav `g` / `m`. Spawn a fresh Graph tab inside the draft's focused
/// pane. Same no-dedup semantic as `paneModeOpenBrowser`. When `ctx`
/// carries a file or dir, scope the new tab to that node and pre-select
/// it; GraphPanel pops the inspector on `pendingSelectId`.
export function paneModeOpenGraph(ctx?: SpawnContext): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  // The graph, on the context's node: a file selected, a directory
  // selected and opened, or the workspace's own node.
  const tab: GraphTab = {
    kind: "graph",
    id: id("graph"),
    title: GRAPH_TAB_TITLE,
    depth: 1,
    expanded: ctx?.file ? { "": true } : openedForPath(ctx?.dir ?? ""),
    filters: { ...DEFAULT_GRAPH_FILTERS },
    inspectorOpen: false,
    pendingSelectId: ctx?.file ?? ctx?.dir ?? "",
  };
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
}

/// A new Dashboard tab, for the live layout and for Hybrid Nav's draft. It
/// opens on the slide `opts` names when this window has that slide, and on
/// Metrics otherwise.
function newDashboardTab(opts?: OpenDashboardOptions): DashboardTab {
  const tab: DashboardTab = {
    kind: "dashboard",
    id: id("dashboard"),
    title: "Dashboard",
  };
  tab.carouselSlide = opts?.slide !== undefined && dashboardSlotAvailable(opts.slide)
    ? opts.slide : DASHBOARD_METRICS_SLIDE;
  if (opts?.autoRotate !== undefined) tab.autoRotate = opts.autoRotate;
  return tab;
}

export function paneModeOpenDashboard(opts?: OpenDashboardOptions): void {
  const draft = ownDraftLayout();
  if (!draft) return;
  const p = draft.nodes[draft.activePaneId];
  if (!p || p.kind !== "leaf") return;
  const side = paneSide(p);
  const tabs = mutablePaneTabs(p, side);
  const tab = newDashboardTab(opts);
  tabs.push(tab);
  setPaneActiveTabId(p, tab.id, side);
  p.side = side;
}

/// Carousel slide id of the Search / Indexing graph. Matches the
/// indexing poll's `slideIndex` gate in EmptyPaneCarousel and the slot's
/// place in `DASHBOARD_SLOT_LABELS` (0 Workspace, 1 Search, 2 About,
/// 3 Metrics).
export const DASHBOARD_SEARCH_SLIDE = 1;

/// Optional overrides applied to a freshly-spawned Dashboard tab: pre-select
/// a carousel slide and/or start with auto-rotation off. Shared by the
/// `cs dashboard` server command and the indexing-pill shortcut.
export interface OpenDashboardOptions {
  focus?: boolean;
  slide?: number;
  autoRotate?: boolean;
  side?: PaneSide;
}

/// Whether the pane shows a tmux pane, and so draws no tab strip: the pane
/// is tmux's and its one tab is tmux's pane. So is every pane while Hybrid
/// Nav stages a tmux window's layout.
export function paneShowsTmux(node: Node | undefined): boolean {
  if (paneMode.tmux !== null) return true;
  if (!node || node.kind !== "leaf") return false;
  return allPaneTabs(node).some((tab) => tab.kind === "terminal" && Boolean(tab.tmuxPane));
}

/// Spawn a Dashboard tab inside the named pane (live layout). Mirrors
/// the shape of `openTerminalInPane` + `openBrowserInActivePane`:
/// append and flip active. False, with nothing opened, when the pane id
/// doesn't resolve to a leaf or the pane shows a tmux pane: with no strip
/// there, the Dashboard would hide tmux's pane with no way back but the
/// tab shortcuts, and tmux has no window to hold anything but a terminal.
export function openDashboardInPane(
  paneId: string,
  opts?: OpenDashboardOptions,
): boolean {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf" || paneShowsTmux(node)) return false;
  const side = opts?.side ?? paneSide(node);
  const tabs = mutablePaneTabs(node, side);
  const tab = newDashboardTab(opts);
  tabs.push(tab);
  placeCreatedTab(node, side, tab.id, opts?.focus);
  return true;
}

export function openDashboardInActivePane(opts?: OpenDashboardOptions): boolean {
  return openDashboardInPane(layout.activePaneId, opts);
}

/// Open a local extension inside the named pane. The caller passes only stable
/// public metadata; ExtensionTab.svelte resolves the tokened URL from the live
/// in-memory catalog, so it tracks a catalog refresh.
export function openExtensionInPane(
  paneId: string,
  extensionId: string,
  title: string,
  side?: PaneSide,
): ExtensionTab | null {
  if (!/^[a-z0-9][a-z0-9_-]{0,63}$/.test(extensionId)) return null;
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  const targetSide = side ?? paneSide(node);
  const tab: ExtensionTab = {
    kind: "extension",
    id: id("extension"),
    title: title.trim() || extensionId,
    extensionId,
  };
  mutablePaneTabs(node, targetSide).push(tab);
  setPaneActiveTabId(node, tab.id, targetSide);
  node.side = targetSide;
  layout.activePaneId = node.id;
  return tab;
}

export function openExtensionInActivePane(
  extensionId: string,
  title: string,
): ExtensionTab | null {
  return openExtensionInPane(layout.activePaneId, extensionId, title);
}

/// Focus the existing singleton extension tab wherever it lives in this
/// window, or create it in the active pane. The extension catalog decides
/// singleton policy; persisted tabs remain credential-free either way.
export function openOrFocusExtension(
  extensionId: string,
  title: string,
  singleton: boolean,
): ExtensionTab | null {
  if (singleton) {
    for (const node of Object.values(layout.nodes)) {
      if (node.kind !== "leaf") continue;
      for (const side of ["a", "b"] as const) {
        const existing = paneTabs(node, side).find(
          (tab): tab is ExtensionTab =>
            tab.kind === "extension" && tab.extensionId === extensionId,
        );
        if (!existing) continue;
        setPaneActiveTabId(node, existing.id, side);
        node.side = side;
        layout.activePaneId = node.id;
        return existing;
      }
    }
  }
  return openExtensionInActivePane(extensionId, title);
}

/// Open a Dashboard tab focused on the Indexing (Search) slide with
/// auto-rotation paused. Target of clicking the indexing status pill: a user
/// watching the index build lands straight on the live graph, and it stays
/// there instead of rotating away.
export function openIndexingDashboard(): void {
  openDashboardInActivePane({
    slide: DASHBOARD_SEARCH_SLIDE,
    autoRotate: false,
  });
}

/// Stage a "new draft editor" intent onto the currently-focused pane.
/// Materialization is async (needs `api.createDraft()` to mint the
/// file), so the intent queues to commit-time. Multiple presses queue
/// multiple staged drafts, each targeting the pane focused at press
/// time.
export function paneModeStageDraftEditor(kind: PaneModeDraftEditorKind = "draft"): void {
  if (!paneMode.active || !paneMode.draft || paneMode.stale || paneMode.tmux) return;
  const paneId = paneMode.draft.activePaneId;
  const node = leafPaneFrom(paneMode.draft, paneId);
  paneMode.stagedDraftEditors.push({
    id: id("staged-editor"),
    paneId,
    side: node ? paneSide(node) : "a",
    kind,
  });
}

export function paneModeStageDiagramEditor(): void {
  paneModeStageDraftEditor("diagram");
}

export function paneModeStagedDraftEditorsFor(
  paneId: string,
  side: PaneSide,
): PaneModeStagedDraftEditor[] {
  if (!paneMode.active) return [];
  return paneMode.stagedDraftEditors.filter(
    (intent) => intent.paneId === paneId && intent.side === side,
  );
}

export function paneModeRemoveStagedDraftEditor(id: string): void {
  if (!paneMode.active || paneMode.stale) return;
  const index = paneMode.stagedDraftEditors.findIndex((intent) => intent.id === id);
  if (index >= 0) paneMode.stagedDraftEditors.splice(index, 1);
}

/// Return the set of tab ids that exist in the draft but not in the
/// live layout. Consumers (Pane.svelte's tab strip) render these as
/// dimmed "ghost rows" while pane mode is open. Derived fresh each
/// call; cheaper than a parallel index given the small tab count.
export function paneModeStagedTabIds(): Set<string> {
  if (!paneMode.active || !paneMode.draft) return new Set();
  const live = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind === "leaf") {
      for (const t of allPaneTabs(node)) live.add(t.id);
    }
  }
  const staged = new Set<string>();
  for (const node of Object.values(paneMode.draft.nodes)) {
    if (node.kind === "leaf") {
      for (const t of allPaneTabs(node)) {
        if (!live.has(t.id)) staged.add(t.id);
      }
    }
  }
  return staged;
}

/// Move a tab from one pane to another. If `toIndex` is omitted the tab
/// is appended. Source pane collapses if it becomes empty. A pane only
/// Hybrid Nav's draft has is no pane of the layout's, so a move from or to
/// one moves nothing.
export type MoveTabOptions = {
  fromSide?: PaneSide;
  toSide?: PaneSide;
};
export function moveTab(
  fromPaneId: string,
  tabId: string,
  toPaneId: string,
  toIndex?: number,
  opts: MoveTabOptions = {},
): void {
  const from = paneUnlessDraftOnly(fromPaneId);
  const to = paneUnlessDraftOnly(toPaneId);
  if (!from || !to) return;
  const found = findTabInPane(from, tabId, opts.fromSide);
  if (!found) return;
  const targetSide = opts.toSide ?? paneSide(to);
  if (fromPaneId === toPaneId && found.side === targetSide) {
    if (toIndex !== undefined) reorderTab(fromPaneId, tabId, toIndex, found.side);
    return;
  }
  const targetTabs = mutablePaneTabs(to, targetSide);
  // The editor in the old place is torn down with the original, and what it
  // commits then lands on the original, so the copy takes its input first.
  flushTabEdits([found.tab]);
  // Pull a plain snapshot of the tab. The proxied element won't survive
  // splice + push cleanly across pane boundaries; copying its fields
  // sidesteps the question.
  const moved = cloneTab(found.tab);
  found.tabs.splice(found.index, 1);
  if (paneActiveTabId(from, found.side) === tabId) {
    setPaneActiveTabId(
      from,
      found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
      found.side,
    );
  }
  if (toIndex === undefined || toIndex >= targetTabs.length) {
    targetTabs.push(moved);
  } else {
    targetTabs.splice(Math.max(0, toIndex), 0, moved);
  }
  setPaneActiveTabId(to, moved.id, targetSide);
  to.side = targetSide;
  layout.activePaneId = to.id;
  if (!paneHasAnyTabs(from) && layout.rootId !== from.id) {
    collapseEmptyPane(from.id);
  }
  draftFollowsMove(moved);
}

export function selectTabInPane(paneId: string, tabId: string): void {
  const current = activeLayout();
  const p = leafPaneFrom(current, paneId);
  if (!p) return;
  const found = findTabInPane(p, tabId);
  if (!found) return;
  p.side = found.side;
  setPaneActiveTabId(p, tabId, found.side);
  current.activePaneId = p.id;
  bumpTabFocusPulse();
}

export function moveActiveTabToSide(targetSide: PaneSide): boolean {
  if (!panesHaveSides()) return false;
  const current = activeLayout();
  const p = activePane();
  const sourceSide = paneSide(p);
  if (sourceSide === targetSide) return false;
  const activeId = paneActiveTabId(p, sourceSide);
  if (!activeId) return false;
  const sourceTabs = mutablePaneTabs(p, sourceSide);
  const sourceIndex = sourceTabs.findIndex((tab) => tab.id === activeId);
  if (sourceIndex < 0) return false;
  // The copy takes the board's input first, as in `reorderTab`.
  flushTabEdits([sourceTabs[sourceIndex]!]);
  // Hybrid Nav's draft holds the layout's own file tabs, so a move inside
  // the draft moves the object and copies nothing.
  const source = sourceTabs[sourceIndex]!;
  const moved = current !== layout && source.kind === "file" ? source : cloneTab(source);
  sourceTabs.splice(sourceIndex, 1);
  setPaneActiveTabId(
    p,
    sourceTabs[Math.max(0, sourceIndex - 1)]?.id ?? null,
    sourceSide,
  );
  const targetTabs = mutablePaneTabs(p, targetSide);
  targetTabs.push(moved);
  setPaneActiveTabId(p, moved.id, targetSide);
  p.side = targetSide;
  current.activePaneId = p.id;
  bumpTabFocusPulse();
  return true;
}

export type PaneDropEdge = "left" | "right" | "top" | "bottom";

/// Detach a tab into a new sibling pane at the requested edge of the
/// target leaf. This is the body-drop counterpart to `moveTab`:
/// tab-bar drops merge tab lists, body-edge drops split the target
/// pane and make the moved tab the new sibling content.
export function detachTabToPaneEdge(
  fromPaneId: string,
  tabId: string,
  targetPaneId: string,
  edge: PaneDropEdge,
): void {
  const fromNode = layout.nodes[fromPaneId];
  const targetNode = layout.nodes[targetPaneId];
  if (!fromNode || fromNode.kind !== "leaf") return;
  if (!targetNode || targetNode.kind !== "leaf") return;

  const found = findTabInPane(fromNode, tabId);
  if (!found) return;
  if (fromPaneId === targetPaneId && allPaneTabs(fromNode).length <= 1) return;

  // The editor in the old place is torn down with the original, and what it
  // commits then lands on the original, so the copy takes its input first.
  flushTabEdits([found.tab]);
  const moved = cloneTab(found.tab);
  found.tabs.splice(found.index, 1);
  if (paneActiveTabId(fromNode, found.side) === tabId) {
    setPaneActiveTabId(
      fromNode,
      found.tabs[Math.max(0, found.index - 1)]?.id ?? null,
      found.side,
    );
  }
  if (!paneHasAnyTabs(fromNode) && fromNode.id !== targetNode.id && layout.rootId !== fromNode.id) {
    collapseEmptyPane(fromNode.id);
  }

  const target = layout.nodes[targetPaneId];
  if (!target || target.kind !== "leaf") return;
  const newPane: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [moved],
    activeTabId: moved.id,
  };
  const direction: SplitNode["direction"] =
    edge === "left" || edge === "right" ? "row" : "column";
  const placement: "before" | "after" =
    edge === "left" || edge === "top" ? "before" : "after";
  insertSiblingPane(target.id, newPane, direction, placement);
  layout.activePaneId = newPane.id;
  draftFollowsMove(moved);
}

function collapseEmptyPane(emptyId: string): void {
  // Find the parent split.
  const entries = Object.values(layout.nodes);
  const parent = entries.find(
    (n): n is SplitNode => n.kind === "split" && (n.a === emptyId || n.b === emptyId),
  );
  if (!parent) return;
  const siblingId = parent.a === emptyId ? parent.b : parent.a;
  const grand = entries.find(
    (n): n is SplitNode => n.kind === "split" && (n.a === parent.id || n.b === parent.id),
  );
  if (grand) {
    if (grand.a === parent.id) grand.a = siblingId;
    else grand.b = siblingId;
  } else {
    // parent is root.
    layout.rootId = siblingId;
  }
  delete layout.nodes[parent.id];
  delete layout.nodes[emptyId];
  // If the active pane was the emptied one, fall back to the sibling.
  if (layout.activePaneId === emptyId) layout.activePaneId = firstLeafId(siblingId);
  // Wobble the leaf that just absorbed the freed space so the
  // user has a visual anchor on where their attention should
  // land. If the sibling was a split, wobble its first leaf;
  // the rest of the subtree just inherits the new dimensions
  // without wobble (cheaper, and the focal point is enough).
  const absorber = firstLeafId(siblingId);
  if (absorber) requestPaneWobble(absorber);
}


/// Splits are uncapped. Kept as a function (rather than removing
/// every call site) because Pane.svelte and `splitActive` both go
/// through it; if a future surface needs a cap, this is the choke
/// point.
export function canSplit(): boolean {
  return true;
}

export function splitActive(direction: "row" | "column"): void {
  const paneId = splitPane(layout.activePaneId, direction, "after");
  // Terminal-only windows never have an empty pane: the new split pane (now
  // active) gets its own terminal.
  if (paneId && !windowCaps.workspace) openTerminalInActivePane({});
}

/// Materialize an R×C grid of panes starting from `startPaneId`.
/// Returns the pane IDs in row-major order (`cells[r * cols + c]`).
///
/// Strategy:
///   1. Build a top row of `cols` panes by splitting horizontally
///      from the starting pane `cols - 1` times. Each split adds a
///      pane to the RIGHT.
///   2. For each column-head, split vertically `rows - 1` times.
///      Each split adds a pane BELOW.
///
/// Side effect: `layout.activePaneId` ends on the bottom-right pane.
/// Callers that need focus on a specific pane restore it afterwards.
/// For `1×1` grids the helper short-circuits with `[startPaneId]`.
export function buildSplitGrid(
  startPaneId: string,
  rows: number,
  cols: number,
): string[] {
  if (rows <= 1 && cols <= 1) return [startPaneId];
  // Step 1: top row of column-heads.
  const columnHeads: string[] = [startPaneId];
  for (let c = 1; c < cols; c += 1) {
    splitPane(columnHeads[c - 1], "row", "after");
    columnHeads.push(layout.activePaneId);
  }
  // Step 2: build down each column to populate the rest of the
  // grid. `grid[r][c]` is the pane at row r, column c.
  const grid: string[][] = Array.from({ length: rows }, () =>
    Array<string>(cols).fill(""),
  );
  for (let c = 0; c < cols; c += 1) {
    grid[0][c] = columnHeads[c];
    for (let r = 1; r < rows; r += 1) {
      splitPane(grid[r - 1][c], "column", "after");
      grid[r][c] = layout.activePaneId;
    }
  }
  // Flatten row-major to match the dialog's slot ordering
  // (`TeamRealEstate.slots[i]` is cell i in row-major).
  const flat: string[] = [];
  for (let r = 0; r < rows; r += 1) {
    for (let c = 0; c < cols; c += 1) flat.push(grid[r][c]);
  }
  return flat;
}

export function splitPane(
  paneId: string,
  direction: "row" | "column",
  placement: "before" | "after" = "after",
  focus = true,
): string | null {
  if (!canSplit()) return null;
  const original = layout.nodes[paneId];
  if (!original || original.kind !== "leaf") return null;
  const newPane: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [],
    activeTabId: null,
  };
  insertSiblingPane(original.id, newPane, direction, placement);
  if (focus) layout.activePaneId = newPane.id;
  requestPaneWobble(original.id);
  requestPaneWobble(newPane.id);
  return newPane.id;
}

function insertSiblingPane(
  originalId: string,
  newPane: LeafNode,
  direction: SplitNode["direction"],
  placement: "before" | "after",
): void {
  insertSiblingPaneIn(layout, originalId, newPane, direction, placement);
}

export function setActivePane(paneId: string): void {
  const current = activeLayout();
  if (current.nodes[paneId]?.kind !== "leaf") return;
  // Single-shot wobble cue on keyboard / click pane-switch, mirroring
  // the bounce already fired by split / close / pane-move. Only fire
  // when the active pane actually CHANGES so re-clicks on the same
  // pane (already-focused) stay quiet; otherwise the wobble would
  // re-trigger on every mousedown that lands on the focused pane.
  const previousActive = current.activePaneId;
  current.activePaneId = paneId;
  if (previousActive !== paneId) requestPaneWobble(paneId);
}

export function focusPane(paneId: string, side?: PaneSide): boolean {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return false;
  if (side) {
    node.side = side;
    const tabs = paneTabs(node, side);
    if (!paneActiveTabId(node, side) && tabs.length > 0) {
      setPaneActiveTabId(node, tabs[0]!.id, side);
    }
  }
  setActivePane(paneId);
  return true;
}

export function resizePane(paneId: string, delta: number): number | null {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  const split = parentOf(layout, paneId);
  if (!split) return 0.5;
  const grow = split.a === paneId ? delta : -delta;
  split.ratio = Math.min(0.9, Math.max(0.1, split.ratio + grow));
  return split.ratio;
}

export function equalizePane(paneId: string): boolean {
  return equalizePaneIn(layout, paneId);
}

export function swapPanes(sourcePaneId: string, otherPaneId: string): boolean {
  return swapPaneContentsIn(layout, sourcePaneId, otherPaneId);
}

/// Flip the pane between its A and B tab sides.
export function flipHybrid(paneId: string): void {
  if (!panesHaveSides()) return;
  const node = activeLayout().nodes[paneId];
  if (!node || node.kind !== "leaf") return;
  const next = oppositePaneSide(paneSide(node));
  node.side = next;
  const tabs = paneTabs(node, next);
  if (!paneActiveTabId(node, next) && tabs.length > 0) {
    setPaneActiveTabId(node, tabs[0]!.id, next);
  }
}

export function setMode(tab: Tab, mode: Mode): void {
  if (tab.kind === "file") tab.mode = mode;
}

/// Flip the active pane's file tab between source and its rendered surface
/// (markdown → wysiwyg, JSON → pretty, CSV/TSV → table). Gated to files that
/// HAVE a rendered surface: plain text (.rs/.py/.toml/Makefile) has only source
/// mode, so the Mod+E chord is a NO-OP there instead of forcing an invalid
/// wysiwyg render. `defaultModeForPath` yields the rendered mode for renderable
/// files and "source" for source-only ones -- the same split FileEditorTab uses
/// for rendered/source mode controls (`hasRenderedMode` / `renderedModeForTab`).
/// Routed via the Mod+E chord and command launcher. Component-local mode buttons
/// call FileEditorTab's `doToggleMode`; both paths remap the caret across the
/// markdown source<->wysiwyg boundary (an image collapses to a single rendered
/// position, so the offset shifts) before flipping, so the caret lands on the
/// same logical spot. No-op when the active tab isn't a file tab.
export function toggleActiveFileTabMode(): void {
  const tab = activeFileTab();
  if (!tab) return;
  const rendered = defaultModeForPath(tab.path, tab.fileKind);
  if (rendered === "source") return;
  const next = tab.mode === "source" ? rendered : "source";
  // Caret remapping only applies to the markdown<->wysiwyg pair; pretty
  // (JSON) and table (CSV) reflow the text wholesale, so there is no
  // offset correspondence to preserve.
  if (tab.caret && rendered === "wysiwyg") {
    const mapped =
      next === "wysiwyg"
        ? renderedCaretForSourceCaret(tab.content, tab.caret)
        : sourceCaretForRenderedCaret(tab.content, tab.caret);
    setTabCaret(tab, mapped.from, mapped.to);
  }
  setMode(tab, next);
}

/// Tab-state mutators. These exist so child components (FileEditorTab
/// etc.) don't write tab.X = ... directly on a non-bindable prop - /// Svelte 5's ownership tracking warns about that pattern. Centralizing
/// the writes here also gives us one place to add side-effects
/// (persistence, telemetry) later.
export function setTabCaret(tab: FileTab, from: number, to: number): void {
  tab.caret = { from, to };
  // Persist the caret per file (debounced) so a later reopen lands here.
  // Skip while the file is still streaming: the editor parks at {0,0} during
  // load, and recording that would clobber the saved offset before the
  // post-load restore reads it back.
  if (!tab.loading) recordCaret(tab.path, from, to);
}
/// Imperatively command a mounted editor to (re)place its caret. A
/// kept-alive tab's editor snapshots `initialCaret` once and latches, so an
/// explicit reopen of an already-mounted tab can't move the caret through the
/// prop. Setting a fresh object here re-fires the FileEditorTab effect that
/// calls the editor's `resetCaret`, even when the position repeats. Sets
/// `caret` too so the position survives a later remount; the command itself is
/// transient and never serialized.
export function issueCaretCommand(tab: FileTab, from: number, to: number): void {
  tab.caret = { from, to };
  tab.caretCommand = { from, to };
}
/// Clear a consumed caret command so a later remount of the same kept-alive
/// tab does not replay it. The consuming FileEditorTab effect calls this once
/// it has driven the editor.
export function clearTabCaretCommand(tab: FileTab): void {
  tab.caretCommand = undefined;
}
/// A graph tab's selection, as its panel reports a click: the node, and the
/// label the tab strip titles the tab with before the graph has loaded.
export function setGraphSelection(tab: GraphTab, id: string | null, label: string | null): void {
  tab.selectedNodeId = id;
  tab.selectedNodeLabel = label;
}
/// A graph tab's selection still waiting on the graph, as its panel hands a
/// restored or moved tab's selection to the path a reload restores it by.
export function setGraphPendingSelect(tab: GraphTab, id: string | null): void {
  tab.pendingSelectId = id;
}

/// Reads the depth a graph tab's panel shows for the selected node, or null
/// while the panel shows no tab.
type GraphDepthReader = () => number | null;

/// The readers of the mounted graph panels, by tab id. The depth is the
/// selected node's (levels opened below a directory, hops from any other
/// node) and only the panel can work it out, from the graph it has loaded.
/// The launcher's depth steps read through here while one of them is listed,
/// so the panel works nothing out for them the rest of the time. The record
/// is reactive: a row listed before its panel registered reads again once it
/// has, and a row whose panel is gone reads none.
const graphDepthReaders = $state<{ byTab: Record<string, GraphDepthReader> }>({ byTab: {} });

/// Registers the reader of the panel mounted on the graph tab `tabId`.
/// Returns the call that removes it, for the panel's teardown.
export function registerGraphDepthReader(tabId: string, read: GraphDepthReader): () => void {
  graphDepthReaders.byTab[tabId] = read;
  return () => {
    if (graphDepthReaders.byTab[tabId] === read) delete graphDepthReaders.byTab[tabId];
  };
}

/// The depth the panel of the graph tab `tab` shows now, or null for a tab
/// no panel shows. Read inside a derived or an effect, it follows the depth.
export function graphShownDepth(tab: GraphTab): number | null {
  return graphDepthReaders.byTab[tab.id]?.() ?? null;
}

/// The tab's buffer, as its editor or its board reports an edit.
export function setTabContent(tab: FileTab, content: string): void {
  tab.content = content;
  // A buffer back at the file's text has nothing unwritten.
  if (tab.refusedUnwritten && content === tab.saved) {
    tab.saveError = null;
    tab.refusedUnwritten = false;
  }
}
/// The person's own edit of the tab's whole text made outside its editor: a
/// command over the text ("Remove trailing whitespace"), a recovery copy's
/// Restore. It reaches the editor as text applied from outside, which the
/// count of the person's edits leaves out (`noteLocalEdit`), so it is
/// counted here, and a Reload answered after it replaces none of it.
export function setTabContentByPerson(tab: FileTab, content: string): void {
  if (content === tab.content) return;
  noteLocalEdit(tab.id);
  setTabContent(tab, content);
}

/// The draft file a terminal's Rich Prompt composer edits, recorded when the
/// composer creates it.
export function setRichPromptDraftPath(tab: TerminalTab, path: string): void {
  tab.richPromptDraftPath = path;
}
/// Rich Prompt composer caret mirror. The bubble's editor pushes every
/// selection change here so the caret survives a bubble remount, a window
/// reload, and a cross-window restore (serialized as SerTab.rpc alongside
/// the draft path).
export function setRichPromptCaret(
  tab: TerminalTab,
  from: number,
  to: number,
): void {
  tab.richPromptCaret = { from, to };
}
/// Rich Prompt bubble height mirror, committed when a drag-resize ends.
export function setRichPromptHeight(tab: TerminalTab, height: number): void {
  tab.richPromptHeight = height;
}
export function setTabInspectorOpen(tab: FileTab | TerminalTab, open: boolean): void {
  tab.inspectorOpen = open;
}
export function setTabOutlineOpen(tab: FileTab, open: boolean): void {
  tab.outlineOpen = open;
}
/// The tab's own details and outline panel widths, set by a drag of the
/// panel's edge; without them the panels use the shared widths.
export function setTabInspectorWidth(tab: FileTab, width: number): void {
  tab.inspectorWidth = width;
}
export function setTabOutlineWidth(tab: FileTab, width: number): void {
  tab.outlineWidth = width;
}
function clampSlidePreviewIndex(index: number): number {
  if (!Number.isFinite(index)) return 0;
  return Math.max(0, Math.floor(index));
}
/// The tab's slide preview state, created on first use. The tab's own field is
/// returned rather than the assignment's value: an assignment evaluates to the
/// plain object assigned, not the reactive state the tab now holds. The tab sees
/// a write through the plain object only until that field has a signal, which a
/// read of the field or a write through the tab creates; after that, the write
/// misses it.
export function ensureTabSlidePreview(tab: FileTab): SlidePreviewTabState {
  if (!tab.slidePreview) tab.slidePreview = { open: false, index: 0, mode: "preview" };
  return tab.slidePreview;
}
export function setTabSlidePreviewOpen(tab: FileTab, open: boolean): void {
  ensureTabSlidePreview(tab).open = open;
}
export function setTabSlidePreviewIndex(tab: FileTab, index: number): void {
  ensureTabSlidePreview(tab).index = clampSlidePreviewIndex(index);
}
export function setTabSlidePreviewMode(
  tab: FileTab,
  mode: SlidePreviewMode,
): void {
  ensureTabSlidePreview(tab).mode = mode;
}
export function setTabStyleToolbarOpen(tab: FileTab, open: boolean): void {
  tab.styleToolbarOpen = open && tabHasStyleToolbar(tab);
}
export function setTabSyntaxHighlight(tab: FileTab, on: boolean): void {
  tab.syntaxHighlight = on;
}
export function setTabHighlightTrailingWhitespace(tab: FileTab, on: boolean): void {
  tab.highlightTrailingWhitespace = on;
}
export function setTabCodeBlocksCollapsed(tab: FileTab, collapsed: boolean): void {
  tab.codeBlocksCollapsed = collapsed;
}
/// The user's read-only toggle for the tab, the status bar's lamp.
export function setTabReadMode(tab: FileTab, on: boolean): void {
  tab.readMode = on;
}

/// Whether a tab represents an unsaved buffer.
export function isDirty(t: Tab): boolean {
  if (t.kind !== "file") return false;
  if (t.loading) return false;
  return holdsUnsavedText(t);
}

// ---- autosave + CAS conflict prompt -------------------------------------

// Debounce window for idle autosave. Picked short enough that data loss
// from a crash is small, long enough that bursty typing doesn't
// hammer the disk + watcher.
const AUTOSAVE_DEBOUNCE_MS = 800;
const autosaveTimers = new Map<string, ReturnType<typeof setTimeout>>();
/// The running save of each tab that has one, which a later call joins.
const savingTabs = new Map<string, Promise<SaveHold>>();
const savingTabActivity = $state<Record<string, boolean>>({});

/// Reactive membership for session acquisition. The editor observes this
/// only while it has no session, so an attached save never releases one.
export function isClassicSaveRunning(tabId: string): boolean {
  return savingTabActivity[tabId] === true;
}
const saveAgainAfterCurrent = new Set<string>();
/// Tabs whose user chose Overwrite and whose choice has met no answer yet.
/// The click adopts the conflict's token while the tab keeps the text it
/// loaded before the conflict, so a write built under the mark goes over
/// bytes the tab did not load and names no hash of that text. The mark ends
/// where the token and the loaded text agree again or the user is asked
/// again: at an accepted write of the tab, at a conflict answered to a write
/// built under it, at a write a live session took and could not write to the
/// file (503 `write_unflushed`) whose text and version the tab names, at a
/// write built under it that was taken (accepted, or held unwritten by a
/// session) while a rename moved the tab off its path, and at a load, where
/// it starts and where it ends, so a click made while the tab loads marks
/// nothing past that load. Past its end the next save names the tab's base,
/// its hash included. A write that meets no answer and a save that builds no
/// write leave it, or the next save would name the hash the user chose to
/// write over and be refused for a file nobody changed since the click. It
/// goes with the adopted token and so outlives a close: a reopened tab
/// replays that token. It is kept by tab id: a move replaces the tab object
/// between the click and the write.
const overwritePending = new Set<string>();
/// A live session named a base with a file's time on the tab, through its
/// one gate: the tab names the file by that token now, so a Save here's
/// create only (`FileTab.createOnly`) ends.
export function endCreateOnly(tabId: string): void {
  const t = liveFileTabById(tabId);
  if (t) t.createOnly = false;
}

/// Whether an answer names the file by a time the tab can name it by.
function namesFileTime(answer: { mtime?: number | null; mtime_ns?: string | null }): boolean {
  return answer.mtime_ns != null || answer.mtime != null;
}

/// The missing-file tab the next file opened into its pane replaces, and how
/// that re-open ends (see `beginMissingFileReopen`).
let pendingMissingFileReopen: { tabId: string; by: "pick" | "open"; consented: boolean } | null = null;

/// Conflict dialog state. Populated when a save is refused as the write
/// conflict (an external edit landed, or a live authority requires explicit
/// preconditions). Mounted by
/// ConflictModal.svelte; closed via reloadConflictedTab,
/// overwriteConflictedTab, or dismissConflict, and by an accepted write of
/// its tab.
export const conflictDialog = $state<{
  open: boolean;
  kind: "classic" | "first_attach";
  /// Tab the conflict is for. Null when the dialog is closed.
  tabId: string | null;
  /// Tab path for display in the dialog (the user shouldn't have to
  /// guess which tab triggered the prompt).
  path: string;
  /// Mtime currently on disk per the server's 409 body. Used as the
  /// next CAS token whether the user reloads (refetch with this
  /// token) or overwrites (write with this token; another conflict
  /// re-prompts if a third edit landed in the meantime).
  currentMtime: number | null;
  currentMtimeNs: string | null;
  currentAuthorityVersion: number | null;
  /// The id of the session object that refused the write, per the same
  /// body. Overwrite adopts it with the version: a write that kept the id
  /// of an object that is gone would be refused again whatever its number.
  currentAuthorityEpoch: string | null;
  diskConflicted: boolean;
  /// The disk's file time the disk conflict holds, as a read named it when
  /// the question was asked again; never a refusal's file time, which is
  /// the session's. Absent where none named it.
  diskMtimeNs?: string | null;
  /// That disk side's name, as the same read or refusal named it with its
  /// time. Absent where none named it.
  diskSide?: string;
}>({
  open: false,
  kind: "classic",
  tabId: null,
  path: "",
  currentMtime: null,
  currentMtimeNs: null,
  currentAuthorityVersion: null,
  currentAuthorityEpoch: null,
  diskConflicted: false,
});

type ConflictEntry = Omit<typeof conflictDialog, "open">;

function showConflict(entry: ConflictEntry): void {
  // A held tab has its own banner and save-line reason. It never evicts
  // another tab's modal; a classic refusal keeps its existing behavior.
  if (entry.kind === "first_attach" && conflictDialog.open &&
      conflictDialog.tabId !== entry.tabId) return;
  Object.assign(conflictDialog, entry, { open: true });
}

/// The first-attach choice uses the same window-level modal as classic CAS
/// conflicts. A second tab keeps its own banner if the modal is occupied.
export function showFirstAttachConflict(t: FileTab): void {
  showConflict({
    kind: "first_attach",
    tabId: t.id,
    path: t.path,
    currentMtime: null,
    currentMtimeNs: null,
    currentAuthorityVersion: null,
    currentAuthorityEpoch: null,
    diskConflicted: t.diskConflicted ?? false,
  });
}

export function clearFirstAttachConflict(tabId: string): void {
  if (conflictDialog.open && conflictDialog.tabId === tabId && conflictDialog.kind === "first_attach") {
    dismissConflict();
  }
}

/// The per-tab banner uses the same answer as the modal, even when another
/// tab currently owns that window-level dialog.
export function chooseFirstAttachForTab(tabId: string, action: "reload" | "overwrite"): void {
  for (const choose of docFirstAttachChoices) if (choose(tabId, action)) return;
}

export function dismissConflict(): void {
  conflictDialog.open = false;
  conflictDialog.kind = "classic";
  conflictDialog.tabId = null;
  conflictDialog.path = "";
  conflictDialog.currentMtime = null;
  conflictDialog.currentMtimeNs = null;
  conflictDialog.currentAuthorityVersion = null;
  conflictDialog.currentAuthorityEpoch = null;
  conflictDialog.diskConflicted = false;
  conflictDialog.diskMtimeNs = undefined;
  conflictDialog.diskSide = undefined;
}

function findFileTabById(tabId: string): { paneId: string; tab: FileTab } | null {
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    const found = findTabInPane(node, tabId);
    if (found?.tab.kind === "file") return { paneId, tab: found.tab };
  }
  return null;
}

/// The file tab `layout` holds for `tabId` right now, or null when no pane
/// holds it. Every path that moves a tab puts a NEW object there (see
/// `cloneTab`), so a reference captured once stops being the object the rest
/// of the app reads: a holder that outlives a move resolves through here on
/// each access instead of keeping the tab it was handed.
///
/// While Hybrid Nav is up the app renders the draft (`activeLayout`), whose
/// panes hold this same object for a file tab, and the commit keeps it. So
/// this is the tab the person sees in the mode and out of it, and the one
/// place its text and base are.
export function liveFileTabById(tabId: string): FileTab | null {
  return findFileTabById(tabId)?.tab ?? null;
}

/// Whether Hybrid Nav's draft holds file tab `tabId` after the layout let it
/// go. The draft is built of the layout's own file tabs and stages none, so
/// a file tab it holds and the layout does not is one the layout closed
/// during the mode. The window draws the draft, so an editor can still be
/// mounted on that tab, over text the person closed: nothing takes a live
/// session for it, so nothing dials for it or sends its text again.
///
/// Read outside the caller's tracking. A tab's host asks this from the effect
/// that takes and releases its session, and that effect must not re-run for
/// every tab when the mode begins or the layout changes.
export function draftHoldsClosedFileTab(tabId: string): boolean {
  return untrack(() => {
    const draft = paneMode.active ? paneMode.draft : null;
    if (!draft || liveFileTabById(tabId)) return false;
    return Object.values(draft.nodes).some((node) => node.kind === "leaf" && findTabInPane(node, tabId)?.tab.kind === "file");
  });
}

/// Whose text a disk conflict's resolution kept: the disk's (a reload) or
/// the server's own (an overwrite of the disk).
export type ResolutionTook = "disk" | "server";

/// The text a resolution's answer carries, with the version, the id of the
/// server object that counts it and the file's time that name it.
export type ResolvedText = {
  content: string;
  version: number | null;
  epoch: string | null;
  mtimeNs: string | null;
};

/// Adopt the answer of a disk conflict's resolution, which kept the text
/// `took` names, on the tab the layout holds now: a move during the resolve
/// replaced the object the caller resolved. The conflict ends here.
///
/// A tab whose live session holds its saves takes the answer through that
/// session (`tookResolution`), which settles the rest: an editor that
/// carries the tab's text through collab is never handed the answer as a
/// replacement, which it would send as the tab's own edit and so remove
/// edits the server has not confirmed yet; the base the tab names is
/// written only by the session's one gate; and the unsaved mark and a push
/// in doubt end only where the session knows them settled. A drawing's
/// session takes an Overwrite's answer where a board holds its scene: the
/// tab's scene, its version and its conflict with the disk are that
/// session's word, and the answer replaces none of them.
///
/// Any other tab takes the answer's text, saved text and tokens here, and
/// its marks end with the buffer the answer replaces (create only too, where
/// the answer names the file's time), unless it holds text past its base,
/// other than the answer's, and the person kept the server's text: the tab
/// then keeps its text, the base it descends from and its marks, the status
/// line says its text was not written, and its next save meets the server,
/// settled now, as a write or a conflict. So does a drawing's tab wherever
/// its session does not take the answer: on a Reload, whose scene the board
/// is seeded from again, and on an Overwrite while no board has adopted the
/// session's scene or the session has stopped owning the saves.
function adoptConflictResolution(tab: FileTab, response: FileResponse, took: ResolutionTook): void {
  const live = liveFileTabById(tab.id) ?? tab;
  if (resolutionMetNoFile(response)) {
    keepTextOverGoneFile(live, took === "disk" ? "Reload" : "Overwrite");
    return;
  }
  live.diskConflicted = response.disk_conflicted ?? false;
  takeConflictDisk(live, response);
  live.fsWritable = response.writable;
  live.error = null;
  live.fileMissing = null;
  live.externalChange = false;
  const answer: ResolvedText = {
    content: response.content,
    version: response.authority_version ?? null,
    epoch: response.authority_epoch ?? null,
    mtimeNs: response.mtime_ns ?? null,
  };
  const sessionTook = docResolutionHooks.some((take) => take(live.id, answer, took));
  // The answer's text replaces the tab's buffer where the person took the
  // disk's text, and where a tab with no session holds nothing past its base.
  // A write sent over the buffer that goes is not this buffer's
  // (`holdsWhatWasSentOver`).
  const installs = took === "disk" || (!sessionTook && (live.content === live.saved || live.content === response.content));
  if (installs) tabBufferReplacements.set(live.id, (tabBufferReplacements.get(live.id) ?? 0) + 1);
  if (sessionTook) {
    if (took === "disk") live.openedEmpty = response.content === "";
  } else if (installs) {
    live.content = response.content;
    live.saved = response.content;
    live.openedEmpty = response.content === "";
    live.savedMtime = response.mtime ?? null;
    live.savedMtimeNs = response.mtime_ns ?? null;
    live.authorityVersion = response.authority_version ?? null;
    live.authorityEpoch = response.authority_epoch ?? null;
    live.refusedUnwritten = false;
    live.unresolvedLivePush = false;
    endUnsavedMark(live, "chosen");
    // An answer that names the file's time gives the tab a token. One that
    // names none (the file went) leaves create only standing.
    if (namesFileTime(response)) live.createOnly = false;
  } else {
    // The dialog closes and the tab still holds text the server lacks; the
    // status line says so.
    notify(`Overwrite wrote the server's text to ${live.path}. This tab's unsaved changes were not written; the tab keeps them.`);
  }
  mirrorToSiblings(live.path, response.content, live.id);
  for (const hook of docFallbackSavedHooks) hook(live.id);
}

/// Adopt a resolution that took the disk's content, the answer to a
/// "reload". The sessions are told before the answer is adopted: a
/// document session lets go of the editor first, so the answer is not an
/// edit of the tab's, and its next snapshot must find nothing of the
/// buffer that went.
///
/// `over` is the tab's text when the Reload was asked for, and `editsAt` the
/// person's edits of it then (`editedSince`). The editor stays writable
/// while the request is out, and what the person entered since is not the
/// text the person chose to give up, so an answer that would replace it replaces
/// nothing: the tab keeps its text and its base, and the status line says
/// the reload was not applied. The server's document is the file's all the
/// same. A live session brings that to the editor as another writer's
/// change, under what was typed, and has said on its own socket what the
/// server holds since the answer was made, so nothing of the answer is
/// written over what the session mirrors, its word of the disk conflict
/// included. A tab with no session has only the answer: it takes the
/// conflict's end from it and is told by the changed-on-disk banner, and
/// its next save meets the file as a write or the conflict. A drawing's
/// session holds its tab's saves only through a connection outage, so
/// outside one the drawing's tab takes the conflict's end from the answer
/// too, as it must: a Reload that changes the scene reaches the session as
/// an update, which says nothing of the conflict.
///
/// With no edit of the person's since the choice, an answer older than
/// another writer's change its session heard since (`heardPastAnswer`)
/// leaves the tab on that writer's newer text or scene, never on the
/// answer's: what the person gave up goes, and nothing is said. A
/// drawing's session whose bound board shows its scene keeps the scene it
/// heard (`keptPastReload`), and the tab takes only the conflict's end from
/// the answer; a document's session lets go of its text, and the snapshot it
/// then takes brings the newer text to the tab (`editedSince`), as a
/// drawing's next board's bind brings its scene where no board was bound.
function adoptDiskResolution(tab: FileTab, response: FileResponse, over: string, editsAt: number): void {
  const asked = liveFileTabById(tab.id) ?? tab;
  if (!resolutionMetNoFile(response) && editedSince(asked, over, response, editsAt)) {
    if (!docSavePausedQueries.some((q) => q(asked.id))) {
      asked.diskConflicted = response.disk_conflicted ?? false;
      if (response.content !== asked.saved) asked.externalChange = true;
    }
    notify(`Reload of ${asked.path} was not applied: the tab was edited while it read. The tab keeps its text.`);
    return;
  }
  if (!resolutionMetNoFile(response)) {
    if (response.authority_version == null) {
      // An answer that names the file's time and no session's version read a
      // file no session holds: the session let go of the file it resolved,
      // and another program put this one at the path since. The tab takes it
      // as a load takes a file. Its live session, a drawing's as a
      // document's, is released first, so nothing of that session judges the
      // text, and the `removed` frame the server sent on its socket before
      // this answer, which can arrive after it, reaches no session to mark
      // the tab missing; the install below takes the text and the file's
      // tokens. A drawing's appState claim was picked on the board the
      // answer replaces, so it ends before the release, which would hand it
      // on to the session the tab takes next. The tab's host takes that
      // session at once (`sessionRetakes`), as it does once a load ends.
      if (isExcalidraw(tab.path)) for (const hook of docTookDiskHooks) hook(tab.id);
      releaseDocSessionForTab(tab.id, true);
      noteSessionRetake(tab.id);
    } else if (heardPastAnswer(asked, response) && keptPastReloadHooks.some((kept) => kept(asked.id))) {
      // The conflict's end is the answer's word, as a Reload that changes the
      // scene sends no snapshot. The tab took the Reload, if not the
      // answer's scene: the changed-on-disk banner ends, as at an adopted
      // answer, and a clean tab of the path in this window takes the scene
      // the tab ends on, as it takes an adopted answer's text.
      const kept = liveFileTabById(tab.id) ?? asked;
      kept.diskConflicted = response.disk_conflicted ?? false;
      takeConflictDisk(kept, response);
      kept.externalChange = false;
      mirrorToSiblings(kept.path, kept.content, kept.id);
      return;
    } else {
      for (const hook of docTookDiskHooks) hook(tab.id);
    }
  }
  adoptConflictResolution(tab, response, "disk");
}

/// Whether `t` names a version of the answer's server object past the one
/// the `answer` was made at: another writer's change after it, which the
/// tab's session heard before the answer reached the page.
function heardPastAnswer(t: FileTab, answer: FileResponse): boolean {
  const version = answer.authority_version ?? null;
  if (t.authorityVersion == null || version === null) return false;
  return (t.authorityEpoch ?? null) === (answer.authority_epoch ?? null) && t.authorityVersion > version;
}

/// The person's own edits of each tab, counted: a document editor's input
/// and a board's new strokes and picks, never a session's remote change, a
/// rebase over one, or a flush that brings either into the tab
/// (`noteLocalEdit`).
const localEdits = new Map<string, number>();

/// Count an edit the person made in `tabId`'s editor or board.
export function noteLocalEdit(tabId: string): void {
  localEdits.set(tabId, (localEdits.get(tabId) ?? 0) + 1);
}

function localEditsOf(tabId: string): number {
  return localEdits.get(tabId) ?? 0;
}

/// Test seam: the person's edits counted for `tabId`.
export function localEditsForTests(tabId: string): number {
  return localEditsOf(tabId);
}

/// Whether the person edited `t` since a request was made over `over`, when
/// it had `editsAt` edits: text the `answer` must not replace. A tab a live
/// session holds is judged by the person's edits alone (`noteLocalEdit`):
/// that session brings the request's own change, as a Reload's update
/// reaches the socket before its answer, and another writer's change after
/// it, and lays what the person entered before choosing under or over them,
/// and none of that is the person's edit since. Such a tab takes the answer
/// with what the session held for the text given up going with it
/// (`tookDisk`), and the snapshot the session then takes brings another
/// writer's change after the answer, newer than it, to the tab; a drawing's
/// session that heard such a change keeps its scene instead
/// (`keptPastReload`). A tab no session holds changes only by the person's
/// hand, so its text decides: changed from `over` to other text than the
/// answer's.
function editedSince(t: FileTab, over: string, answer: FileResponse, editsAt: number): boolean {
  flushTabEdits([t]);
  if (isDocAttached(t) || docSavePausedQueries.some((q) => q(t.id))) return localEditsOf(t.id) !== editsAt;
  return t.content !== over && t.content !== answer.content;
}

/// Whether a resolution's answer met no file: it says the file is gone, or
/// names no file time. A session whose reload found its file gone lets go
/// of the file and of its text, and answers with that text, which no file
/// and no record holds; an answer that names no file time names nothing the
/// tab could take as its file.
function resolutionMetNoFile(response: FileResponse): boolean {
  return response.removed === true || !namesFileTime(response);
}

/// What the save line says of a tab whose text a resolution found no file
/// for.
const FILE_GONE_REASON = "the file was deleted before its text was written";

/// A resolution met no file: the session that held the conflict let go of
/// the file and of the text it held, so the tab holds the only copy of its
/// text. It keeps that text and its base, its missing state, which nothing
/// that names no file time ends, and is marked unsaved, so a close asks
/// or saves and Save here writes the text again. The conflict is over.
function keepTextOverGoneFile(live: FileTab, verb: string): void {
  live.diskConflicted = false;
  if (!live.fileMissing) markTabFileMissing(live.id);
  withholdLiveSave(live, FILE_GONE_REASON);
  notify(`${verb} found ${live.path} gone. The tab keeps its text.`);
}

/// Discard the in-memory buffer for the conflicted tab and re-fetch
/// from disk. The user picked Reload: their unsaved edits go away,
/// the disk version takes over.
export async function reloadConflictedTab(): Promise<void> {
  const asked: ConflictEntry = { ...conflictDialog };
  const tabId = conflictDialog.tabId;
  const kind = conflictDialog.kind;
  const diskConflicted = conflictDialog.diskConflicted;
  dismissConflict();
  if (!tabId) return;
  if (kind === "first_attach") {
    chooseFirstAttachForTab(tabId, "reload");
    return;
  }
  const found = findFileTabById(tabId);
  if (!found) return;
  if (diskConflicted) {
    const path = found.tab.path;
    let over = found.tab.content;
    let editsAt = localEditsOf(tabId);
    try {
      await sendResolution(path, "reload", chosenInDialog(asked), (response) => {
        // Resolved again after the round trip, in which a move can replace
        // the tab and a rename can take it off the path the answer is for.
        const live = liveFileTabById(tabId);
        if (live && live.path === path) adoptDiskResolution(live, response, over, editsAt);
      }, () => {
        flushTabEdits([found.tab]);
        over = (liveFileTabById(tabId) ?? found.tab).content;
        editsAt = localEditsOf(tabId);
      });
    } catch (e) {
      // No session holds the path (404): the file decides, as for a tab
      // with no session. Any other refusal resolved nothing, and the
      // question is asked again.
      if (e instanceof ApiError && e.status === 404) {
        await loadWhereNoSessionResolved(tabId, path, over);
        return;
      }
      notify(`Reload failed: ${(e as Error).message}`);
      await askConflictAgain(asked, path);
    }
    return;
  }
  await loadTabContent(found.tab.id, found.tab.path);
}

/// Open again a conflict's question whose resolution the server refused: the
/// dialog closed at the click, and nothing was resolved. The question named
/// what the refusal that opened it found, and the server's refusal says that
/// may not be what holds the path now: a session that holds no file time
/// refuses a write that names only its version over a file another program
/// put at the path as the disk's conflict, and refuses to resolve one until
/// the watcher has told it of that file. Asked again as it was, the question
/// would send the same request over the same state. The page reads the path
/// once and asks with what that read names (the file's time, the session's
/// version and object, whether a session holds a disk conflict), so each
/// answer is to the state the server reports. A read that fails asks
/// nothing, and the status line says so; the tab keeps its text either way.
/// Only while the tab is at the path the question was for and no other
/// question opened meanwhile.
///
/// An Overwrite refused as stale is asked again so too, a drawing's as a
/// document's, even where the read names the very state it was refused over:
/// that read is a word the server has not caught up with (the file is not
/// that side yet, and the conflict takes it in), and an Overwrite asked
/// again over the side the conflict holds lands.
async function askConflictAgain(asked: ConflictEntry, path: string): Promise<void> {
  if (conflictDialog.open || asked.tabId === null) return;
  const read = await readToAskAgain(path);
  if (read === null || conflictDialog.open) return;
  const live = liveFileTabById(asked.tabId);
  if (!live || live.path !== path) return;
  showConflict({
    ...asked,
    currentMtime: read.mtime ?? null,
    currentMtimeNs: read.mtime_ns ?? null,
    currentAuthorityVersion: read.authority_version ?? null,
    currentAuthorityEpoch: read.authority_epoch ?? null,
    diskConflicted: read.disk_conflicted ?? false,
    diskMtimeNs: read.disk_conflicted ? read.conflict_disk_mtime_ns : undefined,
    diskSide: read.disk_conflicted ? read.conflict_disk_side : undefined,
  });
}

/// The disk side `t`'s disk conflict holds, its file time and its name: as
/// its live session's freshest word named it, or else as the last read or
/// answer that said the tab is in conflict named it; undefined where none
/// named it. Its time is null where the conflict is over a file that is gone.
function conflictDiskOf(t: FileTab): ConflictDisk | undefined {
  for (const query of diskConflictQueries) {
    const at = query(t.id);
    if (at !== undefined) return at;
  }
  return t.diskConflicted && t.diskConflictMtimeNs !== undefined
    ? { mtimeNs: t.diskConflictMtimeNs, side: t.diskConflictSide }
    : undefined;
}

/// The disk side a read or an answer names the conflict at its path holds:
/// undefined where it says no conflict or names no side's time.
function conflictDiskNamed(r: FileResponse): ConflictDisk | undefined {
  return r.disk_conflicted === true && r.conflict_disk_mtime_ns !== undefined
    ? { mtimeNs: r.conflict_disk_mtime_ns, side: r.conflict_disk_side }
    : undefined;
}

/// Record on `t` the disk side its conflict holds as the read or answer `r`
/// names it, its time and its name together, or none where `r` says no
/// conflict.
function takeConflictDisk(t: FileTab, r: FileResponse): void {
  t.diskConflictMtimeNs = r.disk_conflicted ? r.conflict_disk_mtime_ns : undefined;
  t.diskConflictSide = r.disk_conflicted ? r.conflict_disk_side : undefined;
}

/// What a resolution names, with the disk side an Overwrite decides over
/// where one is known: its time, and its name where the page was told one.
function overDisk(chosen: ChosenOver, disk: ConflictDisk | undefined): ChosenOver {
  if (disk === undefined) return chosen;
  return { ...chosen, diskMtimeNs: disk.mtimeNs, ...(disk.side !== undefined ? { diskSide: disk.side } : {}) };
}

/// Read `path` once to ask a resolution's question again, after the server
/// refused the answer to it, or to learn the disk side its conflict holds;
/// null where the read fails, which the status line says, and nothing is
/// asked. The disk side the read names is the freshest word of the
/// conflict, and the sessions at the path take it (`readConflictDisk`).
async function readToAskAgain(path: string): Promise<FileResponse | null> {
  try {
    const read = await api.read(path);
    const disk = conflictDiskNamed(read);
    if (disk !== undefined) for (const hook of readConflictDiskHooks) hook(path, disk);
    return read;
  } catch (e) {
    notify(`${path} could not be read to ask again: ${(e as Error).message}. The tab keeps its text.`);
    return null;
  }
}

/// The disk side an Overwrite of the tab `tabId`'s conflict decides over
/// where none is known by its name (no frame, read or refusal named one, a
/// time named alone included): a read of `path` now, so the Overwrite names
/// the side the server's conflict holds and not none, which the server would
/// take over any write of the file since. A time alone is no side the page
/// was shown: another program's rewrite that kept the file's time moves the
/// side's name and not its time. Undefined where the read names none: the
/// session has not met the file the refusal did yet, or a server of the
/// previous release names none, and the Overwrite names what it was told,
/// for the server to judge. "stop" where the read fails, which the status
/// line says, or a move took the tab meanwhile.
async function readConflictSide(tabId: string, path: string): Promise<ConflictDisk | undefined | "stop"> {
  const read = await readToAskAgain(path);
  if (read === null || liveFileTabById(tabId)?.path !== path) return "stop";
  return conflictDiskNamed(read);
}

/// What the conflict dialog showed of the session when the person answered:
/// the version and object the refusal or the read that opened it named. A tab
/// the dialog asks about takes no frame of the session, so that is all the
/// person was shown of it.
function chosenInDialog(asked: ConflictEntry): ChosenOver {
  return { version: asked.currentAuthorityVersion, epoch: asked.currentAuthorityEpoch };
}

/// What a tab showed of its session when the person chose: the version and
/// object of the base it names. While an editor carries the tab's text
/// through collab that base is the session's shadow, as the editor shows it;
/// otherwise it is the base the tab's text descends from, which the session
/// may have passed, and the server then refuses the choice and the page asks
/// again.
///
/// A tab that names no version has shown none of a session's text: its text
/// was read over the files route, and a choice holds it, or no editor has
/// taken the session's text in, or its session has not heard the server yet.
/// Where a live session of the page holds such a tab, or has heard the
/// server for it, the server's session can hold text the person never saw
/// (another writer's, or this page's sent after a request it gave up on), and
/// a resolution that names nothing would be judged with no guard and decide
/// over all of it: null, and nothing is sent (`notShownSentence`). With no
/// such session the tab names nothing, and its resolution is judged as one
/// from the previous release is.
function chosenOnTab(t: FileTab): ChosenOver | null {
  if (t.authorityVersion != null) return { version: t.authorityVersion, epoch: t.authorityEpoch ?? null };
  if (isDocAttached(t) || docSavePausedQueries.some((q) => q(t.id)) || sessionHeardQueries.some((heard) => heard(t.id) !== null)) {
    return null;
  }
  return { version: null, epoch: null };
}

/// What the status line says where a resolution from a tab is not sent: the
/// tab has shown none of the text its live session holds (`chosenOnTab`).
function notShownSentence(verb: string, path: string): string {
  return `${verb} was not sent: this tab has not shown the live text of ${path}, which it would decide over. Choose it again once the tab shows that text (live editing connected, or Use server text chosen).`;
}

/// Whether the resolve route refused a resolution as chosen over a version, or
/// an object, the session no longer holds: it took nothing.
function isStaleResolution(e: unknown): boolean {
  return e instanceof ApiError && e.status === 409 && apiErrorCode(e) === "stale_resolution";
}

/// Resolve a live-session conflict explicitly, or adopt the
/// server-reported on-disk mtime as the classic path's next CAS
/// token. Another external edit still re-prompts.
export async function overwriteConflictedTab(): Promise<void> {
  const asked: ConflictEntry = { ...conflictDialog };
  const tabId = conflictDialog.tabId;
  const kind = conflictDialog.kind;
  const currentMtime = conflictDialog.currentMtime;
  const currentMtimeNs = conflictDialog.currentMtimeNs;
  const currentAuthorityVersion = conflictDialog.currentAuthorityVersion;
  const currentAuthorityEpoch = conflictDialog.currentAuthorityEpoch;
  const diskConflicted = conflictDialog.diskConflicted;
  dismissConflict();
  if (!tabId) return;
  if (kind === "first_attach") {
    chooseFirstAttachForTab(tabId, "overwrite");
    return;
  }
  const found = findFileTabById(tabId);
  if (!found) return;
  if (diskConflicted) {
    const path = found.tab.path;
    try {
      // The Overwrite decides over the disk side its conflict holds, as a
      // read or the session's refusal named it when the question was asked,
      // or as the tab's session or last read named it; never the refusal's
      // file time, which is the session's.
      let disk = asked.diskMtimeNs !== undefined ? { mtimeNs: asked.diskMtimeNs, side: asked.diskSide } : conflictDiskOf(found.tab);
      if (disk?.side === undefined) {
        const read = await readConflictSide(tabId, path);
        if (read === "stop") return;
        disk = read ?? disk;
      }
      const over = overDisk(chosenInDialog(asked), disk);
      await sendResolution(path, "overwrite", over, (response) => {
        const live = liveFileTabById(tabId);
        if (live && live.path === path) adoptConflictResolution(live, response, "server");
      });
    } catch (e) {
      const uncertain = reportUncertainOutcome("Overwrite", e, null);
      notify(uncertain ?? `Overwrite failed: ${(e as Error).message}`);
      // A refusal resolved nothing, and the server still holds the conflict:
      // the question is asked again. Not where the overwrite may have been
      // made (no answer in time), nor where no session holds the path
      // (404): there is no server text to overwrite with, and the tab's next
      // save meets the file.
      if (uncertain === null && !(e instanceof ApiError && e.status === 404)) {
        await askConflictAgain(asked, path);
      }
    }
    return;
  }
  // Overwrite is a classic write of the tab's text and passes the gate
  // every one passes. A document tab whose save is held adopts nothing of
  // the refusal: the token and version are its session's to stamp, and no
  // write is sent. The save is still asked for, so the hold says why on
  // the save line. A drawing keeps the adoption it had.
  if (isExcalidraw(found.tab.path) || !isDocSavePaused(found.tab)) {
    found.tab.savedMtime = currentMtime;
    found.tab.savedMtimeNs = currentMtimeNs;
    found.tab.authorityVersion = currentAuthorityVersion;
    found.tab.authorityEpoch = currentAuthorityEpoch;
    found.tab.diskConflicted = diskConflicted;
    overwritePending.add(tabId);
    // The person chose to write over the file, by the refusal's token. A
    // refusal that names no file time met no file, and gives the tab no
    // token: this write creates only too, so a file another program put at
    // the path since is met as a new conflict, never replaced, and the tab's
    // writes after it create only until an answer names a time.
    if (namesFileTime({ mtime: currentMtime, mtime_ns: currentMtimeNs })) found.tab.createOnly = false;
  }
  try {
    await performSave(found.tab);
  } catch (e) {
    // The modal awaits nothing of the click, so a failed write is said on
    // the tab's save line, as a failed autosave is. The write took a turn
    // or more: the layout may hold another object for the tab by then.
    const live = liveFileTabById(tabId) ?? found.tab;
    live.saveError = classicSaveFailure(e);
  }
}

// ---- live session integration (docSync / sceneSync .svelte.ts) ------------
// Each sync module registers these hooks at ITS module load; tabs never
// imports either (the import edge points sync module -> tabs), so the
// classic save path below runs unchanged when no module is present (unit
// tests that never import one, minimal bundles). The slots are arrays: a
// tab holds at most one live session KIND, so consumers iterate in
// registration order and the first non-classic answer wins.

/// Save-funnel delegate: "saved" consumed the save (every local edit is
/// confirmed and the authority flushed to disk); "degraded" and
/// "classic" fall through to the PUT path below. "unresolved" keeps
/// the buffer without starting a competing PUT. "refused" writes nothing
/// either: the buffer is not the tab's to write, in any state of its
/// session, and a session that is still the tab's has written on the save
/// line why the file was not saved. "held" writes nothing: the session
/// keeps the save and could not complete it, and has marked the tab
/// unsaved with the reason on its save line (`withholdLiveSave`).
///
/// A document session answers "saved", "refused", "held" or "classic",
/// and "classic" only once it has stopped for good or was released: it is
/// the tab's one writer until then, so it never hands a save to the PUT
/// path while it lives. A drawing's session answers "degraded" and
/// "unresolved" for a save its flush could not complete.
export type DocSaveDelegate = (
  t: FileTab,
) => Promise<"saved" | "degraded" | "classic" | "unresolved" | "refused" | "held">;

export type PushSettlement = "settled" | "unresolved";

/// A push a document session sent at `path` that nothing answered before a
/// rename took its tab from that path: the server session object it was sent
/// to (`epoch`), the version of that object it can land at, and the text it
/// makes of that version.
export type PushLeftBehind = { path: string; epoch: string | null; version: number; sent: string };

/// Record on `t`, which a rename is taking from its path, the push its
/// session there left in doubt. The server object that push was sent to
/// stays at that path and can still take it, whatever the session at the
/// tab's next path hears: that session meets another object, whose first
/// snapshot rightly ends the tab's own mark of the push, since the push
/// cannot land there. A rename back meets the first object again, and the
/// session that takes the tab there reads this record, so the tab does not
/// send beside a push that can still land the edit that push carries. The
/// tab names that object and version as its base while the push is in doubt.
/// A push already recorded for a path the tab left earlier, which no session
/// has judged since, is not recorded again for this one.
function leavePushBehind(t: FileTab): void {
  if (t.unresolvedLivePush !== true || t.lastLivePushText === undefined || t.authorityVersion == null) return;
  const left: PushLeftBehind = { path: t.path, epoch: t.authorityEpoch ?? null, version: t.authorityVersion,
    sent: t.lastLivePushText };
  const others = (t.pushesLeftBehind ?? []).filter((p) => p.path !== left.path);
  if (others.some((p) => p.epoch === left.epoch && p.version === left.version && p.sent === left.sent)) return;
  t.pushesLeftBehind = [...others, left];
}

export const UNRESOLVED_LIVE_PUSH_REASON = "the previous live push has not been confirmed";

/// Preserve a save refusal on the tab object the layout holds now. A move
/// can replace it while the flush and settle bounds are running. With no
/// session mirrored on the tab, a line its session's end settled about the
/// push stays: it says more than the bare fallback.
export function withholdUnresolvedLiveSave(t: FileTab): void {
  const live = liveFileTabById(t.id) ?? t;
  live.unresolvedLivePush = true;
  live.unresolvedLiveSave = true;
  live.saveError = live.doc?.saveUnconfirmedReason ??
    (live.saveError?.startsWith("Save unconfirmed:") ? live.saveError : UNRESOLVED_LIVE_PUSH_REASON);
}

/// Mark a tab whose text the live session cannot say is written (a save it
/// keeps and could not complete, a write error the server reported): the
/// tab reads unsaved and its save line says why, until `endUnsavedMark`.
/// No push is marked unanswered: that mark holds the classic save past the
/// session's end and changes how the next first snapshot is judged, and a
/// held save alone says nothing of any push.
export function withholdLiveSave(t: FileTab, reason: string): void {
  const live = liveFileTabById(t.id) ?? t;
  live.unresolvedLiveSave = true;
  live.saveError = reason;
}

/// What may end a tab's unsaved mark (`unresolvedLiveSave`). The mark says
/// the tab's text is not known to be in the file, and it ends only where
/// that stops being so:
/// - "written": the text is known written, by a flush the live session
///   confirms or a snapshot that says the server's text is written, with
///   nothing typed since unconfirmed;
/// - "chosen": the person chose a text through its own path (a reload, the
///   disk's text or Overwrite through the resolve route, the server's text
///   or the tab's own in a choice);
/// - "classic-save": a save over the files route that was accepted, which
///   only a tab whose session has ended sends.
/// Nothing else ends it: not a closed frame, an error frame, a stop for
/// good, a release, the snapshot bound, a refused push or a choice left
/// open.
export type UnsavedMarkEnd = "written" | "chosen" | "classic-save";

/// The one place the unsaved mark ends, for one of the causes above. A
/// write the live session confirmed ends what the save line said of the
/// channel, and on a document tab a failure of an earlier classic save too:
/// the text that save did not write is written now. A line about a state
/// that still holds stays, and a drawing keeps its line as it is. A chosen
/// text or an accepted save leaves nothing to say.
export function endUnsavedMark(t: FileTab, cause: UnsavedMarkEnd): void {
  t.unresolvedLiveSave = false;
  if (cause !== "written") {
    t.saveError = null;
    return;
  }
  if (t.saveError === UNRESOLVED_LIVE_PUSH_REASON || t.saveError === DOC_SAVE_SENTENCES.diskConflict ||
      t.saveError?.startsWith("Save unconfirmed:") ||
      (!isExcalidraw(t.path) && t.saveError?.startsWith(CLASSIC_SAVE_FAILURE_PREFIX))) t.saveError = null;
}

/// A live flush or clean fresh-snapshot reconciliation confirms the uncertain push and saved buffer.
export function clearUnresolvedLiveSave(t: FileTab): void {
  const live = liveFileTabById(t.id) ?? t;
  live.unresolvedLivePush = false;
  endUnsavedMark(live, "written");
}

/// One live-session kind's whole integration with the classic save path.
///
/// Every member is required. A kind that fills only some of them is
/// indistinguishable at runtime from one whose sessions all answer no, so
/// the gap surfaces as a prompt that does not warn or a session that never
/// takes ownership back, with nothing to read. A member a kind has nothing
/// to do for is written here as a no-op, where the decision is visible.
export type LiveSessionKind = {
  save: DocSaveDelegate;
  /// Release `tabId`'s session, if this kind holds it. `immediate` skips
  /// the remount linger: tab close, rename rekey and file discard detach
  /// now, which also asks the server for a prompt flush.
  /// `leavingPath` says a rename is taking the tab from the path the
  /// session holds.
  release: (tabId: string, immediate: boolean, leavingPath?: boolean) => void;
  /// A resolution's request to the resolve route for `path` is out (`out`),
  /// a Reload's or an Overwrite's, or its answer has been dealt with. A kind
  /// that sends edits holds those of every session it has at that path
  /// meanwhile.
  resolving?: (path: string, out: boolean) => void;
  /// A move this page asked for, which was taking `source` (a file, or a
  /// folder with what is under it) away, has ended: followed, refused or
  /// failed (`ownMoveIsOut`). A kind whose session held the server's word
  /// that its file went while that move was on its way asks the server again
  /// where the session is still at a path under `source`.
  ownMoveEnded?: (source: string) => void;
  /// The version and object `tabId`'s session last heard the server at, or
  /// null where it holds the tab with nothing heard, or does not hold it. A
  /// tab that names no version of its own has shown none of what its session
  /// heard, so no resolution is sent for it (`chosenOnTab`).
  heard?: (tabId: string) => ChosenOver | null;
  /// The disk side `tabId`'s session's conflict named, its file time and its
  /// name, while it holds one: its time null over a file that is gone;
  /// undefined with no conflict or none named. What Overwrite disk decides
  /// over (`conflictDiskOf`).
  diskConflictAt?: (tabId: string) => ConflictDisk | undefined;
  /// A read of `path` named the disk side the server's conflict holds now:
  /// the sessions at the path take it as their freshest word of it.
  readConflictDisk?: (path: string, disk: ConflictDisk) => void;
  /// Does `tabId`'s session hold the tab's classic save? A document
  /// session answers true in every state until it has stopped for good,
  /// whatever its socket's state: it is the tab's one writer, and a write
  /// of the whole text beside it can double an edit. A drawing's session
  /// answers true while it is degraded by a CONNECTION outage that is
  /// still being retried (dead server), where the classic PUT is doomed
  /// and the buffer is left for the reattach diff-push.
  savePaused: (tabId: string) => boolean;
  /// Does `tabId`'s session hold state the DISK does not (unconfirmed
  /// edits, an in-flight push, or a confirmed-but-unflushed authority)?
  /// The force-reload prompt keys on this; for an attached tab
  /// `content === saved` only means "confirmed", not "on disk".
  unflushed: (tabId: string) => boolean;
  /// A classic PUT for `tabId` just landed on disk. A drawing's session
  /// degraded with its channel still up uses this to resync and take
  /// ownership of saves back, so there is one writer again instead of a
  /// session that stays degraded-classic for the rest of its life. A
  /// document session has nothing to do here: no classic write of its
  /// tab's text lands while it lives.
  fallbackSaved: (tabId: string) => void;
  /// `tabId` took the disk's content through a conflict's resolution, which
  /// runs no load: its buffer is the answer's, and the user discarded with
  /// it whatever of this window's the session still held for the buffer
  /// that went. A document session resets itself in every state and takes
  /// a snapshot, judged from the text the tab then has. A drawing's session
  /// ends its appState claim and drops the push it had queued. A load tells
  /// a session the same by releasing it while the tab loads.
  tookDisk: (tabId: string) => void;
  /// A Reload `tabId` asked for was answered with a version older than a
  /// later writer's change its session heard, and the person made no edit
  /// since the choice. A session that can keep the scene it heard, under a
  /// bound board that shows it, drops what of this window's it held for the
  /// scene the person gave up, as at `tookDisk`, puts the scene it heard on
  /// the tab, and answers true; the tab then takes nothing of the answer but
  /// its conflict's end. An answer of false, as with no board bound, leaves
  /// the tab to take the answer as at any Reload, its version included.
  keptPastReload?: (tabId: string) => boolean;
  /// `tabId` takes the answer of a disk conflict's resolution, which kept the
  /// text `took` names. A session that holds the tab's saves takes what the
  /// tab takes of it, its text and the base it names, through its own gate,
  /// settles the unsaved mark and a push in doubt by what it knows, and
  /// answers true; the classic adoption then does none of it. A drawing's
  /// session answers true for an Overwrite's answer where a board holds its
  /// scene, and keeps the scene and the conflict with the disk as its frames
  /// said them. An answer of false leaves the classic adoption standing.
  tookResolution: (tabId: string, answer: ResolvedText, took: ResolutionTook) => boolean;
  /// Optional first-document-attach choice handler. Only the owning
  /// session kind answers; classic and scene conflicts use their paths.
  firstAttachChoice?: (tabId: string, action: "reload" | "overwrite") => boolean;
};

const docSaveDelegates: DocSaveDelegate[] = [];
const docReleaseHooks: ((tabId: string, immediate: boolean, leavingPath?: boolean) => void)[] = [];
const docSavePausedQueries: ((tabId: string) => boolean)[] = [];
const docUnflushedQueries: ((tabId: string) => boolean)[] = [];
const docFallbackSavedHooks: ((tabId: string) => void)[] = [];
const docTookDiskHooks: ((tabId: string) => void)[] = [];
const keptPastReloadHooks: ((tabId: string) => boolean)[] = [];
const docResolvingHooks: ((path: string, out: boolean) => void)[] = [];
const ownMoveEndedHooks: ((source: string) => void)[] = [];
const sessionHeardQueries: ((tabId: string) => ChosenOver | null)[] = [];
const diskConflictQueries: ((tabId: string) => ConflictDisk | undefined)[] = [];
const readConflictDiskHooks: ((path: string, disk: ConflictDisk) => void)[] = [];
const docResolutionHooks: ((tabId: string, answer: ResolvedText, took: ResolutionTook) => boolean)[] = [];
const docFirstAttachChoices: ((tabId: string, action: "reload" | "overwrite") => boolean)[] = [];

/// Register a live-session kind, once per sync module at ITS module load.
/// A kind answers for the tab ids it holds and defers on the rest, so the
/// members run in registration order and the first non-classic answer wins.
export function registerLiveSessionKind(kind: LiveSessionKind): void {
  docSaveDelegates.push(kind.save);
  docReleaseHooks.push(kind.release);
  docSavePausedQueries.push(kind.savePaused);
  docUnflushedQueries.push(kind.unflushed);
  docFallbackSavedHooks.push(kind.fallbackSaved);
  docTookDiskHooks.push(kind.tookDisk);
  if (kind.keptPastReload) keptPastReloadHooks.push(kind.keptPastReload);
  if (kind.resolving) docResolvingHooks.push(kind.resolving);
  if (kind.ownMoveEnded) ownMoveEndedHooks.push(kind.ownMoveEnded);
  if (kind.heard) sessionHeardQueries.push(kind.heard);
  if (kind.diskConflictAt) diskConflictQueries.push(kind.diskConflictAt);
  if (kind.readConflictDisk) readConflictDiskHooks.push(kind.readConflictDisk);
  docResolutionHooks.push(kind.tookResolution);
  if (kind.firstAttachChoice) docFirstAttachChoices.push(kind.firstAttachChoice);
}

/// Receives a file's modified time (a nanosecond token) and, when known, its
/// size, as a save or a live session last wrote or read the file on disk. A
/// null or absent token is a disk state the reporter does not know.
type SavedStatSink = (
  path: string,
  mtimeNs: string | null | undefined,
  size: number | undefined,
) => void;

const savedStatSinks = new Set<SavedStatSink>();

/// Register a reader of saved file stats; the store registers its tree patch
/// at module load. Returns the unregister function.
export function registerSavedStatSink(sink: SavedStatSink): () => void {
  savedStatSinks.add(sink);
  return () => {
    savedStatSinks.delete(sink);
  };
}

/// Report the disk state a save's answer or a live session's frame names for
/// `path`.
export function noteSavedStat(
  path: string,
  mtimeNs: string | null | undefined,
  size: number | undefined,
): void {
  for (const sink of savedStatSinks) sink(path, mtimeNs, size);
}

export function isDocUnflushed(tabId: string): boolean {
  return docUnflushedQueries.some((q) => q(tabId));
}

/// Release a tab's live session, if any. Every registered hook runs (a
/// session module ignores tab ids it does not own). `immediate` skips the
/// remount linger: tab close, rename rekey, and file discard must detach
/// now (a detach also asks the server for a prompt flush).
export function releaseDocSessionForTab(tabId: string, immediate = false, leavingPath = false): void {
  for (const hook of docReleaseHooks) hook(tabId, immediate, leavingPath);
}

/// How many times a resolution let go of each tab's live session for the tab
/// to take a file no session holds, by tab id. A load does the same through
/// `loading`, which a mounted tab's host reads to let go of its session and
/// to take another once the load ends. Such a resolution changes nothing the
/// host's eligibility reads, so the host reads this count beside it.
const sessionRetakeCounts = $state<Record<string, number>>({});

/// The count above for `tabId`. Read in an effect, it re-runs the effect at
/// each such resolution.
export function sessionRetakes(tabId: string): number {
  return sessionRetakeCounts[tabId] ?? 0;
}

function noteSessionRetake(tabId: string): void {
  sessionRetakeCounts[tabId] = untrack(() => sessionRetakes(tabId)) + 1;
}

/// True while the tab's mirrored status says a live session has a channel
/// or is inside its first connect or reconnect grace, or holds a choice
/// open. The external-change banner and the missing-file probe stay quiet
/// in these states. It is not the whole of who owns the tab's saves:
/// `isDocSavePaused` is, and also asks the session itself, whose answer
/// covers `degraded`.
export function isDocAttached(t: FileTab): boolean {
  const s = t.doc?.state;
  return t.doc?.firstAttachChoice === true || s === "attached" || s === "connecting" || s === "reconnecting";
}

/// True when the classic autosave/PUT path must stay quiet for this tab:
/// the mirrored status says a session has it (`isDocAttached`), a previous
/// push is unresolved, or the tab's session says it holds the save. The
/// tab carries the unresolved claim across session release and object
/// replacement. The session is asked whatever the mirrored status reads:
/// a document session holds the save in every state until it has stopped
/// for good, and a drawing's while a connection outage is being retried.
export function isDocSavePaused(t: FileTab): boolean {
  if (isDocAttached(t)) return true;
  if (t.unresolvedLivePush) return true;
  return docSavePausedQueries.some((q) => q(t.id));
}

/// Mirror mutator for docSync's status/peers writes. Called from socket
/// callbacks (never effects); deduped so keystroke-scale frame traffic
/// does not wake reactive consumers spuriously.
export function setTabDocState(t: FileTab, doc: DocTabState | null): void {
  const was = t.doc?.state;
  if (doc === null) {
    if (t.doc !== undefined) t.doc = undefined;
    settleRemovalHeard(t, false);
    return;
  }
  if (t.doc && t.doc.state === doc.state && t.doc.peers === doc.peers &&
      t.doc.firstAttachChoice === doc.firstAttachChoice &&
      t.doc.choiceReason === doc.choiceReason && t.doc.answerTimedOut === doc.answerTimedOut &&
      t.doc.saveUnconfirmedReason === doc.saveUnconfirmedReason) return;
  t.doc = doc;
  settleRemovalHeard(t, was !== "attached" && doc.state === "attached");
}

/// Single source of truth for "send this tab's content to the
/// server". Both autosave and explicit saveTab funnel through here.
/// On the write conflict, opens the conflict dialog and returns; the
/// dialog's Reload / Overwrite buttons resolve the recovery. Any other
/// refusal is thrown as a failed save.
///
/// Format-specific pre-checks live here so the gate is uniform across
/// every save. Only a drawing is checked, since a scene that does not
/// parse is one the canvas cannot restore. Its refusal writes nothing and
/// sets `saveError`, not `error`: the tab keeps its editor so the text can
/// be fixed where it was typed, and a close asks before it throws the text
/// away, except a forced close and the window's teardown, which ask
/// nothing of any tab. Every other text file, a `.json` among them, is
/// written as typed, which is also how a live document session's
/// authority writes it; the JSON tree is where a `.json` that does not
/// parse is said.
///
/// A tab has one save running at a time. A call made while it runs marks
/// the tab to be saved again and answers with that running save, so every
/// caller's await ends where the save ends, the follow-up write included,
/// and reads the tab as the save left it; a save that fails fails each of
/// them.
function performSave(t: FileTab): Promise<SaveHold> {
  const running = savingTabs.get(t.id);
  if (running) {
    saveAgainAfterCurrent.add(t.id);
    return running;
  }
  const run = runSave(t);
  savingTabs.set(t.id, run);
  return run;
}

/// Why a save's last pass left the buffer unwritten without a reason on the
/// tab's save line: a live session refused the buffer, or the session's
/// connection outage paused the save.
type SaveHold = "refused" | "paused" | null;

async function runSave(t: FileTab): Promise<SaveHold> {
  savingTabActivity[t.id] = true;
  try {
    let held: SaveHold;
    do {
      saveAgainAfterCurrent.delete(t.id);
      held = await performSaveOnce(t);
    } while (saveAgainAfterCurrent.has(t.id) && isDirty(liveFileTabById(t.id) ?? t));
    return held;
  } finally {
    savingTabs.delete(t.id);
    delete savingTabActivity[t.id];
    saveAgainAfterCurrent.delete(t.id);
  }
}

async function performSaveOnce(t: FileTab): Promise<SaveHold> {
  if (t.loading) {
    t.error = "file is still loading";
    return null;
  }
  // A tab that mirrors a live session asks it first, in whatever state
  // the session is: the mirror is on the tab from the session's first
  // turn to its release. While the session owns the tab's saves,
  // confirmed edits are already on the authority, so "save" means "flush
  // to disk", never a PUT (the ConflictModal is unreachable while
  // attached). Delegates run in registration order; "classic" means "not
  // mine to answer, ask the next one", which a session that has stopped
  // owning saves also answers for a buffer the classic path may write.
  //
  // A document session owns the tab's saves until it has stopped for
  // good. A save it cannot complete is "held": nothing is written, the
  // session has marked the tab unsaved and said why on the save line,
  // and its own redial is what saves the text. It answers "classic" for
  // a save that was waiting when it stopped or was released, which the
  // path below then writes in this same call.
  //
  // A drawing's flush failure degrades its session, stops its pump and
  // waits a finite time for any in-flight push. An unresolved result
  // retains the buffer and reason; a positive answer permits the classic
  // path below with its latest flush token, and a successful classic
  // save then heals the session through the fallback-saved hook.
  //
  // A refusal holds a buffer that is not the tab's to write, whether or
  // not the session owns saves: nothing is written, and a session that
  // is still the tab's keeps its reason on the save line.
  //
  // Whether a session holds the tab's save is the registry's to say, by
  // the tab's id: the handed object can lack the mirror of one, as an
  // object a move has since replaced in the layout does. A tab with neither
  // a mirror nor a session that holds its save has no delegate to wait on.
  if (t.doc !== undefined || docSavePausedQueries.some((q) => q(t.id))) {
    for (const delegate of docSaveDelegates) {
      const r = await delegate(t);
      if (r === "classic") continue;
      if (r === "saved") {
        const live = liveFileTabById(t.id) ?? t;
        live.error = null;
        clearUnresolvedLiveSave(live);
        return null;
      }
      if (r === "unresolved") {
        withholdUnresolvedLiveSave(t);
        return null;
      }
      if (r === "held") return null;
      if (r === "refused") return "refused";
      break;
    }
  }
  // Everything below reads and writes the tab the layout holds NOW. The
  // delegate above can await for seconds, and any move in that window
  // replaces the tab object: the suppression gate would read a mirror
  // nothing updates any more, and the CAS token would be stamped where
  // the next save cannot find it.
  const live = liveFileTabById(t.id) ?? t;
  // A load that started while the delegate waited is the person's choice of
  // the file's text: the buffer is the load's, not the text the save was
  // asked for, and nothing is written.
  if (live.loading) return null;
  // The gate every classic write of a tab's text passes. A document
  // session that has not stopped for good holds the save whatever its
  // socket's state, and its delegate has answered for it above, so the
  // gate holds for a document only past its session's end: a push whose
  // outcome is unknown, or a mirror that still reads a choice open on a
  // session that stopped. A drawing's session holds it while a
  // dead-server outage is still being retried: a classic PUT would hit
  // the same unreachable server, and the edits live in the buffer (and
  // editorBuffer) for the reattach diff-push; a reachable degraded
  // drawing may PUT only after its prior push has a known outcome.
  //
  // A hold says why on the save line and leaves the tab unsaved. The
  // sentence is the one the session mirrored onto the tab for a save it
  // has not confirmed. A session that mirrors no sentence, as a
  // drawing's does, pauses with nothing said here.
  if (isDocSavePaused(live)) {
    if (live.unresolvedLivePush) withholdUnresolvedLiveSave(live);
    else if (live.doc?.saveUnconfirmedReason !== undefined) {
      withholdLiveSave(live, live.doc.saveUnconfirmedReason);
    }
    return "paused";
  }
  // A drawing's buffer must parse: a source-mode typo would otherwise
  // write a scene the canvas then refuses to restore.
  if (isExcalidraw(live.path)) {
    const reason = validateJsonBuffer(live.content);
    // A pass clears the reason at once, since the text parses, so a save
    // that then meets a conflict keeps no reason the text no longer has.
    // The hold stays until the write below lands.
    live.saveError = reason === null ? null : `${DRAWING_PARSE_FAILURE_PREFIX}${reason})`;
    if (reason !== null) {
      live.refusedUnwritten = true;
      return null;
    }
  }
  const path = live.path;
  const sourceContent = live.content;
  const stripOnSave = editorToolsPrefs.stripTrailingWhitespaceOnSave;
  const content = stripOnSave
    ? stripTrailingWhitespaceText(sourceContent)
    : sourceContent;
  const expectedMtimeNs = live.savedMtimeNs ?? null;
  const expectedMtime = live.savedMtime;
  const authorityVersion = live.authorityVersion ?? null;
  const authorityEpoch = live.authorityEpoch ?? null;
  // The tab's saved text, which the write names as the text it is based on,
  // hashed: the token is a timestamp, and a change to the file can keep it.
  // That text is what the tab's last load or accepted save left it, or what
  // the accepted save of another tab on the same file mirrored into it
  // (`mirrorToSiblings`). The mirror writes the text and not the token: on
  // the standalone surface a mirrored tab's save is still refused by its
  // older token wherever the other tab's write moved the file's time, and a
  // workspace's route takes a write whose base is the file's text whatever
  // time it names. Nothing is handed where nothing was loaded (the tab holds
  // no token and no session's version), for a write under Overwrite's choice,
  // or for a drawing in a workspace window, from which the route expects no
  // hash.
  const overwriting = overwritePending.has(live.id);
  const holdsToken = expectedMtimeNs !== null || expectedMtime !== null;
  const hashable = !overwriting && (usesStandaloneFiles() || !isExcalidraw(path));
  // A tab that holds a live session's version and no file time read the text
  // that session held where it held none, or took the version a session's
  // 503 write_unflushed named for the tab's own text. It names that text by
  // its hash with the version and object: a session judges the hash against
  // its own text, whatever file time it holds by then, and where no session
  // holds the path any more the files route judges it against the file, so
  // the file's own text takes the write and any other text, or no file, is
  // the write conflict. It does not create only, which a session refuses
  // whatever the write names. A tab already create-only stays so, as Save
  // here's write over a file that went must create it.
  const namesVersionBase = !holdsToken && authorityVersion !== null && hashable && live.createOnly !== true;
  // Any other write that holds no token for the file can name nothing of the
  // file it would replace, so it writes by Save here's rule whatever asks for
  // it (a close's save before it asks, Cmd+S, autosave, Overwrite of a refusal
  // that named no file time) and whether or not the tab is still missing its
  // file: create only, so a file that is there is met as the write conflict,
  // not replaced, and the tab stays create-only past it. Only Overwrite of a
  // refusal that named the file's time writes over a file, by that time, and
  // Overwrite of a refusal a live session made, which named the version of
  // the text it holds and no file time (the session holds none to name): the
  // write names that version, which says what it replaces, and a session
  // refuses every create only, so asking for one would refuse it for good.
  //
  // A tab that holds a token names the file by it and by its base, as any
  // save does, whatever its create-only reads (a Save here the gate held
  // keeps the tokens a later session judges the held push by). Create only
  // asks for an absent file and a token or a base hash names a file's, so a
  // write that carried both is one no file can meet: it is refused where the
  // tab's own file is there, and where none is.
  const overSession = overwriting && !holdsToken && authorityVersion !== null;
  const creating = !holdsToken && !overSession && !namesVersionBase;
  if (creating) live.createOnly = true;
  const loadedText = (holdsToken || namesVersionBase) && hashable ? live.saved : null;
  // What the tab holds as the request goes out. The answer is the tab's to
  // take only while the tab still holds it (`holdsWhatWasSentOver`).
  const sentOver: SentOver = {
    saved: live.saved,
    mtimeNs: expectedMtimeNs,
    mtime: expectedMtime,
    version: authorityVersion,
    epoch: authorityEpoch,
    missing: live.fileMissing !== null,
    loads: tabLoadVersions.get(live.id),
    replaced: tabBufferReplacements.get(live.id),
  };
  try {
    // The loaded text is an argument only of a save that has one, and the
    // create only of one that asks for it, so every other save is the same
    // request on both surfaces. The id of the session object is an argument
    // only of a save that holds one: it names the object the version was
    // read from, and a tab that holds none sends the request a server that
    // names no object expects.
    // A stale answer to a draft's write is decided by the drafts list, as
    // its read is.
    const r = await decidingStale(path, () =>
      creating
        ? api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion, loadedText, authorityEpoch, true)
        : authorityEpoch !== null
          ? api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion, loadedText, authorityEpoch)
          : loadedText === null
            ? api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion)
            : api.write(path, content, expectedMtimeNs, expectedMtime, authorityVersion, loadedText),
    );
    // Resolved again: the write is the second await a move can land in.
    const done = liveFileTabById(t.id) ?? live;
    // The answer is of the path the write went to. A tab a rename or a
    // promotion moved off that path while the write was on the wire takes
    // none of it, since what it names (the saved text, the token, the end of
    // the mark) is of that path's file and says nothing of the one the tab
    // is on now: the tab keeps its text, base and mark, reads unsaved, and
    // its next save writes its own path.
    if (done.path !== path) {
      // An Overwrite's choice this write was made under is answered, and the
      // tab, which takes none of the answer, goes on naming the base its text
      // descends from: its next save names that base at its own path, and the
      // file there decides it, never the choice's token alone.
      if (overwriting) overwritePending.delete(done.id);
      mirrorToSiblings(path, content, done.id);
      noteSavedStat(
        path,
        r.mtime_ns,
        r.authority_version == null ? new TextEncoder().encode(content).byteLength : undefined,
      );
      notify(`The save went to ${path}, which the tab left for ${done.path} while it saved. The tab keeps its text, unsaved at ${done.path}.`);
      return null;
    }
    // The answer is of the buffer the write was sent over. A tab that holds
    // another when it arrives takes none of it, and no other tab on the path
    // is handed the sent text from it: what the answer names is older or
    // newer than what the tab has read since, and nothing here can say
    // which. The write did reach the path, so the file's entry in the tree
    // takes its time, and an Overwrite's choice it was made under is
    // answered.
    if (!holdsWhatWasSentOver(done, sentOver)) {
      if (overwriting) overwritePending.delete(done.id);
      noteSavedStat(
        path,
        r.mtime_ns,
        r.authority_version == null ? new TextEncoder().encode(content).byteLength : undefined,
      );
      return null;
    }
    if (stripOnSave && content !== sourceContent && done.content === sourceContent) {
      done.content = content;
    }
    done.saved = content;
    done.savedMtime = r.mtime ?? null;
    done.savedMtimeNs = r.mtime_ns ?? null;
    done.authorityVersion = r.authority_version ?? null;
    done.authorityEpoch = r.authority_epoch ?? null;
    done.diskConflicted = r.disk_conflicted ?? false;
    done.diskConflictMtimeNs = undefined;
    done.diskConflictSide = undefined;
    done.error = null;
    done.refusedUnwritten = false;
    done.unresolvedLivePush = false;
    endUnsavedMark(done, "classic-save");
    done.fileMissing = null;
    // The saved text is the file's again, whichever write this is.
    overwritePending.delete(done.id);
    // An answer that names the file's time gives the tab a token.
    if (namesFileTime(r)) done.createOnly = false;
    // So a prompt for this tab has nothing left to ask. One can be open
    // here: a prompt nobody answered stays open while the tab's later saves
    // run.
    if (conflictDialog.tabId === done.id) dismissConflict();
    mirrorToSiblings(path, content, done.id);
    // An answer with no authority version comes from the disk path, which
    // writes the body as sent. A live session that takes the write stores
    // it in its own file form, so that answer names the time alone.
    noteSavedStat(
      path,
      r.mtime_ns,
      r.authority_version == null ? new TextEncoder().encode(content).byteLength : undefined,
    );
    for (const hook of docFallbackSavedHooks) hook(done.id);
    return null;
  } catch (e) {
    if (
      e instanceof ApiError &&
      (e.status === 409 || e.status === 428) &&
      apiErrorCode(e) === "write_conflict"
    ) {
      const current = liveFileTabById(t.id) ?? live;
      // The refusal is of the buffer the write was sent over. A tab that
      // holds another when it arrives is asked nothing and marked by nothing
      // of it: its next save names what it holds, and the file decides that
      // one. An Overwrite's choice the write was made under is answered.
      if (!holdsWhatWasSentOver(current, sentOver)) {
        if (overwriting) overwritePending.delete(t.id);
        return null;
      }
      if (current.saveError?.startsWith(CLASSIC_SAVE_FAILURE_PREFIX)) {
        current.saveError = null;
      }
      // A conflict answered to a write built under the choice ends it, and
      // the prompt below asks again. The refusal of a write built before the
      // click answers nothing of a choice that stands and opens no prompt:
      // the write that follows is Overwrite's and its own answer decides.
      // Where none follows (the buffer is the saved text again, or the tab
      // loads), nothing is said and the choice stands.
      if (overwriting) overwritePending.delete(t.id);
      else if (overwritePending.has(t.id)) return null;
      const data = e.data as WriteConflictBody | null;
      // A refusal for a file that is gone is not an external edit: the tab
      // says the file was moved or deleted and keeps the buffer, and no
      // prompt asks to reload a file that has nothing to read.
      const renames = renamesFollowed(t.id);
      if (await writeMetFileGone(path, data)) {
        // The read was of the path the write went to: a tab a move took from
        // it meanwhile is not missing the file it went with.
        const gone = liveFileTabById(t.id) ?? live;
        if (noFileReadSaysGone(gone.id, path, renames) && !gone.fileMissing) markTabFileMissing(gone.id);
        return null;
      }
      // A create only refused: a file took the name. The tab is no longer
      // missing its file; it meets that one as the write conflict below.
      if (creating) (liveFileTabById(t.id) ?? live).fileMissing = null;
      showConflict({
        kind: "classic",
        tabId: live.id,
        path: live.path,
        currentMtime: data?.current_mtime ?? null,
        currentMtimeNs: data?.current_mtime_ns ?? null,
        currentAuthorityVersion: data?.current_authority_version ?? null,
        currentAuthorityEpoch: data?.current_authority_epoch ?? null,
        diskConflicted: data?.disk_conflicted ?? false,
        // The disk side the session's conflict holds, as the refusal named it
        // by its time and its name: the dialog's Overwrite decides over that.
        diskMtimeNs: data?.disk_conflicted ? data.conflict_disk_mtime_ns : undefined,
        diskSide: data?.disk_conflicted ? data.conflict_disk_side : undefined,
      });
      return null;
    }
    // A live session took the write and could not write the file (503
    // write_unflushed): it holds the sent text at the version it names. The
    // tab names that text and version as its base, so its next save does not
    // meet its own write as the conflict, and stays marked unsaved, as the
    // file lacks the text. The save still failed, which the caller says. A
    // tab that holds another buffer than the one the write was sent over
    // names nothing of the answer.
    //
    // The answer carries out an Overwrite's choice the write was made under,
    // wherever the tab is now, and a tab that names the text it sent names
    // its base again: the choice ends either way, so the next save names the
    // hash of the tab's base, not the choice's token alone, which a file
    // another program wrote within one tick of that token would pass once
    // the session is gone.
    if (e instanceof ApiError && e.status === 503 && apiErrorCode(e) === "write_unflushed") {
      const data = e.data as { authority_version?: number | null; authority_epoch?: string | null } | null;
      const current = liveFileTabById(t.id) ?? live;
      const named = current.path === path && typeof data?.authority_version === "number" &&
        holdsWhatWasSentOver(current, sentOver);
      if (named) {
        current.saved = content;
        current.authorityVersion = data.authority_version;
        current.authorityEpoch = data.authority_epoch ?? null;
        current.unresolvedLiveSave = true;
        // The session holds the path and the tab's text at that version: a
        // create only, which a session refuses whatever it names, would meet
        // the tab's own write. The tab names that text by its version and
        // object from here, which stands in for the token it lacks.
        current.createOnly = false;
      }
      if (overwriting || named) overwritePending.delete(current.id);
    }
    // The draft is gone: the tab holds the only copy of what was typed, and
    // says so the way a tab whose file vanished does.
    if (e instanceof DraftGoneError) markFileMissing(liveFileTabById(t.id) ?? live);
    throw e;
  }
}

/// What a tab holds as a classic write of its text goes out: the base it
/// names (the saved text, the file's time, a session's version and object),
/// whether it is missing its file, and the count of its loads.
type SentOver = {
  saved: string;
  mtimeNs: string | null;
  mtime: number | null;
  version: number | null;
  epoch: string | null;
  missing: boolean;
  loads: number | undefined;
  replaced: number | undefined;
};

/// How many times a resolution's answer has replaced each tab's buffer, by
/// tab id. Such an install runs no load, so the count of loads does not
/// tell it, and it can put back the very saved text and token a write was
/// sent over.
const tabBufferReplacements = new Map<string, number>();

/// Whether `now` still holds the buffer a classic write was sent over, so
/// that write's answer is this tab's to take: its saved text, token and
/// version, the end of its marks and of its missing state. The request takes
/// a round trip, and the tab is not held for it.
///
/// It does not where the tab is loading, whose buffer is its load's; where
/// its saved text is another, which a load's install, a resolution, another
/// tab's save or a session put there; where a resolution's answer replaced
/// the buffer since, whatever text and token it put there, as the person's
/// choice of that text over the one the write carried; where it went missing
/// after the request went out, which the answer to a write sent before that
/// cannot take back; or where a load that began after it left the tab
/// another token or version, which is a read of the file installed over the
/// same saved text.
///
/// The token and the version alone say nothing: the frames of the write
/// itself move them before its answer where a drawing's session still has a
/// socket, and so does an Overwrite chosen while the request is out.
function holdsWhatWasSentOver(now: FileTab, sent: SentOver): boolean {
  if (now.loading || now.saved !== sent.saved) return false;
  if (tabBufferReplacements.get(now.id) !== sent.replaced) return false;
  if (now.fileMissing !== null && !sent.missing) return false;
  if (tabLoadVersions.get(now.id) === sent.loads) return true;
  return (now.savedMtimeNs ?? null) === sent.mtimeNs && now.savedMtime === sent.mtime &&
    (now.authorityVersion ?? null) === sent.version && (now.authorityEpoch ?? null) === sent.epoch;
}

/// The body of a write refused as the write conflict.
type WriteConflictBody = {
  current_mtime?: number | null;
  current_mtime_ns?: string | null;
  current_authority_version?: number | null;
  current_authority_epoch?: string | null;
  disk_conflicted?: boolean;
  /// The disk's file time the session's conflict holds, where a session
  /// refused the write because it holds one: null for a gone side.
  conflict_disk_mtime_ns?: string | null;
  /// That disk side's name, beside its time.
  conflict_disk_side?: string;
};

/// Whether a write refused as the write conflict met its file gone. The
/// server answers a conditional write to a missing file under a live root
/// with the conflict, and its body names the time on disk as null (it sends
/// `current_mtime` on every refusal, null when the file has none). A read of
/// the path then confirms the file is not there. A file that is back by the
/// read, or a read that fails another way, is an external edit.
async function writeMetFileGone(path: string, data: WriteConflictBody | null): Promise<boolean> {
  if (data === null || data.current_mtime !== null || data.current_mtime_ns != null) return false;
  if (data.current_authority_version != null || data.disk_conflicted) return false;
  try {
    await api.read(path);
    return false;
  } catch (e) {
    return isMissingFileError(e);
  }
}

/// Return null when `src` parses as JSON, otherwise the
/// JSON.parse error message. An empty / whitespace-only buffer is
/// accepted: a fresh file the user has not yet typed into is allowed
/// to round-trip empty.
function validateJsonBuffer(src: string): string | null {
  if (src.trim() === "") return null;
  try {
    JSON.parse(src);
    return null;
  } catch (e) {
    return (e as Error).message;
  }
}

/// Schedule (or reschedule) a save for `tab` in `pane`. Multiple
/// rapid calls coalesce: only the last one's timer fires.
export function scheduleAutosave(paneId: string, tabId: string): void {
  const existing = autosaveTimers.get(tabId);
  if (existing) clearTimeout(existing);
  const timer = setTimeout(async () => {
    autosaveTimers.delete(tabId);
    const node = layout.nodes[paneId];
    if (!node || node.kind !== "leaf") return;
    const found = findTabInPane(node, tabId);
    const t = found?.tab.kind === "file" ? found.tab : undefined;
    if (!t) return;
    if (t.loading || !isDirty(t)) return;
    // A tab whose live session holds its save writes nothing here: the
    // session saves it, by flush. The autosave effect already skips such
    // a tab; this re-check covers a change in the debounce window between
    // schedule and fire.
    if (isDocSavePaused(t)) return;
    try {
      await performSave(t);
    } catch (e) {
      // The save took a turn or more, so the object `t` is not necessarily
      // the one the layout holds any more; a message written on the old one
      // is never shown.
      const live = liveFileTabById(tabId) ?? t;
      live.saveError = classicSaveFailure(e);
    }
  }, AUTOSAVE_DEBOUNCE_MS);
  autosaveTimers.set(tabId, timer);
}

/// After a save, sync the new content into every other tab pointing
/// at the same path so the duplicate views don't drift. Skip tabs
/// that have their own dirty buffer (they have local edits the
/// user hasn't saved yet, and overwriting would silently destroy
/// work). Those stay divergent and the user can resolve manually;
/// the dirty dot already signals the divergence.
function mirrorToSiblings(path: string, content: string, originId: string): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const sib of allPaneTabs(node)) {
      if (sib.kind !== "file") continue;
      if (sib.id === originId) continue;
      if (sib.path !== path) continue;
      // A loading tab's buffer is its load's: the install replaces it in one
      // step, and a read that fails leaves it as it was, which a mirror
      // written meanwhile would not be.
      if (sib.loading) continue;
      // Honor an unsaved buffer in the sibling; don't clobber.
      if (holdsUnsavedText(sib)) continue;
      // A sibling whose file was gone holds text that may be its only copy.
      // Where this save wrote other text, the file is back under that text:
      // the sibling keeps it, no longer missing the file and marked unsaved
      // (`fileBackUnderText`), so its save meets this file as the conflict.
      if ((holdsMissingFileText(sib) || holdsGoneDraftText(sib)) && sib.content !== content) {
        sib.fileMissing = null;
        sib.error = null;
        withholdLiveSave(sib, FILE_BACK_REASON);
        continue;
      }
      // Attached siblings get their sync as authority updates; a mirror
      // write here would fork them from their confirmed shadow.
      if (isDocAttached(sib)) continue;
      // A document tab whose session has not stopped for good gets the
      // text from its authority in every state of that session, so the
      // gate of the classic write decides for it: what the classic path
      // may not write to the server it does not write into the editor,
      // where it would be an edit of that tab's to send. A drawing keeps
      // the rule above alone.
      if (!isExcalidraw(sib.path) && isDocSavePaused(sib)) continue;
      sib.content = content;
      sib.saved = content;
      sib.error = null;
      sib.fileMissing = null;
    }
  }
}

export function isMissingFileError(e: unknown): boolean {
  // An answer with a status says by it: a refusal whose words happen to say
  // "not found" (an access policy's, say) is not a missing file. Only an
  // error that came in a stream's frame (status 0) or with no answer is
  // read by its words.
  if (e instanceof ApiError && e.status !== 0) return e.status === 404;
  if (e instanceof DraftGoneError) return true;
  const msg = String((e as Error | null)?.message ?? e).toLowerCase();
  return (
    msg.includes("no such file") ||
    msg.includes("not found") ||
    msg.includes("os error 2") ||
    msg.includes("enoent")
  );
}

function missingFragment(content: string): string | null {
  const normalized = content
    .split(/\r?\n/)
    .map((line) => line.trim())
    .find((line) => line.length >= 8);
  if (!normalized) return null;
  return normalized.length > 80 ? normalized.slice(0, 80) : normalized;
}

function markFileMissing(t: FileTab): void {
  t.error = null;
  t.loading = false;
  t.fileMissing = {
    path: t.path,
    fragment: missingFragment(t.content || t.saved),
  };
  // An external-edit prompt has nothing left to ask of a file that is gone,
  // and its Reload would empty the tab. A live session's first-attach choice
  // is ended by the session itself when its file goes.
  if (conflictDialog.open && conflictDialog.tabId === t.id && conflictDialog.kind === "classic") {
    dismissConflict();
  }
}

/// Set of paths with unsaved changes across all panes. Used by the
/// file tree to surface the same dirty indicator the per-tab UI shows.
export function dirtyPaths(): Set<string> {
  const out = new Set<string>();
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "file" && isDirty(t)) out.add(t.path);
    }
  }
  return out;
}

// ---- serialization for URL-based persistence -----------------------------

// Tree-shaped serialized form. We store the layout as a recursive
// shape without IDs; restore generates fresh IDs. Tabs carry just
// enough to reconstruct each variant.
//   k: compact tab-kind discriminator. Legacy "s" settings and "h" health
//      entries are dropped on restore; current kinds are reconstructed below.
//   p,m,o only meaningful for files
//   a: active tab in this pane (one per pane)
//   f: focused pane (one per layout)
export type SerTab = {
  k?: "f" | "b" | "s" | "g" | "h" | "t" | "d" | "x";
  p?: string;
  /// The lifetime id of the draft `p` is a path of. Present for a draft's
  /// file alone, whose `p` is then the server's draft path.
  di?: string;
  n?: string;
  m?: Mode;
  a?: 1;
  o?: 1;
  /// Outline pane (left-side) visibility. Default off, so we only
  /// emit `ol: 1` when the user has opted the outline in.
  ol?: 1;
  /// Slides preview open flag. Omitted when closed.
  spo?: 1;
  /// Slides preview slide index. Emitted when preview is open or
  /// the stored index is non-zero.
  sp?: number;
  /// Slides preview mode. Omitted for regular preview.
  spm?: "p";
  /// Style toolbar visibility the user chose: `1` shown, `0` hidden.
  /// Omitted until they choose, so a restore lands on the restoring
  /// device's default.
  s?: 0 | 1;
  /// User-toggled read mode. Default is write; we only emit
  /// `r: 1` when the user explicitly flipped a tab into read
  /// mode so the common case keeps the hash short. fsWritable
  /// is NOT persisted (it's a disk property; refreshed on first
  /// loadTabContent).
  r?: 1;
  /// Persisted caret as `[from, to]`. Omitted when at offset 0 so
  /// fresh tabs keep the hash short. The active editor mirrors
  /// `tab.caret` here on every selection change.
  c?: [number, number];
  /// Syntax-highlight toggle. Default is "on" so we only emit
  /// `h: 0` when the user has explicitly disabled highlighting
  /// for this tab. Restores without the field land on default-on.
  h?: 0;
  /// Terminal PTY session id. Only emitted in the per-window
  /// session payload, never in the shareable URL hash.
  tsid?: string;
  /// Terminal was created through the HTTP control channel; restart
  /// uses the server-side restart endpoint.
  tc?: 1;
  /// Terminal broadcast group. Emitted only when non-default so a
  /// reattach after reload keeps the terminal in its group (and the
  /// SPA group stays consistent with the server's per-session tab_group).
  tg?: string;
  /// Shell profile id the terminal was opened with. Emitted only when set, so
  /// a tab on the default profile keeps the hash short. Deliberately its own
  /// key rather than riding `spawnCommand`, which is one-shot and never
  /// serialized: a reload must reopen the tab on the shell the user picked.
  tp?: string;
  /// Negotiated keyboard-protocol snapshot (modifyOtherKeys / kitty
  /// flags). Emitted only for a live session with non-default state so
  /// Shift+Enter -> newline survives a reload reattaching to a long-lived
  /// agent. See `TerminalTab.keyboardProtocol`.
  kp?: SerializedKeyboardProtocolState;
  /// Valid only beside kp and the session id that owns it.
  kpg?: number;
  /// Rich Prompt per-terminal draft path (<draftsDir>/<name>/draft.md). Persisted
  /// so a reload rebinds the per-terminal Rich Prompt draft + the close
  /// cleanup deletes the right draft folder. Per-window session payloads only.
  rpd?: string;
  /// The lifetime id of the draft `rpd` is a path of, as `di` is for `p`.
  rpi?: string;
  /// Rich Prompt composer caret as `[from, to]`. Omitted at offset 0 (the
  /// fresh-composer default). Per-window session payloads only, like `rpd`
  /// (the caret indexes into the draft the same payload carries).
  rpc?: [number, number];
  /// Rich Prompt bubble drag-resized height in px. Omitted at the default
  /// auto height. Per-window session payloads only.
  rph?: number;
  /// Rich Prompt in-flight message (id + phase) so a queued message survives a
  /// window reload (GAP 2 / the reload contract): on reattach it is re-proved
  /// against the `session` frame's `queued_prompt_ids` (still queued → re-lock +
  /// re-show with position; drained → clear). Only the actionable in-flight
  /// phases ("sent"/"queued") are persisted. Per-window session payloads only.
  pp?: { id: string; ph: "sent" | "queued" };
  /// Rich Prompt bubble was visible -- reshow it on reload so a restored queued
  /// message is actionable without re-toggling Cmd+Shift+P. Session payloads only.
  rpv?: 1;
  /// Rich Prompt bubble's style toolbar was shown -- a reload shows it again,
  /// as a file tab's `s` keeps its toolbar. Session payloads only.
  rpt?: 1;
  /// Team Work spawn-agents dialog config draft for a pending LEAD terminal, so
  /// a reload reopens the dialog with exactly what the user was editing. Stored
  /// verbatim (the session blob isn't size-constrained like the URL hash).
  /// Per-window session payloads ONLY -- kept out of the shareable URL hash since
  /// a member's `env` can carry secrets. See `TerminalTab.teamWorkPending`.
  twk?: TeamDialogConfig;
  /// Graph tab state. `gm` and `gs` are read, never written: the mode and
  /// the scope id a tab carried when a graph could be the filesystem's or
  /// a language's, or scoped to a node.
  gm?: "s" | "f" | "l";
  gs?: string;
  gd?: number;
  gi?: 1;
  gf?: string;
  /// Expanded directory paths for the filesystem spine (graph expand /
  /// collapse). Workspace-relative; the root ("") is always expanded and
  /// omitted. Absent when nothing beyond the root is open.
  ge?: string[];
  gp?: string;
  /// Persisted live selection: `gn` is the last-tapped graph node id,
  /// `gnl` is the cached human-readable label so the tab title renders
  /// before graph data finishes reloading.
  gn?: string;
  gnl?: string;
  /// Browser tab state.
  bi?: 1;
  /// Per-tab File Browser view state. Selection (`bs`), workspace-info-
  /// showing flag (`bd`), expanded directory paths (`be`), and scroll
  /// offset (`bsc`). All optional; absence means default state.
  bs?: string;
  bp?: string;
  bo?: "name" | "kind" | "size" | "modified";
  br?: 1;
  bsel?: string[];
  bd?: 1;
  be?: string[];
  bsc?: number;
  /// Per-tab inspector / outline widths. `iw` covers every inspector;
  /// `ow` is FileTab only (outline pane). Emitted
  /// only when set so single-tab hashes stay clean.
  iw?: number;
  ow?: number;
  /// DashboardTab carousel slide cursor. 0 (the About slide, the
  /// default) is omitted to keep the hash compact.
  cs?: number;
  /// Selected indexing directory. Empty string is the workspace root.
  dsi?: string;
  /// Directories opened on the Search slide. The root is always open and
  /// omitted. Absent when nothing below it is open.
  de?: string[];
  /// DashboardTab disabled slot indices. Omitted when empty (all slots
  /// enabled, the default).
  ds?: number[];
  /// DashboardTab auto-rotate flag. Omitted when true (the default);
  /// emitted as false when the tab opted out of auto-rotation.
  ar?: boolean;
  /// Stable extension id. The authenticated entry URL is intentionally never
  /// serialized; it is resolved from the process-local catalog after restore.
  xi?: string;
};
export type SerFocusColor = "b" | "o" | "g" | "p" | "y";
export type SerHybridTheme = "d" | "l";
export type SerLeaf = {
  k: "l";
  t: SerTab[];
  f?: 1;
  wc?: SerFocusColor;
  pc?: SerFocusColor;
  /// Per-pane Hybrid side state.
  /// `t`: side A tabs.
  /// `bt`: side B tabs.
  /// `ht`: per-Hybrid theme override.
  /// `sb`: `1` when side B is visible.
  /// `bm` / `hb`: legacy config-back hints, ignored on restore.
  ht?: SerHybridTheme;
  sb?: 1;
  bm?: 1;
  bt?: SerTab[];
  hb?: SerHybridTheme;
};
export type SerSplit = {
  k: "s";
  d: "r" | "c";
  a: SerNode;
  b: SerNode;
  r?: number;
  wc?: SerFocusColor;
};
export type SerNode = SerLeaf | SerSplit;

type PaneModeConflictFieldPartition = {
  readonly included: readonly string[];
  readonly excluded: readonly string[];
};

/// Closed declaration of the serialized fields that do and do not belong to
/// Hybrid Nav's conflict domain. The comparator validates runtime keys against
/// these partitions before reading the included fields, so an unclassified
/// future field fails closed instead of silently acquiring semantics.
export const paneModeConflictFieldSets = {
  node: {
    included: ["k", "d", "r", "a", "b", "t", "bt", "sb", "f"],
    excluded: ["wc", "pc", "ht", "bm", "hb"],
  },
  tabs: {
    f: {
      // `di` is identity with `p`: one draft path under two lifetime ids
      // names two files.
      included: ["k", "a", "p", "di"],
      excluded: ["m", "o", "ol", "spo", "sp", "spm", "s", "r", "c", "h", "iw", "ow"],
    },
    t: {
      included: ["k", "a", "n", "tg", "tsid"],
      // `tp` is excluded for the same reason as `tc`: it is spawn provenance,
      // not identity. Which shell a tab was opened with does not make two
      // layouts semantically different -- `tsid` already identifies the live
      // PTY, and a session's shell cannot change without a restart.
      excluded: ["tc", "tp", "kp", "kpg", "rpd", "rpi", "rpc", "rph", "pp", "rpv", "rpt", "twk", "o", "iw"],
    },
    s: { included: ["k", "a"], excluded: [] },
    h: { included: ["k", "a"], excluded: [] },
    g: {
      included: ["k", "a"],
      excluded: ["gm", "gs", "gd", "gi", "gf", "ge", "gp", "gn", "gnl", "iw"],
    },
    b: {
      included: ["k", "a"],
      excluded: ["bi", "bs", "bd", "be", "bsc", "iw", "bp", "bo", "br", "bsel"],
    },
    d: { included: ["k", "a"], excluded: ["cs", "ds", "ar", "dsi", "de", "iw"] },
    x: { included: ["k", "a", "xi"], excluded: ["n"] },
  },
} as const;

function paneModeFieldsAreClassified(
  value: object,
  partition: PaneModeConflictFieldPartition,
): boolean {
  const declared = new Set([...partition.included, ...partition.excluded]);
  return Object.keys(value).every((field) => declared.has(field));
}

function paneModeTabKind(tab: SerTab): NonNullable<SerTab["k"]> {
  return tab.k ?? "f";
}

function paneModeIncludedTabFieldEqual(
  field: string,
  kind: NonNullable<SerTab["k"]>,
  baseline: SerTab,
  incoming: SerTab,
): boolean {
  if (field === "k") return paneModeTabKind(baseline) === paneModeTabKind(incoming);
  if (field === "a") return (baseline.a === 1) === (incoming.a === 1);
  if (field === "p") return (baseline.p ?? "") === (incoming.p ?? "");
  if (field === "di") return (baseline.di ?? "") === (incoming.di ?? "");
  if (field === "xi") {
    return (baseline.xi?.trim() ?? "") === (incoming.xi?.trim() ?? "");
  }
  if (field === "n" && kind === "t") {
    return (
      (baseline.n?.trim() || "Terminal") ===
      (incoming.n?.trim() || "Terminal")
    );
  }
  if (field === "tg" && kind === "t") {
    return (
      (baseline.tg?.trim() || DEFAULT_TERMINAL_GROUP) ===
      (incoming.tg?.trim() || DEFAULT_TERMINAL_GROUP)
    );
  }
  if (field === "tsid" && kind === "t") {
    // A just-attached terminal gains its settled id without becoming a new
    // inventory item. Once both sides have ids, identity changes are real.
    return !baseline.tsid || !incoming.tsid || baseline.tsid === incoming.tsid;
  }
  return false;
}

function paneModeTabsSemanticallyEqual(
  baseline: readonly SerTab[],
  incoming: readonly SerTab[],
): boolean {
  if (baseline.length !== incoming.length) return false;
  return baseline.every((left, index) => {
    const right = incoming[index]!;
    const kind = paneModeTabKind(left);
    if (kind !== paneModeTabKind(right)) return false;
    const partition = paneModeConflictFieldSets.tabs[kind];
    if (
      !paneModeFieldsAreClassified(left, partition) ||
      !paneModeFieldsAreClassified(right, partition)
    ) {
      return false;
    }
    return partition.included.every((field) =>
      paneModeIncludedTabFieldEqual(field, kind, left, right),
    );
  });
}

function paneModeNodesSemanticallyEqual(
  baseline: SerNode,
  incoming: SerNode,
): boolean {
  const partition = paneModeConflictFieldSets.node;
  if (
    !paneModeFieldsAreClassified(baseline, partition) ||
    !paneModeFieldsAreClassified(incoming, partition) ||
    baseline.k !== incoming.k
  ) {
    return false;
  }
  return partition.included.every((field) => {
    if (field === "k") return true;
    if (field === "d") {
      return baseline.k !== "s" || baseline.d === (incoming as SerSplit).d;
    }
    if (field === "r") {
      return (
        baseline.k !== "s" ||
        (baseline.r ?? 0.5) === ((incoming as SerSplit).r ?? 0.5)
      );
    }
    if (field === "a") {
      return (
        baseline.k !== "s" ||
        paneModeNodesSemanticallyEqual(baseline.a, (incoming as SerSplit).a)
      );
    }
    if (field === "b") {
      return (
        baseline.k !== "s" ||
        paneModeNodesSemanticallyEqual(baseline.b, (incoming as SerSplit).b)
      );
    }
    if (field === "t") {
      return (
        baseline.k !== "l" ||
        paneModeTabsSemanticallyEqual(baseline.t, (incoming as SerLeaf).t)
      );
    }
    if (field === "bt") {
      return (
        baseline.k !== "l" ||
        paneModeTabsSemanticallyEqual(
          baseline.bt ?? [],
          (incoming as SerLeaf).bt ?? [],
        )
      );
    }
    if (field === "sb") {
      return (
        baseline.k !== "l" ||
        (baseline.sb === 1) === ((incoming as SerLeaf).sb === 1)
      );
    }
    if (field === "f") {
      return (
        baseline.k !== "l" ||
        (baseline.f === 1) === ((incoming as SerLeaf).f === 1)
      );
    }
    return false;
  });
}

export function paneModeLayoutsSemanticallyEqual(
  baseline: SerNode | null,
  incoming: SerNode | null,
): boolean {
  if (!baseline || !incoming) return baseline === incoming;
  return paneModeNodesSemanticallyEqual(baseline, incoming);
}

function clonePaneModeRemoteLayout(layout: SerNode | null): SerNode | null {
  return layout ? (JSON.parse(JSON.stringify(layout)) as SerNode) : null;
}

function markPaneModeStale(): void {
  paneMode.stale = true;
}

/// Screen an authoritative remote layout against the fixed entry snapshot.
/// Once stale, every subsequent snapshot replaces the pending value, including
/// a snapshot that happens to resemble the original baseline.
///
/// A tmux window's transaction never replaces the live tree, so nothing a
/// remote writes there conflicts with it: tmux's layout, and a peer's copy of
/// it, apply at once.
export function paneModeDeferRemoteLayout(incoming: SerNode | null): boolean {
  if (!paneMode.active || paneMode.tmux) return false;
  if (paneMode.stale) {
    paneMode.pendingRemoteLayout = clonePaneModeRemoteLayout(incoming);
    return true;
  }
  if (paneModeLayoutsSemanticallyEqual(paneMode.entryLayout, incoming)) {
    return false;
  }
  markPaneModeStale();
  paneMode.pendingRemoteLayout = clonePaneModeRemoteLayout(incoming);
  return true;
}

/// Authoritative terminal metadata callers invoke this only after detecting
/// and applying a settled live-pair change to `tab`. It never manufactures a
/// pending session snapshot. A tmux window's commit keeps the live tabs, and
/// with them the change. A tab the live tree does not hold, such as a staged
/// terminal settling its name, is the draft's alone, and the commit adopts
/// it with the change.
export function paneModeMarkStaleForAuthoritativeMetadata(tab: TerminalTab): void {
  if (!paneMode.active || paneMode.tmux) return;
  if (!allTerminalTabs().some((live) => live.id === tab.id)) return;
  markPaneModeStale();
}

function serializeFocusColor(color: FocusColor | undefined): { wc?: SerFocusColor } {
  if (color === "blue") return { wc: "b" };
  if (color === "orange") return { wc: "o" };
  if (color === "green") return { wc: "g" };
  if (color === "pink") return { wc: "p" };
  if (color === "grey") return { wc: "y" };
  return {};
}

function restoreFocusColor(color: SerFocusColor | undefined): FocusColor {
  if (color === "o") return "orange";
  if (color === "g") return "green";
  if (color === "p") return "pink";
  if (color === "y") return "grey";
  return "blue";
}

/// Expanded directory paths for a graph tab, excluding the always-open
/// root. Used to serialize the filesystem-spine expand/collapse state.
function graphExpandedList(expanded: Record<string, boolean>): string[] {
  return Object.keys(expanded).filter((k) => k && expanded[k]);
}

/// Rebuild a graph tab's expanded set from its serialized path list. The
/// root ("") is always expanded.
function graphExpandedFromList(
  list: string[] | undefined,
): Record<string, boolean> {
  const map: Record<string, boolean> = { "": true };
  if (Array.isArray(list)) {
    for (const p of list) if (typeof p === "string" && p) map[p] = true;
  }
  return map;
}

function encodeGraphTabFilters(f: GraphFilters): string {
  // The leading `2` is a version sentinel so the decoder can tell a
  // legacy payload (no prefix; missing `d`/`s` default ON) from a
  // current payload (prefix present; missing `d`/`s` mean explicit OFF).
  return [
    "2",
    f.link ? "l" : "",
    f.tag ? "t" : "",
    f.mention ? "m" : "",
    f.language ? "a" : "",
    f.img ? "i" : "",
    f.folder ? "f" : "",
    f.markdown ? "d" : "",
    f.source ? "s" : "",
  ].join("");
}

function decodeGraphTabFilters(s: string | undefined): GraphFilters {
  const src = s ?? "2ltmaifds";
  // A leading `2` marks the current payload format. Without it the
  // payload is from an older session and `markdown` / `source` default
  // ON; with it, missing chars are explicit OFF.
  const isV2 = src.startsWith("2");
  return {
    link: src.includes("l"),
    tag: src.includes("t"),
    mention: src.includes("m"),
    language: src.includes("a"),
    img: src.includes("i"),
    folder: src.includes("f"),
    markdown: isV2 ? src.includes("d") : true,
    source: isV2 ? src.includes("s") : true,
  };
}

/// "Copy link to graph": the launcher serializes a graph tab to a
/// `chan://graph?...` URL that reproduces the view when opened from a
/// markdown file. A custom-scheme URL survives a paste into markdown
/// intact and is trivial to detect on a link click. Round-trips
/// scope / depth / mode / filters / selection via `parseGraphLink`.
export const GRAPH_LINK_PREFIX = "chan://graph?";

export function graphLinkFor(tab: GraphTab): string {
  const params = new URLSearchParams();
  // `s` and `m` are the scope and mode a link named when a graph could be
  // scoped. A link without `s` is refused, here and by the release before
  // this one, so both are still written, as the only values left.
  params.set("s", "workspace");
  if (tab.depth !== 1) params.set("d", String(tab.depth));
  params.set("m", "s");
  params.set("f", encodeGraphTabFilters(tab.filters));
  if (tab.selectedNodeId != null) params.set("n", tab.selectedNodeId);
  // One `e` per opened directory: a directory's depth is the tree's
  // state, so a link without it would open on a closed tree.
  for (const dir of graphExpandedList(tab.expanded)) params.append("e", dir);
  return `${GRAPH_LINK_PREFIX}${params.toString()}`;
}

export type ParsedGraphLink = {
  depth: number;
  filters: GraphFilters;
  selectedNodeId: string | null;
  expanded: Record<string, boolean>;
};

/// Parse a `chan://graph?...` link back into the fields needed to open a
/// graph tab. Returns null when the string is not a graph link or carries
/// no `s`, which every link is written with. Lenient on the rest: missing
/// depth -> 1, missing filters -> all-on (decodeGraphTabFilters default).
/// A link whose `s` names a scope of its own reads as the workspace with
/// that scope's node selected.
export function parseGraphLink(link: string): ParsedGraphLink | null {
  const trimmed = link.trim();
  if (!trimmed.startsWith(GRAPH_LINK_PREFIX)) return null;
  let params: URLSearchParams;
  try {
    params = new URLSearchParams(trimmed.slice(GRAPH_LINK_PREFIX.length));
  } catch {
    return null;
  }
  const scopeId = params.get("s");
  if (!scopeId) return null;
  const depthRaw = params.get("d");
  const depth = depthRaw ? Number.parseInt(depthRaw, 10) : 1;
  const one = oneGraphOf(
    scopeId,
    params.get("n"),
    graphExpandedFromList(params.getAll("e")),
  );
  return {
    depth: Number.isFinite(depth) && depth > 0 ? depth : 1,
    filters: decodeGraphTabFilters(params.get("f") ?? undefined),
    selectedNodeId: one.select,
    expanded: one.expanded,
  };
}

/// A file tab's path as a layout saves it: a draft's as the server's path
/// with its lifetime id beside it, never the marked client string.
function serPathOf(path: string): Pick<SerTab, "p" | "di"> {
  const saved = persistedPath(path);
  return saved.d ? { p: saved.p, di: saved.d } : { p: saved.p };
}

/// The client path a saved file tab restores to. Empty for an entry that is
/// refused: a marked string where a saved layout holds a path.
function pathOfSer(sertab: SerTab): string {
  return revivedPath({ p: sertab.p ?? "", d: sertab.di }) ?? "";
}

function serPromptDraftOf(path: string): Pick<SerTab, "rpd" | "rpi"> {
  const saved = persistedPath(path);
  return saved.d ? { rpd: saved.p, rpi: saved.d } : { rpd: saved.p };
}

function promptDraftOfSer(
  ser: Pick<SerTab, "rpd" | "rpi"> | undefined,
): string | undefined {
  if (!ser?.rpd) return undefined;
  return revivedPath({ p: ser.rpd, d: ser.rpi }) ?? undefined;
}

/// Walk the layout starting at `nodeId`, producing a serializable tree.
function serializeTab(
  t: Tab,
  isActive: boolean,
  opts: SerializeLayoutOptions,
): SerTab {
  const active = isActive ? { a: 1 as const } : {};
  if (t.kind === "terminal") {
    return {
      k: "t",
      n: terminalTabName(t),
      ...(t.inspectorOpen ? { o: 1 as const } : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      ...(terminalTabGroup(t) !== DEFAULT_TERMINAL_GROUP
        ? { tg: terminalTabGroup(t) }
        : {}),
      ...(t.profile ? { tp: t.profile } : {}),
      ...(opts.terminalSessions && t.terminalSessionId
        ? {
            tsid: t.terminalSessionId,
            ...(t.controlledTerminal ? { tc: 1 as const } : {}),
            ...(() => {
              const kp = serializeKeyboardProtocolState(t.keyboardProtocol);
              const kpg = t.keyboardProtocolGeneration;
              return kp ? {
                kp,
                ...(isTerminalKeyboardProtocolGeneration(kpg) ? { kpg } : {}),
              } : {};
            })(),
          }
        : {}),
      ...(opts.terminalSessions && t.richPromptDraftPath
        ? serPromptDraftOf(t.richPromptDraftPath)
        : {}),
      // Rich Prompt composer caret + drag-resized height. The caret is
      // skipped at offset 0 (the fresh-composer default) so terminal
      // payloads stay compact, mirroring the file-tab `c` field.
      ...(opts.terminalSessions &&
      t.richPromptCaret &&
      (t.richPromptCaret.from !== 0 || t.richPromptCaret.to !== 0)
        ? {
            rpc: [t.richPromptCaret.from, t.richPromptCaret.to] as [
              number,
              number,
            ],
          }
        : {}),
      ...(opts.terminalSessions && t.richPromptHeight && t.richPromptHeight > 0
        ? { rph: Math.round(t.richPromptHeight) }
        : {}),
      // Persist a QUEUED Rich Prompt message (id + phase) + bubble visibility
      // so it survives a reload (GAP 2). Only "queued" (acked + in the queue)
      // is persisted: "sent" is a sub-300ms pre-ack transient, and terminal
      // phases resolve before any save. On reattach it's re-proved against the
      // session frame's queued_prompt_ids (kept+positioned, or cleared).
      ...(opts.terminalSessions && t.pendingPrompt?.phase === "queued"
        ? { pp: { id: t.pendingPrompt.id, ph: "queued" as const } }
        : {}),
      ...(opts.terminalSessions && isRichPromptVisible(t.id) ? { rpv: 1 as const } : {}),
      ...(opts.terminalSessions && isRichPromptToolbarOpen(t.id) ? { rpt: 1 as const } : {}),
      // Pending Team Work dialog config: session payloads only (never the
      // shareable URL hash). Reopens the dialog with the user's in-progress
      // config on reload.
      ...(opts.terminalSessions && t.teamWorkPending ? { twk: t.teamWorkPending } : {}),
      ...active,
    };
  }
  if (t.kind === "graph") {
    return {
      k: "g",
      ...(t.depth !== 1 ? { gd: t.depth } : {}),
      ...(t.inspectorOpen ? { gi: 1 as const } : {}),
      gf: encodeGraphTabFilters(t.filters),
      ...(graphExpandedList(t.expanded).length
        ? { ge: graphExpandedList(t.expanded) }
        : {}),
      // The workspace's own node has the id "", so both are written
      // whenever they are set, not whenever they are truthy.
      ...(t.pendingSelectId != null ? { gp: t.pendingSelectId } : {}),
      // Persist the live selection so reload restores both the selected
      // node and the selection-driven tab title before data reloads.
      ...(t.selectedNodeId != null ? { gn: t.selectedNodeId } : {}),
      ...(t.selectedNodeLabel ? { gnl: t.selectedNodeLabel } : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      ...active,
    };
  }
  if (t.kind === "browser") {
    const expanded = t.expanded?.filter((p) => p.length > 0) ?? [];
    return {
      k: "b",
      ...(t.inspectorOpen ? { bi: 1 as const } : {}),
      ...(t.selected ? { bs: t.selected } : {}),
      ...(t.directory !== undefined ? { bp: t.directory } : {}),
      ...(t.browserSort ? { bo: t.browserSort } : {}),
      ...(t.browserDescending ? { br: 1 as const } : {}),
      ...(t.selectedPaths?.length ? { bsel: [...t.selectedPaths] } : {}),
      ...(t.showWorkspace ? { bd: 1 as const } : {}),
      ...(expanded.length > 0 ? { be: expanded } : {}),
      ...(t.scroll && t.scroll > 0 ? { bsc: Math.round(t.scroll) } : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      ...active,
    };
  }
  if (t.kind === "dashboard") {
    return {
      k: "d",
      ...(typeof t.indexingSelectedId === "string" ? { dsi: t.indexingSelectedId } : {}),
      ...(t.indexingExpanded && t.indexingExpanded.length > 0
        ? { de: [...t.indexingExpanded] }
        : {}),
      ...(t.inspectorWidth && t.inspectorWidth > 0
        ? { iw: Math.round(t.inspectorWidth) }
        : {}),
      // Persist the carousel slide so reload restores the user to the
      // slide they were on. Skip at default (0) to keep the hash short.
      ...(typeof t.carouselSlide === "number" && t.carouselSlide > 0
        ? { cs: t.carouselSlide }
        : {}),
      // Persist the disabled slot set; omit when empty (all-on default).
      ...(t.disabledSlots && t.disabledSlots.length > 0
        ? { ds: t.disabledSlots }
        : {}),
      // Persist the auto-rotate opt-out; omit when on (the default).
      ...(t.autoRotate === false ? { ar: false } : {}),
      ...active,
    };
  }
  if (t.kind === "extension") {
    return {
      k: "x",
      xi: t.extensionId,
      n: t.title,
      ...active,
    };
  }
  // Only file tabs left; omit `k:"f"` since `"f"` is the default.
  // Skip the caret field when it sits at the doc start. New tabs
  // (and never-focused restored tabs) have caret==undefined; only
  // emit it when the user has moved off offset 0.
  const c =
    t.caret && (t.caret.from !== 0 || t.caret.to !== 0)
      ? { c: [t.caret.from, t.caret.to] as [number, number] }
      : {};
  const slidePreview = t.slidePreview;
  return {
    ...serPathOf(t.path),
    m: t.mode,
    ...active,
    ...(t.inspectorOpen ? { o: 1 as const } : {}),
    ...(t.outlineOpen ? { ol: 1 as const } : {}),
    ...(slidePreview?.open ? { spo: 1 as const } : {}),
    ...(slidePreview && (slidePreview.open || slidePreview.index > 0)
      ? { sp: clampSlidePreviewIndex(slidePreview.index) }
      : {}),
    ...(slidePreview?.open && slidePreview.mode === "play"
      ? { spm: "p" as const }
      : {}),
    ...(t.styleToolbarOpen === null ? {} : { s: t.styleToolbarOpen ? (1 as const) : (0 as const) }),
    ...(t.readMode ? { r: 1 as const } : {}),
    ...(t.syntaxHighlight ? {} : { h: 0 as const }),
    ...(t.inspectorWidth && t.inspectorWidth > 0
      ? { iw: Math.round(t.inspectorWidth) }
      : {}),
    ...(t.outlineWidth && t.outlineWidth > 0
      ? { ow: Math.round(t.outlineWidth) }
      : {}),
    ...c,
  };
}

function serializeHybridTheme(
  theme: HybridTheme | undefined,
): SerHybridTheme | undefined {
  if (theme === "dark") return "d";
  if (theme === "light") return "l";
  return undefined;
}

function serializeNode(
  nodeId: string,
  opts: SerializeLayoutOptions,
): SerNode | null {
  const n = layout.nodes[nodeId];
  if (!n) return null;
  if (n.kind === "leaf") {
    const serializeSide = (tabs: Tab[], activeId: string | null): SerTab[] =>
      tabs.map((t) => {
        if (t.kind === "terminal") {
          opts.cliReloadBits?.push(t.cliReloadNotice ? 2 : t.cliCommandPending ? 1 : 0);
        }
        return serializeTab(t, t.id === activeId, opts);
      });
    const tabs = serializeSide(n.tabs, n.activeTabId);
    const bTabs = serializeSide(n.bTabs ?? [], n.bActiveTabId ?? null);
    const out: SerLeaf = {
      k: "l",
      t: tabs,
      ...(n.id === layout.activePaneId ? { f: 1 as const } : {}),
    };
    const ht = serializeHybridTheme(n.theme);
    if (ht) out.ht = ht;
    if (bTabs.length > 0) out.bt = bTabs;
    if (paneSide(n) === "b") out.sb = 1;
    return out;
  }
  const a = serializeNode(n.a, opts);
  const b = serializeNode(n.b, opts);
  if (!a || !b) return null;
  // Only emit `r` if the split has been resized off the 50/50
  // default. Tiny rounding kindness so the URL hash stays short.
  const rRound = Math.round(n.ratio * 1000) / 1000;
  const rField = Math.abs(rRound - 0.5) > 0.001 ? { r: rRound } : {};
  return { k: "s", d: n.direction === "row" ? "r" : "c", a, b, ...rField };
}

/// Snapshot of the layout for persistence in the URL hash. Returns
/// `null` for a single empty blue pane, so we
/// don't litter the URL when there's nothing to save.
type SerializeLayoutOptions = {
  terminalSessions?: boolean;
  cliReloadBits?: number[];
};

export function serializeLayout(opts: SerializeLayoutOptions = {}): SerNode | null {
  const tree = serializeNode(layout.rootId, opts);
  if (!tree) return null;
  const serialized = {
    ...tree,
    ...serializeFocusColor(layout.focusColor),
  };
  if (
    serialized.k === "l" &&
    serialized.t.length === 0 &&
    (serialized.bt?.length ?? 0) === 0 &&
    (!serialized.wc || serialized.wc === "b")
  )
    return null;
  return serialized;
}

// ---- per-kind constructors for serialized tabs ---------------------------
//
// One place maps a SerTab onto a fresh live tab object, shared by
// `restoreLayout` (bootstrap restore) and `reconcileLayout` (live co-view
// creates). Caller-specific concerns stay with the callers: positional
// session grafts for terminals arrive via `savedTerm`, and the rpv
// bubble-reshow side effect, active markers, and content loads are the
// caller's job.

function restoreGraphTabFromSer(sertab: SerTab): GraphTab {
  // Prefer `gn` (persisted live selection) as the post-restore
  // seed so the user lands on the same focal node. The graph
  // load consumes `pendingSelectId` once; `selectedNodeId`
  // stays so the tab title remains selection-driven.
  const selectedNodeId = typeof sertab.gn === "string" ? sertab.gn : null;
  const selectedNodeLabel = typeof sertab.gnl === "string" ? sertab.gnl : null;
  // A tab saved with a scope of its own, in any of the modes a graph had,
  // reads as the one graph with that scope's node selected.
  const one = oneGraphOf(
    sertab.gs || "workspace",
    sertab.gp ?? selectedNodeId,
    graphExpandedFromList(sertab.ge),
  );
  return {
    kind: "graph",
    id: id("graph"),
    title: GRAPH_TAB_TITLE,
    depth: Number.isFinite(sertab.gd) ? Math.max(0, Number(sertab.gd)) : 1,
    expanded: one.expanded,
    filters: decodeGraphTabFilters(sertab.gf),
    inspectorOpen: sertab.gi === 1,
    pendingSelectId: one.select,
    selectedNodeId,
    selectedNodeLabel,
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
  };
}

function restoreBrowserTabFromSer(sertab: SerTab): BrowserTab {
  return {
    kind: "browser",
    id: id("browser"),
    title: "Files",
    inspectorOpen: sertab.bi === 1,
    ...(typeof sertab.bs === "string" ? { selected: sertab.bs } : {}),
    ...(typeof sertab.bp === "string" ? { directory: sertab.bp } : {}),
    ...(["name", "kind", "size", "modified"].includes(sertab.bo ?? "") ? { browserSort: sertab.bo } : {}),
    ...(sertab.br === 1 ? { browserDescending: true } : {}),
    ...(Array.isArray(sertab.bsel) ? { selectedPaths: sertab.bsel.filter((p) => typeof p === "string") } : {}),
    ...(sertab.bd === 1 ? { showWorkspace: true } : {}),
    ...(Array.isArray(sertab.be) && sertab.be.length > 0
      ? { expanded: sertab.be.filter((p) => typeof p === "string") }
      : {}),
    ...(typeof sertab.bsc === "number" && sertab.bsc > 0
      ? { scroll: sertab.bsc }
      : {}),
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
  };
}

function restoreTerminalTabFromSer(
  sertab: SerTab,
  savedTerm?: SerTab,
): TerminalTab {
  const terminalSessionId = sertab.tsid ?? savedTerm?.tsid;
  const group = (sertab.tg ?? savedTerm?.tg)?.trim();
  const profile = (sertab.tp ?? savedTerm?.tp)?.trim();
  // Keep the snapshot and its provenance from the same serialized source.
  // A session answer validates them before replay; a legacy snapshot has
  // no generation and must not borrow one from the saved-session graft.
  const kpSource = sertab.kp != null ? sertab : savedTerm;
  const kpSnapshot = terminalSessionId && (!kpSource?.tsid || kpSource.tsid === terminalSessionId)
    ? kpSource?.kp
    : undefined;
  const kpg = kpSource?.kpg;
  // Restore an in-flight Rich Prompt message (GAP 2). It re-locks the
  // bubble on mount; the `session` frame's `queued_prompt_ids` then
  // re-proves it (still queued → keep + position; drained → clear) via
  // reproveRestoredPrompt.
  const pp = sertab.pp ?? savedTerm?.pp;
  // Restore a pending Team Work dialog config (#4 reload-survival). The
  // hash carries no `twk` (session-only), so a hash reload sources it
  // from the `savedTerm` graft, same as `tsid`. Presence makes
  // `findTeamWorkPendingLead` reopen the dialog post-restore.
  const twk = sertab.twk ?? savedTerm?.twk;
  // Rich Prompt composer caret + height (session-only, like `rpd`).
  const rpc = sertab.rpc ?? savedTerm?.rpc;
  const rph = sertab.rph ?? savedTerm?.rph;
  return {
    kind: "terminal",
    id: id("term"),
    title: sertab.n || "Terminal",
    createdAt: Date.now(),
    inspectorOpen: sertab.o === 1,
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
    broadcastEnabled: false,
    broadcastTargetIds: [],
    terminalSessionId,
    controlledTerminal: sertab.tc === 1 || savedTerm?.tc === 1,
    group: group && group !== DEFAULT_TERMINAL_GROUP ? group : undefined,
    profile: profile || undefined,
    keyboardProtocol: kpSnapshot
      ? restoreKeyboardProtocolState(kpSnapshot)
      : undefined,
    keyboardProtocolGeneration: kpSnapshot && kpSource?.tsid === terminalSessionId &&
      isTerminalKeyboardProtocolGeneration(kpg) ? kpg : undefined,
    richPromptDraftPath: promptDraftOfSer(sertab) ?? promptDraftOfSer(savedTerm),
    ...(Array.isArray(rpc) && rpc.length === 2
      ? { richPromptCaret: { from: rpc[0], to: rpc[1] } }
      : {}),
    ...(typeof rph === "number" && rph > 0
      ? { richPromptHeight: rph }
      : {}),
    ...(pp && (pp.ph === "sent" || pp.ph === "queued")
      ? { pendingPrompt: { id: pp.id, phase: pp.ph } }
      : {}),
    ...(twk ? { teamWorkPending: twk } : {}),
  };
}

function restoreDashboardTabFromSer(sertab: SerTab): DashboardTab {
  // Sanitize the disabled-slot set to in-range indices; ignore
  // it entirely if it would leave no slot enabled (malformed
  // hash) so the carousel can never restore blank.
  const rawDs = Array.isArray(sertab.ds)
    ? [...new Set(sertab.ds)]
        .filter(
          (n) =>
            Number.isInteger(n) && n >= 0 && n < DASHBOARD_SLOT_COUNT,
        )
        .sort((a, b) => a - b)
    : [];
  const disabledSlots =
    rawDs.length > 0 && DASHBOARD_SLOT_ORDER.some((i) => dashboardSlotAvailable(i) && !rawDs.includes(i))
      ? rawDs
      : [];
  const validDirectory = (dir: unknown): dir is string =>
    typeof dir === "string" && dir.split("/").every((part) => part !== "" && part !== "..");
  const selected =
    typeof sertab.dsi === "string" && (sertab.dsi === "" || (
      sertab.dsi.startsWith("directory:") && validDirectory(sertab.dsi.slice("directory:".length))
    ))
      ? sertab.dsi
      : null;
  // The slide draws a directory only under opened ones. A saved tab can
  // name a nested selection with nothing opened above it, as a session
  // from a release whose slide drew the whole tree does: the directories
  // above the selection open with it, so Details has its node.
  // Each drawn-open path goes in the poll's query. Bound its encoded size
  // as well as the count, so a shared link fits the server's request head.
  const indexingExpanded: string[] = [];
  const seen = new Set<string>();
  const encoder = new TextEncoder();
  let queryBytes = 0;
  for (const dir of [
    ...(Array.isArray(sertab.de) ? sertab.de : []),
    ...(selected ? dirsAbove(selected.slice("directory:".length)) : []),
  ]) {
    if (!validDirectory(dir) || seen.has(dir) || encoder.encode(dir).byteLength > DASHBOARD_RESTORED_DIRECTORY_BYTES) continue;
    let encoded: string;
    try {
      encoded = encodeURIComponent(dir);
    } catch {
      continue;
    }
    const bytes = (indexingExpanded.length ? 1 : 0) + "open=".length + encoded.length;
    if (queryBytes + bytes > DASHBOARD_RESTORED_QUERY_BYTES) break;
    indexingExpanded.push(dir);
    seen.add(dir);
    queryBytes += bytes;
    if (indexingExpanded.length === DASHBOARD_MAX_RESTORED_DIRECTORIES) break;
  }
  const tab: DashboardTab = {
    kind: "dashboard",
    id: id("dashboard"),
    title: "Dashboard",
    ...(selected !== null ? { indexingSelectedId: selected } : {}),
    ...(indexingExpanded.length > 0 ? { indexingExpanded } : {}),
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
    ...(disabledSlots.length > 0 ? { disabledSlots } : {}),
  };
  // Restore the carousel slide when the hash carries one, clamping
  // off a disabled slot to the first enabled one. Absence falls
  // back to the saved default Workspace (slot 0), if available.
  if (typeof sertab.cs === "number" && sertab.cs > 0) {
    const want = Math.max(0, Math.floor(sertab.cs));
    tab.carouselSlide = want < DASHBOARD_SLOT_COUNT && dashboardSlotEnabled(tab, want)
      ? want
      : firstEnabledSlot(tab);
  } else if (!dashboardSlotEnabled(tab, 0)) {
    tab.carouselSlide = firstEnabledSlot(tab);
  }
  if (sertab.ar === false) tab.autoRotate = false;
  return tab;
}

function restoreExtensionTabFromSer(sertab: SerTab): ExtensionTab | null {
  const extensionId = sertab.xi?.trim() ?? "";
  if (!/^[a-z0-9][a-z0-9_-]{0,63}$/.test(extensionId)) return null;
  return {
    kind: "extension",
    id: id("extension"),
    title: sertab.n?.trim() || extensionId,
    extensionId,
  };
}

/// Close a file tab that MOVED to another window.
///
/// A move is not a destroy, and the ordinary close path cannot tell the
/// difference. Run it on a draft and it offers promote / discard / cancel: the
/// discard deletes the very file the target window just opened, the promote
/// moves it out from under the target's path, and the cancel leaves the same
/// draft open in both windows. An empty or pristine-seed draft is not even
/// asked about - it is discarded outright.
///
/// So the move flushes the buffer (the target reads the file from disk) and
/// then closes with `force`, which is what skips the draft flow. This is the
/// file-tab counterpart of `markTerminalMovingOut`: the terminal path already
/// distinguishes a move from a kill, and this one did not. The close says
/// the file moved, so a draft leaves nothing here for a reopen to open
/// beside the window that holds it.
///
/// A save that fails leaves the tab open HERE, accepting a tab visible in both
/// windows over destroying a buffer that never reached disk. So does a load
/// that reads over unsaved text: the tab holds that text until the load's
/// install, a save over a load writes nothing, and the target window reads
/// the file from disk, which lacks it.
///
/// `paneId` is the pane the tab was dragged from, the draft's while Hybrid
/// Nav is up, so the tab is the one the close below finds
/// (`tabNamedInPane`): a tab this function did not find would be closed
/// with nothing flushed or saved.
export async function closeFileTabAfterMove(
  paneId: string,
  tabId: string,
): Promise<void> {
  const tab = tabNamedInPane(paneId, tabId);
  if (!tab) return;
  if (tab.kind === "file") pendingEditFlushes.get(tab.id)?.();
  if (tab.kind === "file" && tab.loading && holdsUnsavedText(tab)) {
    notify(`${namedSaveError(tab, "it is still loading from disk")} It stays in this window.`);
    return;
  }
  // A missing file's text, or a gone draft's, may be the tab's only copy, and
  // the target window reads the path, where no file is: the tab stays here.
  // So does one whose file a check has not answered for, which may be gone.
  if (tab.kind === "file" && (holdsMissingFileText(tab) || holdsGoneDraftText(tab))) {
    notify(`${tabLabel(tab)} may hold the only copy of its text, whose file is gone. It stays in this window.`);
    return;
  }
  if (tab.kind === "file" && holdsUncheckedFileText(tab)) {
    notify(`${tabLabel(tab)} may hold the only copy of its text: its file may be gone, and the check could not read it. It stays in this window.`);
    return;
  }
  if (tab.kind === "file" && isDirty(tab)) {
    try {
      await performSave(tab);
    } catch (e) {
      const live = liveFileTabById(tab.id) ?? tab;
      live.saveError = classicSaveFailure(e);
      notify(`${tabLabel(live)} was not saved and stays in this window.`);
      return;
    }
    const live = liveFileTabById(tab.id) ?? tab;
    // A load that began while the save waited holds the tab's text until its
    // install and reads as not dirty meanwhile: the tab stays, as it does
    // where the load was reading before the move.
    if (live.loading && holdsUnsavedText(live)) {
      notify(`${namedSaveError(live, "it is still loading from disk")} It stays in this window.`);
      return;
    }
    if (isDirty(live)) {
      if (live.saveError) notify(`${tabLabel(live)} was not saved and stays in this window.`);
      return;
    }
  }
  await closeTab(paneId, tabId, { force: true, file: "moved" });
}

/// Snapshot a tab so ANOTHER window can rebuild it. See adoptCrossWindowTab
/// for why this rides the session serializer.
export function crossWindowTabSnapshot(t: Tab): SerTab {
  // `terminalSessions` is off: a terminal is snapshotted by
  // crossWindowTerminalSnapshot instead, and the kinds routed through here
  // have no session to preserve.
  return serializeTab(t, false, {});
}

/// Snapshot a terminal so ANOTHER window can rebuild it, riding the session
/// serializer for the reason adoptCrossWindowTab gives: a moved tab is
/// reconstructed by exactly the code a reload runs.
///
/// `terminalSessions` is ON, unlike the view-state kinds above. A move
/// preserves the live shell, so what the target needs is what a reload of a
/// reattaching session restores: the shell profile, the negotiated keyboard
/// protocol, the Rich Prompt draft with its caret, height and bubble
/// visibility, a still-queued prompt, and a pending Team Work configuration.
/// The session id rides the wire object beside this snapshot rather than only
/// inside it, because a window on an older build sends no snapshot at all and
/// its terminal still has to arrive.
export function crossWindowTerminalSnapshot(t: TerminalTab): SerTab {
  return serializeTab(t, false, { terminalSessions: true });
}

/// Every field a `TerminalTab` declares, each marked carry or drop for a move
/// to another window. The mapped type is the point: a field added to
/// `TerminalTab` without a line here does not compile, so every field's
/// disposition is a decision someone wrote down rather than whatever the
/// payload happened to include.
///
/// The table is the decision; `crossWindowTerminalSnapshot` is the mechanism,
/// and it carries a field exactly when the session payload does. The two are
/// held together by the move's own test, which reads every name from here and
/// asserts it against a real payload and the tab rebuilt from it, so a line
/// that disagrees with the serializer fails there.
///
/// Three carried fields do not reach the target through the snapshot: the live
/// session id and the environment provenance and working directory beside it
/// ride the wire object, where `reattachTerminalInPane` reads them.
export const TERMINAL_MOVE_DECISIONS: Record<
  keyof TerminalTab,
  "carry" | "drop"
> = {
  controlledTerminal: "carry",
  cwd: "carry",
  group: "carry",
  keyboardProtocol: "carry",
  keyboardProtocolGeneration: "carry",
  kind: "carry",
  inspectorOpen: "carry",
  inspectorWidth: "carry",
  pendingPrompt: "carry",
  profile: "carry",
  richPromptCaret: "carry",
  richPromptDraftPath: "carry",
  richPromptHeight: "carry",
  /// The spawn-agents dialog's config draft, verbatim, so the dialog reopens
  /// over the terminal in its new window with what the user was editing. A
  /// member's `env` rides in it, as it already does in the on-disk session
  /// blob this snapshot comes from.
  teamWorkPending: "carry",
  terminalEnvTabName: "carry",
  terminalSessionId: "carry",
  title: "carry",
  // Dropped on purpose, in groups. The receiving window mints the tab's
  // identity, so a move can never collide with a tab already live there and
  // the timestamp says when this window built it.
  createdAt: "drop",
  id: "drop",
  // Fan-out membership is per-window: the target's roster sync decides who
  // this terminal broadcasts to, and a carried target list would name tab ids
  // from the window the terminal just left.
  broadcastEnabled: "drop",
  broadcastTargetIds: "drop",
  cliCommandPending: "drop",
  cliReloadNotice: "drop",
  // Server-owned: this window's attach prelude and its `session` frame are
  // authoritative for these fields and replace whatever the tab holds,
  // including with nothing. Carrying the source window's reading would put a
  // value on screen that this window never measured, for as long as it takes
  // the first frame to arrive.
  queueDepth: "drop",
  programStatus: "drop",
  terminalProgram: "drop",
  tmuxConsent: "drop",
  tmuxPane: "drop",
  tmuxHostGrid: "drop",
  submitAgent: "drop",
  terminalActivity: "drop",
  terminalActivityPulsing: "drop",
  terminalEnvTabGroup: "drop",
  // Local and never authoritative: a rename the user is typing, a proposal
  // waiting on the server, the error from the last one, and the two dismissal
  // marks for the stale-environment prompt. None of them survive a reload
  // either.
  terminalMetadataDraft: "drop",
  terminalMetadataError: "drop",
  terminalMetadataPending: "drop",
  terminalEnvNamePromptDismissed: "drop",
  terminalEnvPromptDismissedFor: "drop",
  // A provisional label the registry has already settled, a first line the
  // source shell has already been given, and the two spawn overrides, which
  // belong to creating a session rather than to moving a running one. The
  // attach prelude clears both overrides on the source as well, their values
  // being potentially sensitive.
  pendingGlobalName: "drop",
  seedInput: "drop",
  spawnCommand: "drop",
  spawnEnv: "drop",
  // This window's masking of this terminal: the terminal seeds its own choice
  // from the preference as it starts in the target window, where no masker
  // of its has failed.
  secretMasking: "drop",
  secretMaskingFailed: "drop",
};

/// Rebuild a tab from another window's snapshot and append it to `paneId`.
///
/// The view-state kinds (graph, file browser, dashboard) cross a window
/// boundary through the SESSION serializer rather than a bespoke drag payload:
/// a moved tab is reconstructed by exactly the code a reload runs, so its
/// fidelity is whatever a reload already guarantees, and a newly persisted
/// field has to be taught to one mapping instead of two that silently drift.
/// The tab arrives with a freshly minted id (the restore path mints one), so a
/// move can never collide with an id already live in the target window.
///
/// Returns null when the snapshot names a kind this build cannot rebuild - a
/// peer window on a different version. The caller must treat null as a refused
/// drop and leave the source tab alone, or the tab is lost in transit.
export function adoptCrossWindowTab(paneId: string, sertab: SerTab): Tab | null {
  const node = layout.nodes[paneId];
  if (!node || node.kind !== "leaf") return null;
  let tab: Tab;
  switch (sertab.k) {
    case "g":
      tab = restoreGraphTabFromSer(sertab);
      break;
    case "b":
      tab = restoreBrowserTabFromSer(sertab);
      break;
    case "d":
      tab = restoreDashboardTabFromSer(sertab);
      break;
    default:
      return null;
  }
  const side = paneSide(node);
  mutablePaneTabs(node, side).push(tab);
  setPaneActiveTabId(node, tab.id, side);
  node.side = side;
  layout.activePaneId = node.id;
  return tab;
}

function restoreFileTabFromSer(sertab: SerTab): FileTab {
  // Recompute fileKind from the path. Cheaper than persisting
  // it (the hash already carries the path) and keeps a session
  // restored after a chan upgrade aligned with the current
  // classifier instead of a stale snapshot.
  const restoredPath = pathOfSer(sertab);
  const restoredPathKind = classifyPath(restoredPath);
  const restoredFileKind: FileKind =
    restoredPathKind === "document" || restoredPathKind === "text"
      ? restoredPathKind
      : "document";
  return {
    kind: "file",
    fileKind: restoredFileKind,
    id: id("tab"),
    path: restoredPath,
    content: "",
    saved: "",
    savedMtime: null,
    savedMtimeNs: null,
    authorityVersion: null,
    authorityEpoch: null,
    diskConflicted: false,
    // Trust the persisted mode when it is a valid pair for
    // this tab's path; otherwise fall back to the default.
    // Guards: a markdown-only "wysiwyg" mode persisted for a
    // .py file restores to source; a "pretty" persisted for a
    // non-JSON text file restores to source.
    mode: validateRestoredMode(sertab.m, restoredPath, restoredFileKind),
    loading: true,
    error: null,
    fileMissing: null,
    inspectorOpen: !!sertab.o,
    outlineOpen: !!sertab.ol && tabHasOutline({ path: restoredPath, fileKind: restoredFileKind }),
    slidePreview: {
      open: sertab.spo === 1,
      index: clampSlidePreviewIndex(
        typeof sertab.sp === "number" ? sertab.sp : 0,
      ),
      mode: sertab.spm === "p" ? "play" : "preview",
    },
    // Restore the user-toggled read mode if it was persisted.
    // fsWritable is NOT carried in the session payload - it's
    // a disk property; the first loadTabContent refreshes it
    // (and an `!fsWritable` will dominate even if readMode is
    // false, so we don't need to fake it here).
    readMode: sertab.r === 1,
    fsWritable: true,
    // Absent means the device's default; `s: 1` shown, `s: 0` hidden.
    styleToolbarOpen: sertab.s === 1 ? true : sertab.s === 0 ? false : null,
    // Default-on. `h: 0` in the hash means user disabled
    // highlight on this tab; any other value (absent / 1)
    // restores to default-on.
    syntaxHighlight: sertab.h !== 0,
    highlightTrailingWhitespace: false,
    codeBlocksCollapsed: false,
    // Restored caret rides through to the editor via tab.caret;
    // the editor lands it once content finishes loading.
    caret:
      Array.isArray(sertab.c) && sertab.c.length === 2
        ? { from: sertab.c[0], to: sertab.c[1] }
        : undefined,
    ...(typeof sertab.iw === "number" && sertab.iw > 0
      ? { inspectorWidth: sertab.iw }
      : {}),
    ...(typeof sertab.ow === "number" && sertab.ow > 0
      ? { outlineWidth: sertab.ow }
      : {}),
  };
}

/// Where a restore finds the server session of a terminal tab that carries no
/// id of its own, as no URL hash does: saved layouts in priority order, then
/// the live sessions bound to this window.
export type TerminalGraft = {
  layouts: (SerNode | null)[];
  roster?: { id: string; name: string }[];
};

function serializedTerminals(node: SerNode | null): SerTab[] {
  return serializedLeaves(node)
    .flatMap((leaf) => [...leaf.t, ...(leaf.bt ?? [])])
    .filter((tab) => tab.k === "t");
}

function serializedTerminalName(tab: SerTab): string {
  return tab.n?.trim() || "Terminal";
}

/// Pair each terminal of `s` without a session id with the saved entry it
/// restores from, by name: a terminal tab's title is its session's name,
/// which a registry keeps unique, while a hash, a reload snapshot and a blob
/// a peer wrote can each hold the tabs in other panes and orders. Sources are
/// read in order and each session id is taken once, a tab restored with its
/// own id holding that id; among tabs of one name the k-th takes the k-th
/// entry still free. An entry without an id lends its other fields when no
/// source holds an id for the tab.
function terminalGraftLenders(s: SerNode, graft: TerminalGraft | null): Map<SerTab, SerTab> {
  const lenders = new Map<SerTab, SerTab>();
  if (!graft) return lenders;
  const restored = serializedTerminals(s);
  const taken = new Set(restored.flatMap((tab) => (tab.tsid ? [tab.tsid] : [])));
  const pending = restored.filter((tab) => !tab.tsid);
  const idless = new Map<SerTab, SerTab>();
  const sources: SerTab[][] = [
    ...graft.layouts.map(serializedTerminals),
    (graft.roster ?? []).map(({ id, name }): SerTab => ({ k: "t", n: name, tsid: id })),
  ];
  for (const source of sources) {
    const byName = new Map<string, SerTab[]>();
    for (const entry of source) {
      const name = serializedTerminalName(entry);
      byName.set(name, [...(byName.get(name) ?? []), entry]);
    }
    for (const tab of pending) {
      if (lenders.has(tab)) continue;
      const entries = byName.get(serializedTerminalName(tab)) ?? [];
      const index = entries.findIndex((entry) => !entry.tsid || !taken.has(entry.tsid));
      if (index < 0) continue;
      const [entry] = entries.splice(index, 1);
      if (entry!.tsid) {
        taken.add(entry!.tsid);
        lenders.set(tab, entry!);
      } else if (!idless.has(tab)) {
        idless.set(tab, entry!);
      }
    }
  }
  for (const [tab, entry] of idless) {
    if (!lenders.has(tab)) lenders.set(tab, entry);
  }
  return lenders;
}

/// Replace the live layout with the deserialized tree, then kick off a
/// content load for every tab. The DOM updates as content arrives;
/// tabs initially appear in a "loading..." state. A terminal without a
/// session id takes one, with its session-only fields, from `graft`.
export async function restoreLayout(
  s: SerNode,
  graft: TerminalGraft | null = null,
  cliReloadBits?: unknown,
): Promise<void> {
  // Clear current state.
  for (const k of Object.keys(layout.nodes)) delete layout.nodes[k];
  layout.focusColor = restoreFocusColor(s.wc ?? graft?.layouts.find((saved) => saved?.wc)?.wc);

  let activePaneId: string | null = null;
  const tabsToLoad: { paneId: string; tabId: string; path: string }[] = [];
  const lenders = terminalGraftLenders(s, graft);
  const terminalCount = serializedLeaves(s).reduce(
    (count, leaf) => count + [...leaf.t, ...(leaf.bt ?? [])].filter((tab) => tab.k === "t").length,
    0,
  );
  const validCliReloadBits =
    Array.isArray(cliReloadBits) &&
    cliReloadBits.length === terminalCount &&
    cliReloadBits.every((bit) => bit === 0 || bit === 1 || bit === 2)
      ? (cliReloadBits as number[])
      : null;
  let cliReloadIndex = 0;

  function build(node: SerNode): string {
    if (node.k === "l") {
      const p: LeafNode = {
        kind: "leaf",
        id: id("pane"),
        tabs: [],
        activeTabId: null,
      };
      const restoreTabsForSide = (
        side: PaneSide,
        serializedTabs: SerTab[],
      ): void => {
        const targetTabs = mutablePaneTabs(p, side);
        for (const sertab of serializedTabs) {
          const kind = sertab.k ?? "f";
          if (kind === "t") {
            const savedTerm = lenders.get(sertab);
            const tab = restoreTerminalTabFromSer(sertab, savedTerm);
            const cliReloadBit = validCliReloadBits?.[cliReloadIndex++];
            if (cliReloadBit === 1) tab.cliCommandPending = true;
            if (cliReloadBit === 2 || (cliReloadBit === 1 && !tab.terminalSessionId)) {
              tab.cliReloadNotice = true;
              tab.cliCommandPending = false;
            }
            targetTabs.push(tab);
            if (sertab.a) setPaneActiveTabId(p, tab.id, side);
            // Reshow the bubble so the restored queued message is visible +
            // actionable without re-toggling Cmd+Shift+P (GAP 2).
            if (sertab.rpv ?? savedTerm?.rpv) showRichPromptForTab(tab.id);
            if (sertab.rpt ?? savedTerm?.rpt) setRichPromptToolbarOpen(tab.id, true);
            continue;
          }
          if (kind === "g" || kind === "b" || kind === "d" || kind === "x") {
            const tab =
              kind === "g"
                ? restoreGraphTabFromSer(sertab)
                : kind === "b"
                  ? restoreBrowserTabFromSer(sertab)
                  : kind === "d"
                    ? restoreDashboardTabFromSer(sertab)
                    : restoreExtensionTabFromSer(sertab);
            if (!tab) continue;
            targetTabs.push(tab);
            if (sertab.a) setPaneActiveTabId(p, tab.id, side);
            continue;
          }
          // Settings ("s") and health ("h") are overlays; silently
          // drop their saved tab entries when restoring a session.
          if (kind !== "f") continue;
          const tab = restoreFileTabFromSer(sertab);
          targetTabs.push(tab);
          if (sertab.a) setPaneActiveTabId(p, tab.id, side);
          if (tab.path) {
            tabsToLoad.push({ paneId: p.id, tabId: tab.id, path: tab.path });
          }
        }
      };
      restoreTabsForSide("a", node.t);
      restoreTabsForSide("b", node.bt ?? []);
      // If no tab was marked active but there are tabs, focus the first.
      if (!p.activeTabId && p.tabs.length > 0) p.activeTabId = p.tabs[0]!.id;
      if (!p.bActiveTabId && (p.bTabs?.length ?? 0) > 0) {
        p.bActiveTabId = p.bTabs![0]!.id;
      }
      if (node.ht) p.theme = node.ht === "d" ? "dark" : "light";
      p.side = node.sb ? "b" : "a";
      layout.nodes[p.id] = p;
      if (node.f) activePaneId = p.id;
      return p.id;
    }
    const split: SplitNode = {
      kind: "split",
      id: id("split"),
      direction: node.d === "r" ? "row" : "column",
      a: build(node.a),
      b: build(node.b),
      ratio: typeof node.r === "number" ? node.r : 0.5,
    };
    layout.nodes[split.id] = split;
    return split.id;
  }

  layout.rootId = build(s);
  layout.activePaneId = activePaneId ?? firstLeafId(layout.rootId);

  // Load all tab contents in parallel; failures land in tab.error.
  await Promise.all(
    tabsToLoad.map((t) => loadTabContent(t.tabId, t.path)),
  );
}

/// Result of `reconcileLayout`. "applied": the remote snapshot was
/// structurally congruent with the live tree and its shared fields were
/// applied without keeping or refusing anything. "diverged": the live
/// tree kept a dirty or mid-save file tab the peer closed, or refused a peer
/// terminal without a session id that cannot be attached. The caller keys
/// echo suppression on this: applied -> pre-seed the session-save dedupe
/// snapshot so the trailing local save no-ops; diverged -> push back what the
/// window holds, or record an apply of nothing when it holds nothing.
/// "deferred" means an active Pane Mode transaction retained the conflicting
/// snapshot for Escape and neither reconciliation nor save-back may run yet.
export type ReconcileResult = "applied" | "diverged" | "deferred";

/// Non-destructive sibling of `restoreLayout` for live co-view sync:
/// apply a peer's persisted layout snapshot onto the LIVE tree without
/// remounting matched tabs, so unsaved editors and running terminals
/// survive.
///
/// Applied from remote: the pane tree (splits, directions, ratios), the
/// tab set per pane side, pane A/B side visibility, per-Hybrid theme
/// overrides, the window focus color, and terminal titles. Tabs are
/// matched TREE-WIDE by stable identity -- terminals by `tsid` (with an
/// ordinal fallback for structure-only blobs that omit session ids),
/// files by path + ordinal, graph/browser/dashboard by kind + ordinal, and
/// extensions by stable extension id + ordinal --
/// so a matched live tab OBJECT moves to its remote position, including
/// across panes (the keyed component salvage local drag-move relies on).
/// Remote tabs with no live match are created via the restore
/// constructors; a remote terminal without a `tsid` is skipped (a sync
/// never spawns a PTY; the peer's next save carries the id). Before
/// closing a file tab absent from the remote, flush its pending editor
/// edits; this can update its buffer and send live scene deltas. Dirty
/// file tabs (content !== saved) and tabs mid-save stay in their pane
/// (or park in the focused pane when theirs was rebuilt away).
///
/// Never applied from remote: active markers `a`, focus `f`, carets,
/// scroll, read mode. Each co-viewer keeps its own view; local active
/// tabs and pane focus survive whenever their objects do, falling back
/// to the remote markers only when the local target vanished.
export function reconcileLayout(remote: SerNode): ReconcileResult {
  if (paneModeDeferRemoteLayout(remote)) return "deferred";
  const ctx: ReconcileCtx = {
    diverged: false,
    remoteFocusPaneId: null,
    toLoad: [],
    parked: [],
    match: matchRemoteTabs(remote),
    materialized: new Map(),
  };
  layout.rootId = reconcileNode(remote, layout.rootId, ctx);
  // `wc` is stamped on the root node only. A nonempty blue layout carries
  // `wc: "b"`; absence still reads as blue.
  layout.focusColor = restoreFocusColor(remote.wc);
  // Focus overlay: local focus wins while its pane survives; when the
  // pane was rebuilt away, fall back to the remote focus marker, then
  // the first leaf.
  const focused = layout.nodes[layout.activePaneId];
  if (!focused || focused.kind !== "leaf") {
    layout.activePaneId = ctx.remoteFocusPaneId ?? firstLeafId(layout.rootId);
  }
  // Park protected tabs whose pane was rebuilt away in the focused pane
  // (their owner keeps them visible; the save-back returns them to the
  // peer).
  if (ctx.parked.length > 0) {
    const target = layout.nodes[layout.activePaneId];
    if (target?.kind === "leaf") {
      mutablePaneTabs(target).push(...ctx.parked);
      if (!paneActiveTabId(target)) {
        setPaneActiveTabId(target, ctx.parked[0]!.id);
      }
    }
  }
  // Load content for created file tabs; failures land in tab.error.
  for (const t of ctx.toLoad) {
    void loadTabContent(t.tabId, t.path);
  }
  return ctx.diverged ? "diverged" : "applied";
}

type ReconcileCtx = {
  diverged: boolean;
  remoteFocusPaneId: string | null;
  toLoad: { paneId: string; tabId: string; path: string }[];
  /// Protected tabs whose live pane did not survive a subtree rebuild.
  parked: Tab[];
  match: TabMatch;
  /// SerTab -> live tab for everything placed this apply (matched OR
  /// created); the per-side active fallback resolves remote `a` markers
  /// through it.
  materialized: Map<SerTab, Tab>;
};

type TabMatch = {
  byRemote: Map<SerTab, Tab>;
  consumed: Set<Tab>;
};

/// Flush pending editor edits before checking whether a file tab holds text
/// that may be its only copy, or a write in flight, and must survive
/// reconciliation. The flush can update the buffer and send live scene
/// deltas. A loading tab holds its text until its load's install, so text it
/// holds past its base, or its unsaved mark, protects it as a dirty tab's
/// does; so does a missing file's text and a gone draft's, saved or not
/// (`holdsOnlyCopyText`).
function reconcileProtectedTab(t: Tab): boolean {
  if (t.kind === "file") pendingEditFlushes.get(t.id)?.();
  return (
    t.kind === "file" &&
    (savingTabs.has(t.id) || holdsOnlyCopyText(t))
  );
}

function liveLeavesInOrder(nodeId: string, out: LeafNode[] = []): LeafNode[] {
  const n = layout.nodes[nodeId];
  if (!n) return out;
  if (n.kind === "leaf") {
    out.push(n);
    return out;
  }
  liveLeavesInOrder(n.a, out);
  liveLeavesInOrder(n.b, out);
  return out;
}

/// Tree-wide identity matching between the remote snapshot's tabs and
/// the live tabs. Terminals match by `tsid` first (the PTY is the
/// identity); remaining remote terminals WITHOUT a tsid fall back to
/// ordinal order against unclaimed live terminals, so a peer's
/// transient structure-only blob (serialized before its terminals
/// reconnected) does not close every live terminal here. Files match by
/// path in ordinal order (dup paths pair up nth-to-nth); graph, browser,
/// and dashboard tabs by kind in ordinal order; extension tabs by extension
/// id in ordinal order. Tree-wide (not per-pane)
/// so a tab the peer moved across panes matches its live object and
/// moves instead of close-and-recreate.
function matchRemoteTabs(remote: SerNode): TabMatch {
  const remoteTabs = serializedLeaves(remote).flatMap((l) => [
    ...l.t,
    ...(l.bt ?? []),
  ]);
  const liveTabs = liveLeavesInOrder(layout.rootId).flatMap((l) => [
    ...l.tabs,
    ...(l.bTabs ?? []),
  ]);
  const byRemote = new Map<SerTab, Tab>();
  const consumed = new Set<Tab>();

  const byTsid = new Map<string, TerminalTab>();
  for (const t of liveTabs) {
    if (t.kind === "terminal" && t.terminalSessionId) {
      byTsid.set(t.terminalSessionId, t);
    }
  }
  for (const st of remoteTabs) {
    if ((st.k ?? "f") !== "t" || !st.tsid) continue;
    const hit = byTsid.get(st.tsid);
    if (hit && !consumed.has(hit)) {
      byRemote.set(st, hit);
      consumed.add(hit);
    }
  }

  const fileQueues = new Map<string, FileTab[]>();
  const kindQueues = new Map<string, Tab[]>();
  const termQueue: TerminalTab[] = [];
  for (const t of liveTabs) {
    if (consumed.has(t)) continue;
    if (t.kind === "file") {
      const q = fileQueues.get(t.path);
      if (q) q.push(t);
      else fileQueues.set(t.path, [t]);
    } else if (t.kind === "terminal") {
      termQueue.push(t);
    } else {
      const key =
        t.kind === "graph"
          ? "g"
          : t.kind === "browser"
            ? "b"
            : t.kind === "dashboard"
              ? "d"
              : `x:${t.extensionId}`;
      const q = kindQueues.get(key);
      if (q) q.push(t);
      else kindQueues.set(key, [t]);
    }
  }
  const take = <T extends Tab>(q: T[] | undefined): T | undefined => {
    const hit = q?.find((t) => !consumed.has(t));
    if (hit) consumed.add(hit);
    return hit;
  };
  for (const st of remoteTabs) {
    if (byRemote.has(st)) continue;
    const kind = st.k ?? "f";
    if (kind === "t") {
      // A remote tsid with no live counterpart creates a reattach tab
      // later; only tsid-less remote terminals match ordinally.
      if (st.tsid) continue;
      const hit = take(termQueue);
      if (hit) byRemote.set(st, hit);
      continue;
    }
    if (kind === "f") {
      const hit = take(fileQueues.get(pathOfSer(st)));
      if (hit) byRemote.set(st, hit);
      continue;
    }
    if (kind === "g" || kind === "b" || kind === "d" || kind === "x") {
      const key = kind === "x" ? `x:${st.xi ?? ""}` : kind;
      const hit = take(kindQueues.get(key));
      if (hit) byRemote.set(st, hit);
    }
  }
  return { byRemote, consumed };
}

/// Walk the remote and live trees together. A live node of the same
/// shape (leaf, or split with the same direction) is kept in place, its
/// id and object identity intact; a shape mismatch rebuilds that subtree
/// from the remote, salvaging matched live tab objects into the new
/// panes and parking protected leftovers. Returns the (kept or new) node
/// id for the parent to reference.
function reconcileNode(
  remoteNode: SerNode,
  liveId: string | null,
  ctx: ReconcileCtx,
): string {
  const live = liveId ? layout.nodes[liveId] : undefined;
  if (remoteNode.k === "s") {
    const direction = remoteNode.d === "r" ? "row" : "column";
    if (live?.kind === "split" && live.direction === direction) {
      // Serialization omits `r` near the 50/50 default, so absence
      // means the peer's split sits at (or rounded to) even.
      live.ratio = typeof remoteNode.r === "number" ? remoteNode.r : 0.5;
      live.a = reconcileNode(remoteNode.a, live.a, ctx);
      live.b = reconcileNode(remoteNode.b, live.b, ctx);
      return live.id;
    }
    releaseSubtree(liveId, ctx);
    const split: SplitNode = {
      kind: "split",
      id: id("split"),
      direction,
      a: reconcileNode(remoteNode.a, null, ctx),
      b: reconcileNode(remoteNode.b, null, ctx),
      ratio: typeof remoteNode.r === "number" ? remoteNode.r : 0.5,
    };
    layout.nodes[split.id] = split;
    return split.id;
  }
  if (live?.kind === "leaf") {
    reconcileLeafTabs(remoteNode, live, ctx);
    applyLeafChrome(remoteNode, live);
    if (remoteNode.f) ctx.remoteFocusPaneId = live.id;
    return live.id;
  }
  releaseSubtree(liveId, ctx);
  const p: LeafNode = {
    kind: "leaf",
    id: id("pane"),
    tabs: [],
    activeTabId: null,
  };
  layout.nodes[p.id] = p;
  p.tabs = materializeSide(remoteNode.t, p.id, ctx);
  const bTabs = materializeSide(remoteNode.bt ?? [], p.id, ctx);
  if (bTabs.length > 0) p.bTabs = bTabs;
  // A rebuilt pane has no local view state to preserve: the remote
  // active markers (else the first tab) seed each side.
  p.activeTabId = remoteActiveTabId(remoteNode.t, p.tabs, ctx);
  if (p.bTabs && p.bTabs.length > 0) {
    p.bActiveTabId = remoteActiveTabId(remoteNode.bt ?? [], p.bTabs, ctx);
  }
  applyLeafChrome(remoteNode, p);
  if (remoteNode.f) ctx.remoteFocusPaneId = p.id;
  return p.id;
}

/// Drop a replaced live subtree from the node table, parking any
/// protected tabs the tree-wide match did not place elsewhere.
function releaseSubtree(nodeId: string | null, ctx: ReconcileCtx): void {
  if (!nodeId) return;
  const n = layout.nodes[nodeId];
  if (!n) return;
  if (n.kind === "leaf") {
    for (const t of allPaneTabs(n)) {
      if (!ctx.match.consumed.has(t) && reconcileProtectedTab(t)) {
        ctx.parked.push(t);
        ctx.diverged = true;
      }
    }
  } else {
    releaseSubtree(n.a, ctx);
    releaseSubtree(n.b, ctx);
  }
  delete layout.nodes[nodeId];
}

/// Rebuild a kept leaf's per-side tab lists in remote order, keeping the
/// local active tab whenever its object survived on that side.
function reconcileLeafTabs(
  remoteLeaf: SerLeaf,
  live: LeafNode,
  ctx: ReconcileCtx,
): void {
  const prevA = [...live.tabs];
  const prevB = [...(live.bTabs ?? [])];
  const priorActiveA = live.activeTabId;
  const priorActiveB = live.bActiveTabId ?? null;

  const nextA = materializeSide(remoteLeaf.t, live.id, ctx);
  const nextB = materializeSide(remoteLeaf.bt ?? [], live.id, ctx);
  // Protected tabs of THIS leaf the remote no longer carries stay on
  // their side, after the synced set.
  for (const t of prevA) {
    if (!ctx.match.consumed.has(t) && reconcileProtectedTab(t)) {
      nextA.push(t);
      ctx.diverged = true;
    }
  }
  for (const t of prevB) {
    if (!ctx.match.consumed.has(t) && reconcileProtectedTab(t)) {
      nextB.push(t);
      ctx.diverged = true;
    }
  }
  live.tabs = nextA;
  if (nextB.length > 0) live.bTabs = nextB;
  else if (live.bTabs) live.bTabs = [];

  live.activeTabId = overlayActiveTabId(
    priorActiveA,
    remoteLeaf.t,
    nextA,
    ctx,
  );
  live.bActiveTabId =
    nextB.length > 0
      ? overlayActiveTabId(priorActiveB, remoteLeaf.bt ?? [], nextB, ctx)
      : null;
}

/// Map one side's remote tab list onto live objects: matched tabs move
/// here (terminal titles ride along), unmatched ones are created via the
/// restore constructors. A remote terminal without a `tsid` is skipped --
/// a sync never spawns a PTY -- and flags divergence so the caller pushes
/// back what this window holds, or records an apply of nothing when it holds
/// no layout. Legacy overlay kinds ("s"
/// settings, "h" health) drop silently, as on restore.
function materializeSide(
  sertabs: SerTab[],
  paneId: string,
  ctx: ReconcileCtx,
): Tab[] {
  const out: Tab[] = [];
  for (const sertab of sertabs) {
    const kind = sertab.k ?? "f";
    if (kind === "s" || kind === "h") continue;
    const matched = ctx.match.byRemote.get(sertab);
    if (matched) {
      // Terminal titles are shared structure (a rename should co-view);
      // every other per-tab field on a matched tab stays local.
      if (
        matched.kind === "terminal" &&
        typeof sertab.n === "string" &&
        sertab.n &&
        sertab.n !== matched.title
      ) {
        matched.title = sertab.n;
      }
      ctx.materialized.set(sertab, matched);
      out.push(matched);
      continue;
    }
    if (kind === "t") {
      if (!sertab.tsid) {
        ctx.diverged = true;
        continue;
      }
      const tab = restoreTerminalTabFromSer(sertab);
      ctx.materialized.set(sertab, tab);
      out.push(tab);
      continue;
    }
    const tab =
      kind === "g"
        ? restoreGraphTabFromSer(sertab)
        : kind === "b"
          ? restoreBrowserTabFromSer(sertab)
          : kind === "d"
            ? restoreDashboardTabFromSer(sertab)
            : kind === "x"
              ? restoreExtensionTabFromSer(sertab)
              : restoreFileTabFromSer(sertab);
    if (!tab) continue;
    ctx.materialized.set(sertab, tab);
    out.push(tab);
    if (tab.kind === "file" && tab.path) {
      ctx.toLoad.push({ paneId, tabId: tab.id, path: tab.path });
    }
  }
  return out;
}

/// Local active tab wins while it survives on this side; otherwise the
/// remote `a` marker (resolved through the materialized map), then the
/// first tab.
function overlayActiveTabId(
  priorActiveId: string | null,
  sertabs: SerTab[],
  next: Tab[],
  ctx: ReconcileCtx,
): string | null {
  if (priorActiveId && next.some((t) => t.id === priorActiveId)) {
    return priorActiveId;
  }
  return remoteActiveTabId(sertabs, next, ctx);
}

function remoteActiveTabId(
  sertabs: SerTab[],
  next: Tab[],
  ctx: ReconcileCtx,
): string | null {
  const marked = sertabs.find((st) => st.a);
  const mapped = marked ? ctx.materialized.get(marked) : undefined;
  if (mapped && next.some((t) => t.id === mapped.id)) return mapped.id;
  return next[0]?.id ?? null;
}

/// Pane chrome shared by kept and rebuilt leaves: theme override and A/B
/// side visibility. Absent `ht` means "follow global": clear the
/// override rather than keeping a stale local one.
function applyLeafChrome(remoteLeaf: SerLeaf, live: LeafNode): void {
  live.theme =
    remoteLeaf.ht === "d" ? "dark" : remoteLeaf.ht === "l" ? "light" : undefined;
  const side: PaneSide = remoteLeaf.sb ? "b" : "a";
  if (paneSide(live) !== side) {
    live.side = side;
    // Mirror flipHybrid: landing on a side that has tabs but no active
    // id seeds the first tab so the flip shows content.
    const tabs = paneTabs(live, side);
    if (!paneActiveTabId(live, side) && tabs.length > 0) {
      setPaneActiveTabId(live, tabs[0]!.id, side);
    }
  }
}

function serializedLeaves(node: SerNode | null, out: SerLeaf[] = []): SerLeaf[] {
  if (!node) return out;
  if (node.k === "l") {
    out.push(node);
    return out;
  }
  serializedLeaves(node.a, out);
  serializedLeaves(node.b, out);
  return out;
}

/// True when a serialized layout carries durable content -- at least one
/// non-terminal tab (a file/browser/graph/hybrid/dashboard surface).
/// Terminal tabs (`k:"t"`) are ephemeral: the PTY dies on restart and a
/// saved `tsid` only respawns a fresh shell, so a window whose tabs are ALL
/// terminals (or has none) is not worth persisting as a saved window. Used
/// by `serializeSession()` so a terminal-only window deletes its blob
/// instead of saving it.
export function layoutHasDurableContent(layout: SerNode | null): boolean {
  for (const leaf of serializedLeaves(layout)) {
    // Side A plus side B tabs.
    for (const tab of [...leaf.t, ...(leaf.bt ?? [])]) {
      if ((tab.k ?? "f") !== "t") return true;
    }
  }
  return false;
}

/// True when a serialized layout has at least one terminal tab carrying a
/// `tsid` -- i.e. a live server-side PTY to RE-ATTACH on reload. A terminal
/// without a tsid (not yet connected, or its session ended) has nothing to
/// reattach, so persisting a reload snapshot of it would only spawn a stray
/// fresh PTY when restored. Gates the all-terminal reload snapshot in
/// store.svelte.ts so a tsid-less terminal layout is never snapshotted.
export function layoutHasReattachableTerminal(layout: SerNode | null): boolean {
  for (const leaf of serializedLeaves(layout)) {
    for (const tab of [...leaf.t, ...(leaf.bt ?? [])]) {
      if ((tab.k ?? "f") === "t" && !!tab.tsid) return true;
    }
  }
  return false;
}

/// True when a serialized layout is worth persisting for its STRUCTURE alone,
/// even with no durable content and no reattachable PTY: a split (more than one
/// pane, so empty panes survive) or a terminal-only window. Restoring it
/// recreates the panes and spawns FRESH shells for the terminals -- the PTYs are
/// gone after a restart or a workspace off->on, and the layout is what we keep.
/// Gates the on-disk session save (store.svelte.ts) so a terminal-only or
/// empty-split window does not restore blank. A single empty pane stays
/// unpersisted (it is just the default window).
export function layoutHasPersistableStructure(layout: SerNode | null): boolean {
  if (!layout) return false;
  const leaves = serializedLeaves(layout);
  if (leaves.length > 1) return true;
  for (const leaf of leaves) {
    for (const tab of [...leaf.t, ...(leaf.bt ?? [])]) {
      if ((tab.k ?? "f") === "t") return true;
    }
  }
  return false;
}

function firstLeafId(nodeId: string): string {
  const n = layout.nodes[nodeId];
  if (!n) return layout.rootId;
  if (n.kind === "leaf") return n.id;
  return firstLeafId(n.a);
}

export async function saveTab(t: Tab): Promise<void> {
  if (t.kind !== "file") return;
  await performSave(t);
}

/// End the missing state of a tab a move of the page's took to the path its
/// file went to, at the move's answer: a word that the file went, heard from
/// the path it left while the move was on its way, is not of the file the
/// tab went with. A load's error stays: a tab whose read failed holds none of
/// the file, and reads as failed until a load gives it the file's text.
/// No-op if no tab matches.
///
/// The page's own move marks nothing missing while it is on its way
/// (`leavesByOwnMove`), so a tab still missing its file at the answer was
/// missing it before the move, and the file the move brought is another
/// program's. Where the tab holds text that may be its only copy, that text
/// is kept unsaved, as a load that finds a file back under it keeps it
/// (`fileBackUnderText`): a save meets the file as the write conflict, a
/// session that takes the tab asks, and a close asks.
export function clearMovedTabMissing(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found?.tab.fileMissing) return;
  const t = found.tab;
  const onlyCopy = holdsOnlyCopyText(t);
  t.fileMissing = null;
  if (onlyCopy) withholdLiveSave(t, MOVED_UNDER_TEXT_REASON);
}

/// What the save line says of a tab missing its file that a move took to the
/// file it brought.
const MOVED_UNDER_TEXT_REASON = "the file the move brought here may hold other text; a save meets it as a conflict";

export function markTabFileMissing(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found) return;
  markFileMissing(found.tab);
  // A workspace's draft did not move to another path of the workspace, so
  // no file of the workspace is suggested in its place.
  if (isDraftClientPath(found.tab.path)) return;
  void runSuggestReopenLookup(tabId, found.tab.path);
}

/// Mark as missing every open tab on a draft whose lifetime the drafts list
/// no longer has: the draft was discarded or saved to the workspace, here or
/// in another window. Runs after each answered list.
function markGoneDraftTabs(): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind !== "file" || t.fileMissing || !draftGone(t.path)) continue;
      markFileMissing(t);
    }
  }
}
onDraftsListed(markGoneDraftTabs);

/// Whether a tab is open on a workspace's draft.
export function hasWorkspaceDraftTab(): boolean {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "file" && isDraftClientPath(t.path)) return true;
    }
  }
  return false;
}

/// A draft was saved to the workspace, here or in another window: each tab
/// on its primary follows the file to `destination`. A tab already marked
/// missing follows too and loses the mark, since the list and the news of
/// the promotion arrive in either order. A clean buffer is read again from
/// the new path. One that holds unsaved text, loading or not, is kept as
/// typed, and its next save meets the file that is there now
/// (`reloadPromotedDraftTab`).
export function followPromotedDraft(source: string, destination: string): void {
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind !== "file" || t.path !== source) continue;
      void reloadPromotedDraftTab(t, destination);
    }
  }
}

/// Debounced watcher-event reaction for "Removed" / "Renamed"
/// frames on an open file's path. Atomic-write patterns (temp +
/// rename) make the file vanish for a few milliseconds before
/// reappearing under the same name; chan's own self-write
/// dedupe usually suppresses the echo but races still leak
/// through, and external editors that don't go through
/// chan-server bypass the dedupe entirely. Delay the missing-
/// check long enough for the path to come back if it's going
/// to, then resolve via a path stat.
const pendingMissingChecks = new Map<string, ReturnType<typeof setTimeout>>();
const MISSING_CHECK_DEBOUNCE_MS = 150;

/// A check of a tab's file whose read said nothing of the file (no answer
/// within the load's bound, a transport error, a refusal other than 404) is
/// asked again, by tab id, after a wait that doubles from the first to the
/// last: the word that started it (the watcher's removal, a refused attach,
/// a move's end) has no other check behind it, and a tab whose file is gone
/// would read saved over no file. A read that answers ends it, and so does
/// the watcher's word that the file is back (`cancelMissingFileCheck`).
const fileCheckRetries = new Map<string, { timer: ReturnType<typeof setTimeout> | null; attempts: number }>();
const FILE_CHECK_RETRY_FIRST_MS = 1_000;
const FILE_CHECK_RETRY_MAX_MS = 30_000;

/// The tabs a check of whether their file is there has asked about and no
/// read has answered for yet, by id: from the watcher's word that the file
/// was removed (`scheduleMissingFileCheck`), a refused attach's or a move's
/// end's question (`checkFileIsThere`), through each read that said nothing
/// of the file and the wait before it is asked again (`fileCheckRetries`),
/// until a read answers, the watcher says the file is back, or the tab left
/// the path (`fileCheckAnswered`). The file may be gone meanwhile, so the
/// tab may hold the only copy of its text (`holdsUncheckedFileText`). It is
/// reactive, as `removalsHeard` is: a tab's host keeps its recovery record
/// while that holds, from the moment the check is asked.
const fileChecksUnanswered = new SvelteSet<string>();

function askFileCheckAgain(tabId: string, check: () => void): void {
  fileChecksUnanswered.add(tabId);
  const prior = fileCheckRetries.get(tabId);
  if (prior?.timer) clearTimeout(prior.timer);
  const attempts = (prior?.attempts ?? 0) + 1;
  const entry: { timer: ReturnType<typeof setTimeout> | null; attempts: number } = { timer: null, attempts };
  entry.timer = setTimeout(() => {
    entry.timer = null;
    check();
  }, Math.min(FILE_CHECK_RETRY_FIRST_MS * 2 ** (attempts - 1), FILE_CHECK_RETRY_MAX_MS));
  fileCheckRetries.set(tabId, entry);
}

function fileCheckAnswered(tabId: string): void {
  const prior = fileCheckRetries.get(tabId);
  if (prior?.timer) clearTimeout(prior.timer);
  fileCheckRetries.delete(tabId);
  fileChecksUnanswered.delete(tabId);
}

/// The watcher's removals heard while a live session held the tab, by tab
/// id: the path each named. The session speaks for the path while the page
/// can hear it, so the check waits. It is not dropped: a session that ends
/// or loses its channel with no word of the file leaves nobody else to say
/// the file is gone, and the tab would read saved over no file.
const removalsHeard = new SvelteMap<string, string>();

/// A tab's session changed state with a removal heard for the tab. One the
/// server has answered since speaks for the path (its `removed`, its disk
/// conflict, or a snapshot of the file that is there), and so does a tab
/// already marked missing: the removal is forgotten. A session that no
/// longer holds the tab (stopped, released, or past its reconnect grace)
/// leaves the check to the files route, as for a tab with no session.
function settleRemovalHeard(t: FileTab, answered: boolean): void {
  const path = removalsHeard.get(t.id);
  if (path === undefined) return;
  if (answered || t.fileMissing) {
    removalsHeard.delete(t.id);
    return;
  }
  if (isDocAttached(t)) return;
  removalsHeard.delete(t.id);
  scheduleMissingFileCheck(t.id, path);
}

/// Test seam: forget every check of a tab's file and every removal held for
/// a session, as a page that starts afresh has none. A test that ends with a
/// check's wait pending under fake timers drops the wait's timer, and its
/// tab's id, reused by the next test, would read as one a check has not
/// answered for.
export function forgetFileChecksForTests(): void {
  for (const entry of fileCheckRetries.values()) if (entry.timer) clearTimeout(entry.timer);
  fileCheckRetries.clear();
  for (const timer of pendingMissingChecks.values()) clearTimeout(timer);
  pendingMissingChecks.clear();
  fileChecksUnanswered.clear();
  removalsHeard.clear();
}

export function scheduleMissingFileCheck(tabId: string, path: string): void {
  // An attached tab's authority owns the path lifecycle: the session's
  // `removed` frame routes into the missing-file machinery directly, so
  // a watcher-driven probe would double-fire and race the reconciler's
  // rename handling. The removal is kept for the session's end
  // (`settleRemovalHeard`).
  const attached = findFileTabById(tabId);
  if (attached && isDocAttached(attached.tab)) {
    removalsHeard.set(tabId, path);
    return;
  }
  fileChecksUnanswered.add(tabId);
  const prior = pendingMissingChecks.get(tabId);
  if (prior !== undefined) clearTimeout(prior);
  const timer = setTimeout(() => {
    pendingMissingChecks.delete(tabId);
    void resolveMissingFileCheck(tabId, path);
  }, MISSING_CHECK_DEBOUNCE_MS);
  pendingMissingChecks.set(tabId, timer);
}

/// Cancel any pending missing-file check for `tabId`. Called
/// when a subsequent watcher frame (e.g. a "Created" that
/// follows a temp + rename "Removed") confirms the file is
/// back; the check would resolve the same way but cancelling
/// avoids the extra read.
export function cancelMissingFileCheck(tabId: string): void {
  removalsHeard.delete(tabId);
  fileCheckAnswered(tabId);
  const prior = pendingMissingChecks.get(tabId);
  if (prior === undefined) return;
  clearTimeout(prior);
  pendingMissingChecks.delete(tabId);
}

/// The paths, files and folders, that a move this page asked for is taking
/// away, each with the number of such moves: from the request's send until
/// the page has followed its answer (`rekeyTabsForRename`) or heard that it
/// was refused or failed.
///
/// chan-server writes the sessions at a move's sources, renames, and then has
/// each of those sessions let its file go and say `removed` on the path the
/// file left, before it answers the move; a push it reads after that write is
/// refused as `removed`, and an attach that waited for the move finds no file.
/// The page that asked for the move hears those words first, and they are not
/// of a file that went: the file is where the move put it, and the answer
/// takes the tab there. So while a tab's path is leaving by such a move,
/// nothing marks the tab missing, drops what it names or withholds its save
/// on those words (`leavesByOwnMove`). A move that ends without taking the
/// tab (refused, failed, or answered where the page could not hear it) has
/// each such word asked for again, of the server as it is then. The watcher's
/// frames for those paths are dropped meanwhile too, by the file browser, so
/// a tab no live session holds, left at such a path, is asked about at the
/// files route then (`checkFileIsThere`): a move that got no answer may have
/// taken its file.
const ownMovesOut = new Map<string, number>();

/// The tabs whose load found no file at a path the page's own move was
/// taking away, by id: the read reached the server after the move's rename.
/// Each is read again at the path the move takes it to, or asked about at
/// the path it is left at.
const loadsCutByOwnMove = new Set<string>();

/// A move this page asked for of `sources` is on its way (`out`), or has
/// ended: its answer followed, or its refusal or failure heard.
export function ownMoveIsOut(sources: readonly string[], out: boolean): void {
  for (const source of sources) {
    const n = (ownMovesOut.get(source) ?? 0) + (out ? 1 : -1);
    if (n > 0) ownMovesOut.set(source, n);
    else ownMovesOut.delete(source);
  }
  if (out) return;
  for (const source of sources) {
    if (ownMovesOut.has(source)) continue;
    for (const hook of ownMoveEndedHooks) hook(source);
    // A tab a live session holds has that session to speak for its path.
    for (const node of Object.values(layout.nodes)) {
      if (node.kind !== "leaf") continue;
      for (const t of allPaneTabs(node)) {
        if (t.kind !== "file" || !isAtOrUnder(t.path, source)) continue;
        loadsCutByOwnMove.delete(t.id);
        if (!isDocAttached(t)) checkFileIsThere(t.id, t.path);
      }
    }
  }
}

/// Whether `path` is one a move this page asked for is taking away: a source
/// of such a move, or a path under a folder that is one (`ownMovesOut`).
export function leavesByOwnMove(path: string): boolean {
  for (const source of ownMovesOut.keys()) if (isAtOrUnder(path, source)) return true;
  return false;
}

/// Whether `path` is `root` or a path under the folder `root`.
export function isAtOrUnder(path: string, root: string): boolean {
  return path === root || path.startsWith(`${root}/`);
}

/// A live session's attach was refused for good. The refusal does not say
/// why, and one reason is that the file is gone with no session left to say
/// so: the files route is asked whether the file is there, and a tab whose
/// file is not is marked missing. Nothing is loaded: a file that is there
/// was refused for another reason, which a load would only meet again at the
/// attach it leads to. A refusal heard while a move of this page's takes the
/// path away is the move's own (no file is left there, and the answer takes
/// the tab to where it is), so nothing is asked then: the move's end asks
/// about a tab it left at the path (`ownMoveIsOut`).
export function checkFileAfterRefusedAttach(tabId: string, path: string): void {
  if (leavesByOwnMove(path)) return;
  checkFileIsThere(tabId, path);
}

/// Ask the files route whether the file of the tab at `path` is there, and
/// mark the tab missing where it is not. Nothing is loaded, and a tab whose
/// file is there, or one that left the path, was marked or began a load
/// meanwhile, is left as it is. A tab that left the path or was marked
/// missing has nothing left to ask, and the check ends. A load reads the
/// file and speaks for it where it answers, but one that fails says nothing,
/// so a check asked again that meets a load waits and asks again: the chain
/// ends only at an answer.
function checkFileIsThere(tabId: string, path: string): void {
  const before = findFileTabById(tabId);
  if (!before || before.tab.path !== path || before.tab.fileMissing) {
    fileCheckAnswered(tabId);
    return;
  }
  if (before.tab.loading) {
    if (fileCheckRetries.has(tabId)) askFileCheckAgain(tabId, () => checkFileIsThere(tabId, path));
    return;
  }
  const renames = renamesFollowed(tabId);
  fileChecksUnanswered.add(tabId);
  void api.read(path).then(() => fileCheckAnswered(tabId), (e: unknown) => {
    // A read that said nothing of the file is asked again.
    if (!isMissingFileError(e)) {
      askFileCheckAgain(tabId, () => checkFileIsThere(tabId, path));
      return;
    }
    fileCheckAnswered(tabId);
    if (!noFileReadSaysGone(tabId, path, renames)) return;
    const found = findFileTabById(tabId);
    if (found && !found.tab.fileMissing) markTabFileMissing(tabId);
  });
}

/// The renames each file tab has followed (`rekeyTabsForRename`), by id.
const renameCounts = new Map<string, number>();

function renamesFollowed(tabId: string): number {
  return renameCounts.get(tabId) ?? 0;
}

/// Test seam: the renames counted for `tabId`.
export function renamesFollowedForTests(tabId: string): number {
  return renamesFollowed(tabId);
}

/// Whether a read of `path`, asked for the tab with `tabId` when it had
/// followed `renames` renames, that found no file there says the tab's file
/// is gone. It says so only of the file the tab was at when it was asked: a
/// tab that has followed a rename since is at another file, back at that
/// path included, where the rename put the file it left. Nor does it while a
/// move this page asked for is taking the path away, since that move's rename
/// leaves no file there; the move's end asks again of a tab it leaves at the
/// path (`ownMoveIsOut`).
function noFileReadSaysGone(tabId: string, path: string, renames: number): boolean {
  if (renamesFollowed(tabId) !== renames || leavesByOwnMove(path)) return false;
  return findFileTabById(tabId)?.tab.path === path;
}

async function resolveMissingFileCheck(
  tabId: string,
  path: string,
): Promise<void> {
  const before = findFileTabById(tabId);
  // Watcher event was for a stale path that the tab no longer
  // points at (rename rekey happened in between). Drop, with any check of
  // the path the tab left that was to be asked again.
  if (!before || before.tab.path !== path) {
    fileCheckAnswered(tabId);
    return;
  }
  // Input an editor still holds is not in the buffer yet, so the tab would
  // read clean and the reload below would replace what was just entered.
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) {
    fileCheckAnswered(tabId);
    return;
  }
  const tab = found.tab;
  if (holdsUnsavedText(tab)) {
    // Buffer is dirty. Don't clobber the user's in-flight typing; just
    // probe existence and clear / set fileMissing.
    const renames = renamesFollowed(tabId);
    try {
      await api.read(path);
      fileCheckAnswered(tabId);
      tab.fileMissing = null;
      tab.error = null;
    } catch (e) {
      // Any other error (no answer, a transport's, another status) says
      // nothing of the file: the tab is left as it is, and asked about again.
      if (!isMissingFileError(e)) {
        askFileCheckAgain(tabId, () => scheduleMissingFileCheck(tabId, path));
        return;
      }
      fileCheckAnswered(tabId);
      // The read was of `path`: a tab a rename took from it meanwhile is not
      // missing the file it went with.
      if (noFileReadSaysGone(tabId, path, renames)) markTabFileMissing(tabId);
    }
    return;
  }
  // Clean buffer - full reload is safe. loadTabContent fires
  // markFileMissing on a genuine 404 in its catch branch, and keeps the text
  // of a missing tab that may be its only copy where the file is back with
  // other text (`fileBackUnderText`). A read that failed (no answer within
  // the load's bound, a transport error, another status) keeps the tab's
  // text and says nothing of the file, so the check is asked again.
  const ended = await loadTabContent(tabId, path);
  if (ended === "failed") {
    askFileCheckAgain(tabId, () => scheduleMissingFileCheck(tabId, path));
    return;
  }
  fileCheckAnswered(tabId);
  if (tab.fileMissing) {
    void runSuggestReopenLookup(tabId, path);
  }
}

/// Best-effort "did the file just move?" lookup. Runs after a
/// genuine missing-file detection. Requests exact-basename
/// candidates and drops the original path; only surfaces a
/// suggestion when there's a unique candidate. Ambiguous results leave
/// `suggestedPath` null so the user is steered to Find.
async function runSuggestReopenLookup(
  tabId: string,
  path: string,
): Promise<void> {
  const name = basename(path);
  if (!name) return;
  let candidates: string[] = [];
  try {
    const hits = await api.search(name, 5);
    candidates = hits
      .map((h) => h.path)
      .filter((candidate) => candidate !== path);
  } catch {
    // Search failure is non-blocking; missing-file UX is still
    // usable without the suggestion.
    return;
  }
  const found = findFileTabById(tabId);
  if (!found || !found.tab.fileMissing) return;
  if (found.tab.path !== path) return;
  found.tab.fileMissing.suggestedPath =
    candidates.length === 1 ? candidates[0] : null;
}

/// Try to reload the missing file at its ORIGINAL path. Used by the
/// missing-file panel's Re-open button. It asks first where the tab's text
/// may be its only copy (`askReopenOverText`), since this read and the pick
/// that follows it replace that text. Returns true when there is nothing
/// more to do: the load succeeded (the panel goes away in that branch), the
/// read failed another way, or the person kept the tab's text; false when
/// the file is still gone and the person agreed (the caller falls through
/// to FB navigation so the user can pick the moved file, with that answer).
export async function attemptInPlaceReopen(
  tabId: string,
): Promise<boolean> {
  if (!(await askReopenOverText(tabId))) return true;
  // A tab closed while it was asked has nothing left to re-open.
  const found = findFileTabById(tabId);
  if (!found) return true;
  const path = found.tab.path;
  found.tab.loading = true;
  const ended = await loadTabContent(tabId, path, undefined, undefined, true);
  const after = findFileTabById(tabId);
  // A read that failed another way says nothing of where the file is: the
  // tab keeps its missing state and its text, the status says the reload
  // failed, and no pick of a moved file starts over that.
  return after !== null && (after.tab.fileMissing === null || ended === "failed");
}

/// Write a missing-file tab's buffer back to its own path: the missing state's
/// Save here. It reads the path first.
///
/// Where the file is gone, the write creates only (`createOnly`): it creates
/// the file and any folder above it that went with it, and a file that takes
/// the name after the read refuses the write as the write conflict, which the
/// tab meets as such. Against a server that reads no create only, the read is
/// the guard it was, and a file that takes the name between the read and the
/// write is replaced, as before.
///
/// Where the file is back, the tab is no longer missing it. A tab that holds
/// a token for the file saves as any save does, naming that token and its
/// base, so a file that holds the tab's base text takes the write and any
/// other is the write conflict. A tab that holds none writes nothing: the
/// file is another program's, and the tab meets it as the write conflict
/// from the read's answer, which no server can then replace by a write that
/// names no time. Its later saves create only.
///
/// A save the gate holds writes nothing, so it keeps the tokens a later
/// session judges the held push by.
export async function saveMissingTabHere(tabId: string): Promise<void> {
  const found = findFileTabById(tabId);
  if (!found || !found.tab.fileMissing) return;
  const path = found.tab.path;
  let back: FileResponse | null;
  try {
    back = await api.read(path);
  } catch (e) {
    if (!isMissingFileError(e)) {
      notify(`Save failed: ${(e as Error).message}`);
      return;
    }
    back = null;
  }
  const live = liveFileTabById(tabId);
  if (!live || live.path !== path || !live.fileMissing) return;
  if (back !== null) {
    live.fileMissing = null;
    if (live.savedMtimeNs == null && live.savedMtime == null) {
      live.createOnly = true;
      showConflict({
        kind: "classic",
        tabId,
        path,
        currentMtime: back.mtime ?? null,
        currentMtimeNs: back.mtime_ns ?? null,
        currentAuthorityVersion: back.authority_version ?? null,
        currentAuthorityEpoch: back.authority_epoch ?? null,
        diskConflicted: back.disk_conflicted ?? false,
      });
      return;
    }
  } else {
    if (!isDocSavePaused(live)) {
      live.savedMtime = null;
      live.savedMtimeNs = null;
      live.authorityVersion = null;
      live.authorityEpoch = null;
      live.diskConflicted = false;
    }
    live.createOnly = true;
  }
  try {
    await performSave(live);
  } catch (e) {
    const after = liveFileTabById(tabId) ?? live;
    after.saveError = classicSaveFailure(e);
    notify(`Save failed: ${(e as Error).message}`);
  }
}

/// The instruction a re-open by a pick shows while it waits for the user.
export const MISSING_FILE_REOPEN_STATUS = "Choose the moved file in Files to re-open this tab";

/// Whether the pick's instruction still shows. The status lives in the
/// store, which this module cannot import, so it is read through the status
/// bus.
export function missingFileReopenInstructionShows(): boolean {
  return statusShows(MISSING_FILE_REOPEN_STATUS);
}

/// Arm the re-open of a missing-file tab: the next file opened into its pane
/// replaces it. A "pick" waits for the user to choose the moved file in Files
/// and is live only while its instruction shows; an "open" ends when the
/// caller's own open settles, through `endMissingFileReopen`. `consented`
/// says the person already agreed to replace the tab's text
/// (`attemptInPlaceReopen` asked); otherwise the open asks first where that
/// text may be its only copy.
export function beginMissingFileReopen(tabId: string, by: "pick" | "open", consented = false): void {
  const found = findFileTabById(tabId);
  if (!found || found.tab.fileMissing === null) return;
  pendingMissingFileReopen = { tabId, by, consented };
  const node = layout.nodes[found.paneId];
  if (node?.kind === "leaf") {
    const match = findTabInPane(node, tabId);
    if (match) {
      node.side = match.side;
      setPaneActiveTabId(node, tabId, match.side);
    }
  }
  layout.activePaneId = found.paneId;
}

/// End the re-open of `tabId`; return whether it owned the armed request.
export function endMissingFileReopen(tabId: string): boolean {
  if (pendingMissingFileReopen?.tabId !== tabId) return false;
  pendingMissingFileReopen = null;
  return true;
}

/// Refresh a non-dirty tab's content from disk. Used by user-initiated
/// flows that intend to adopt the new disk content (e.g. file replace).
/// If the buffer is dirty, it is left alone. Not used for watcher events;
/// watcher events must not silently reload an open doc (see `flagExternalChange`).
///
/// Answers how the load ended, "unsaved" where the tab holds unsaved text
/// and none ran, or null where the tab is gone, so a caller can say that a
/// tab did not take the disk content, and why, rather than that it did.
export async function refreshTabFromDisk(tabId: string): Promise<RefreshEnd | null> {
  const before = findFileTabById(tabId);
  if (!before) return null;
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) return null;
  if (holdsUnsavedText(found.tab)) return "unsaved";
  return loadTabContent(found.tab.id, found.tab.path);
}

/// How a refresh of an open tab from disk ended: its load's end, or
/// "unsaved" where the tab holds unsaved text and was not reloaded.
export type RefreshEnd = LoadEnd | "unsaved";

/// A watcher event needs a banner on this open file's path. Do NOT reload:
/// replacing the doc snaps the caret to 1:1 while the user is typing.
/// Raise the dismissable "changed on disk" banner instead; the user opts
/// into the reload, or their next save hits the 409 conflict modal.
/// Applies to clean and dirty buffers
/// (workspace saves have their echoes dropped; standalone saves carry
/// their writer, and the watch handler skips this window's own echo).
export function flagExternalChange(tabId: string): void {
  const found = findFileTabById(tabId);
  if (!found) return;
  // Attached tabs merge external writes live through the authority's
  // reconciler; the banner is for the classic disk-mediated path only.
  if (isDocAttached(found.tab)) return;
  found.tab.externalChange = true;
}

/// Dismiss the "changed on disk" banner without reloading (the user
/// chose to keep editing). It re-raises on the next external write.
export function dismissExternalChange(tabId: string): void {
  const found = findFileTabById(tabId);
  if (found) found.tab.externalChange = false;
}

/// Adopt the live user-write bit carried on a watcher frame. chmod
/// does not touch mtime, so neither the doc-session reconciler nor the
/// banner path ever surfaces a permission flip: without this the
/// locked lamp and the editor's readOnly only ever re-sample on load.
export function applyFsWritable(tabId: string, writable: boolean): void {
  const found = findFileTabById(tabId);
  if (found) found.tab.fsWritable = writable;
}

export async function reloadTabFromDisk(tabId: string): Promise<void> {
  const found = findFileTabById(tabId);
  if (!found) return;
  await loadTabContent(found.tab.id, found.tab.path);
}

/// The changed-on-disk banner's Reload. Its load would install the file's
/// text over unsaved text where the file is there, so the person is asked
/// first, as Reload from disk asks (`forceReloadFromDisk`). A missing file's
/// text is kept by the load itself (`fileBackUnderText`).
export async function reloadChangedOnDisk(tabId: string): Promise<void> {
  const before = findFileTabById(tabId);
  if (!before) return;
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) return;
  if (found.tab.fileMissing === null && holdsUnsavedText(found.tab)) {
    await forceReloadFromDisk(tabId);
    return;
  }
  await loadTabContent(found.tab.id, found.tab.path);
}

/// Force-adopt the on-disk content for `tabId`, discarding whatever
/// the buffer or the live authority holds instead. The user-initiated
/// escape hatch (context-menu "Reload from disk", the conflict
/// banner): a live doc session must adopt the disk SERVER-side through
/// the resolve route -- the diverted GET would otherwise serve the
/// stale authority right back -- while classic tabs simply re-fetch.
/// Prompts before discarding unsaved edits or a conflict's authority
/// side.
export async function forceReloadFromDisk(tabId: string): Promise<void> {
  const before = findFileTabById(tabId);
  if (!before) return;
  flushTabEdits([before.tab]);
  const found = findFileTabById(tabId);
  if (!found) return;
  let t = found.tab;
  if (holdsOnlyCopyText(t) || t.diskConflicted || isDocUnflushed(t.id)) {
    const throughSession = sessionReloads(t);
    const ok = await uiConfirm({
      title: "Reload from disk?",
      message: throughSession
        ? DOC_DISK_CONFLICT_BODY
        : holdsUnsavedText(t)
          ? "Unsaved changes in this tab will be replaced by the file on disk."
          : "This tab's text, which may be its only copy, will be replaced by the file on disk.",
      confirmLabel: throughSession ? "Use disk text (replace everyone's live edits)" : "Reload",
      destructive: true,
    });
    if (!ok) return;
    // The question took a turn or more: a move may have replaced the tab.
    const asked = liveFileTabById(tabId);
    if (!asked) return;
    t = asked;
  }
  await takeDiskText(t);
}

/// Whether a Reload from disk of `t` goes through the resolve route: a live
/// session holds the tab (attached, holding its saves in any state but
/// stopped, degraded past its reconnect grace included) or holds a disk
/// conflict over it. Such a session serves its own text to the files
/// route's read, so only the resolve route reads the disk.
function sessionReloads(t: FileTab): boolean {
  return isDocAttached(t) || t.diskConflicted === true || docSavePausedQueries.some((q) => q(t.id));
}

/// Tell the live sessions that a resolution's request to the resolve route
/// for `path` is out, or dealt with (`sendResolution`).
function resolutionIsOut(path: string, out: boolean): void {
  for (const hook of docResolvingHooks) hook(path, out);
}

/// Send a disk conflict's resolution for `path` and hand its answer to
/// `take`: the one way a choice of the page reaches the resolve route, the
/// dialog's Reload and Overwrite, Reload from disk and Overwrite disk alike.
///
/// The request names what the person chose over (`chosen`), and the server
/// takes the side only while its session holds that, refusing it otherwise
/// (`stale_resolution`). While the request is out no session of this page at
/// the path sends an edit (`resolutionIsOut`): the server discards what its
/// session there holds unwritten at a Reload, and writes it at an Overwrite,
/// when the request reaches it, which can be after a push the page sent
/// later. Text typed since the choice is not what the person gave up or
/// chose to write, so it is held, never the server's to discard, and no edit
/// the page sends after the choice makes the server refuse it. The hold
/// is by the path the request names, not the tab that asked: a second tab of
/// the file sends into the same document, and so does the session that takes
/// the tab once a rename has brought it back to the path. It ends once `take`
/// has dealt with the answer, at a refusal, or where the transport gives up
/// on the request, and what was held goes then; a refusal is the caller's to
/// handle, after the hold. `before` runs once the hold is on: a Reload
/// flushes the editor's pending input there, so what the person entered
/// before choosing is held, never sent, and is the text given up.
async function sendResolution<T>(
  path: string,
  action: "reload" | "overwrite",
  chosen: ChosenOver,
  take: (response: FileResponse) => T,
  before?: () => void,
): Promise<T> {
  resolutionIsOut(path, true);
  try {
    before?.();
    return take(await api.resolveSessionConflict(path, action, chosen));
  } finally {
    resolutionIsOut(path, false);
  }
}

/// The Reload itself, the person having chosen the file's text: through the
/// resolve route where a session holds the tab, by a load otherwise. The
/// request names what the tab shows as the person answers (`chosenOnTab`).
async function takeDiskText(t: FileTab): Promise<void> {
  if (sessionReloads(t)) {
    const path = t.path;
    let over = t.content;
    let editsAt = localEditsOf(t.id);
    const chosen = chosenOnTab(t);
    if (chosen === null) {
      notify(notShownSentence("Reload from disk", path));
      return;
    }
    try {
      await sendResolution(path, "reload", chosen, (response) => {
        const live = liveFileTabById(t.id);
        if (live && live.path === path) adoptDiskResolution(live, response, over, editsAt);
      }, () => {
        flushTabEdits([t]);
        over = (liveFileTabById(t.id) ?? t).content;
        editsAt = localEditsOf(t.id);
      });
    } catch (e) {
      // 404 = no live session after all; the classic re-fetch below is
      // the honest fallback. Anything else means a LIVE session could
      // not adopt the disk (unreadable file) -- falling back would hit
      // the diverted GET and re-serve the stale authority as if it
      // were a reload, so surface the failure instead. A refusal over a
      // session that moved on is asked again, the hold off by then, so
      // what is typed while the question is open goes as any edit does.
      if (isStaleResolution(e)) await askReloadAgain(t.id, path);
      else if (!(e instanceof ApiError && e.status === 404)) notify(`Reload from disk failed: ${(e as Error).message}`);
      else await loadWhereNoSessionResolved(t.id, path, over);
    }
    return;
  }
  // The person chose the file's text, asked first where the tab's may be its
  // only copy.
  await loadTabContent(t.id, t.path, undefined, undefined, true);
}

/// The resolve route refused a Reload from disk: the session had taken an
/// edit after the person chose (another window's, or one this page sent after
/// it gave up on an earlier Reload's request), or another session object holds
/// the path, and nothing was discarded. The page reads the path once and asks
/// again; a no, or a read that fails, sends nothing. Only while the tab is
/// still at that path.
///
/// A yes names what the tab shows as the person answers, as the first yes
/// did, and never what the read names: the read can hold text the editor has
/// not shown (another writer's edit whose frame is still on the socket), and
/// a Reload chosen over it would discard text the person never saw. Where the
/// editor has taken that text by the yes, the request names it; where it has
/// not, the server refuses again and the page asks again.
async function askReloadAgain(tabId: string, path: string): Promise<void> {
  if (await readToAskAgain(path) === null || liveFileTabById(tabId)?.path !== path) return;
  const ok = await uiConfirm({
    title: "Reload from disk?",
    message: `${path} changed after Reload from disk was chosen, and nothing was reloaded. ${DOC_DISK_CONFLICT_BODY}`,
    confirmLabel: "Use disk text (replace everyone's live edits)",
    destructive: true,
  });
  const asked = liveFileTabById(tabId);
  if (!ok || !asked || asked.path !== path) return;
  await takeDiskText(asked);
}

/// A Reload whose resolve route found no session to resolve (404): the
/// session went, or let go of its file and of the text it held, as the GET
/// answers a session whose file went. The load reads the file, and one that
/// finds it gone met no file: the tab keeps the text that session let go,
/// unsaved and missing its file, and the conflict is over, as where a
/// resolution's answer met no file (`keepTextOverGoneFile`), since no session
/// holds one.
async function loadWhereNoSessionResolved(tabId: string, path: string, over: string): Promise<void> {
  if (await loadTabContent(tabId, path, undefined, over) !== "missing") return;
  const live = liveFileTabById(tabId);
  if (!live || live.path !== path) return;
  live.diskConflicted = false;
  withholdLiveSave(live, FILE_GONE_REASON);
}

/// Resolve a retained session conflict in favor of the live authority:
/// the server's live text overwrites the external edit on disk. Destructive
/// for the OTHER writer's content, so it confirms like the reload half.
export async function overwriteDiskConflict(tabId: string): Promise<void> {
  const found = findFileTabById(tabId);
  if (!found || !found.tab.diskConflicted || found.tab.doc?.firstAttachChoice) return;
  await askOverwriteDisk(tabId, DOC_DISK_CONFLICT_BODY);
}

/// Ask Overwrite disk's question with `message` and, on yes, send it, naming
/// what the tab shows as the person answers. The server refuses an Overwrite
/// chosen over a version the session has passed, or another session object,
/// and writes nothing: the page reads the path once and, where a disk
/// conflict still stands, asks again, and a yes again names what the tab
/// shows then, never what the read names, which the editor may not have
/// shown (`askReloadAgain`). The disk side it decides over is the freshest
/// word of it as the question is asked (`conflictDiskOf`): the read that
/// asked it again named one, which the sessions at the path and the tab
/// took. A side the conflict takes in while the question is open is a file
/// the person was not shown, so the yes names the side shown, which the
/// server refuses, and the question is asked again over the new side, as the
/// dialog's is. It sends nothing more where the conflict is over, the person
/// says no, or the read fails.
async function askOverwriteDisk(tabId: string, message: string): Promise<void> {
  const shown = liveFileTabById(tabId);
  const shownDisk = shown ? conflictDiskOf(shown) : undefined;
  const ok = await uiConfirm({
    title: "Choose the live document or the disk file",
    message,
    confirmLabel: "Overwrite disk (revert external edits)",
    destructive: true,
  });
  if (!ok) return;
  // Asked again of the tab the layout holds once the question is answered:
  // a move may have replaced it, and the conflict may have ended or turned
  // into a choice meanwhile.
  const asked = liveFileTabById(tabId);
  if (!asked || !asked.diskConflicted || asked.doc?.firstAttachChoice) return;
  const path = asked.path;
  const chosen = chosenOnTab(asked);
  if (chosen === null) {
    notify(notShownSentence("Overwrite disk", path));
    return;
  }
  try {
    // The disk side the conflict held as the question was asked is the file
    // this Overwrite decides over: the server refuses it where its conflict
    // took in another side since, at the same time included, or the file
    // changed.
    let disk = shownDisk;
    if (disk?.side === undefined) {
      const read = await readConflictSide(tabId, path);
      if (read === "stop") return;
      disk = read ?? disk;
    }
    await sendResolution(path, "overwrite", overDisk(chosen, disk), (response) => {
      const live = liveFileTabById(tabId);
      if (live && live.path === path) adoptConflictResolution(live, response, "server");
    });
  } catch (e) {
    if (!isStaleResolution(e)) {
      notify(
        reportUncertainOutcome("Overwrite disk", e, null) ??
          `Overwrite disk failed: ${(e as Error).message}`,
      );
      return;
    }
    const read = await readToAskAgain(path);
    if (read === null || liveFileTabById(tabId)?.path !== path) return;
    if (read.disk_conflicted !== true) {
      notify(`Overwrite disk was not applied: ${path} changed after it was chosen, and its conflict with the disk is over.`);
      return;
    }
    // The conflict's disk side the read names is what the question asked
    // again decides over, unless a conflict frame names a later one before
    // the person answers, a drawing's as a document's: a read that names the
    // side the Overwrite was refused over is a word the server has not caught
    // up with, and the conflict takes the file in. The sessions at the path
    // took the read's side (`readToAskAgain`), and the tab takes it here.
    const live = liveFileTabById(tabId);
    if (live) takeConflictDisk(live, read);
    await askOverwriteDisk(tabId, `${path} changed after Overwrite disk was chosen, and nothing was written. ${DOC_DISK_CONFLICT_BODY}`);
  }
}

/// Aggregate read-only state across the whole window: true iff
/// every leaf pane has at least one file tab AND every active
/// file tab is in read mode (either user-toggled `readMode` or
/// filesystem-locked via `!fsWritable`). Walks layout.nodes so
/// callers reading this from a $derived re-run when any of those
/// fields flip. Returns false when there are no open file tabs
/// at all (an empty workspace isn't conceptually "in read mode").
export function isWindowFullyReadOnly(): boolean {
  let sawFile = false;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    if (paneTabs(node).length === 0) continue;
    const active = activeTabInPane(node);
    if (!active || active.kind !== "file") continue;
    sawFile = true;
    if (!active.readMode && active.fsWritable) return false;
  }
  return sawFile;
}

/// Look up every open tab for `path`, regardless of pane. The
/// watcher subscriber uses this to fan an external-edit event out
/// to the (potentially multiple) tabs viewing the same file.
export function tabsForPath(path: string): { paneId: string; tabId: string }[] {
  const out: { paneId: string; tabId: string }[] = [];
  for (const [paneId, node] of Object.entries(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind === "file" && t.path === path) {
        out.push({ paneId, tabId: t.id });
      }
    }
  }
  return out;
}

/// Rewrite tab paths in place after a rename/move. Handles both
/// the single-file rename (exact path match) and the directory
/// rename (every tab whose path starts with `from/`). Editor state
/// - buffer, cursor, dirty flag, savedMtime - is preserved so the
/// rename feels like a relabel rather than a close+reopen. The
/// server already moved the bytes atomically; mtime stays valid
/// for the moved file, so the next save's CAS check still works.
///
/// Tabs that were dirty stay dirty after the rename: the user's
/// unsaved buffer follows the file. If the new path doesn't accept
/// it (kind change, etc.) the next save surfaces the failure beside
/// the editor. Create-only goes with the tab too: the renamed file
/// is one the tab still holds no token for.
///
/// A load running on a renamed tab reads the path the file left, and
/// its install would put that answer on a tab no longer on it, so the
/// load ends here (`followRenameWhileLoading`).
export function rekeyTabsForRename(from: string, to: string): void {
  // Move the persisted caret(s) with the file/dir so a renamed file keeps its
  // remembered caret and does not orphan a stale entry.
  rekeyCaret(from, to);
  const dirPrefix = `${from}/`;
  const newDirPrefix = `${to}/`;
  for (const node of Object.values(layout.nodes)) {
    if (node.kind !== "leaf") continue;
    for (const t of allPaneTabs(node)) {
      if (t.kind !== "file") continue;
      const before = t.path;
      if (t.path === from) {
        // The doc session is keyed to the old path server-side; detach
        // now and let the acquire effect re-attach under the new path. The
        // session is told the tab leaves its path: text the server took and
        // has not written stays with the object at that path, and the file
        // that moved may never hold it.
        releaseDocSessionForTab(t.id, true, true);
        leavePushBehind(t);
        t.path = to;
      } else if (t.path.startsWith(dirPrefix)) {
        releaseDocSessionForTab(t.id, true, true);
        leavePushBehind(t);
        t.path = newDirPrefix + t.path.slice(dirPrefix.length);
      } else {
        continue;
      }
      renameCounts.set(t.id, renamesFollowed(t.id) + 1);
      // A drawing parse reason depends on the path's format; a failed write
      // still names an unwritten buffer after a rename. The hold stays.
      if (!isExcalidraw(t.path) && t.saveError?.startsWith(DRAWING_PARSE_FAILURE_PREFIX)) {
        t.saveError = null;
      }
      // A load the move itself cut short, by renaming before its read
      // arrived, is taken up where a load still reading is.
      const cut = loadsCutByOwnMove.delete(t.id);
      if (t.loading || cut) followRenameWhileLoading(t, before, cut);
    }
  }
}

/// End the load of a tab a rename moved from `before`: its read is of the
/// path the file left. A tab that holds unsaved text keeps it with the base
/// it descends from, as after a read that failed, and the status line says
/// so; any other tab (a clean buffer, a first open) is read again where the
/// file now is, a load that supersedes the one reading `before`. A re-open by
/// a pick reads another file, and a rename of the tab's own path (its
/// folder's) ends it the same way; the status line names the pick it ended.
/// A load the move itself cut short (`cut`: its read found no file at the
/// path the move was taking away) has ended and is taken up the same way.
function followRenameWhileLoading(t: FileTab, before: string, cut = false): void {
  const picked = tabLoadReopens.get(t.id);
  const ended = picked === undefined
    ? `Reload of ${before} ended: the file was renamed to ${t.path}.`
    : `Re-open of ${picked} ended: ${before} was renamed to ${t.path}.`;
  if (holdsUnsavedText(t)) {
    // A load the move cut short has ended already, and said nothing.
    if (!cut) endLoadKeepingText(t, `${ended} The tab keeps its text.`);
    return;
  }
  if (picked !== undefined) notify(ended);
  void loadTabContent(t.id, t.path);
}
