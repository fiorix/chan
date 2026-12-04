/// Editor hang-recovery via localStorage.
///
/// Persists unsaved editor content so a forced reload (the SPA hangs
/// and the user closes-and-reopens the window) doesn't lose unsaved
/// data. The mechanism:
///
///   * On every editor mutation (debounced ~500ms),
///     `queueBufferWrite(key, content, path)` stores
///     `{ content, updatedAt, path, sessionId }` under
///     `chan:editor-buffer:<key>`.
///   * On editor mount, `watchRecoveryOffer` compares any stored
///     buffer to the on-disk content and surfaces a restore banner
///     only when the buffer represents recoverable work.
///   * On save / clean transition, `clearCleanEditorBuffer` removes this
///     load's own entry or one the saved text holds; Discard removes
///     the offered entry through `discardRecoveryOffer`.
///   * On app load, `pruneEditorBuffers()` evicts entries past the TTL
///     and total-size cap.
///
/// Buffers are keyed on the workspace root plus the file's workspace-
/// relative path, not the in-memory tab id: tab ids are regenerated on
/// every page load, so a path key is what survives the reload the
/// recovery exists for, and the root scopes it so two workspaces with a
/// same-relative-path file (e.g. README.md) do not share one buffer.
///
/// Restore eligibility turns on `sessionId` and on whether its writer
/// still lives. Each page load gets a fresh SESSION_ID; a buffer carries
/// the id of the load that wrote it. The user's own live edits remount
/// the tab without reloading the page, so their buffer always matches
/// the current SESSION_ID and is treated as live (no banner). A buffer
/// of a DIFFERENT load is either a crashed or closed load's (the
/// crash-then-reload case) or another window's live work on the same
/// file. Each load holds a Web Lock for its life (editorLiveness.ts)
/// and stamps its entries once it holds it, so another window can tell
/// the two apart: a stamped entry whose writer's lock is free is
/// offered as left by an earlier load; one whose writer's lock is held
/// is not offered, and the tab decides again when the lock is released.
/// An entry without the stamp (an older release's, or a load without Web
/// Locks), or any entry read by a page without Web Locks, has unknown
/// liveness: it is offered in words that say the writer may still be
/// open, and never cleared by another load's clean tab.
///
/// localStorage SSR-safety: every entry point gates on
/// `typeof localStorage !== "undefined"` so unit tests (vitest node
/// env) and SSR builds don't blow up; they return null / no-op when
/// storage is unavailable.
///
/// Dirty or held mounts register by path so a clean sibling in this
/// page cannot erase their recovery entry. Two dirty tabs still share
/// one entry: the last writer wins while present, then the newest remaining
/// owner supplies its text. Other pages have separate registries.

import { storageKeyPart } from "../api/fileIdentity";
import { workspace } from "./workspace.svelte";
import { isStorageAvailable } from "./storage";
import { newUuid } from "./ids";
import { browserLockManager, holdLoadLock, probeWriter, writerGone } from "./editorLiveness";

const BUFFER_KEY_PREFIX = "chan:editor-buffer:";
/// A draft's buffer is kept under a prefix of its own, keyed by the parts of
/// its identity, so no key holds a draft's marked path and no workspace
/// file's key can equal a draft's.
const BUFFER_DRAFT_PREFIX = "chan:editor-buffer-draft:";
/// 7-day TTL. Stale buffers from forgotten tabs evict on the next page
/// load so localStorage doesn't accumulate forever.
const MAX_BUFFER_AGE_MS = 7 * 24 * 60 * 60 * 1000;
/// 10MB total cap across all editor buffers. localStorage quota is
/// typically 5-10MB per origin; staying under the lower bound avoids
/// quota errors on busy tabs.
const MAX_BUFFER_BYTES = 10 * 1024 * 1024;

/// Identity of the current page load. Regenerated on every reload: a
/// buffer whose sessionId differs from this one is another load's, an
/// earlier load's or another open window's. Random (state/ids.ts), never
/// the clock, so two windows loaded in one millisecond on an insecure origin
/// still tell their entries apart.
export const SESSION_ID: string = newUuid();

export interface EditorBuffer {
  /// Unsaved content as of the last debounced write.
  content: string;
  /// Wall-clock ms since epoch of the last write. Drives TTL eviction
  /// and the size cap's oldest-first order.
  updatedAt: number;
  /// Workspace-relative path of the tab when the buffer was written.
  /// Guards against restoring one file's content into a different
  /// file that happens to reuse the storage key.
  path: string;
  /// SESSION_ID of the page load that wrote this buffer. Separates the
  /// user's own live edits (same session) from another load's: content
  /// stranded by a crashed or closed load, or another open window's.
  sessionId: string;
  /// "lock" when the writing load held its load lock as it wrote, so its
  /// lock tells another window whether it is still open. Absent on an
  /// entry of unknown liveness: a load without Web Locks wrote it, or it
  /// came before the lock was granted, or from a release without the stamp.
  liveness?: "lock";
}

const STORAGE_PROBE_KEY = "__chan_editor_buffer_probe__";

/// This page's lock manager, or null where the page has none (an insecure
/// context, or a browser without Web Locks).
const locks = browserLockManager();
/// This page's window, for the `storage` events other windows' writes fire
/// here and for `pageshow`; taken once, when the module loads.
const page: EventTarget | null =
  typeof window !== "undefined" && typeof window.addEventListener === "function" ? window : null;
/// This load's lock, held for the page's life. On each grant the entries
/// this load already wrote take the stamp they lacked.
const loadLock = holdLoadLock(locks, SESSION_ID, restampOwnEntries, page);

/// Queued-write registry. Each `queueBufferWrite` call replaces the
/// pending write for that key; `flushPendingBufferWrites` (invoked from
/// a `beforeunload` / `pagehide` handler) drains it synchronously so a
/// force-reload keeps the last 500ms of edits.
///
/// The debounce lives here rather than in the FileEditorTab component
/// so the flush can run independently of Svelte's component teardown,
/// which `window.location.reload()` skips.
interface PendingWrite {
  owner?: symbol;
  content: string;
  path: string;
  timer: ReturnType<typeof setTimeout> | null;
}
const pendingWrites = new Map<string, PendingWrite>();
const dirtyBufferOwners = new Map<string, Map<symbol, string>>();

/// A mount registers its text while dirty or held and unregisters with null
/// on clean, path change or teardown. Map order tracks the newest writer.
export function setBufferOwnerContent(key: string, owner: symbol, content: string | null): void {
  const owners = dirtyBufferOwners.get(key) ?? new Map<symbol, string>();
  const removed = owners.delete(owner);
  if (content !== null) {
    owners.set(owner, content);
    dirtyBufferOwners.set(key, owners);
  } else if (owners.size === 0) {
    dirtyBufferOwners.delete(key);
  } else if (removed) {
    const [remainingOwner, remainingContent] = [...owners].at(-1)!;
    queueBufferWrite(key, remainingContent, key, remainingOwner);
  }
}

export function hasDirtyBufferOwner(key: string): boolean {
  return dirtyBufferOwners.has(key);
}

const QUEUED_WRITE_DEBOUNCE_MS = 500;

/// Schedule a debounced buffer write for `key`. Calling repeatedly for
/// the same key cancels the prior timer and reschedules with the
/// latest content. The callback writes via `writeEditorBuffer` so the
/// quota retry and SSR-safety behave identically to a direct call.
export function queueBufferWrite(
  key: string,
  content: string,
  path: string,
  owner?: symbol,
): void {
  const existing = pendingWrites.get(key);
  if (existing?.timer !== null && existing?.timer !== undefined) {
    clearTimeout(existing.timer);
  }
  const entry: PendingWrite = { content, path, owner, timer: null };
  pendingWrites.set(key, entry);
  entry.timer = setTimeout(() => {
    writeEditorBuffer(key, entry.content, entry.path);
    pendingWrites.delete(key);
  }, QUEUED_WRITE_DEBOUNCE_MS);
}

/// Cancel any pending debounced write for `key`. Used on graceful tab
/// close (Cmd+W) and when the editor transitions back to clean state.
/// With an owner, leave a sibling's newer queued write alone.
export function cancelPendingBufferWrite(key: string, owner?: symbol): void {
  const entry = pendingWrites.get(key);
  if (owner !== undefined && entry?.owner !== owner) return;
  if (entry?.timer !== null && entry?.timer !== undefined) {
    clearTimeout(entry.timer);
  }
  pendingWrites.delete(key);
}

/// Synchronously flush every pending debounced write, for the
/// `beforeunload` / `pagehide` handlers so a force-reload persists
/// in-flight buffers before the page tears down. Returns the number of
/// entries flushed.
export function flushPendingBufferWrites(): number {
  let flushed = 0;
  for (const [key, entry] of pendingWrites) {
    if (entry.timer !== null) clearTimeout(entry.timer);
    writeEditorBuffer(key, entry.content, entry.path);
    flushed += 1;
  }
  pendingWrites.clear();
  return flushed;
}

export function bufferKey(key: string): string {
  // Namespace by the workspace root so two workspaces with a file at the
  // same relative path (e.g. README.md) do not collide on one recovery
  // buffer. When no workspace is mounted yet (boot / SSR / unit tests)
  // there is no editing in flight, so fall back to the un-namespaced key.
  const { draft, part } = storageKeyPart(key);
  const prefix = draft ? BUFFER_DRAFT_PREFIX : BUFFER_KEY_PREFIX;
  const root = workspace.info?.root;
  return root ? `${prefix}${root}:${part}` : `${prefix}${part}`;
}

/// Report an error without throwing it here: through the page's
/// `reportError` where it has one, else by throwing it again in a
/// microtask, so it reaches the page as an uncaught error either way.
function reportLater(error: unknown): void {
  if (typeof globalThis.reportError === "function") {
    globalThis.reportError(error);
    return;
  }
  queueMicrotask(() => {
    throw error;
  });
}

export function writeEditorBuffer(
  key: string,
  content: string,
  path: string,
): void {
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return;
  const entry: EditorBuffer = {
    content,
    updatedAt: Date.now(),
    path,
    sessionId: SESSION_ID,
    ...(loadLock.held ? { liveness: "lock" as const } : {}),
  };
  try {
    localStorage.setItem(bufferKey(key), JSON.stringify(entry));
  } catch (e) {
    // Quota exceeded or other storage error. Prune-then-retry once;
    // throwing in the editor mutation path is worse than losing the
    // buffer, so give up silently if the retry also fails. A prune that
    // throws has met a bug: it is reported, not thrown, and the retry
    // still runs, so the unload flush still writes every entry.
    try {
      pruneEditorBuffers();
    } catch (error) {
      reportLater(error);
    }
    try {
      localStorage.setItem(bufferKey(key), JSON.stringify(entry));
    } catch {
      console.warn("[chan] editorBuffer: storage write failed", e);
    }
  }
}

export function readEditorBuffer(key: string): EditorBuffer | null {
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return null;
  const raw = localStorage.getItem(bufferKey(key));
  if (!raw) return null;
  try {
    const parsed = JSON.parse(raw) as Partial<EditorBuffer>;
    if (
      typeof parsed?.content !== "string" ||
      typeof parsed?.updatedAt !== "number" ||
      typeof parsed?.path !== "string" ||
      typeof parsed?.sessionId !== "string"
    ) {
      // Malformed or hand-edited entry. Clear it so the editor never
      // tries to restore garbage.
      localStorage.removeItem(bufferKey(key));
      return null;
    }
    return {
      content: parsed.content,
      updatedAt: parsed.updatedAt,
      path: parsed.path,
      sessionId: parsed.sessionId,
      ...(parsed.liveness === "lock" ? { liveness: "lock" as const } : {}),
    };
  } catch {
    localStorage.removeItem(bufferKey(key));
    return null;
  }
}

export function clearEditorBuffer(key: string): void {
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return;
  localStorage.removeItem(bufferKey(key));
}

/// A clean tab's clear, once no tab of this page is dirty or held on `key`.
/// It removes this load's own entry, or an entry whose content `saved`
/// already holds. Any other entry is another load's text that the file
/// lacks: a live window's unsaved work, or a recovery copy still to offer,
/// so it stays whether that load lives or not. The rule reads no liveness
/// and runs synchronously.
export function clearCleanEditorBuffer(key: string, saved: string): void {
  if (hasDirtyBufferOwner(key)) return;
  const buf = readEditorBuffer(key);
  if (!buf) return;
  if (buf.sessionId === SESSION_ID || buf.content === saved) clearEditorBuffer(key);
}

/// Discard of an offered entry: removes the stored entry only while it is
/// the one offered (same load, stamp time and content), and reports
/// whether it did. A different entry stored since stays for a new decision.
export function discardRecoveryOffer(key: string, offered: EditorBuffer): boolean {
  const buf = readEditorBuffer(key);
  if (
    !buf ||
    buf.sessionId !== offered.sessionId ||
    buf.updatedAt !== offered.updatedAt ||
    buf.content !== offered.content
  ) {
    return false;
  }
  clearEditorBuffer(key);
  return true;
}

/// Put the liveness stamp on the entries this load wrote before its lock
/// was granted. Nothing else about them changes, `updatedAt` included.
function restampOwnEntries(): void {
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return;
  const keys: string[] = [];
  for (let i = 0; i < localStorage.length; i++) {
    const key = localStorage.key(i);
    if (key && (key.startsWith(BUFFER_KEY_PREFIX) || key.startsWith(BUFFER_DRAFT_PREFIX))) keys.push(key);
  }
  for (const key of keys) {
    const raw = localStorage.getItem(key);
    if (!raw) continue;
    let parsed: Partial<EditorBuffer>;
    try {
      parsed = JSON.parse(raw) as Partial<EditorBuffer>;
    } catch {
      continue;
    }
    if (parsed?.sessionId !== SESSION_ID || parsed.liveness === "lock") continue;
    try {
      localStorage.setItem(key, JSON.stringify({ ...parsed, liveness: "lock" }));
    } catch {
      // A full store keeps the entry unstamped: other windows then read
      // its liveness as unknown, which is the conservative side.
    }
  }
}

/// Eviction sweep. Runs at app load and on a quota-exceeded write
/// retry. Two passes:
///
///   1. TTL: drop entries older than MAX_BUFFER_AGE_MS.
///   2. Size cap: if remaining entries exceed MAX_BUFFER_BYTES total,
///      drop oldest-first until under the cap.
///
/// Returns the number of evicted entries (for tests and ops telemetry).
export function pruneEditorBuffers(): number {
  if (!isStorageAvailable(STORAGE_PROBE_KEY)) return 0;
  const now = Date.now();
  const entries: Array<{ key: string; updatedAt: number; bytes: number }> = [];
  // A store that refuses a read must not end the caller's work, the app's
  // load among them: an entry it will not hand over is left for a later
  // prune, and a walk it cuts short prunes what it collected. The store
  // refuses with a DOMException; anything else thrown from the walk is a
  // bug and stays loud.
  try {
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (
        !key ||
        !(key.startsWith(BUFFER_KEY_PREFIX) || key.startsWith(BUFFER_DRAFT_PREFIX))
      ) {
        continue;
      }
      let raw: string | null;
      try {
        raw = localStorage.getItem(key);
      } catch {
        continue;
      }
      if (!raw) continue;
      try {
        const parsed = JSON.parse(raw) as Partial<EditorBuffer>;
        if (typeof parsed?.updatedAt !== "number") continue;
        entries.push({ key, updatedAt: parsed.updatedAt, bytes: raw.length });
      } catch {
        // Corrupt entry counts as immediately-evictable.
        entries.push({ key, updatedAt: 0, bytes: raw.length });
      }
    }
  } catch (error) {
    if (!(error instanceof DOMException)) throw error;
    // Prune what the walk collected.
  }
  let evicted = 0;
  // Pass 1: TTL.
  for (const e of entries) {
    if (now - e.updatedAt > MAX_BUFFER_AGE_MS) {
      localStorage.removeItem(e.key);
      evicted += 1;
    }
  }
  // Pass 2: size cap (oldest-first eviction).
  const remaining = entries.filter((e) => now - e.updatedAt <= MAX_BUFFER_AGE_MS);
  let totalBytes = remaining.reduce((sum, e) => sum + e.bytes, 0);
  if (totalBytes <= MAX_BUFFER_BYTES) return evicted;
  remaining.sort((a, b) => a.updatedAt - b.updatedAt);
  for (const e of remaining) {
    if (totalBytes <= MAX_BUFFER_BYTES) break;
    localStorage.removeItem(e.key);
    totalBytes -= e.bytes;
    evicted += 1;
  }
  return evicted;
}

/// Whether a stored buffer is a candidate for the restore banner, before
/// its writer's liveness is asked. Returns the buffer only when it is
/// another load's work the file lacks; returns null otherwise, and clears
/// an entry stored for another path (every writer stores an entry under
/// its own path's key, so such an entry is no window's live work and no
/// reader would ever offer it).
///
/// A buffer is a candidate only when ALL hold:
///   * its path matches the current tab (not stale wrong-file content),
///   * it came from a DIFFERENT page load (own-session edits are live,
///     already in the editor, never a recovery candidate),
///   * its content diverges from disk (nothing to recover otherwise).
///
/// A buffer is stale only once the file holds what it holds, so the
/// file's mtime is not compared with the buffer's stamp. A write after
/// the stamp need not carry the buffer's last change: a peer's edit, a
/// scene session's write at its last detach, and a save of older content
/// still on the wire all land after it, and the page's clock and the
/// file's may be two machines'.
export function divergentBufferOrNull(
  key: string,
  tabPath: string,
  diskContent: string,
): EditorBuffer | null {
  const buf = readEditorBuffer(key);
  if (!buf) return null;
  if (buf.path !== tabPath) {
    clearEditorBuffer(key);
    return null;
  }
  if (buf.sessionId === SESSION_ID) return null;
  if (buf.content === diskContent) return null;
  return buf;
}

/// Whether the writer of an offered entry is known to be gone, or this page
/// cannot tell.
export type RecoveryWriter = "gone" | "unknown";

export interface RecoveryOffer {
  buffer: EditorBuffer;
  writer: RecoveryWriter;
}

/// Decide what the restore banner of the tab on `tabPath` offers, given its
/// saved text, and hand each decision to `onDecision`. The decision is
/// handed over synchronously when no liveness needs asking. A stamped entry
/// of another load, read in a page with Web Locks, asks its writer's lock:
/// free, the writer is gone and the entry is offered; held, the writer
/// lives, nothing is offered, and a request queued on that lock decides
/// again from storage as it is when the writer goes. An entry of unknown
/// liveness is offered as such.
///
/// The decision also listens for the `storage` event other windows' writes
/// to this entry fire here, and decides again from storage: a new or changed
/// stamped entry is asked about as above (with no second request on a
/// writer this decision already waits on), an offered entry that is gone or
/// replaced is withdrawn, and an unknown offer whose entry gained the stamp
/// is asked about. An entry of unknown liveness raises no offer from the
/// event alone: the event shows its writer wrote a moment ago. It is offered
/// at the tab's next ordinary decision.
///
/// The returned function withdraws the decision (a new path, saved text or
/// teardown supersedes it): its lock request is aborted, its listener
/// removed, and nothing more is handed over.
export function watchRecoveryOffer(
  key: string,
  tabPath: string,
  saved: string,
  onDecision: (offer: RecoveryOffer | null) => void,
): () => void {
  const controller = new AbortController();
  const { signal } = controller;
  /// Loads whose lock this decision has seen free; a load never takes its
  /// lock back once the browser released it, short of the back/forward
  /// cache case editorLiveness.ts covers.
  const gone = new Set<string>();
  /// Writers this decision has a request queued on.
  const waiting = new Set<string>();
  /// What was handed over last, and whether anything has been.
  let shown: RecoveryOffer | null = null;
  let handed = false;
  /// Bumped by each decision, so an answer to a superseded one is dropped.
  let generation = 0;

  const hand = (offer: RecoveryOffer | null): void => {
    shown = offer;
    handed = true;
    onDecision(offer);
  };

  /// Whether `buf` is the entry the shown offer holds, stamp included.
  const isShown = (buf: EditorBuffer | null): boolean =>
    shown !== null &&
    buf !== null &&
    buf.sessionId === shown.buffer.sessionId &&
    buf.updatedAt === shown.buffer.updatedAt &&
    buf.content === shown.buffer.content &&
    buf.liveness === shown.buffer.liveness;

  /// An entry of unknown liveness: offered, except from the event alone.
  const unknown = (buf: EditorBuffer | null, quiet: boolean): void => {
    if (buf && !quiet) hand({ buffer: buf, writer: "unknown" });
    else if (shown !== null || !quiet) hand(null);
  };

  const decide = (fromEvent: boolean): void => {
    if (signal.aborted) return;
    // Quiet only once this watch has handed the tab a decision: an event
    // that supersedes an unanswered first decision must still answer it.
    const quiet = fromEvent && handed;
    const buf = divergentBufferOrNull(key, tabPath, saved);
    // An event that leaves the shown entry stored changes nothing.
    if (fromEvent && isShown(buf)) return;
    const run = ++generation;
    if (!buf) return hand(null);
    if (buf.liveness !== "lock" || !locks) return unknown(buf, quiet);
    if (gone.has(buf.sessionId)) return hand({ buffer: buf, writer: "gone" });
    const writer = buf.sessionId;
    if (waiting.has(writer)) {
      if (shown !== null) hand(null);
      return;
    }
    void (async () => {
      if ((await probeWriter(locks, writer, signal)) === "gone") {
        gone.add(writer);
        if (run === generation) decide(quiet);
        return;
      }
      if (run !== generation || waiting.has(writer)) return;
      hand(null);
      waiting.add(writer);
      try {
        await writerGone(locks, writer, signal);
      } finally {
        waiting.delete(writer);
      }
      gone.add(writer);
      decide(false);
    })().catch((error: unknown) => {
      if (signal.aborted) return;
      // A lock manager that refuses the request leaves the writer's
      // liveness unknown, never gone.
      console.warn("[chan] editorBuffer: writer liveness check failed", error);
      if (run !== generation) return;
      unknown(divergentBufferOrNull(key, tabPath, saved), quiet);
    });
  };

  const storageKey = bufferKey(key);
  const onStorage = (event: Event): void => {
    const { key: changed, storageArea } = event as StorageEvent;
    // Another store's event (a sessionStorage change in a same-origin
    // frame) says nothing about this entry.
    if (storageArea && storageArea !== localStorage) return;
    // A null key is the origin's whole store cleared.
    if (changed === null || changed === storageKey) decide(true);
  };
  page?.addEventListener("storage", onStorage);
  signal.addEventListener("abort", () => page?.removeEventListener("storage", onStorage), { once: true });

  decide(false);
  return () => controller.abort();
}
