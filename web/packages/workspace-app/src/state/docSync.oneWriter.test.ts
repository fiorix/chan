// @vitest-environment jsdom
//
// One writer per tab. While a tab's document session has not stopped for
// good, nothing writes the tab's text over the files route: a save the
// session cannot complete is held, says why on the save line and leaves the
// tab unsaved, and the session's own redial is what saves it. A session that
// stops for good, or is released, hands the save to the files route.
//
// The server here is a model of one session object as chan-server builds it,
// with the two ways it takes text: a push on the document socket, and a write
// over the files route, which it applies as a `$http` update and fans to
// every attachment before it answers the request. A tab that still holds its
// own edit as unconfirmed applies that update as another writer's, so a
// write of the tab's text beside a live session is what doubles an edit.
// Every write the page makes over the files route goes through that model.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { ChangeSet, type Compartment, EditorState, StateEffect, Text, type TransactionSpec } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { history, undo } from "@codemirror/commands";
import { getSyncedVersion, sendableUpdates } from "@codemirror/collab";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { setSocketFactory } from "../api/transport";
import { createValueSync, externalValue } from "../editor/base";
import { fileTab, readTab, resetLayout, terminalTab } from "../__tests__/tabs";
import {
  acquireDocSession, docSessionFor, DOC_FLUSH_CAP_MS, DOC_FLUSH_TIMEOUT_MS, DOC_SNAPSHOT_TIMEOUT_MS,
  isDocSyncEligible, releaseDocSession, resetDocSyncForTests, type DocSession,
} from "./docSync.svelte";
import {
  activeLayout, cancelMissingFileCheck, cancelPaneMode, chooseFirstAttachForTab, clearMovedTabMissing, clearRecentlyClosedTabsForTest, closeTab, forgetFileChecksForTests, commitPaneMode, conflictDialog,
  dismissConflict, DOC_SAVE_SENTENCES, enterPaneMode, forceReloadFromDisk, isDirty, isDocSavePaused, isDocUnflushed,
  liveFileTabById, overwriteConflictedTab, overwriteDiskConflict, ownMoveIsOut, refreshTabFromDisk, registerPendingEditFlush,
  reconcileLayout, rekeyTabsForRename, reloadConflictedTab, reloadTabFromDisk, reorderTab, saveMissingTabHere, saveTab,
  scheduleAutosave, scheduleMissingFileCheck, serializeLayout, type FileTab, type SerLeaf, type Tab,
} from "./tabs.svelte";
import { commandById } from "./commands";
// The editor's commands register at load, "Remove trailing whitespace" among them.
import "./commands/editor";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import * as notifications from "./notify.svelte";
import { editorToolsPrefs } from "./editorTools.svelte";

Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect(0, 0, 0, 0);

// Node's hash, typed here: the package declares no types for Node's modules.
const { createHash } = await vi.importActual<{
  createHash(algorithm: string): { update(text: string, encoding: string): { digest(encoding: string): string } };
}>("node:crypto");

function sha256(text: string): string {
  return createHash("sha256").update(text, "utf8").digest("hex");
}
/// A text with its line ends as LF, as a base hash names it.
function lf(text: string): string {
  return text.replace(/\r\n?/g, "\n");
}
/// The base hash a workspace window's classic write sends (`base_sha256`)
/// for the text the page hands the request layer as the one the write is
/// based on, made as that layer makes it: none where it hands none.
function baseSha256(loaded: string | null | undefined): string | null {
  return loaded == null ? null : sha256(lf(loaded));
}

type Update = { clientID: string; changes: unknown };
type Push = { type: "push"; version: number; epoch?: string; updates: Update[] };
type Frame = { type: string; [key: string]: unknown };

// Each direction has its own FIFO. Closing the browser's socket neither
// retracts its queued request nor removes the authority's attachment, and a
// frame delivered to a socket the page closed reaches nobody.
class Socket {
  readyState = 0;
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  inbound: Frame[] = [];
  outbound: Frame[] = [];
  sent: Frame[] = [];
  constructor(readonly url: string) { sockets.push(this); }
  send(data: string) {
    const frame = JSON.parse(data) as Frame;
    this.sent.push(frame);
    this.outbound.push(frame);
  }
  close() { this.readyState = 3; }
  drop() { this.readyState = 3; this.onclose?.(); }
  open() { this.readyState = 1; this.onopen?.(); }
  deliver() {
    const frame = this.inbound.shift();
    if (!frame) throw new Error("empty server queue");
    if (this.readyState === 1) this.onmessage?.({ data: JSON.stringify(frame) });
  }
  async drain() {
    while (this.inbound.length) { this.deliver(); await micro(); }
  }
  pushes(): Push[] { return this.sent.filter(f => f.type === "push") as unknown as Push[]; }
  query(name: string): string | null { return new URL(this.url).searchParams.get(name); }
}

let objects = 0;

/// One edit that turns `from` into `to`, as the server's own diff would.
function replace(from: string, to: string): unknown {
  let head = 0;
  while (head < from.length && head < to.length && from[head] === to[head]) head += 1;
  let tail = 0;
  while (tail < from.length - head && tail < to.length - head &&
      from[from.length - 1 - tail] === to[to.length - 1 - tail]) tail += 1;
  return ChangeSet.of({ from: head, to: from.length - tail, insert: to.slice(head, to.length - tail) }, from.length).toJSON();
}

/// One document session object of the server.
class Authority {
  readonly epoch = `object-${(objects += 1)}`;
  text: Text;
  disk: string;
  log: Update[] = [];
  attachments = new Set<Socket>();
  accepted: Push[] = [];
  refused: Push[] = [];
  closed = false;
  dirty = false;
  /// The disk holds another writer's bytes the session could not merge: it
  /// writes nothing until the conflict is resolved.
  conflicted = false;
  /// Why the session's writes to disk fail, while they do. chan-server says
  /// each failed write to every attachment, the first included.
  failing: string | null = null;
  /// The last write that failed, which chan-server keeps until its text is
  /// written and says again to every attach, after its answer.
  lastFlushError: string | null = null;
  /// The file is gone and the session let go of it (chan-server's Removed):
  /// it names no file time, says it again to every attach after its answer,
  /// and takes no write.
  gone = false;
  /// A file is at the path again after the session let its file go (Save
  /// here's write, another program's), and the watcher has not told the
  /// session of it yet.
  back = false;
  /// chan-server looks at the disk under the path's lock before it attaches a
  /// page to a session that let its file go, and folds a file back at the
  /// path into it first (`file_is_back`, then `reconcile_session`, in
  /// `DocRegistry::attach`). `false` is the server before that rule, which
  /// attached the page to the session as it was: a snapshot of the text it let
  /// go, naming no file time, then `removed`.
  foldsAtAttach = true;
  /// chan-server refuses a push into a session that let its file go, by the
  /// name `removed`. `false` is the server before that rule, which took the
  /// push as text its file lacks.
  refusesRemoved = true;
  /// A move has written this session and marked it as leaving its path
  /// (chan-server's `write_for_move`): from here to the end of the move's
  /// rename it takes no push, each refused as `moving`.
  leaving = false;
  /// The file's time, which every write of the file moves: the token a
  /// write over the files route names and the disk path compares.
  mtimeNs = "1000000000";
  /// `names` false is a server of the previous release, whose frames name
  /// no session object.
  constructor(initial = "hello", public version = 0, readonly names = true) {
    this.text = Text.of(initial.split("\n"));
    this.disk = initial;
  }
  /// Another session object takes the path: this one stops answering, its
  /// sockets drop, and the new one starts with an empty log. The file is
  /// the same file, with the time its last write left.
  replacedBy(initial: string, version = 0): Authority {
    this.closed = true;
    for (const socket of this.attachments) socket.drop();
    const next = new Authority(initial, version, this.names);
    next.mtimeNs = this.mtimeNs;
    return next;
  }
  /// A write of the file moves its time.
  touch(): string {
    this.mtimeNs = String(Number(this.mtimeNs) + 1_000_000_000);
    return this.mtimeNs;
  }
  /// The file found gone. A session that holds text it has not written
  /// answers that with a disk conflict and sends no `removed` frame, so a
  /// test cannot have this one send it.
  removed(socket: Socket) {
    if (this.unflushed()) throw new Error("a session that holds unwritten text does not send removed");
    socket.inbound.push({ type: "removed" });
  }
  /// Another program deleted the file, and the session, holding nothing
  /// unwritten, lets it go (chan-server's `mark_removed`): it keeps its text,
  /// names no file time from here and says `removed` to every attachment.
  deleted() {
    if (this.unflushed()) throw new Error("a session that holds unwritten text meets a deletion as a disk conflict");
    this.gone = true;
    this.broadcast({ type: "removed" });
  }
  /// A file back at the path of a session that let its file go folds in as
  /// the reconciler folds it: the file's text as one `$disk` update to every
  /// attachment, written, with the file's time.
  private foldBack() {
    this.gone = false;
    this.back = false;
    const disk = this.disk;
    if (disk !== this.text.toString()) {
      const changes = replace(this.text.toString(), disk);
      this.text = Text.of(disk.split("\n"));
      this.log.push({ clientID: "$disk", changes });
      this.broadcast(this.versioned({ type: "updates", version: this.version, updates: [{ clientID: "$disk", changes }] }));
      this.version += 1;
    }
    this.dirty = false;
  }
  private unflushed() { return !this.gone && (this.dirty || this.disk !== this.text.toString()); }
  private versioned(frame: Frame): Frame { return this.names ? { ...frame, epoch: this.epoch } : frame; }
  snapshot(): Frame {
    return this.versioned({ type: "snapshot", path: "notes/a.md", version: this.version,
      doc: this.text.toString(), dirty: this.unflushed(), conflicted: this.conflicted,
      ...(this.conflicted ? { conflict_disk_mtime_ns: this.conflictDisk, conflict_disk_side: this.conflictSide } : {}),
      mtime_ns: this.gone ? null : this.mtimeNs, size: this.disk.length, cursors: [] });
  }
  /// The flush frame of an answer, which names no file time where the
  /// session holds none.
  private answerFlush(): Frame {
    return this.gone ? { type: "flush", dirty: false } : { type: "flush", dirty: this.unflushed(), mtime_ns: this.mtimeNs };
  }
  /// What chan-server says again to every attach after its answer: a write
  /// that failed and has not been written since, then a file that is gone.
  private restate(socket: Socket) {
    if (this.lastFlushError !== null) socket.inbound.push({ type: "flush", dirty: true, error: this.lastFlushError });
    if (this.gone) socket.inbound.push({ type: "removed" });
  }
  /// The upgrade and its hello, which the server sends before it attaches.
  open(socket: Socket) {
    socket.open();
    socket.inbound.push({ type: "hello" });
  }
  /// The attach's answer: incremental inside the log for a resume that
  /// names this object, opening with an `updates` frame; a snapshot otherwise,
  /// a resume that names no object included. A server that names no object
  /// reads none a resume names, and answers by number. A session that let its
  /// file go first takes in a file back at the path (`foldsAtAttach`).
  answer(socket: Socket) {
    if (this.gone && this.back && this.foldsAtAttach) this.foldBack();
    const raw = socket.query("version");
    const named = this.names ? socket.query("epoch") : null;
    const version = raw === null ? null : Number(raw);
    const logBase = this.version - this.log.length;
    const incremental = version !== null && (!this.names || named === this.epoch) &&
      version >= logBase && version <= this.version;
    if (!incremental) {
      socket.inbound.push(this.snapshot());
    } else {
      if (version < this.version || named !== null) {
        socket.inbound.push(this.versioned({ type: "updates", version, updates: this.log.slice(version - logBase) }));
      }
      socket.inbound.push({ type: "conflict", active: this.conflicted }, this.answerFlush());
    }
    this.restate(socket);
    this.attachments.add(socket);
  }
  attach(socket: Socket) {
    this.open(socket);
    this.answer(socket);
  }
  /// The server never read what `socket` sent last and sends it nothing more.
  lose(socket: Socket) {
    socket.outbound.length = 0;
    socket.inbound.length = 0;
    this.attachments.delete(socket);
  }
  broadcast(frame: Frame) {
    for (const socket of this.attachments) socket.inbound.push(frame);
  }
  process(socket: Socket) {
    const frame = socket.outbound.shift();
    if (!frame) throw new Error("empty client queue");
    if (frame.type !== "push") return;
    const push = frame as unknown as Push;
    if (this.closed) {
      this.refused.push(push);
      socket.inbound.push({ type: "error", reason: "session-closed", message: "session closed" });
      return;
    }
    if (this.names && push.epoch !== undefined && push.epoch !== this.epoch) {
      this.refused.push(push);
      socket.inbound.push({ type: "error", reason: "wrong-epoch", message: "the push names another session object" });
      return;
    }
    // A session a move has written and marked takes no push until the
    // move's rename has ended, whatever version it names (chan-server's
    // `PushError::Moving`, checked before the removed check): the error,
    // then the socket's close, which a test makes with `drop`.
    if (this.leaving) {
      this.refused.push(push);
      socket.inbound.push({ type: "error", reason: "moving",
        message: "the file is being moved; the edit was not applied and is sent again later" });
      this.attachments.delete(socket);
      return;
    }
    // A session that let its file go takes no push, whatever version it
    // names (chan-server's `PushError::Removed`, checked before the version):
    // the error, then the socket's close, which a test makes with `drop`.
    if (this.gone && this.refusesRemoved) {
      this.refused.push(push);
      socket.inbound.push({ type: "error", reason: "removed",
        message: "the file is gone; the edit was not applied, and none is until the file is back" });
      this.attachments.delete(socket);
      return;
    }
    if (push.version !== this.version) {
      this.refused.push(push);
      socket.inbound.push(this.versioned({ type: "push-stale", version: this.version }));
      return;
    }
    let next = this.text;
    for (const update of push.updates) next = ChangeSet.fromJSON(update.changes).apply(next);
    this.accepted.push(push);
    this.dirty ||= push.updates.length > 0;
    this.text = next;
    this.log.push(...push.updates);
    this.broadcast(this.versioned({ type: "updates", version: this.version, updates: push.updates }));
    this.version += push.updates.length;
    socket.inbound.push(this.versioned({ type: "push-ok", version: this.version }));
  }
  /// The flusher's turn: write the document, or say why it could not. A
  /// session in disk conflict writes nothing and says nothing.
  flush() {
    if (!this.unflushed() || this.conflicted) return;
    if (this.failing !== null) {
      this.lastFlushError = this.failing;
      this.broadcast({ type: "flush", dirty: true, error: this.failing });
      return;
    }
    this.dirty = false;
    this.lastFlushError = null;
    this.disk = this.text.toString();
    this.broadcast({ type: "flush", dirty: false, mtime_ns: this.touch(), size: this.disk.length });
  }
  /// A move of the file begins: the server writes what this session holds,
  /// says so with a flush, and marks the session as leaving. It says nothing
  /// of the mark.
  moveWrites() {
    this.flush();
    this.leaving = true;
  }
  /// The move's rename is done: the session lets its file go and says
  /// `removed` to every attachment, before the move's own answer goes out.
  moveRenamed() {
    this.leaving = false;
    this.gone = true;
    this.broadcast({ type: "removed" });
  }
  /// The move's rename failed: the session is as it was before the move, and
  /// says nothing.
  moveFailed() {
    this.leaving = false;
  }
  /// The server closes the session (`close_sessions` in
  /// doc_sessions/mod.rs, which a workspace-mode reset reaches through
  /// `close_all`): a forced flush of what it holds comes first
  /// (`flush_and_record`), which writes the file and says so with a flush
  /// frame naming the file's new time (`finish_flush`), or says the write
  /// failed (`note_flush_failure`), as a session in disk conflict says it
  /// writes nothing; then `closed` to every attachment, after which the
  /// object takes nothing and its attachments hear nothing more.
  close(reason: string) {
    if (this.conflicted) this.broadcast({ type: "flush", dirty: true, error: CONFLICT_FLUSH_ERROR });
    else this.flush();
    this.closed = true;
    this.broadcast({ type: "closed", reason });
    this.attachments.clear();
  }
  /// The session object a workspace-mode reset's refill of the workspace
  /// builds from the record of text this object's close could not write
  /// (`close_workspace_sessions` with `Keep::Nothing` in routes/metadata.rs,
  /// then `load_editor_recoveries`): the same text, not written, under a new
  /// object with its own count, over the file as it is.
  fromRecord(): Authority {
    const next = new Authority(this.text.toString(), 0, this.names);
    next.disk = this.disk;
    next.mtimeNs = this.mtimeNs;
    next.dirty = true;
    next.failing = this.failing;
    return next;
  }
  /// The disk conflict begins or ends, said once to every attachment. One
  /// begins where another program wrote the file.
  conflict(active: boolean) {
    this.conflicted = active;
    this.conflictDisk = active ? this.touch() : null;
    this.conflictSide = active ? this.sideName() : null;
    this.broadcast({ type: "conflict", active, ...(active ? { disk_mtime_ns: this.conflictDisk, disk_side: this.conflictSide } : {}) });
  }
  /// The disk's file time the session's conflict holds, while it holds one,
  /// and that disk side's name, which moves with its bytes or its time.
  conflictDisk: string | null = null;
  conflictSide: string | null = null;
  /// An opaque name of the disk side the file is now, as chan-server derives
  /// one from the side's bytes and its time.
  private sideName(): string {
    return `side(${this.mtimeNs}:${this.disk})`;
  }
  /// Another program rewrites the file of a session in conflict and puts its
  /// time back: the conflict takes in the side at the same time, under
  /// another name, and says so to every attachment.
  rewriteKeepingTime(text: string) {
    if (!this.conflicted) throw new Error("only a conflict takes in a side");
    this.disk = text;
    this.conflictSide = this.sideName();
    this.broadcast({ type: "conflict", active: true, disk_mtime_ns: this.conflictDisk, disk_side: this.conflictSide });
  }
  /// A write of the whole text over the files route, as the session takes
  /// it (chan-server's `http_replace_refusal` and
  /// `check_write_preconditions_based`). A write of the text it holds is
  /// taken. One that names the hash of the text it is based on (`base`) is
  /// missing its precondition where it names no version, and otherwise
  /// judged by that hash alone, held against the session's text. Any other
  /// is judged in the server's order: refused for another object's id, as
  /// missing its precondition where it names no version, for another
  /// version, as missing its precondition where it names no file time, and
  /// for another file time than its last write's; else one `$http` update
  /// fanned to every attachment, which reaches them before the request is
  /// answered. A server that names no object reads none a write names, and
  /// names none in its answers.
  async http(content: string, version: number | null, epoch: string | null, mtimeNs: string | null, mtime: number | null,
    base: string | null = null) {
    writes.push(content);
    const own = this.names ? this.epoch : null;
    const refusal = (status = 409) => new ApiError(status, "the file changed", { code: "write_conflict",
      current_mtime: Number(this.mtimeNs) / 1e9, current_mtime_ns: this.mtimeNs, current_authority_version: this.version,
      current_authority_epoch: own, disk_conflicted: this.conflicted });
    // A session in disk conflict takes no write: the caller resolves it.
    if (this.conflicted) throw refusal();
    if (content !== this.text.toString()) {
      if (base !== null) {
        if (version === null) throw refusal(428);
        if (base !== sha256(this.text.toString())) throw refusal();
      } else {
        if (own !== null && epoch !== null && epoch !== own) throw refusal();
        if (version === null) throw refusal(428);
        if (version !== this.version) throw refusal();
        if (mtimeNs === null && mtime === null) throw refusal(428);
        if (this.timeDiffers(mtimeNs, mtime)) throw refusal();
      }
      const changes = replace(this.text.toString(), content);
      this.text = Text.of(content.split("\n"));
      this.log.push({ clientID: "$http", changes });
      this.broadcast(this.versioned({ type: "updates", version: this.version, updates: [{ clientID: "$http", changes }] }));
      this.version += 1;
      this.dirty = true;
    }
    this.flush();
    for (const socket of this.attachments) await socket.drain();
    // The answer waits for the forced flush, and 200 means the bytes are in
    // the file: a flush that failed answers 503 with the text kept, naming
    // the version the session holds it at.
    if (this.unflushed()) {
      throw new ApiError(503, "doc session accepted the write but the disk flush failed; retry", {
        error: "doc session accepted the write but the disk flush failed; retry", code: "write_unflushed",
        authority_version: this.version, ...(own === null ? {} : { authority_epoch: own }) });
    }
    return { mtime: Number(this.mtimeNs) / 1e9, mtime_ns: this.mtimeNs, authority_version: this.version,
      authority_epoch: own, disk_conflicted: this.conflicted };
  }
  /// Whether a file time a write names is not the file's: the exact time
  /// where it names one, else the whole seconds; one that names neither
  /// names nothing to differ.
  timeDiffers(mtimeNs: string | null, mtime: number | null): boolean {
    if (mtimeNs !== null) return mtimeNs !== this.mtimeNs;
    return mtime !== null && mtime !== Math.floor(Number(this.mtimeNs) / 1e9);
  }
  /// Another writer's edit, taken by this object from its own socket: one
  /// update fanned to every attachment, not yet written.
  take(to: string) {
    const changes = replace(this.text.toString(), to);
    this.text = Text.of(to.split("\n"));
    this.log.push({ clientID: "peer", changes });
    this.broadcast(this.versioned({ type: "updates", version: this.version, updates: [{ clientID: "peer", changes }] }));
    this.version += 1;
    this.dirty = true;
  }
  /// A write over the files route with no session to take it: the route
  /// writes the file itself. A write that names the hash of the text it is
  /// based on (`base`, as the page sends `base_sha256`) is judged by that
  /// hash alone, as chan-server's disk path judges it: taken where it is the
  /// hash of the file's text with its line ends as LF, whatever time it
  /// names, and refused otherwise. One that names no hash is refused where
  /// the time it names is not the file's, and taken where it names none.
  async diskWrite(content: string, mtimeNs: string | null, mtime: number | null = null, base: string | null = null) {
    writes.push(content);
    if (base !== null ? base !== sha256(lf(this.disk)) : this.timeDiffers(mtimeNs, mtime)) {
      throw new ApiError(409, "the file changed", { code: "write_conflict", current_mtime: Number(this.mtimeNs) / 1e9,
        current_mtime_ns: this.mtimeNs, current_authority_version: null, current_authority_epoch: null,
        disk_conflicted: false });
    }
    this.disk = content;
    if (this.gone) this.back = true;
    return { mtime: Number(this.touch()) / 1e9, mtime_ns: this.mtimeNs };
  }
  /// The resolve route's "reload", as chan-server's `reload_from_disk` makes
  /// it: the session takes the file's text, a conflict it held ends, and the
  /// answer carries that text. A file whose text differs from the session's
  /// is taken as one `$disk` update, and a flush lands the clean state; one
  /// whose text the session holds already changes nothing, and every
  /// attachment gets a snapshot on its own socket.
  async resolveReload() {
    const taken = this.disk;
    const changed = taken !== this.text.toString();
    if (changed) {
      const changes = replace(this.text.toString(), taken);
      this.text = Text.of(taken.split("\n"));
      this.log.push({ clientID: "$disk", changes });
      this.broadcast(this.versioned({ type: "updates", version: this.version, updates: [{ clientID: "$disk", changes }] }));
      this.version += 1;
    }
    this.dirty = false;
    this.lastFlushError = null;
    if (this.conflicted) this.conflict(false);
    this.broadcast(changed ? { type: "flush", dirty: false, mtime_ns: this.mtimeNs, size: taken.length } : this.snapshot());
    for (const socket of this.attachments) await socket.drain();
    return { path: "notes/a.md", content: taken, mtime: Number(this.mtimeNs) / 1e9, mtime_ns: this.mtimeNs,
      authority_version: this.version,
      authority_epoch: this.names ? this.epoch : null, disk_conflicted: false, writable: true };
  }
  /// The resolve route's "reload" over a file another program deleted, as
  /// chan-server's `reload_locked` makes it: the conflict ends, the session
  /// lets go of the file and of its text's record and says `removed` to
  /// every attachment. The route then answers as the GET reads the disk:
  /// 404 for the file gone, or, where another program put `recreated` at
  /// the path meanwhile, that file with its own time and no session's
  /// version. "named no time" is the answer before the server half of this
  /// rule, a 200 that carries the text let go and names no file time.
  async resolveReloadGone(answer: "named no time" | "404" | "recreated", recreated = "") {
    if (this.conflicted) {
      this.conflicted = false;
      this.broadcast({ type: "conflict", active: false });
    }
    this.gone = true;
    this.dirty = false;
    this.lastFlushError = null;
    this.broadcast({ type: "removed" });
    for (const socket of this.attachments) await socket.drain();
    if (answer === "404") throw new ApiError(404, "io error: not found: notes/a.md");
    if (answer === "recreated") {
      this.disk = recreated;
      this.back = true;
      const mtimeNs = this.touch();
      return { path: "notes/a.md", content: recreated, mtime: Number(mtimeNs) / 1e9, mtime_ns: mtimeNs,
        authority_version: null, authority_epoch: null, disk_conflicted: false, writable: true };
    }
    return { path: "notes/a.md", content: this.text.toString(), mtime: null, mtime_ns: null,
      authority_version: this.version, authority_epoch: this.names ? this.epoch : null, disk_conflicted: false, writable: true };
  }
  /// The resolve route's "overwrite", as chan-server's `overwrite_conflict`
  /// makes it: the conflict ends, then the server writes its text over the
  /// disk's (`overwriteWrite`). One that names a disk side (`named`) other
  /// than its conflict holds, or where it holds none, takes nothing and is
  /// refused as stale; one that names none is not judged by it.
  async resolveOverwrite(named?: { diskSide?: string }) {
    if (named?.diskSide !== undefined && (!this.conflicted || named.diskSide !== this.conflictSide)) {
      const error = "the document changed since this choice was asked; nothing was resolved";
      throw new ApiError(409, error, { error, code: "stale_resolution" });
    }
    this.conflict(false);
    return this.overwriteWrite();
  }
  /// The write of an overwrite whose conflict has ended. One that lands fans
  /// a snapshot to every attachment, and the answer carries the text. One
  /// that fails resolves nothing: the failure is said, the session holds the
  /// conflict again over the disk side it held, told to every attachment
  /// with no snapshot, and the route answers that it could not resolve it.
  async overwriteWrite() {
    this.dirty = true;
    this.flush();
    if (this.failing !== null) {
      this.conflicted = true;
      this.conflictDisk = this.mtimeNs;
      this.conflictSide = this.sideName();
      this.broadcast({ type: "conflict", active: true, disk_mtime_ns: this.mtimeNs, disk_side: this.conflictSide });
      for (const socket of this.attachments) await socket.drain();
      throw new ApiError(409, "document session conflict could not be resolved");
    }
    this.broadcast(this.snapshot());
    for (const socket of this.attachments) await socket.drain();
    return { path: "notes/a.md", content: this.text.toString(), mtime: Number(this.mtimeNs) / 1e9, mtime_ns: this.mtimeNs,
      authority_version: this.version, authority_epoch: this.names ? this.epoch : null, disk_conflicted: false, writable: true };
  }
  /// The resolve route's "reload" pressed by anyone over a file that holds
  /// the text the session holds: nothing changes, and chan-server fans a
  /// snapshot to every attachment, each on its own socket. A session that
  /// holds text it has not written would take the file's text instead, so a
  /// test cannot have this one send the snapshot then.
  reloadUnchanged() {
    if (this.unflushed()) throw new Error("a reload over unwritten text takes the file's text");
    this.broadcast(this.snapshot());
  }
  async settle() {
    for (let i = 0; i < 30; i++) {
      for (const socket of this.attachments) {
        while (socket.outbound.length) this.process(socket);
        await socket.drain();
      }
      if ([...this.attachments].every(s => !s.outbound.length && !s.inbound.length)) {
        this.flush();
        for (const socket of this.attachments) await socket.drain();
        return;
      }
    }
    throw new Error("authority failed to quiesce");
  }
}

const SENTENCES = DOC_SAVE_SENTENCES;
/// What chan-server's flush says of a session in disk conflict
/// (`CONFLICT_FLUSH_ERROR` in doc_sessions/mod.rs).
const CONFLICT_FLUSH_ERROR =
  "the file changed on disk and conflicts with this text; nothing is written until the conflict is resolved";
/// Time past the quiet window that a page which waits on a sent push before
/// writing the text over the files route would need to make that write. The
/// tests advance past it, so such a write shows as a failure and not as a
/// test that ended too early to see it.
const SETTLE_MS = 2001;
const sockets: Socket[] = [];
const editors: EditorView[] = [];
/// Every text an editor of the writer's has shown, in order.
const shown: string[] = [];
/// The body of every write the page made over the files route.
const writes: string[] = [];
/// The session object the files route reaches, or null for a path no
/// session holds, where the route writes the file itself.
let server: Authority | null = null;
const last = () => sockets.at(-1)!;
const text = (view: EditorView) => view.state.doc.toString();
const writer = () => readTab("writer")!;
async function micro() { for (let i = 0; i < 10; i++) await Promise.resolve(); }
/// Turns enough for a save to run from the session's answer to its end with
/// no timer between: the same call, as far as a person can tell.
async function turns() { for (let i = 0; i < 4; i++) await micro(); }
function append(view: EditorView, insert: string) {
  view.dispatch({ changes: { from: view.state.doc.length, insert } });
}
/// An editor of `tab` bound to `session`. `doc` is the text it starts with:
/// an empty one fills only when its value sync applies the tab's text.
function mount(tab: FileTab, session: DocSession, doc = tab.content) {
  const view = new EditorView({ parent: document.body.appendChild(document.createElement("div")),
    state: EditorState.create({ doc, extensions: [history(), session.extension(),
      EditorView.updateListener.of(u => {
        if (!u.docChanged) return;
        if (tab.id === "writer") shown.push(u.state.doc.toString());
        const node = Object.values(activeLayout().nodes).find(n => n.kind === "leaf" && n.tabs.some(t => t.id === tab.id));
        const live = node?.kind === "leaf" ? node.tabs.find(t => t.id === tab.id) : undefined;
        (live?.kind === "file" ? live : liveFileTabById(tab.id) ?? tab).content = u.state.doc.toString();
      })] }) });
  editors.push(view);
  return view;
}
/// A writer and an observer, both attached to one session object.
async function setup(initial = "hello", names = true) {
  resetLayout(["writer", "observer"].map(id => fileTab({ id, mode: "source", content: initial, saved: initial })));
  const authority = new Authority(initial, 0, names);
  server = authority;
  const tab = readTab("writer")!;
  const session = acquireDocSession(tab)!;
  const socket = last();
  const view = mount(tab, session);
  const observerTab = readTab("observer")!;
  const observerSession = acquireDocSession(observerTab)!;
  const observerSocket = last();
  const observer = mount(observerTab, observerSession);
  await micro();
  for (const s of [socket, observerSocket]) { authority.attach(s); await s.drain(); }
  expect(writer().doc?.state).toBe("attached");
  return { authority, tab, session, socket, view, observer, observerSocket };
}
type Fixture = Awaited<ReturnType<typeof setup>>;
/// What chan-server's files route answers a read of a path a live session
/// holds: the session's text, version and object, and its conflict with the
/// disk with the disk's file time that conflict holds.
function sessionRead(authority: Authority) {
  return { path: "notes/a.md", content: authority.text.toString(), mtime: Number(authority.mtimeNs) / 1e9,
    mtime_ns: authority.mtimeNs, authority_version: authority.version, authority_epoch: authority.names ? authority.epoch : null,
    disk_conflicted: authority.conflicted,
    ...(authority.conflicted ? { conflict_disk_mtime_ns: authority.conflictDisk, conflict_disk_side: authority.conflictSide ?? undefined } : {}),
    writable: true };
}
/// Overwrite server text chosen in the writer, over a line the observer, a
/// second tab of the file in this page, shows: the session asks first
/// whether to take that text out of both, and the yes makes the choice.
async function overwriteOverObserver(f: Fixture): Promise<void> {
  expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
  await micro();
  expect({ asked: confirmState.open, title: confirmState.title }).toEqual({ asked: true, title: "Overwrite server text?" });
  resolveConfirm(true);
  await micro();
}
/// The writer alone, its socket open and greeted, its first snapshot not yet
/// sent: the server is still reading the file.
async function greeted(initial = "hello") {
  resetLayout([fileTab({ id: "writer", mode: "source", content: initial, saved: initial })]);
  const authority = new Authority(initial);
  server = authority;
  const session = acquireDocSession(readTab("writer")!)!;
  const socket = last();
  const view = mount(readTab("writer")!, session);
  await micro();
  authority.open(socket); await socket.drain();
  return { authority, session, socket, view };
}
/// `text` typed by the writer, taken and answered by the server, which has
/// not written it to the file.
async function confirmed(f: Fixture, typed: string) {
  append(f.view, typed); await micro();
  f.authority.process(f.socket);
  await f.socket.drain(); await f.observerSocket.drain();
  expect(writer().saved).toBe(text(f.view));
}
/// A save, with time enough for every bound a save has waited on.
async function save(tab: FileTab = writer(), ms = DOC_FLUSH_TIMEOUT_MS + SETTLE_MS) {
  const saving = saveTab(tab);
  await vi.advanceTimersByTimeAsync(ms);
  await saving;
}
/// What a person sees of a save the session keeps: the sentence on the save
/// line, whether the tab reads unsaved, and the two marks behind them.
function kept(tab: FileTab = writer()) {
  return { line: tab.saveError ?? null, unsaved: isDirty(tab), pushUnanswered: tab.unresolvedLivePush === true,
    held: isDocSavePaused(tab) };
}
/// What a person meets at a save of a tab whose session has ended: the
/// conflict's question or none, the tab's text, and what the server and the
/// file hold, with every write the page tried over the files route.
function met(f: Fixture) {
  return { dialog: conflictDialog.open, tab: writer().content, unsaved: isDirty(writer()),
    server: f.authority.text.toString(), disk: f.authority.disk, writes: [...writes] };
}
function clean(tab: FileTab = writer()) {
  return { line: tab.saveError ?? null, unsaved: isDirty(tab), mark: tab.unresolvedLiveSave === true,
    pushUnanswered: tab.unresolvedLivePush === true, state: tab.doc?.state };
}
/// The state the classic write was let through in: degraded, not stopped,
/// with its socket open.
const degradedAndOpen = (socket: Socket) => writer().doc?.state === "degraded" && socket.readyState === 1;
function converged(f: Fixture, expected: string) {
  expect([text(f.view), text(f.observer), f.authority.text.toString(), f.authority.disk]).toEqual(Array(4).fill(expected));
}
/// The dial the page has made since it lost or closed the writer's socket,
/// attached to the same object; a dial the answer sent back for a snapshot
/// is attached too.
async function redial(f: Fixture) {
  let next = last();
  expect({ another: next !== f.socket, dialing: next.readyState }).toEqual({ another: true, dialing: 0 });
  f.authority.attach(next); await next.drain();
  if (last() !== next) {
    next = last();
    f.authority.attach(next); await next.drain();
  }
  f.socket = next;
  return next;
}
async function remountView(f: Fixture) {
  f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
  f.view = mount(f.tab, f.session); await micro();
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  shown.length = 0;
  writes.length = 0;
  objects = 0;
  server = null;
  localStorage.setItem("chan.docsync", "1");
  setSocketFactory(url => new Socket(url) as unknown as WebSocket);
  vi.spyOn(api, "write").mockImplementation(async (_path, content, mtimeNs, mtime, version, loaded, epoch) => {
    if (server !== null && !server.closed && !server.gone) {
      return server.http(content, version ?? null, epoch ?? null, mtimeNs ?? null, mtime ?? null, baseSha256(loaded));
    }
    // No session holds the path, or the one that does let its file go: the
    // route writes the file itself.
    if (server !== null) return server.diskWrite(content, mtimeNs ?? null, mtime ?? null, baseSha256(loaded));
    writes.push(content);
    return { mtime: 2, mtime_ns: "2000000000" };
  });
  vi.spyOn(console, "warn").mockImplementation(() => {});
});
afterEach(() => {
  for (const view of editors.splice(0)) view.destroy();
  resetDocSyncForTests();
  cancelPaneMode();
  setSocketFactory(null);
  dismissConflict();
  if (confirmState.open) resolveConfirm(false);
  clearRecentlyClosedTabsForTest();
  forgetFileChecksForTests();
  editorToolsPrefs.stripTrailingWhitespaceOnSave = false;
  document.body.replaceChildren();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("a save the server does not answer, with the socket open", () => {
  test("Y typed over hello, taken by the server, and a save whose flush gets no frame: nothing goes over the files route and the redial ends at helloY", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    // The page closed the silent socket itself and is dialing again.
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, ...kept() }).toEqual({
      writes: [], socket: 3, state: "reconnecting",
      line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
    f.authority.lose(f.socket);
    const next = await redial(f);
    expect([next.query("version"), next.query("epoch")]).toEqual(["1", f.authority.epoch]);
    // No save is asked for again: the server writes the file on its own.
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, pushes: f.authority.accepted.length, doubled: shown.some(t => t.includes("YY")), ...clean() }).toEqual({
      writes: [], pushes: 1, doubled: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the push itself is never answered and never arrived: the page redials, sends Y once more and it lands once", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    await save();
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, ...kept() }).toEqual({
      writes: [], socket: 3, state: "reconnecting",
      line: SENTENCES.timedOut, unsaved: true, pushUnanswered: true, held: true,
    });
    f.authority.lose(f.socket);
    await redial(f);
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, pushes: f.authority.accepted.length, doubled: shown.some(t => t.includes("YY")), ...clean() }).toEqual({
      writes: [], pushes: 1, doubled: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the push did arrive, on the socket the page then closed: the redial's answer proves it and it lands once", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await save();
    expect({ writes, socket: f.socket.readyState }).toEqual({ writes: [], socket: 3 });
    // The server reads the request the dead socket still carried.
    f.authority.process(f.socket);
    await redial(f);
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, pushes: f.authority.accepted.length, refused: f.authority.refused.length,
      doubled: shown.some(t => t.includes("YY")), ...clean() }).toEqual({
      writes: [], pushes: 1, refused: 0, doubled: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Z typed while the save is held: Y and Z each reach the server once, and no editor ever shows either twice", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    // The server takes the push; its answer is still on its way when the
    // save's window ends, and arrives after it on a socket left open.
    f.authority.process(f.socket);
    await save();
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.view, "Z"); await micro();
    await save();
    expect({ writes, doubled: shown.filter(t => /YY|ZZ/.test(t)), socket: f.socket.readyState, ...kept() }).toEqual({
      writes: [], doubled: [], socket: 3,
      line: SENTENCES.timedOut, unsaved: true, pushUnanswered: true, held: true,
    });
    await redial(f);
    await f.authority.settle();
    converged(f, "helloYZ");
    expect({ writes, pushes: f.authority.accepted.map(push => push.updates.length),
      doubled: shown.filter(t => /YY|ZZ/.test(t)), ...clean() }).toEqual({
      writes: [], pushes: [1, 1], doubled: [],
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a peer's edit before the save and one while it is held each arrive once", async () => {
    const f = await setup();
    f.observer.dispatch({ changes: { from: 0, insert: "P" } }); await micro();
    f.authority.process(f.observerSocket);
    await f.socket.drain(); await f.observerSocket.drain();
    await confirmed(f, "Y");
    await save();
    expect({ writes, socket: f.socket.readyState }).toEqual({ writes: [], socket: 3 });
    f.authority.lose(f.socket);
    f.observer.dispatch({ changes: { from: 0, insert: "Q" } }); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain();
    await redial(f);
    await f.authority.settle();
    converged(f, "QPhelloY");
    expect({ writes, pushes: f.authority.accepted.length, ...clean() }).toEqual({
      writes: [], pushes: 3,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("another writer's write over the files route while the save is held reaches the tab once, on the redial", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    expect({ writes, socket: f.socket.readyState }).toEqual({ writes: [], socket: 3 });
    f.authority.lose(f.socket);
    // A tab with no session, in another window, writes the file, naming
    // the version and the time it read.
    await f.authority.http("helloY and more", f.authority.version, f.authority.epoch, f.authority.mtimeNs, null);
    writes.length = 0;
    await redial(f);
    await f.authority.settle();
    converged(f, "helloY and more");
    expect({ writes, pushes: f.authority.accepted.length, shown: shown.at(-1), ...clean() }).toEqual({
      writes: [], pushes: 1, shown: "helloY and more",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the socket is lost while the save waits: the save is held and the redial saves it", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(1000);
    f.socket.drop();
    f.authority.lose(f.socket);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS);
    await saving;
    expect({ writes, ...kept() }).toEqual({
      writes: [], line: SENTENCES.checking, unsaved: true, pushUnanswered: true, held: true,
    });
    await redial(f);
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, pushes: f.authority.accepted.length, ...clean() }).toEqual({
      writes: [], pushes: 1,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the redial meets another session object: the unanswered edit is judged by text and sent to it once", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await save();
    expect({ writes, socket: f.socket.readyState }).toEqual({ writes: [], socket: 3 });
    // The server was restarted before it read the push: the file's text, a
    // new object, the same version number.
    const old = f.authority;
    old.lose(f.socket);
    f.authority = old.replacedBy("hello", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    const [mine, theirs] = sockets.slice(-2);
    f.socket = mine!; f.observerSocket = theirs!;
    expect([mine!.query("version"), mine!.query("epoch")]).toEqual(["0", old.epoch]);
    for (const socket of [mine!, theirs!]) { f.authority.attach(socket); await socket.drain(); }
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, old: old.accepted.length, pushes: f.authority.accepted.length, dialog: conflictDialog.open, ...clean() }).toEqual({
      writes: [], old: 0, pushes: 1, dialog: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the editor is remounted while the save is held: the redial still saves it", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    expect({ writes, socket: f.socket.readyState }).toEqual({ writes: [], socket: 3 });
    f.authority.lose(f.socket);
    await remountView(f);
    expect(kept()).toEqual({ line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true });
    await redial(f);
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, pushes: f.authority.accepted.length, ...clean() }).toEqual({
      writes: [], pushes: 1,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("with trailing whitespace stripped on save: the held text keeps its spaces, as a live save's does", async () => {
    editorToolsPrefs.stripTrailingWhitespaceOnSave = true;
    const f = await setup();
    await confirmed(f, "Y  ");
    await save();
    expect({ writes, tab: writer().content, socket: f.socket.readyState }).toEqual({ writes: [], tab: "helloY  ", socket: 3 });
    f.authority.lose(f.socket);
    await redial(f);
    await f.authority.settle();
    converged(f, "helloY  ");
    expect({ writes, tab: writer().content, ...clean() }).toEqual({
      writes: [], tab: "helloY  ",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("what a save waits on", () => {
  test("a channel that only relays a peer's caret is alive: the quiet window closes nothing, and the wait ends at the total cap", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "cursor", id: 8, w: "another-window", anchor: 0, head: 0, version: 1 });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await saving;
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, ...kept() }).toEqual({
      writes: [], socket: 1, state: "attached",
      line: SENTENCES.waitingForDisk, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("a tab the session cannot send for is held with its socket left open: read-only, with text typed while the socket was down", async () => {
    const f = await setup();
    f.socket.drop();
    f.authority.attachments.delete(f.socket);
    append(f.view, "X"); await micro();
    writer().readMode = true;
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    f.socket = next;
    expect({ state: writer().doc?.state, sent: next.pushes().length }).toEqual({ state: "attached", sent: 0 });
    await save();
    // The server owes this socket nothing, so its silence closes nothing.
    expect({ writes, socket: next.readyState, state: writer().doc?.state, sent: next.pushes().length, ...kept() }).toEqual({
      writes: [], socket: 1, state: "attached", sent: 0,
      line: SENTENCES.readOnlyUnsent, unsaved: true, pushUnanswered: false, held: true,
    });
    // The lamp goes off: the next save sends the text and the server writes it.
    writer().readMode = false;
    const saving = saveTab(writer());
    await micro();
    await f.authority.settle();
    await saving;
    converged(f, "helloX");
    expect({ writes, ...clean() }).toEqual({
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a read-only tab that reads unsaved only by its mark, held before its session's first snapshot, is not said to hold unsent text", async () => {
    // The buffer equals the saved text: a session that ended left the mark.
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello", readMode: true,
      unresolvedLiveSave: true })]);
    const authority = new Authority("hello");
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    // Greeted, its first snapshot not sent yet.
    authority.open(socket); await socket.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect({ writes, socket: socket.readyState, ...kept() }).toEqual({
      writes: [], socket: 1, line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("a save inside the reconnect grace waits for the redial, and one past it is held at once", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.socket.drop();
    f.authority.attachments.delete(f.socket);
    let done = false;
    const waiting = saveTab(writer()).then(() => { done = true; });
    await turns();
    const waited = !done;
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    await f.authority.settle();
    await waiting;
    expect({ waited, writes, ...clean() }).toEqual({
      waited: true, writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    // Past the grace there is no channel to wait on.
    next.drop();
    f.authority.attachments.delete(next);
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    append(f.view, "Z"); await micro();
    done = false;
    const held = saveTab(writer()).then(() => { done = true; });
    await turns();
    expect({ done, writes, state: writer().doc?.state, ...kept() }).toEqual({
      done: true, writes: [], state: "degraded",
      line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
    await held;
  });
});

describe("a save's wait that ends with the session still the tab's writer", () => {
  test("frames keep arriving and the flush is not done by the total cap: the session stays attached and keeps the save", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "flush", dirty: true, mtime_ns: "1000000000" });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    await saving;
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, open: degradedAndOpen(f.socket), ...kept() }).toEqual({
      writes: [], socket: 1, state: "attached", open: false,
      line: SENTENCES.waitingForDisk, unsaved: true, pushUnanswered: false, held: true,
    });
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, ...clean() }).toEqual({
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a save before the first snapshot: its quiet window closes nothing, and the snapshot is judged with no push unanswered", async () => {
    const f = await greeted();
    append(f.view, "X"); await micro();
    await save();
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, open: degradedAndOpen(f.socket), ...kept() }).toEqual({
      writes: [], socket: 1, state: "connecting", open: false,
      line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
    f.authority.answer(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ writes, editor: text(f.view), server: f.authority.text.toString(), file: f.authority.disk,
      pushes: f.authority.accepted.length, dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending(), ...clean() }).toEqual({
      writes: [], editor: "helloX", server: "helloX", file: "helloX", pushes: 1, dialog: false, choice: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the server answers the save with a write error: the session stays attached and the save line carries the reason", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    const saving = saveTab(writer());
    await micro();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    await saving;
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, open: degradedAndOpen(f.socket), ...kept() }).toEqual({
      writes: [], socket: 1, state: "attached", open: false,
      line: "the server could not write it (disk full)", unsaved: true, pushUnanswered: false, held: true,
    });
    // The disk takes writes again: the server's next flush lands and says so.
    f.authority.failing = null;
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, ...clean() }).toEqual({
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a save during a disk conflict is answered at once: the session stays attached and the save line says the conflict", async () => {
    const f = await setup();
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    await confirmed(f, "Y");
    let answered = false;
    const saving = saveTab(writer()).then(() => { answered = true; });
    await turns();
    const atOnce = answered;
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await saving;
    expect({ atOnce, writes, socket: f.socket.readyState, state: writer().doc?.state, open: degradedAndOpen(f.socket), ...kept() }).toEqual({
      atOnce: true, writes: [], socket: 1, state: "attached", open: false,
      line: SENTENCES.diskConflict, unsaved: true, pushUnanswered: false, held: true,
    });
    // The conflict is resolved for the live document and the server writes it.
    f.authority.conflict(false);
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, ...clean() }).toEqual({
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a hello with no snapshot by the bound is a dead channel: the socket is closed and dialed again, and a save is held", async () => {
    const f = await greeted();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect({ socket: f.socket.readyState, state: writer().doc?.state, open: degradedAndOpen(f.socket),
      notice: writer().doc?.answerTimedOut, held: isDocSavePaused(writer()) }).toEqual({
      socket: 3, state: "degraded", open: false, notice: true, held: true,
    });
    append(f.view, "X"); await micro();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect({ writes, ...kept() }).toEqual({
      writes: [], line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
    const next = last();
    expect({ another: next !== f.socket, dialing: next.readyState }).toEqual({ another: true, dialing: 0 });
    f.authority.attach(next); await next.drain();
    await f.authority.settle();
    expect({ writes, editor: text(f.view), server: f.authority.text.toString(), file: f.authority.disk,
      notice: writer().doc?.answerTimedOut, ...clean() }).toEqual({
      writes: [], editor: "helloX", server: "helloX", file: "helloX", notice: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("text the server holds unwritten, heard of in a resume's answer or at a disk conflict's end", () => {
  test.each([["names its object", true], ["names none, as the previous release", false]] as const)("the socket lost and another program's write made a disk conflict meanwhile, then a save and the redial to a server that %s: the save is held for the conflict the resume's answer restates, and the tab stays unsaved", async (_how, names) => {
    const f = await setup("hello", names);
    f.authority.lose(f.socket); f.socket.drop();
    // Another program wrote the file, and the server could not merge it. No
    // version moves, and the lost socket hears nothing of it.
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.observerSocket.drain();
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await saving;
    expect({ conflicted: writer().diskConflicted === true, writes, mark: writer().unresolvedLiveSave === true, ...kept() }).toEqual({
      conflicted: true, writes: [], mark: true, line: SENTENCES.diskConflict, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test.each([
    ["names its object, its first frame heard", true, false],
    ["names none, as the previous release, its first frame heard", false, false],
    ["names its object, its first frame heard and its socket then lost, the next redial greeted", true, true],
  ] as const)("a save held while a clean tab waits for its redial, a disk conflict made and ended by another window's Overwrite meanwhile, then a release before the answer of a server that %s has come whole: the tab stays unsaved, and the files route's save writes the text", async (_how, names, cut) => {
    const f = await setup("hello", names);
    f.authority.lose(f.socket); f.socket.drop();
    // Another program wrote the file, and another window kept the live text
    // over it: the server holds that text, not yet written over the disk's.
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    f.authority.conflict(false);
    await f.observerSocket.drain();
    // The save's window with no answered socket ends before the redial's
    // dial, made at the backoff, reaches its own bound.
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const held = kept();
    // The redial greeted, and the answer's first frame alone: the frames
    // that say what the server holds unwritten are still on their way.
    const next = last();
    f.authority.attach(next);
    next.deliver(); await micro();
    next.deliver(); await micro();
    if (cut) {
      f.authority.lose(next); next.drop();
      await vi.advanceTimersByTimeAsync(500);
      const again = last();
      expect(again).not.toBe(next);
      f.authority.open(again); await again.drain();
    }
    releaseDocSession("writer", { immediate: true });
    const released = { mark: writer().unresolvedLiveSave === true, ...kept() };
    await save();
    expect({ held, released, saved: met(f) }).toEqual({
      held: { line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      released: { mark: true, line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false },
      saved: { dialog: false, tab: "hello", unsaved: false, server: "hello", disk: "hello", writes: ["hello"] },
    });
  });

  test("a held save of a tab with no editor bound, a disk conflict made and ended by another window's Overwrite while the socket was down, then a close and the redial to a server that names no object, as the previous release: the close's save is not answered before the answer's closing flush is read, and a write that then fails makes the close ask", async () => {
    const f = await setup("hello", false);
    unmount(f);
    f.authority.lose(f.socket); f.socket.drop();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    f.authority.conflict(false);
    await f.observerSocket.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const held = kept();
    const closing = closeTab("pane-test", "writer");
    await turns();
    await redial(f);
    await turns();
    const read = { open: readTab("writer") !== undefined, asked: confirmState.open };
    f.authority.failing = "disk full";
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    await turns();
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    await closing;
    expect({ held, read, asked, open: readTab("writer") !== undefined, line: writer()?.saveError ?? null,
      disk: f.authority.disk }).toEqual({
      held: { line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      read: { open: true, asked: false },
      asked: true, open: true, line: "the server could not write it (disk full)", disk: "from disk",
    });
  });

  test("a disk conflict heard as it began and a save held for it, then the conflict ended by another window's Overwrite: a save waits for the server's write, a write that fails keeps the tab unsaved with its reason, and the one that lands ends the mark", async () => {
    const f = await setup();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    await save();
    const held = kept();
    // Another window keeps the live text over the disk's: the conflict ends,
    // and the server writes that text over the file after it.
    f.authority.conflict(false);
    await f.socket.drain(); await f.observerSocket.drain();
    const saving = saveTab(writer());
    await turns();
    const waiting = { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()), writes: [...writes] };
    f.authority.failing = "disk full";
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    await saving;
    const failed = { mark: writer().unresolvedLiveSave === true, disk: f.authority.disk, ...kept() };
    f.authority.failing = null;
    await f.authority.settle();
    expect({ held, waiting, failed, writes, ...clean() }).toEqual({
      held: { line: SENTENCES.diskConflict, unsaved: true, pushUnanswered: false, held: true },
      waiting: { mark: true, unsaved: true, writes: [] },
      failed: { mark: true, disk: "from disk", line: "the server could not write it (disk full)", unsaved: true,
        pushUnanswered: false, held: true },
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello");
  });

  test("a disk conflict heard as it began, then ended by another window's Overwrite, and the socket lost before the server says its write landed: a save that waits on that write closes the silent socket at its quiet window and dials again, nothing goes over the files route, and the tab stays unsaved until the redial says the write landed", async () => {
    const f = await setup();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    // Another window keeps the live text over the disk's: this socket hears
    // the conflict end and nothing after it, since the server lost it before
    // its write of that text landed.
    f.authority.conflict(false);
    await f.socket.drain(); await f.observerSocket.drain();
    f.authority.lose(f.socket);
    await f.authority.overwriteWrite();
    await save();
    const silent = { writes: [...writes], socket: f.socket.readyState, mark: writer().unresolvedLiveSave === true, ...kept() };
    await redial(f);
    await f.authority.settle();
    expect({ silent, writes, ...clean() }).toEqual({
      silent: { writes: [], socket: 3, mark: true, line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true },
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello");
  });

  test("a disk conflict heard as it began, then another window's Overwrite whose write fails, as chan-server answers it: the failure is said at once and the conflict held again, so a save is answered at once with the conflict, nothing goes over the files route, and the tab stays unsaved until an Overwrite's write lands", async () => {
    const f = await setup();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    // Another window keeps the live text over the disk's, and the server's
    // write of that text fails: it says so, holds the conflict again and
    // refuses the resolution.
    f.authority.failing = "disk full";
    const refused = await f.authority.resolveOverwrite().then(() => null, (e: ApiError) => e.status);
    await f.socket.drain(); await f.observerSocket.drain();
    await save();
    const failed = { refused, writes: [...writes], socket: f.socket.readyState, mark: writer().unresolvedLiveSave === true, ...kept() };
    // Another Overwrite, whose write lands.
    f.authority.failing = null;
    await f.authority.resolveOverwrite();
    await f.authority.settle();
    expect({ failed, writes, ...clean() }).toEqual({
      failed: { refused: 409, writes: [], socket: 1, mark: true, line: SENTENCES.diskConflict, unsaved: true, pushUnanswered: false, held: true },
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello");
  });
});

// Another program rewrites the conflicted file and puts its time back after
// Overwrite disk was chosen, and the session takes that side in before the
// request reaches it: the time the page names is still the conflict's, and
// only the side's name tells the two apart. The Overwrite names the side the
// page was shown, so the server refuses it and writes nothing over the
// rewrite; the page asks again over what a read names, and that yes writes.
describe("Overwrite disk chosen before its conflict took in a rewrite that kept the file's time", () => {
  test("is refused and writes nothing over the rewrite; asked again over the read's side, its yes writes the live text", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const shown = f.authority.conflictSide;
    let rewritten: string | null = null;
    const named: (string | undefined)[] = [];
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async (_path, _action, over) => {
      named.push(over?.diskSide);
      if (rewritten === null) {
        // The rewrite's frame is on its way; the request reaches the server
        // first.
        f.authority.rewriteKeepingTime("rewritten, its time put back");
        rewritten = f.authority.conflictSide;
      }
      return await f.authority.resolveOverwrite(over) as Awaited<ReturnType<typeof api.resolveSessionConflict>>;
    });
    vi.spyOn(api, "read").mockImplementation(async () => sessionRead(f.authority) as Awaited<ReturnType<typeof api.read>>);
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 20 && !confirmState.open; i++) await micro();
    const refused = { asked: confirmState.open ? confirmState.title : null, file: f.authority.disk, conflicted: f.authority.conflicted };
    if (confirmState.open) resolveConfirm(true);
    await overwriting;
    await f.socket.drain(); await f.observerSocket.drain();

    expect({ refused, named, differ: shown !== rewritten, file: f.authority.disk, conflicted: f.authority.conflicted }).toEqual({
      refused: { asked: "Choose the live document or the disk file", file: "rewritten, its time put back", conflicted: true },
      named: [shown, rewritten], differ: true,
      file: "helloY", conflicted: false,
    });
  });
});

// The resolve route's answer says what the server held when it resolved. The
// session's socket says what it has held since, and can be ahead of an answer
// still on its way: another edit taken, then another program's write.
describe("Overwrite disk whose answer is older than what the session has heard since", () => {
  test("another conflict the session said meanwhile stands: the answer does not end it on the tab", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    let answer: (() => void) | undefined;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      const resolved = await f.authority.resolveOverwrite();
      await new Promise<void>((resolve) => { answer = resolve; });
      return resolved as Awaited<ReturnType<typeof api.resolveSessionConflict>>;
    });
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && answer === undefined; i++) await micro();
    const resolved = writer().diskConflicted === true;
    // Another window types and the server takes it (this page's own edits
    // wait for the answer, which the request holds), then another program
    // writes the file once more: the session says the conflict that makes.
    f.authority.take("helloYP");
    f.authority.disk = "again";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const said = writer().diskConflicted === true;
    answer!();
    await overwriting;
    await micro();

    expect({ resolved, said, after: writer().diskConflicted === true, server: f.authority.conflicted,
      text: text(f.view) }).toEqual({ resolved: false, said: true, after: true, server: true, text: "helloYP" });
  });

  // The session's shadow is at the version the answer names, so nothing the
  // version counts tells the two apart: the conflict is still the session's
  // word, not the older answer's.
  test("another conflict the session said at the same version stands: the answer does not end it on the tab", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    let answer: (() => void) | undefined;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      const resolved = await f.authority.resolveOverwrite();
      await new Promise<void>((resolve) => { answer = resolve; });
      return resolved as Awaited<ReturnType<typeof api.resolveSessionConflict>>;
    });
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && answer === undefined; i++) await micro();
    await f.socket.drain(); await f.observerSocket.drain();
    const resolved = writer().diskConflicted === true;
    // Another program writes the file again, with nothing typed since.
    f.authority.disk = "again";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const said = writer().diskConflicted === true;
    answer!();
    await overwriting;
    await micro();

    expect({ resolved, said, after: writer().diskConflicted === true, server: f.authority.conflicted }).toEqual({
      resolved: false, said: true, after: true, server: true,
    });
  });

  // The answer alone ends nothing on a tab its session holds: the session's
  // own word does, when the socket brings it.
  test("with the socket's word of the resolution not heard yet, the tab stays in conflict until the socket says it ended", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      // The server resolves, and its frames have not reached the page.
      f.authority.conflicted = false;
      f.authority.dirty = false;
      f.authority.disk = f.authority.text.toString();
      return { path: "notes/a.md", content: f.authority.text.toString(), mtime: 3, mtime_ns: f.authority.touch(),
        authority_version: f.authority.version, authority_epoch: f.authority.epoch, disk_conflicted: false,
        writable: true } as Awaited<ReturnType<typeof api.resolveSessionConflict>>;
    });
    const before = writer().diskConflicted === true;
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await overwriting;
    await micro();
    const answered = writer().diskConflicted === true;
    f.authority.conflict(false);
    await f.socket.drain(); await f.observerSocket.drain();

    expect({ before, answered, heard: writer().diskConflicted === true, server: f.authority.conflicted }).toEqual({
      before: true, answered: true, heard: false, server: false,
    });
  });

  // The session's word is on the tab only once its first attach is judged: a
  // choice that opened while the request was out holds the tab's text, and
  // the conflict's question waits behind it.
  test("a choice that opened while the request was out keeps the conflict off the tab: the answer puts none back", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    let answer: (() => void) | undefined;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      await new Promise<void>((resolve) => { answer = resolve; });
      return { path: "notes/a.md", content: "helloY", mtime: 3, mtime_ns: "3000000000", authority_version: f.authority.version,
        authority_epoch: f.authority.epoch, disk_conflicted: false, writable: true } as Awaited<ReturnType<typeof api.resolveSessionConflict>>;
    });
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && answer === undefined; i++) await micro();
    // The editor holds an edit the server has not taken when a snapshot of
    // another text, still in conflict, replaces the shadow: the session asks.
    append(f.view, "Z"); await micro();
    f.socket.inbound.push({ ...f.authority.snapshot(), doc: "another text", version: f.authority.version + 5, dirty: true, conflicted: true });
    await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), conflict: writer().diskConflicted === true };
    answer!();
    await overwriting;
    await micro();

    expect({ asked, after: writer().diskConflicted === true, choice: f.session.firstAttachChoicePending() }).toEqual({
      asked: { choice: true, conflict: false }, after: false, choice: true,
    });
  });

  // A session that has heard the server say nothing yet holds the tab, and
  // the tab has shown none of the session's text: an Overwrite that names
  // nothing would be judged with no guard, so none is sent.
  test("before the session's first snapshot, Overwrite disk is not sent, and the tab keeps its conflict", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello", diskConflicted: true })]);
    const authority = new Authority("hello");
    server = authority;
    acquireDocSession(readTab("writer")!);
    const resolve = vi.spyOn(api, "resolveSessionConflict");
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await overwriting;
    await micro();

    expect({ sent: resolve.mock.calls.length, conflict: writer().diskConflicted === true }).toEqual({ sent: 0, conflict: true });
  });
});

describe("a lost socket leaves the server's word unknown until it answers again", () => {
  /// A clean tab's socket lost, and another program's write of the file made
  /// a disk conflict meanwhile, which the lost socket hears nothing of. Where
  /// `ended`, another window's Overwrite ended it: the server holds the
  /// tab's text, not yet written over the disk's.
  async function conflictWhileDown(f: Fixture, ended = false) {
    f.authority.lose(f.socket); f.socket.drop();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    if (ended) f.authority.conflict(false);
    await f.observerSocket.drain();
  }

  test.each([
    ["its dial still connecting", false, "dialing"],
    ["its dial greeted", false, "greeted"],
    ["the server's closed frame on its greeted dial", false, "closed"],
    ["its dial greeted, the conflict ended by another window's Overwrite meanwhile", true, "greeted"],
  ] as const)("a save held while a clean tab waits for its redial, a disk conflict made meanwhile, then the session's end at %s, before any frame of the answer: the tab stays unsaved and says why, and the files route's save meets what the server holds", async (_how, ended, end) => {
    const f = await setup();
    await conflictWhileDown(f, ended);
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const held = kept();
    const next = last();
    expect(next.readyState).toBe(0);
    if (end !== "dialing") { f.authority.open(next); await next.drain(); }
    if (end === "closed") {
      f.authority.closed = true;
      next.inbound.push({ type: "closed", reason: "shutdown" });
      await next.drain();
    } else {
      releaseDocSession("writer", { immediate: true });
    }
    const over = { mark: writer().unresolvedLiveSave === true, ...kept() };
    await save();
    expect({ held, over, saved: met(f) }).toEqual({
      held: { line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      over: { mark: true, line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false },
      saved: ended
        ? { dialog: false, tab: "hello", unsaved: false, server: "hello", disk: "hello", writes: ["hello"] }
        : { dialog: true, tab: "hello", unsaved: true, server: "hello", disk: "from disk", writes: ["hello"] },
    });
  });

  test.each([
    ["a release before the redial's dial", "released"],
    ["the redial refused for good, the server's session gone", "refused"],
  ] as const)("a save waiting while a clean tab's socket is lost and another program writes the file, then %s: the save goes over the files route and meets the conflict, and the tab reads unsaved while its question is open", async (_how, end) => {
    const f = await setup();
    f.authority.lose(f.socket); f.socket.drop();
    if (end === "refused") f.authority.closed = true;
    f.authority.disk = "from disk";
    if (end === "refused") f.authority.touch();
    else f.authority.conflict(true);
    await f.observerSocket.drain();
    const saving = saveTab(writer());
    await micro();
    if (end === "released") {
      releaseDocSession("writer", { immediate: true });
    } else {
      await vi.advanceTimersByTimeAsync(500);
      const next = last();
      f.authority.open(next);
      next.inbound.push({ type: "error", reason: "attach-failed", message: "not found" });
      await next.drain();
    }
    await saving;
    expect({ dialog: conflictDialog.open, mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()),
      line: writer().saveError ?? null, disk: f.authority.disk, writes }).toEqual({
      dialog: true, mark: true, unsaved: true, line: SENTENCES.stoppedUnwritten, disk: "from disk", writes: ["hello"],
    });
  });

  test("a frame the session cannot place, so it dials again for a snapshot, and a save held before that snapshot, then a release: the tab stays unsaved, and the files route's save writes its text once", async () => {
    const f = await setup();
    // An update that names a version the session has not reached.
    f.socket.inbound.push({ type: "updates", version: 7, epoch: f.authority.epoch, updates: [] });
    await f.socket.drain();
    const next = last();
    expect({ another: next !== f.socket, version: next.query("version") }).toEqual({ another: true, version: null });
    f.authority.open(next); await next.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const held = kept();
    releaseDocSession("writer", { immediate: true });
    const over = { mark: writer().unresolvedLiveSave === true, ...kept() };
    await save();
    expect({ held, over, saved: { mark: writer().unresolvedLiveSave === true, ...kept() }, writes,
      disk: f.authority.disk }).toEqual({
      held: { line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      over: { mark: true, line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false },
      saved: { mark: false, line: null, unsaved: false, pushUnanswered: false, held: false },
      writes: ["hello"], disk: "hello",
    });
  });

  test("a held save, then the redial to a server that names no object, as the previous release, whose answer opens with another writer's caret and is cut off there, a disk conflict made meanwhile, then a release: the tab stays unsaved", async () => {
    const f = await setup("hello", false);
    f.authority.lose(f.socket); f.socket.drop();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const next = last();
    f.authority.attach(next);
    // The answer opens with another writer's caret, after the greeting.
    next.inbound.splice(1, 0, { type: "cursor", id: 9, w: "elsewhere", anchor: 0, head: 0, version: 0 });
    next.deliver(); await micro();
    next.deliver(); await micro();
    f.authority.lose(next); next.drop();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    releaseDocSession("writer", { immediate: true });
    expect({ mark: writer().unresolvedLiveSave === true, ...kept() }).toEqual({
      mark: true, line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test.each([
    ["greeted", false],
    ["greeted and silent past the snapshot bound", true],
  ] as const)("a held save's mark kept past the session's end only because the redial had not been answered, its dial %s, over a text the server had said it wrote, then a session that takes the tab again and finds another writer's edit: nothing is asked, the tab takes that edit, and the mark ends once the server writes it", async (_how, silent) => {
    const f = await setup();
    unmount(f);
    f.authority.lose(f.socket); f.socket.drop();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    f.authority.open(last()); await last().drain();
    if (silent) await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS + 1);
    releaseDocSession("writer", { immediate: true });
    const over = { mark: writer().unresolvedLiveSave === true, ...kept() };
    // Another writer edits the document before the tab is taken again.
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    const session = acquireDocSession(writer())!;
    const socket = last();
    f.view = mount(writer(), session);
    await micro();
    f.authority.attach(socket); await socket.drain();
    f.socket = socket;
    const taken = { choice: session.firstAttachChoicePending(), dialog: conflictDialog.open, editor: text(f.view),
      mark: writer().unresolvedLiveSave === true };
    await f.authority.settle();
    expect({ over, taken, pushes: socket.pushes().length, ...clean() }).toEqual({
      over: { mark: true, line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false },
      taken: { choice: false, dialog: false, editor: "hello!", mark: true },
      pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!");
  });
});

describe("every caller of a save, while the session keeps it", () => {
  /// The writer's session past the snapshot bound with X typed: no working
  /// channel, not stopped.
  async function keeping() {
    const f = await greeted();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    append(f.view, "X"); await micro();
    return f;
  }

  test("the autosave timer writes nothing", async () => {
    await keeping();
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(801 + DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    expect({ writes, unsaved: isDirty(writer()) }).toEqual({ writes: [], unsaved: true });
  });

  test("an explicit save writes nothing and says why", async () => {
    await keeping();
    await save();
    expect({ writes, ...kept() }).toEqual({
      writes: [], line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("a close's save writes nothing, and the close asks", async () => {
    await keeping();
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    expect({ writes, asked: confirmState.open, title: confirmState.title,
      names: confirmState.message.includes(SENTENCES.timedOut) }).toEqual({
      writes: [], asked: true, title: "Close without saving?", names: true,
    });
    resolveConfirm(false);
    await closing;
    expect({ writes, open: readTab("writer") !== undefined }).toEqual({ writes: [], open: true });
  });

  test("the conflict dialog's Overwrite writes nothing, adopts nothing and says why", async () => {
    await keeping();
    const before = { token: writer().savedMtimeNs, version: writer().authorityVersion ?? null };
    Object.assign(conflictDialog, { open: true, kind: "classic", tabId: "writer", path: "notes/a.md",
      currentMtime: 9, currentMtimeNs: "9000000000", currentAuthorityVersion: 7, currentAuthorityEpoch: "another",
      diskConflicted: false });
    const overwriting = overwriteConflictedTab();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await overwriting;
    expect({ writes, token: writer().savedMtimeNs, version: writer().authorityVersion ?? null, dialog: conflictDialog.open, ...kept() }).toEqual({
      writes: [], ...before, dialog: false,
      line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("a save handed a tab object with no mirror of the session is held by the session, with its sentence", async () => {
    const f = await setup();
    // No working channel past the reconnect grace: still dialing.
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    append(f.view, "X"); await micro();
    // A copy from before the session mirrored onto the tab, as a holder of
    // the object a move replaced has one: the session is asked by the tab's
    // id.
    const copy: FileTab = { ...writer(), doc: undefined };
    await saveTab(copy);
    expect({ writes, state: writer().doc?.state, ...kept() }).toEqual({
      writes: [], state: "degraded",
      line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("the gate asks the session whatever the tab's mirror reads: a tab object that replaced the session's and carries no mirror is held with the session's sentence, and a close asks", async () => {
    const f = await setup();
    f.socket.drop();
    append(f.view, "X"); await micro();
    // The layout holds another object for the tab than the one the session
    // mirrored onto, with the same text and no mirror.
    resetLayout([{ ...writer(), doc: undefined }, readTab("observer")!]);
    expect({ mirror: writer().doc ?? null, held: isDocSavePaused(writer()) }).toEqual({ mirror: null, held: true });
    await save();
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(801);
    expect({ writes, line: writer().saveError ?? null, unsaved: isDirty(writer()), pushUnanswered: writer().unresolvedLivePush === true }).toEqual({
      writes: [], line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false,
    });
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    expect({ asked: confirmState.open, names: confirmState.message.includes(SENTENCES.disconnected) }).toEqual({ asked: true, names: true });
    resolveConfirm(false);
    await closing;
    expect({ writes, open: readTab("writer") !== undefined }).toEqual({ writes: [], open: true });
  });

  test("a mirror that reads attached with no session behind it holds the save at the gate, with the mirrored sentence", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello",
      doc: { state: "attached", peers: 0, firstAttachChoice: false, answerTimedOut: false, saveUnconfirmedReason: SENTENCES.checking } })]);
    await saveTab(writer());
    expect({ writes, line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true }).toEqual({
      writes: [], line: SENTENCES.checking, unsaved: true, mark: true,
    });
  });

  test("a classic conflict dialog does not outlive its tab's change to live", () => {
    resetLayout(["writer", "other"].map(id => fileTab({ id, mode: "source", content: "hello!", saved: "hello" })));
    const open = (tabId: string) => Object.assign(conflictDialog, { open: true, kind: "classic", tabId,
      path: "notes/a.md", currentMtime: 9, currentMtimeNs: "9000000000", currentAuthorityVersion: null,
      currentAuthorityEpoch: null, diskConflicted: false });
    open("other");
    acquireDocSession(readTab("writer")!);
    const anotherTabs = conflictDialog.open;
    open("writer");
    releaseDocSession("writer", { immediate: true });
    acquireDocSession(readTab("writer")!);
    expect({ anotherTabs, own: conflictDialog.open }).toEqual({ anotherTabs: true, own: false });
  });
});

describe("a held save with no push in doubt", () => {
  test("a close asks, naming the reason, and the recovery of the session clears the question's cause", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    expect(kept()).toEqual({ line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true });
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    expect({ writes, asked: confirmState.open, names: confirmState.message.includes(SENTENCES.timedOut) }).toEqual({
      writes: [], asked: true, names: true,
    });
    resolveConfirm(false);
    await closing;
    f.authority.lose(f.socket);
    await redial(f);
    await f.authority.settle();
    expect({ writes, ...clean() }).toEqual({
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the server is restarted while the save is held: the rebuilt session's snapshot is judged with nothing unanswered, and the hold ends at its flush", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    // The session is rebuilt from its recovery record: the text it had
    // taken, at the version it had reached, not yet in the file.
    const old = f.authority;
    old.lose(f.socket);
    f.authority = old.replacedBy("helloY", 1);
    f.authority.disk = "hello";
    f.authority.dirty = true;
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    const [mine, theirs] = sockets.slice(-2);
    f.socket = mine!; f.observerSocket = theirs!;
    for (const socket of [mine!, theirs!]) { f.authority.attach(socket); await socket.drain(); }
    expect({ dialog: conflictDialog.open, choice: f.session.firstAttachChoicePending(), ...kept() }).toEqual({
      dialog: false, choice: false,
      line: SENTENCES.waitingForDisk, unsaved: true, pushUnanswered: false, held: true,
    });
    await f.authority.settle();
    converged(f, "helloY");
    expect({ writes, pushes: f.authority.accepted.length, ...clean() }).toEqual({
      writes: [], pushes: 0,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("the snapshot bound and the files route", () => {
  test("a stall at the bound repeated on the next socket: nothing goes over the files route, and X reaches the server once", async () => {
    const f = await setup();
    f.authority.lose(f.socket);
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    // The resume is greeted, and the rest of its answer is held.
    const first = last();
    expect(first.query("version")).toBe("0");
    f.authority.attach(first);
    first.deliver(); await micro();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect(first.readyState).toBe(3);
    f.authority.attachments.delete(first);
    // The next dial stalls the same way: greeted, its answer queued and held.
    await vi.advanceTimersByTimeAsync(1000);
    const second = last();
    expect(second).not.toBe(first);
    f.authority.attach(second);
    second.deliver(); await micro();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    // X is typed and saved past that bound, and then what the stalled socket
    // held arrives.
    append(f.view, "X"); await micro();
    await saveTab(writer());
    await second.drain();
    f.authority.attachments.delete(second);
    expect({ writes, server: f.authority.text.toString(), editor: text(f.view), socket: second.readyState, ...kept() }).toEqual({
      writes: [], server: "hello", editor: "helloX", socket: 3, line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
    // A dial the server answers sends X once.
    await vi.advanceTimersByTimeAsync(2000);
    const third = last();
    expect(third).not.toBe(second);
    f.authority.attach(third); await third.drain();
    f.socket = third;
    await f.authority.settle();
    converged(f, "helloX");
    expect({ writes, accepted: f.authority.accepted.length, doubled: shown.filter(t => /XX/.test(t)), ...clean() }).toEqual({
      writes: [], accepted: 1, doubled: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a save held over text the server has not written while a resume stalls: the bound keeps the hold and its sentence, and a close asks", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.lose(f.socket);
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const resumed = last();
    f.authority.open(resumed); await resumed.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect({ unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true, line: writer().saveError ?? null }).toEqual({
      unsaved: true, mark: true, line: SENTENCES.disconnected,
    });
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect({ socket: resumed.readyState, writes, tab: writer().content, saved: writer().saved, mark: writer().unresolvedLiveSave === true,
      ...kept() }).toEqual({
      socket: 3, writes: [], tab: "helloY", saved: "helloY", mark: true,
      line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    expect({ writes, asked: confirmState.open, names: confirmState.message.includes(SENTENCES.timedOut) }).toEqual({
      writes: [], asked: true, names: true,
    });
    resolveConfirm(false);
    await closing;
  });

  test("a push refused for good while a given-up batch can still land: the save line promises no end this tab cannot see", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    f.socket = next;
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect({ fenced: f.session.isHoldingDiscardedBatch(), line: writer().saveError }).toEqual({ fenced: true, line: SENTENCES.discardedWaiting });
    append(f.view, "C"); await micro();
    expect(next.pushes()).toHaveLength(1);
    next.outbound.length = 0;
    next.inbound.push({ type: "error", reason: "doc-too-large", message: "the push was refused" });
    await next.drain();
    const afterError = writer().saveError ?? null;
    await saveTab(writer());
    const afterSave = writer().saveError ?? null;
    // The server closes the socket after its error frame.
    next.drop();
    expect({ writes, afterError, afterSave, afterClose: writer().saveError ?? null, held: isDocSavePaused(writer()),
      unsaved: isDirty(writer()), pushUnanswered: writer().unresolvedLivePush === true }).toEqual({
      writes: [], afterError: SENTENCES.stopped, afterSave: SENTENCES.stopped, afterClose: SENTENCES.stopped, held: true,
      unsaved: true, pushUnanswered: true,
    });
  });
});

describe("a redial of a session that holds a save over text not known written", () => {
  /// The server builds the path's session object again from the file:
  /// another object, without what the old one had not written. Every
  /// socket of the old one drops and its redial reaches the new one.
  async function rebuilt(f: { authority: Authority; socket: Socket }, fileText: string) {
    const before = sockets.length;
    f.authority = f.authority.replacedBy(fileText, 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    const dialed = sockets.slice(before);
    for (const socket of dialed) { f.authority.attach(socket); await socket.drain(); }
    f.socket = dialed[0]!;
    return dialed;
  }
  const asked = (view = editors[0]!) => ({ editor: text(view), tab: writer().content, choice: conflictDialog.open && conflictDialog.kind,
    reason: writer().doc?.choiceReason ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true });

  // Each hold over text not known written, with nothing in flight: the
  // server's file text the rebuilt object starts from, and how it is held.
  const HOLDS: [name: string, fileText: string, hold: () => Promise<{ authority: Authority; socket: Socket }>][] = [
    ["a write error", "hello", async () => {
      const f = await setup();
      await confirmed(f, "Y");
      f.authority.failing = "disk full";
      const saving = saveTab(writer());
      await micro();
      f.authority.flush();
      await f.socket.drain(); await f.observerSocket.drain();
      await saving;
      expect(kept().line).toBe("the server could not write it (disk full)");
      return f;
    }],
    ["a disk conflict", "from another program", async () => {
      const f = await setup();
      f.authority.disk = "from another program";
      f.authority.conflict(true);
      await f.socket.drain(); await f.observerSocket.drain();
      await confirmed(f, "Y");
      await saveTab(writer());
      expect(kept().line).toBe(SENTENCES.diskConflict);
      return f;
    }],
    ["the mark a session took over from an earlier one", "hello", async () => {
      resetLayout([fileTab({ id: "writer", mode: "source", content: "helloY", saved: "helloY", unresolvedLiveSave: true,
        saveError: SENTENCES.stoppedUnwritten })]);
      // The server holds the text and has not written it: nothing is asked.
      const authority = new Authority("helloY");
      authority.disk = "hello";
      authority.dirty = true;
      server = authority;
      const session = acquireDocSession(readTab("writer")!)!;
      const socket = last();
      mount(readTab("writer")!, session);
      await micro();
      authority.attach(socket); await socket.drain();
      expect({ choice: session.firstAttachChoicePending(), unsaved: isDirty(writer()) }).toEqual({ choice: false, unsaved: true });
      return { authority, socket };
    }],
  ];

  test.each(HOLDS)("held for %s, the redial meets a server object rebuilt without the held text: the tab keeps its text and asks, and keeping it saves it", async (_name, fileText, hold) => {
    const f = await hold();
    await rebuilt(f, fileText);
    expect({ writes, sent: f.socket.pushes().length, ...asked() }).toEqual({
      writes: [], sent: 0, editor: "helloY", tab: "helloY", choice: "first_attach", reason: "unconfirmed", unsaved: true, mark: true,
    });
    // The person keeps the tab's text: it reaches the rebuilt object once,
    // and that object writes it.
    expect(docSessionFor("writer")!.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    await f.authority.settle();
    expect({ writes, server: f.authority.text.toString(), file: f.authority.disk, editor: text(editors[0]!), ...clean() }).toEqual({
      writes: [], server: "helloY", file: "helloY", editor: "helloY",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a session that ends with that question open leaves the mark and says why", async () => {
    const f = await HOLDS[0]![2]();
    await rebuilt(f, "hello");
    expect(asked().choice).toBe("first_attach");
    releaseDocSession("writer", { immediate: true });
    expect({ writes, line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
      tab: writer().content }).toEqual({
      writes: [], line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, tab: "helloY",
    });
  });

  test("a tab that gave its edits up for the server's text, over a batch that can still land, is not asked: the redial takes the other object's text", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    f.socket = next;
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect({ fenced: f.session.isHoldingDiscardedBatch(), mark: writer().unresolvedLiveSave === true, tab: writer().content }).toEqual({
      fenced: true, mark: true, tab: "hello",
    });
    await rebuilt(f, "hello there");
    expect({ writes, fenced: f.session.isHoldingDiscardedBatch(), ...asked(f.view) }).toEqual({
      writes: [], fenced: false, editor: "hello there", tab: "hello there", choice: false, reason: null, unsaved: false, mark: false,
    });
  });

  test("a server that names no object: the redial is judged as against the previous release, and takes the rebuilt server's text", async () => {
    const f = await setup("hello", false);
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    const saving = saveTab(writer());
    await micro();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    await saving;
    await rebuilt(f, "hello");
    expect({ writes, ...asked() }).toEqual({
      writes: [], editor: "hello", tab: "hello", choice: false, reason: null, unsaved: false, mark: false,
    });
  });
});

describe("a session that stops for good hands the save to the files route", () => {
  test("the server closes the session while a save waits: its closing write, which it says, answers the save in the same call, and nothing goes over the files route", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    let done = false;
    const saving = saveTab(writer()).then(() => { done = true; });
    await micro();
    const waiting = !done;
    await closedByServer(f);
    await turns();
    expect({ waiting, done, writes, disk: f.authority.disk, ...clean() }).toEqual({
      waiting: true, done: true, writes: [], disk: "helloY",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "off",
    });
    await saving;
  });

  test("the server refuses the attach for good on a redial while a save waits: the save is written in the same call", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.socket.drop();
    let done = false;
    const saving = saveTab(writer()).then(() => { done = true; });
    await vi.advanceTimersByTimeAsync(500);
    const waiting = !done;
    // The server refuses an attach for good only where no live session holds
    // the path, so the one that held Y was closed, after its closing write,
    // which the lost socket did not hear.
    await closedByServer(f);
    const next = last();
    next.open();
    next.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not found" });
    await next.drain();
    await turns();
    expect({ waiting, done, writes, held: isDocSavePaused(writer()), unsaved: isDirty(writer()) }).toEqual({
      waiting: true, done: true, writes: ["helloY"], held: false, unsaved: false,
    });
    await saving;
  });

  test("the page's first dial closes with no frame while a save waits: live editing is off and the save is written in the same call", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    const view = mount(readTab("writer")!, session);
    await micro();
    append(view, "X"); await micro();
    let done = false;
    const saving = saveTab(writer()).then(() => { done = true; });
    await micro();
    const waiting = !done;
    socket.drop();
    await turns();
    expect({ waiting, done, writes, state: writer().doc?.state, unsaved: isDirty(writer()) }).toEqual({
      waiting: true, done: true, writes: ["helloX"], state: "off", unsaved: false,
    });
    await saving;
  });

  test("the session is released while a save waits: the save is written in the same call", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    let done = false;
    const saving = saveTab(writer()).then(() => { done = true; });
    await micro();
    const waiting = !done;
    releaseDocSession("writer", { immediate: true });
    await turns();
    expect({ waiting, done, writes, session: docSessionFor("writer") !== undefined, mirror: writer().doc ?? null,
      unsaved: isDirty(writer()) }).toEqual({
      waiting: true, done: true, writes: ["helloY"], session: false, mirror: null, unsaved: false,
    });
    await saving;
  });

  test("the server closes the session while a hold over text it has not written stands: its closing write, which it says, ends the hold, and nothing goes over the files route", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    f.authority.lose(f.socket);
    // The redial is answered; the server still has not written the file.
    await redial(f);
    expect({ state: writer().doc?.state, ...kept() }).toEqual({
      state: "attached", line: SENTENCES.waitingForDisk, unsaved: true, pushUnanswered: false, held: true,
    });
    await closedByServer(f);
    expect({ writes, disk: f.authority.disk, ...clean() }).toEqual({
      writes: [], disk: "helloY", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "off",
    });
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(801);
    expect({ writes, disk: f.authority.disk, ...clean() }).toEqual({
      writes: [], disk: "helloY", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "off",
    });
  });

  test("a save held while a clean tab waited for its redial, then the redial refused for good before its answer: the tab stays unsaved, since what the server did after the socket was lost is not known, and the files route's save writes the text once", async () => {
    const f = await setup();
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    // The redial is greeted and its attach not answered yet.
    const next = last();
    f.authority.open(next); await next.drain();
    await save();
    expect(kept()).toEqual({ line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
    f.authority.closed = true;
    next.inbound.push({ type: "error", reason: "attach-failed", message: "not found" });
    await next.drain();
    const stopped = { writes: [...writes], ...clean() };
    await save();
    expect({ stopped, saved: { writes, ...clean() } }).toEqual({
      stopped: { writes: [], line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, pushUnanswered: false, state: "degraded" },
      saved: { writes: ["hello"], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "degraded" },
    });
  });

  test("a session that stopped with a push unanswered holds the tab's saves past its own end", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const saving = saveTab(writer());
    await micro();
    f.authority.closed = true;
    f.socket.inbound.push({ type: "closed", reason: "reset" });
    await f.socket.drain();
    await saving;
    expect({ writes, state: writer().doc?.state, ...kept() }).toEqual({
      writes: [], state: "off", line: SENTENCES.stopped, unsaved: true, pushUnanswered: true, held: true,
    });
  });
});

describe("the classic save of one tab and its sibling tabs of the same file", () => {
  /// The tab `origin` has no session and unsaved text; `writer` is a clean
  /// tab of the same file whose session is in `state`.
  async function siblings(state: "attached" | "reconnecting" | "held") {
    resetLayout([
      fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" }),
      fileTab({ id: "origin", mode: "source", content: "hello and more", saved: "hello" }),
    ]);
    const authority = new Authority("hello");
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    authority.attach(socket); await socket.drain();
    if (state !== "attached") socket.drop();
    if (state === "held") {
      // Past the reconnect grace: no working channel, still dialing.
      await vi.advanceTimersByTimeAsync(500);
      last().drop();
      await vi.advanceTimersByTimeAsync(1000);
      last().drop();
    }
  }

  test.each([
    ["attached", "attached"],
    ["reconnecting", "reconnecting"],
    ["held", "degraded"],
  ] as const)("a sibling whose session is %s takes nothing from the write", async (state, mirrored) => {
    await siblings(state);
    expect({ state: writer().doc?.state, held: isDocSavePaused(writer()) }).toEqual({ state: mirrored, held: true });
    await saveTab(readTab("origin")!);
    expect({ writes, origin: readTab("origin")!.saved, content: writer().content, saved: writer().saved }).toEqual({
      writes: ["hello and more"], origin: "hello and more", content: "hello", saved: "hello",
    });
  });

  test("a sibling whose session stopped for good takes the written text", async () => {
    await siblings("attached");
    last().inbound.push({ type: "closed", reason: "reset" });
    await last().drain();
    expect({ state: writer().doc?.state, held: isDocSavePaused(writer()) }).toEqual({ state: "off", held: false });
    await saveTab(readTab("origin")!);
    expect({ content: writer().content, saved: writer().saved }).toEqual({
      content: "hello and more", saved: "hello and more",
    });
  });
});

describe("a tab that takes the disk's text through a conflict's resolution", () => {
  /// What the editor's value sync does when the tab's buffer is replaced
  /// under it: one transaction that replaces the whole document.
  function follow(view: EditorView, tab: FileTab) {
    if (text(view) !== tab.content) {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: tab.content } });
    }
  }

  test.each(["attached", "held"] as const)("with its session %s: the session is reset, the disk's text is no edit of the tab's, and a snapshot is taken from it", async state => {
    const f = await setup();
    await confirmed(f, "Y");
    // Another program wrote the file, and the server could not merge it.
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(writer().diskConflicted).toBe(true);
    if (state === "held") {
      // No working channel past the reconnect grace: still dialing.
      f.socket.drop();
      await vi.advanceTimersByTimeAsync(500);
      last().drop();
      await vi.advanceTimersByTimeAsync(1000);
      last().drop();
      expect({ state: writer().doc?.state, held: isDocSavePaused(writer()) }).toEqual({ state: "degraded", held: true });
      f.authority.lose(f.socket);
    }
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const before = sockets.length;
    const reloading = forceReloadFromDisk("writer");
    await micro();
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    // The session dialed again at once, for a snapshot.
    const fresh = sockets[before]!;
    expect({ dialed: sockets.length - before, version: fresh?.query("version") ?? null, tab: writer().content,
      sent: sockets.flatMap(socket => socket.pushes()).length }).toEqual({
      dialed: 1, version: null, tab: "from disk", sent: 1,
    });
    f.authority.attachments.delete(f.socket);
    // A peer edits the document before the tab's snapshot is sent. The tab
    // holds nothing of its own, so it takes the server's text as it is.
    append(f.observer, " and a peer's"); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.attach(fresh); await fresh.drain();
    f.socket = fresh;
    await f.authority.settle();
    converged(f, "from disk and a peer's");
    expect({ sent: fresh.pushes().length, pushes: f.authority.accepted.length, dialog: conflictDialog.open,
      choice: f.session.firstAttachChoicePending(), ...clean() }).toEqual({
      sent: 0, pushes: 2, dialog: false, choice: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    // The session is live again from that text.
    append(f.view, "!"); await micro();
    await f.authority.settle();
    converged(f, "from disk and a peer's!");
  });

  // After the person took the disk's text, nothing the session held for
  // the buffer they gave up takes part in the next judgment.
  function resolving(f: Fixture) {
    return vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
  }

  test("a choice held because the tab could not tell whether its edits landed does not reopen over equal texts", async () => {
    const f = await setup();
    // A sent batch unanswered, the socket lost and the editor replaced: the
    // redial's snapshot cannot place the batch, and the session asks.
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    expect({ choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open }).toEqual({ choice: true, dialog: true });
    // Another writer changed the file: the person takes the disk's text.
    f.authority.disk = "from disk";
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    const fresh = last();
    expect(fresh).not.toBe(next);
    f.authority.attach(fresh); await fresh.drain();
    await f.authority.settle();
    expect({ tab: writer().content, choice: f.session.firstAttachChoicePending(), dialog: conflictDialog.open,
      ...clean() }).toEqual({
      tab: "from disk", choice: false, dialog: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("an unanswered batch of the old buffer does not hold the next snapshot against a peer's edit", async () => {
    const f = await setup();
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    // A peer types before the tab's snapshot is sent.
    append(f.observer, " and a peer's"); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    const fresh = last();
    f.authority.attach(fresh); await fresh.drain();
    await f.authority.settle();
    expect({ tab: writer().content, editor: text(f.view), choice: f.session.firstAttachChoicePending(),
      dialog: conflictDialog.open, server: f.authority.text.toString(), ...clean() }).toEqual({
      tab: "from disk and a peer's", editor: "from disk and a peer's", choice: false, dialog: false,
      server: "from disk and a peer's",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Y pushed and not yet read by the server, then Reload from disk over a file that holds the server's text, so the answer moves no version, then a release: the push stays in doubt, no save goes over the files route, the tab still reads unsaved when the push lands, and the next session asks", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes().length).toBe(1);
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    releaseDocSession("writer", { immediate: true });
    const released = { tab: writer().content, ...kept() };
    await save();
    const saved = { writes: [...writes], ...kept() };
    // The server reads the old socket's push now, takes it and writes it.
    f.authority.process(f.socket);
    f.authority.flush();
    const landed = { server: f.authority.text.toString(), disk: f.authority.disk, tab: writer().content, ...kept() };
    // A session takes the tab again: its first snapshot finds the push's text.
    unmount(f);
    const session = acquireDocSession(writer())!;
    const socket = last();
    f.view = mount(writer(), session);
    await micro();
    f.authority.attach(socket); await socket.drain();
    expect({ released, saved, landed, choice: session.firstAttachChoicePending(), editor: text(f.view),
      pushes: socket.pushes().length, writes }).toEqual({
      released: { tab: "hello", line: SENTENCES.stopped, unsaved: true, pushUnanswered: true, held: true },
      saved: { writes: [], line: SENTENCES.stopped, unsaved: true, pushUnanswered: true, held: true },
      landed: { server: "helloY", disk: "helloY", tab: "hello", line: SENTENCES.stopped, unsaved: true, pushUnanswered: true,
        held: true },
      choice: true, editor: "hello", pushes: 0, writes: [],
    });
  });

  test.each([
    ["a file another program changed, so the answer moves the version past the push's base", "from disk", false],
    ["the path's session object replaced meanwhile, so the answer names another object", "hello", true],
  ] as const)("Y pushed and its socket lost before the server read it, then Reload from disk over %s, then a release: the push cannot land, nothing holds the tab, and a save writes the disk's text", async (_how, disk, replaced) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket); f.socket.drop();
    if (replaced) server = f.authority = f.authority.replacedBy("hello");
    f.authority.disk = disk;
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    releaseDocSession("writer", { immediate: true });
    const released = { tab: writer().content, version: writer().authorityVersion ?? null, ...kept() };
    await save();
    expect({ released, saved: { writes: [...writes], disk: f.authority.disk, ...kept() } }).toEqual({
      released: { tab: disk, version: replaced ? 0 : 1, line: null, unsaved: false, pushUnanswered: false, held: false },
      saved: { writes: [disk], disk, line: null, unsaved: false, pushUnanswered: false, held: false },
    });
  });

  test("a write error over the old buffer is not held against the text the tab took", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    // The server says it cannot write, and then the tab hears no more of it.
    f.authority.failing = "disk full";
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    expect(writer().saveError).toBe("the server could not write it (disk full)");
    f.authority.lose(f.socket);
    f.socket.drop();
    f.authority.failing = null;
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    const fresh = last();
    f.authority.attach(fresh); await fresh.drain();
    expect({ tab: writer().content, ...clean() }).toEqual({
      tab: "hello", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    // The channel is lost, a save of the clean tab is held, and the server
    // then refuses the attach for good: the write error is not said again,
    // and what the server did after the socket was lost is not known.
    fresh.drop();
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.open(next); await next.drain();
    await save();
    expect(kept().line).toBe(SENTENCES.disconnected);
    f.authority.closed = true;
    next.inbound.push({ type: "error", reason: "attach-failed", message: "not found" });
    await next.drain();
    const stopped = { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    await save();
    expect({ stopped, saved: { line: writer().saveError ?? null, unsaved: isDirty(writer()),
      mark: writer().unresolvedLiveSave === true, writes: [...writes] } }).toEqual({
      stopped: { line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true },
      saved: { line: null, unsaved: false, mark: false, writes: ["hello"] },
    });
  });

  test("a write error over the old buffer is not held against the text the tab took before its next snapshot either: a save held then keeps only its own mark past a release, and the files route's save ends it", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await f.authority.settle();
    // The server then says it could not write, on a resume whose answer
    // said nothing of what it holds unwritten.
    f.authority.lose(f.socket);
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.open(next); await next.drain();
    next.inbound.push({ type: "updates", version: 1, epoch: f.authority.epoch, updates: [] },
      { type: "conflict", active: false }, { type: "flush", dirty: true, error: "disk full" });
    await next.drain();
    expect({ state: writer().doc?.state, line: writer().saveError ?? null }).toEqual({
      state: "attached", line: "the server could not write it (disk full)",
    });
    // The write error marked the tab unsaved, so Reload from disk asks.
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    // The session has dialed again for a snapshot, which has not come, and
    // a save is held until then. Nothing is known unwritten, and nothing is
    // known written either: the session heard nothing of the server's own.
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect(kept()).toEqual({ line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
    releaseDocSession("writer", { immediate: true });
    const released = { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    await save();
    expect({ released, saved: { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
      writes: [...writes], disk: f.authority.disk } }).toEqual({
      released: { line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true },
      saved: { line: null, unsaved: false, mark: false, writes: ["helloY"], disk: "helloY" },
    });
  });

  test("a choice held because an unanswered edit was neither found nor ruled out on the server does not reopen after the reload", async () => {
    // An earlier session of this tab got no answer for Y, sent to another
    // session object than the one the server holds now.
    resetLayout([
      fileTab({ id: "writer", mode: "source", content: "helloY", saved: "hello", unresolvedLivePush: true,
        unresolvedLiveSave: true, lastLivePushText: "helloY", authorityVersion: 0, authorityEpoch: "an-earlier-object" }),
      fileTab({ id: "observer", mode: "source", content: "hello there", saved: "hello there" }),
    ]);
    const authority = new Authority("hello there");
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    const view = mount(readTab("writer")!, session);
    const observerSession = acquireDocSession(readTab("observer")!)!;
    const observerSocket = last();
    const observer = mount(readTab("observer")!, observerSession);
    await micro();
    for (const s of [socket, observerSocket]) { authority.attach(s); await s.drain(); }
    expect({ choice: session.firstAttachChoicePending(), reason: writer().doc?.choiceReason }).toEqual({
      choice: true, reason: "unconfirmed",
    });
    // The person takes the disk's text, and a peer types before the tab's
    // snapshot is sent. The tab holds nothing of its own.
    authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => authority.resolveReload());
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(view, writer());
    await micro();
    append(observer, " and a peer's"); await micro();
    authority.process(observerSocket); await observerSocket.drain();
    const fresh = last();
    authority.attach(fresh); await fresh.drain();
    await authority.settle();
    expect({ tab: writer().content, editor: text(view), choice: session.firstAttachChoicePending(), dialog: conflictDialog.open,
      ...clean() }).toEqual({
      tab: "from disk and a peer's", editor: "from disk and a peer's", choice: false, dialog: false,
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a reload after the server went silent: the notice that it did not answer goes with the text the tab gave up", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    expect({ notice: writer().doc?.answerTimedOut, line: kept().line }).toEqual({ notice: true, line: SENTENCES.timedOut });
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    // The session has dialed again for a snapshot, which has not come.
    expect({ dialing: last().readyState, notice: writer().doc?.answerTimedOut, tab: writer().content }).toEqual({
      dialing: 0, notice: false, tab: "hello",
    });
  });

  test("a batch of the old buffer that the server may still take stays in doubt across a reload that moves no version: a save waits for the server's version to move, and the doubt holds the files route's save past the session's end", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    // The packet is on its way on a socket the page then loses.
    f.socket.drop();
    // The file holds what the server holds: the reload moves no version.
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    const fresh = last();
    f.authority.attach(fresh); await fresh.drain();
    await saveTab(writer());
    expect({ tab: writer().content, fenced: f.session.isHoldingDiscardedBatch(), choice: f.session.firstAttachChoicePending(),
      dialog: conflictDialog.open, sent: fresh.pushes().length, writes, ...clean() }).toEqual({
      tab: "hello", fenced: true, choice: false, dialog: false, sent: 0, writes: [],
      line: SENTENCES.discardedWaiting, unsaved: true, mark: true, pushUnanswered: true, state: "attached",
    });
    // The session ends: the tab carries the doubt over the batch it gave up.
    releaseDocSession("writer", { immediate: true });
    await save();
    expect({ pushUnanswered: writer().unresolvedLivePush === true, held: isDocSavePaused(writer()), unsaved: isDirty(writer()),
      writes }).toEqual({
      pushUnanswered: true, held: true, unsaved: true, writes: [],
    });
  });

  test("a fence over a batch given up before stands across a reload that moves no version: the batch can still land", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    // The person takes the server's text in the choice: the batch is fenced.
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect(f.session.isHoldingDiscardedBatch()).toBe(true);
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    const fresh = last();
    expect(fresh).not.toBe(next);
    f.authority.attach(fresh); await fresh.drain();
    await saveTab(writer());
    expect({ fenced: f.session.isHoldingDiscardedBatch(), writes, ...clean() }).toEqual({
      fenced: true, writes: [], line: SENTENCES.discardedWaiting, unsaved: true, mark: true, pushUnanswered: true,
      state: "attached",
    });
  });

  test("the given-up batch lands late while the tab's next edit is on its way: each arrives once", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const stranded = f.socket;
    stranded.drop();
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    const fresh = last();
    f.authority.attach(fresh); await fresh.drain();
    // The tab's next edit, typed over the text it took.
    append(f.view, "Z"); await micro();
    // The server reads the stranded packet first, then whatever the tab sent.
    f.authority.process(stranded);
    await f.authority.settle();
    f.socket = fresh;
    converged(f, "helloYZ");
    expect({ doubled: shown.filter(t => /YY|ZZ/.test(t)), fenced: f.session.isHoldingDiscardedBatch(), ...clean() }).toEqual({
      doubled: [], fenced: false, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the given-up batch lands late: its text arrives once, as the server's", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const stranded = f.socket;
    stranded.drop();
    resolving(f);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    follow(f.view, writer());
    await micro();
    const fresh = last();
    f.authority.attach(fresh); await fresh.drain();
    // The stranded packet can still land: the reload moved no version.
    expect({ tab: writer().content, fenced: f.session.isHoldingDiscardedBatch() }).toEqual({ tab: "hello", fenced: true });
    // The server reads the stranded packet at the version it was sent for.
    f.authority.process(stranded);
    await fresh.drain(); await f.observerSocket.drain();
    await f.authority.settle();
    f.socket = fresh;
    converged(f, "helloY");
    expect({ fenced: f.session.isHoldingDiscardedBatch(), doubled: shown.filter(t => /YY/.test(t)), ...clean() }).toEqual({
      fenced: false, doubled: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("a session that ends while a held save's text is not known to be in the file", () => {
  const WRITE_ERROR = "the server could not write it (disk full)";
  /// Y typed, taken and answered by the server, which cannot write it, and a
  /// save asked for and held with that reason.
  async function heldUnwritten() {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    const saving = saveTab(writer());
    await micro();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    await saving;
    expect({ saved: writer().saved, disk: f.authority.disk, ...kept() }).toEqual({
      saved: "helloY", disk: "hello", line: WRITE_ERROR, unsaved: true, pushUnanswered: false, held: true,
    });
    return f;
  }
  const left = () => ({ writes: [...writes], line: writer().saveError ?? null, unsaved: isDirty(writer()),
    mark: writer().unresolvedLiveSave === true, held: isDocSavePaused(writer()) });
  async function autosave() {
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(801);
  }

  // Each way a session ends, and whether the server's session object is
  // still there to take the files route's write.
  const ENDINGS: [name: string, server: "gone" | "there", end: (f: Fixture) => Promise<void>][] = [
    ["the server's closed frame", "there", closedByServer],
    ["an attach the server refuses for good", "there", async f => {
      f.socket.drop();
      await vi.advanceTimersByTimeAsync(500);
      const next = last();
      next.open();
      next.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not found" });
      await next.drain();
    }],
    ["a snapshot with CRLF line ends", "there", async f => {
      f.socket.drop();
      await vi.advanceTimersByTimeAsync(500);
      const next = last();
      next.open();
      next.inbound.push({ type: "hello" }, { ...f.authority.snapshot(), doc: "hello\r\n" });
      await next.drain();
    }],
    ["a release, as a mode with no live session makes", "there", async () => {
      releaseDocSession("writer", { immediate: true });
    }],
    ["a rename's rekey", "there", async () => {
      rekeyTabsForRename("notes/a.md", "notes/b.md");
    }],
  ];

  test.each(ENDINGS)("%s: the tab stays unsaved with its reason, and the files route's save is what writes it", async (_name, serverIs, end) => {
    const f = await heldUnwritten();
    await end(f);
    expect({ session: docSessionFor("writer")?.ownsSaves() ?? false, disk: f.authority.disk, ...left() }).toEqual({
      session: false, disk: "hello", writes: [], line: WRITE_ERROR, unsaved: true, mark: true, held: false,
    });
    await autosave();
    if (serverIs === "there") {
      // The server's object still holds the text and still cannot write it:
      // the write is taken and its forced flush fails, so it is no save.
      const refused = left();
      expect({ ...refused, line: refused.line !== null && refused.line !== WRITE_ERROR, disk: f.authority.disk }).toEqual({
        writes: ["helloY"], line: true, unsaved: true, mark: true, held: false, disk: "hello",
      });
      f.authority.failing = null;
      writes.length = 0;
      await autosave();
    }
    expect({ disk: f.authority.disk, ...left() }).toEqual({
      disk: "helloY", writes: ["helloY"], line: null, unsaved: false, mark: false, held: false,
    });
  });

  test("the close of such a tab runs the files route's save and closes on its answer, with no question", async () => {
    const f = await heldUnwritten();
    await closedByServer(f);
    // The disk takes writes again.
    f.authority.failing = null;
    await closeTab("pane-test", "writer");
    expect({ asked: confirmState.open, writes, disk: f.authority.disk, open: readTab("writer") !== undefined }).toEqual({
      asked: false, writes: ["helloY"], disk: "helloY", open: false,
    });
  });

  test("a tab closed over the held save asks first, and Close without saving is the person's answer", async () => {
    const f = await heldUnwritten();
    const closing = closeTab("pane-test", "writer");
    await micro();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    await turns();
    expect({ asked: confirmState.open, names: confirmState.message.includes("the server could not write it (disk full)") }).toEqual({
      asked: true, names: true,
    });
    resolveConfirm(true);
    await closing;
    expect({ writes, open: readTab("writer") !== undefined, session: docSessionFor("writer") !== undefined }).toEqual({
      writes: [], open: false, session: false,
    });
  });

  test("the page's first dial closes with no frame over a held save: the typed text is not known written, so the tab keeps the mark and says why, and the files route's save writes it", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    const view = mount(readTab("writer")!, session);
    await micro();
    append(view, "X"); await micro();
    // Held at the save's window, inside the dial's own.
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect(kept()).toEqual({ line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
    socket.drop();
    await turns();
    expect({ state: writer().doc?.state, ...left() }).toEqual({
      state: "off", writes: [], line: SENTENCES.stoppedUnpushed, unsaved: true, mark: true, held: false,
    });
    await autosave();
    expect(left()).toEqual({ writes: ["helloX"], line: null, unsaved: false, mark: false, held: false });
  });

  test("a hold for a disk conflict outlives a release with its reason, and the files route's refusal asks the person", async () => {
    const f = await setup();
    f.authority.disk = "from another program";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    await saveTab(writer());
    expect(kept()).toEqual({ line: SENTENCES.diskConflict, unsaved: true, pushUnanswered: false, held: true });
    releaseDocSession("writer", { immediate: true });
    expect(left()).toEqual({ writes: [], line: SENTENCES.diskConflict, unsaved: true, mark: true, held: false });
    await autosave();
    expect({ ...left(), line: null, dialog: conflictDialog.open && conflictDialog.kind }).toEqual({
      writes: ["hello"], line: null, unsaved: true, mark: true, held: false, dialog: "classic",
    });
  });

  test("a hold after the server went silent outlives a release, and a server that is there takes the files route's save", async () => {
    const f = await setup();
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    // The redial is greeted and never answered: closed at the bound.
    const next = last();
    f.authority.open(next); await next.drain();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    expect(writer().doc?.answerTimedOut).toBe(true);
    await saveTab(writer());
    expect(kept()).toEqual({ line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true });
    releaseDocSession("writer", { immediate: true });
    expect(left()).toEqual({ writes: [], line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, held: false });
    await autosave();
    expect(left()).toEqual({ writes: ["hello"], line: null, unsaved: false, mark: false, held: false });
  });

  test("a push refused for good while a save is held over text the server could not write keeps that save's mark: the refusal says nothing of the write", async () => {
    const f = await heldUnwritten();
    // Z goes out, and the server refuses it for good.
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(2);
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the push was refused" });
    await f.socket.drain();
    // The person takes Z back out: the tab's text is its saved text again,
    // which the file still lacks.
    f.view.dispatch({ changes: { from: 6, to: 7 } });
    await micro();
    expect({ state: writer().doc?.state, tab: writer().content, disk: f.authority.disk, pushUnanswered: writer().unresolvedLivePush === true,
      ...left() }).toEqual({
      state: "degraded", tab: "helloY", disk: "hello", pushUnanswered: false, writes: [], line: WRITE_ERROR, unsaved: true, mark: true, held: false,
    });
  });

  test("a write error the server reports while the page reads the file as holding the text keeps the hold past the session's end", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    // The server writes Y, and the page hears that the file holds it.
    await f.authority.settle();
    // The socket is lost, and a save is held while the redial waits for
    // its answer.
    f.authority.lose(f.socket);
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.open(next); await next.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect(kept()).toEqual({ line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
    // The resume is answered with nothing new, and the server then says it
    // could not write the document: no frame has said what it holds
    // unwritten.
    next.inbound.push({ type: "updates", version: 1, epoch: f.authority.epoch, updates: [] },
      { type: "conflict", active: false }, { type: "flush", dirty: true, error: "disk full" });
    await next.drain();
    expect(kept()).toEqual({ line: WRITE_ERROR, unsaved: true, pushUnanswered: false, held: true });
    releaseDocSession("writer", { immediate: true });
    expect(left()).toEqual({ writes: [], line: WRITE_ERROR, unsaved: true, mark: true, held: false });
  });

  test("a release over a hold whose sentence named the live channel says the session ended before the write was confirmed", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await save();
    f.authority.lose(f.socket);
    await redial(f);
    expect(kept().line).toBe(SENTENCES.waitingForDisk);
    releaseDocSession("writer", { immediate: true });
    expect(left()).toEqual({ writes: [], line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, held: false });
  });
});

describe("a tab that carries the unsaved mark an earlier session's held save left", () => {
  /// The tab as a session that ended over a held save of Y leaves it: its
  /// buffer equal to its saved text, the mark, and the sentence. A new
  /// session takes it, and its first snapshot is the server's `initial`.
  async function marked(initial: string) {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloY", saved: "helloY", unresolvedLiveSave: true,
      saveError: SENTENCES.stoppedUnwritten })]);
    const authority = new Authority(initial);
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    const view = mount(readTab("writer")!, session);
    await micro();
    authority.attach(socket); await socket.drain();
    return { authority, session, socket, view };
  }
  type Marked = Awaited<ReturnType<typeof marked>>;

  // After the first snapshot is judged, or the person has chosen, the mark
  // has no more say: a save held later, while the session waits for a
  // redial, keeps its own mark past the session's end, since what the
  // server did after the socket was lost is not known.
  test.each([
    ["the server holds the tab's text", "helloY", async (_f: Marked) => {}],
    ["the person keeps the tab's text", "hello", async (f: Marked) => {
      expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
      await micro();
    }],
    ["the person takes the server's text", "hello", async (f: Marked) => {
      expect(f.session.chooseFirstAttach("reload")).toBe(true);
      await micro();
    }],
    // A held tab has shown none of the server's text, so its Reload from disk
    // is sent once the person has taken that text.
    ["the person takes the server's text, then the disk's", "hello", async (f: Marked) => {
      expect(f.session.chooseFirstAttach("reload")).toBe(true);
      await micro();
      f.authority.disk = "from disk";
      vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
      const reloading = forceReloadFromDisk("writer");
      await micro();
      resolveConfirm(true);
      await reloading;
      await micro();
      if (text(f.view) !== writer().content) {
        f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content } });
      }
      await micro();
      f.socket = last();
      f.authority.attach(f.socket); await f.socket.drain();
    }],
  ] as const)("%s: the mark has no more say, and a save held later while the redial is unanswered keeps its own mark past the session's end", async (_how, initial, settleIt) => {
    const f = await marked(initial);
    await settleIt(f);
    await f.authority.settle();
    expect({ ...clean(), choice: f.session.firstAttachChoicePending() }).toEqual({
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached", choice: false,
    });
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.open(next); await next.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect(kept()).toEqual({ line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
    releaseDocSession("writer", { immediate: true });
    expect({ line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true }).toEqual({
      line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true,
    });
  });

  test("the person takes the server's text when asked, then the disk's, and another writer edits it before the next snapshot: the doubt the mark left went with the text given up, so the tab takes the server's text with nothing asked", async () => {
    const f = await marked("hello");
    expect(f.session.firstAttachChoicePending()).toBe(true);
    // A held tab has shown none of the server's text, so its Reload from
    // disk is sent once the person has taken that text.
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    await micro();
    f.authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content } });
    await micro();
    const fresh = last();
    // Another writer's write over the files route lands before the snapshot.
    await f.authority.http("from disk!", f.authority.version, f.authority.epoch, f.authority.mtimeNs, null);
    f.authority.attach(fresh); await fresh.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: fresh.pushes().length, ...clean() }).toEqual({
      choice: false, editor: "from disk!", pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the person takes the server's text when asked, then the disk's: a save held before the next snapshot keeps its mark past the session's end, which heard nothing of the server's own, and the files route's save ends it", async () => {
    const f = await marked("hello");
    expect(f.session.firstAttachChoicePending()).toBe(true);
    // A held tab has shown none of the server's text, so its Reload from
    // disk is sent once the person has taken that text.
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    await micro();
    f.authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content } });
    await micro();
    // The person chose the disk's text: the mark ends with that choice.
    expect({ tab: writer().content, mark: writer().unresolvedLiveSave === true }).toEqual({ tab: "from disk", mark: false });
    // The session has dialed again for a snapshot, which has not come.
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: "from disk", line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
    releaseDocSession("writer", { immediate: true });
    const released = { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    await save();
    expect({ released, saved: { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
      writes: [...writes], disk: f.authority.disk } }).toEqual({
      released: { line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true },
      saved: { line: null, unsaved: false, mark: false, writes: ["from disk"], disk: "from disk" },
    });
  });
});

describe("a tab object that carries no mirror of its session", () => {
  /// The object the layout held for the writer until a move put a copy in
  /// its place: a holder handed it before the move still has it.
  let replaced: FileTab;
  /// A tab with no session yet, moved within its pane, which then gets one:
  /// the session mirrors onto the tab the layout holds, and the object the
  /// move replaced has none.
  async function attachedAfterAMove(over: Partial<FileTab> = {}, initial = "hello") {
    resetLayout([fileTab({ id: "writer", mode: "source", content: initial, saved: initial, ...over }),
      fileTab({ id: "beside", path: "notes/b.md" })]);
    replaced = readTab("writer")!;
    reorderTab("pane-test", "writer", 1);
    const authority = new Authority(initial);
    server = authority;
    const session = acquireDocSession(liveFileTabById("writer")!)!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    expect({ held: liveFileTabById("writer") === replaced, copy: replaced.doc ?? null,
      live: liveFileTabById("writer")!.doc !== undefined }).toEqual({ held: false, copy: null, live: true });
    return { authority, session, socket };
  }

  test("a save handed the object a move replaced, of a clean attached tab, asks the session and marks nothing", async () => {
    const f = await attachedAfterAMove();
    await saveTab(replaced);
    expect({ writes, line: liveFileTabById("writer")!.saveError ?? null, mark: liveFileTabById("writer")!.unresolvedLiveSave === true })
      .toEqual({ writes: [], line: null, mark: false });
    f.authority.closed = true;
    f.socket.inbound.push({ type: "closed", reason: "reset" });
    await f.socket.drain();
    expect({ writes, content: writer().content, ...clean() }).toEqual({
      writes: [], content: "hello", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "off",
    });
  });

  test.each([
    ["a choice between two texts is open", { content: "local", saved: "base" }, "server", SENTENCES.choosing],
    ["the tab's text waits for an editor to push from", { content: "local", saved: "hello" }, "hello", SENTENCES.waitingForEditor],
  ] as const)("a save refused because %s says so on the layout's tab", async (_why, over, initial, sentence) => {
    await attachedAfterAMove(over, initial);
    const live = liveFileTabById("writer")!;
    live.saveError = null;
    await saveTab(replaced);
    expect({ live: live.saveError, copy: replaced.saveError ?? null }).toEqual({ live: sentence, copy: null });
  });
});

describe("a save that meets a refusal while it waits", () => {
  test("a choice that opens during the wait keeps its own sentence: the save is refused with it, and the tab is marked unsaved as a held save's is", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "local", saved: "base" })]);
    const authority = new Authority("server", 3);
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    authority.open(socket); await socket.drain();
    const saving = saveTab(writer());
    await micro();
    authority.answer(socket); await socket.drain();
    expect(session.firstAttachChoicePending()).toBe(true);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await saving;
    expect({ writes, line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true,
      choice: session.firstAttachChoicePending() }).toEqual({
      writes: [], line: SENTENCES.choosing, mark: true, choice: true,
    });
  });

  test("a batch given up during the wait keeps its own sentence too", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    const saving = saveTab(writer());
    await micro();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect(f.session.isHoldingDiscardedBatch()).toBe(true);
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await saving;
    expect({ writes, line: writer().saveError ?? null, pushUnanswered: writer().unresolvedLivePush === true }).toEqual({
      writes: [], line: SENTENCES.discardedWaiting, pushUnanswered: true,
    });
  });
});

// The unsaved mark ends only where the tab's text is known written (a flush
// or a snapshot that says so, with nothing typed since unconfirmed), where
// the person chose a text, or at an accepted save over the files route once
// the session has ended. Every other end of a session, a hold or a choice
// leaves it, with a sentence that is true on a tab with no session.
describe("the unsaved mark ends only where the text is known written, the person chose, or a files route save landed", () => {
  const WRITE_ERROR = "the server could not write it (disk full)";
  const marks = () => ({ writes: [...writes], tab: writer().content, line: writer().saveError ?? null, unsaved: isDirty(writer()),
    mark: writer().unresolvedLiveSave === true, push: writer().unresolvedLivePush === true });
  async function autosave() {
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(801);
  }
  /// Y typed, taken and answered by the server, which cannot write it, and a
  /// save asked for and held with that reason.
  async function heldOnWriteError() {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    const saving = saveTab(writer());
    await micro();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    await saving;
    expect(kept()).toEqual({ line: WRITE_ERROR, unsaved: true, pushUnanswered: false, held: true });
    return f;
  }

  test("a closed frame over a batch given up for the server's text, which the server holds unwritten: the tab stays unsaved, and the close's save writes it", async () => {
    const f = await heldOnWriteError();
    // Z goes out and is lost with its socket; the editor is remounted, so the
    // redial's snapshot cannot prove the batch, and the person takes the
    // server's text, which the server has not written.
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(2);
    f.authority.lose(f.socket);
    f.socket.drop();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    f.socket = next;
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect({ fenced: f.session.isHoldingDiscardedBatch(), ...marks() }).toEqual({
      fenced: true, writes: [], tab: "helloY", line: SENTENCES.discardedWaiting, unsaved: true, mark: true, push: true,
    });
    await closedByServer(f);
    expect({ disk: f.authority.disk, ...marks() }).toEqual({
      disk: "hello", writes: [], tab: "helloY", line: WRITE_ERROR, unsaved: true, mark: true, push: false,
    });
    // The disk takes writes again.
    f.authority.failing = null;
    await closeTab("pane-test", "writer");
    expect({ asked: confirmState.open, writes, disk: f.authority.disk, open: readTab("writer") !== undefined }).toEqual({
      asked: false, writes: ["helloY"], disk: "helloY", open: false,
    });
  });

  /// Held over Y, which the server cannot write; Z sent and taken back out,
  /// so the tab's text is its saved text again; the server rebuilt from the
  /// file before it read Z. The redial's snapshot is another object's, which
  /// lacks Y, and the tab keeps its text and asks.
  async function askedOverLostText() {
    const f = await heldOnWriteError();
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(2);
    f.view.dispatch({ changes: { from: 6, to: 7 } }); await micro();
    const old = f.authority;
    old.lose(f.socket);
    f.socket.drop();
    f.authority = old.replacedBy("hello", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    const [mine, theirs] = sockets.slice(-2);
    f.socket = mine!; f.observerSocket = theirs!;
    for (const socket of [mine!, theirs!]) { f.authority.attach(socket); await socket.drain(); }
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason, ...marks() }).toEqual({
      choice: true, reason: "unconfirmed", writes: [], tab: "helloY", line: SENTENCES.choosing, unsaved: true, mark: true, push: false,
    });
    return f;
  }

  const CHOICE_ENDINGS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["the server's closed frame", async f => {
      f.authority.closed = true;
      f.socket.inbound.push({ type: "closed", reason: "shutdown" });
      await f.socket.drain();
    }],
    ["an error that stops the session for good", async f => {
      f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the document is too large" });
      await f.socket.drain();
    }],
    ["a release, as a mode with no live session makes", async () => {
      releaseDocSession("writer", { immediate: true });
    }],
    ["a rename's rekey", async () => {
      rekeyTabsForRename("notes/a.md", "notes/b.md");
    }],
  ];

  test.each(CHOICE_ENDINGS)("%s while the question asked over text the server lost is open: the tab keeps its text, stays unsaved and says why", async (_name, end) => {
    const f = await askedOverLostText();
    await end(f);
    expect({ owns: docSessionFor("writer")?.ownsSaves() ?? false, dialog: conflictDialog.open, ...marks() }).toEqual({
      owns: false, dialog: false, writes: [], tab: "helloY", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, push: false,
    });
  });

  /// A write error held over Y; the socket drops; the server writes, a peer's
  /// edit replaces what it had of Y, and the redial's snapshot, from the same
  /// object, says its text is written: the tab's edits cannot be combined
  /// with it, and the session asks.
  async function askedOverAPeerEdit() {
    const f = await heldOnWriteError();
    f.authority.lose(f.socket);
    f.socket.drop();
    f.authority.failing = null;
    f.authority.lastFlushError = null;
    f.authority.text = Text.of(["Phello"]);
    f.authority.disk = "Phello";
    f.authority.dirty = false;
    f.authority.log = [];
    f.authority.version = 5;
    vi.spyOn(ChangeSet.prototype, "map").mockImplementationOnce(() => { throw new Error("mapping failed"); });
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason, tab: writer().content }).toEqual({
      choice: true, reason: "combine", tab: "helloY",
    });
    return f;
  }

  test("a release while the question asked because the server's text cannot be combined with the tab's is open: the tab keeps its text, stays unsaved and says why", async () => {
    await askedOverAPeerEdit();
    releaseDocSession("writer", { immediate: true });
    expect(marks()).toEqual({ writes: [], tab: "helloY", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, push: false });
  });

  test("the same question open, then a release and a save over the files route: the tab names the text its editor took in, not the snapshot it did not, so the save meets the peer's edit as a conflict", async () => {
    const f = await askedOverAPeerEdit();
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null };
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloY", version: 1 },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "Phello", disk: "Phello", writes: ["helloY"] },
    });
  });

  test("a save that waits when the server closes the session: its closing write, which it says, answers the save, so no write goes over the files route, where one would have failed", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    vi.mocked(api.write).mockRejectedValueOnce(new TypeError("Failed to fetch"));
    const saving = saveTab(writer()).then(() => null, (e: Error) => e.message);
    await micro();
    await closedByServer(f);
    expect(await saving).toBe(null);
    expect({ disk: f.authority.disk, ...marks() }).toEqual({
      disk: "helloY", writes: [], tab: "helloY", line: null, unsaved: false, mark: false, push: false,
    });
    await autosave();
    expect({ disk: f.authority.disk, ...marks() }).toEqual({
      disk: "helloY", writes: [], tab: "helloY", line: null, unsaved: false, mark: false, push: false,
    });
  });

  test("a save that waits when the session is released, whose files route write the server takes and cannot write: the tab stays unsaved", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    const saving = saveTab(writer()).then(() => null, (e: Error) => e.message);
    await micro();
    releaseDocSession("writer", { immediate: true });
    expect(await saving).toContain("disk flush failed");
    expect({ disk: f.authority.disk, ...marks() }).toEqual({
      disk: "hello", writes: ["helloY"], tab: "helloY", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, push: false,
    });
  });

  test("a push refused for good with no save held: the stop writes no sentence on a tab that holds nothing", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(2);
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the push was refused" });
    await f.socket.drain();
    // The person takes Z back out.
    f.view.dispatch({ changes: { from: 6, to: 7 } }); await micro();
    expect({ state: writer().doc?.state, ...marks() }).toEqual({
      state: "degraded", writes: [], tab: "helloY", line: null, unsaved: false, mark: false, push: false,
    });
  });

  // The refusal marks the tab either way, and the tab's text was never
  // pushed: no editor was bound to push it from.
  test.each([
    ["no mark", false, SENTENCES.stoppedUnpushed],
    ["the mark of a save not known written", true, SENTENCES.stoppedUnpushed],
  ] as const)("a save refused while the tab's text waits for an editor to push from, then a release, over %s: the line says nothing of an editor", async (_how, marked, line) => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "local", saved: "hello",
      ...(marked ? { unresolvedLiveSave: true, saveError: SENTENCES.stoppedUnwritten } : {}) })]);
    const authority = new Authority("hello");
    server = authority;
    acquireDocSession(readTab("writer")!);
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    await saveTab(writer());
    expect(writer().saveError).toBe(SENTENCES.waitingForEditor);
    releaseDocSession("writer", { immediate: true });
    expect({ marked, line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) }).toEqual({
      marked, line, mark: true, unsaved: true,
    });
  });

  test("a write error the server reports while the page reads its text as written: a later save is not read as flushed", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    // The server writes Y, and the page hears that the file holds it.
    await f.authority.settle();
    f.authority.lose(f.socket);
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.open(next); await next.drain();
    // The resume is answered with nothing new, and the server then says it
    // could not write the document.
    next.inbound.push({ type: "updates", version: 1, epoch: f.authority.epoch, updates: [] },
      { type: "conflict", active: false }, { type: "flush", dirty: true, error: "disk full" });
    await next.drain();
    expect({ state: writer().doc?.state, line: writer().saveError }).toEqual({ state: "attached", line: WRITE_ERROR });
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect({ writes, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true }).toEqual({
      writes: [], unsaved: true, mark: true,
    });
  });

  test.each([
    ["differs from what the server held", "from disk"],
    ["is what the server held", "helloY"],
  ])("a tab that took the disk's text while the server held its text unwritten and in conflict, where the disk %s: nothing of the old shadow is held against it before the next snapshot", async (_how, disk) => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.disk = disk;
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    // The resolve route answers before any frame of it reaches the page.
    f.authority.lose(f.socket);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    if (text(f.view) !== writer().content) {
      f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content } });
    }
    await micro();
    const reloaded = { tab: writer().content, unflushed: isDocUnflushed("writer"), ...clean() };
    // The snapshot has not come: a save waits for it and is held, not
    // refused as waiting for the editor, which is bound.
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const held = { writes: [...writes], ...kept() };
    // The tab's text is the disk's, as the resolve route answered, but the
    // session heard nothing of the server's own: a release keeps the held
    // save's mark, and the files route's save ends it.
    releaseDocSession("writer", { immediate: true });
    const released = { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    await save();
    const saved = { writes: [...writes], unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    expect({ reloaded, held, released, saved }).toEqual({
      reloaded: { tab: disk, unflushed: false, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "reconnecting" },
      held: { writes: [], line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      released: { line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true },
      saved: { writes: [disk], unsaved: false, mark: false },
    });
  });

  test("a held save, then a push lost with its socket and its edit taken back out while the editor is between mounts, then a stop for good: both marks stay and the save is held", async () => {
    const f = await setup();
    // Past the reconnect grace a save is held at once, with nothing unwritten.
    f.socket.drop();
    f.authority.attachments.delete(f.socket);
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    expect(writer().doc?.state).toBe("degraded");
    await saveTab(writer());
    expect(kept()).toEqual({ line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
    // Y is typed; the next dial is answered and Y goes out on it.
    append(f.view, "Y"); await micro();
    await vi.advanceTimersByTimeAsync(2000);
    const next = last();
    f.authority.attach(next); await next.drain();
    expect(next.pushes()).toHaveLength(1);
    // The person takes Y back out while it is on its way; the socket is lost
    // with it, and the editor goes before the session.
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    f.authority.lose(next);
    next.drop();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    await vi.advanceTimersByTimeAsync(500);
    const refused = last();
    refused.open();
    refused.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not found" });
    await refused.drain();
    const stopped = { owns: docSessionFor("writer")?.ownsSaves() ?? false, ...marks() };
    await saveTab(writer());
    expect({ stopped, held: isDocSavePaused(writer()), ...marks() }).toEqual({
      stopped: { owns: false, writes: [], tab: "hello", line: SENTENCES.stopped, unsaved: true, mark: true, push: true },
      held: true, writes: [], tab: "hello", line: SENTENCES.stopped, unsaved: true, mark: true, push: true,
    });
  });

  test("a release while the question asked because the editor could not hand over its text is open, over equal texts: the mark stays", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const authority = new Authority("hello");
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    // The editor's text cannot be committed to the tab: what it holds is
    // not known, whatever the tab's text says.
    const unregister = registerPendingEditFlush("writer", () => { throw new Error("editor commit failed"); });
    authority.attach(socket); await socket.drain();
    unregister();
    expect({ choice: session.firstAttachChoicePending(), reason: writer().doc?.choiceReason, ...marks() }).toEqual({
      choice: true, reason: "commit", writes: [], tab: "hello", line: SENTENCES.choosing, unsaved: true, mark: true, push: false,
    });
    releaseDocSession("writer", { immediate: true });
    expect(marks()).toEqual({ writes: [], tab: "hello", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, push: false });
  });

  test("a new session over a tab that carries an earlier session's unanswered push, its edit taken back out: a save held before the first snapshot and a release leave both marks, and the save is held", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello", unresolvedLivePush: true,
      unresolvedLiveSave: true, lastLivePushText: "helloY", saveError: SENTENCES.stopped })]);
    const authority = new Authority("hello");
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    authority.open(socket); await socket.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    releaseDocSession("writer", { immediate: true });
    expect({ held: isDocSavePaused(writer()), ...marks() }).toEqual({
      held: true, writes: [], tab: "hello", line: SENTENCES.stopped, unsaved: true, mark: true, push: true,
    });
  });

  test("a push answered stale by a server that holds nothing unwritten, whose missed edits never come: the save's quiet window closes the silent socket", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.socket.outbound.length = 0;
    // A newer version exists, the server says, and then it says nothing more.
    f.socket.inbound.push({ type: "push-stale", version: 1, epoch: f.authority.epoch });
    await f.socket.drain();
    f.authority.lose(f.socket);
    await save();
    expect({ writes, socket: f.socket.readyState, ...kept() }).toEqual({
      writes: [], socket: 3, line: SENTENCES.timedOut, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("frames keep arriving while a push gets no answer and the cap ends the save's wait: the line says the sent edits are unconfirmed, not that the disk is awaited", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    // The server never reads the push, and relays a peer's caret.
    f.socket.outbound.length = 0;
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "cursor", id: 8, w: "another-window", anchor: 0, head: 0, version: 0 });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await saving;
    expect({ writes, socket: f.socket.readyState, state: writer().doc?.state, ...kept() }).toEqual({
      writes: [], socket: 1, state: "attached", line: SENTENCES.checking, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("a save after a release over an unanswered push keeps the sentence the release settled", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket);
    f.socket.drop();
    releaseDocSession("writer", { immediate: true });
    expect(kept()).toEqual({ line: SENTENCES.stopped, unsaved: true, pushUnanswered: true, held: true });
    await saveTab(writer());
    expect({ writes, ...kept() }).toEqual({ writes: [], line: SENTENCES.stopped, unsaved: true, pushUnanswered: true, held: true });
  });

  // A write error the server reports says the text is not written, whether
  // or not a save waits on it: the tab is marked from there.
  test("a write error the server reports with no save asked for, then a closed frame: the tab stays unsaved with the error on its line, and a close whose files route write fails asks", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    const reported = marks();
    f.authority.closed = true;
    f.socket.inbound.push({ type: "closed", reason: "shutdown" });
    await f.socket.drain();
    const closed = { disk: f.authority.disk, ...marks() };
    // The disk is still full: the close's write over the files route fails.
    vi.mocked(api.write).mockRejectedValueOnce(new ApiError(507, "no space left on device"));
    const closing = closeTab("pane-test", "writer");
    await turns();
    expect({ reported, closed, asked: confirmState.open }).toEqual({
      reported: { writes: [], tab: "helloY", line: WRITE_ERROR, unsaved: true, mark: true, push: false },
      closed: { disk: "hello", writes: [], tab: "helloY", line: WRITE_ERROR, unsaved: true, mark: true, push: false },
      asked: true,
    });
    resolveConfirm(false);
    await closing;
    expect({ open: readTab("writer") !== undefined, disk: f.authority.disk }).toEqual({ open: true, disk: "hello" });
  });

  test("a write error the server reports with no save asked for, then a flush that lands: the mark ends with no save asked for", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    const reported = marks();
    f.authority.failing = null;
    await f.authority.settle();
    expect({ reported, written: { disk: f.authority.disk, ...marks() } }).toEqual({
      reported: { writes: [], tab: "helloY", line: WRITE_ERROR, unsaved: true, mark: true, push: false },
      written: { disk: "helloY", writes: [], tab: "helloY", line: null, unsaved: false, mark: false, push: false },
    });
  });
});

describe("one teardown for every end of a session, and the one test for a text known written", () => {
  const WRITE_ERROR = "the server could not write it (disk full)";
  const marks = () => ({ writes: [...writes], tab: writer().content, line: writer().saveError ?? null, unsaved: isDirty(writer()),
    mark: writer().unresolvedLiveSave === true, push: writer().unresolvedLivePush === true });
  /// Y typed and taken by the server, which cannot write it: the write error
  /// marks the tab.
  async function writeErrorReported() {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    expect({ line: writer().saveError, mark: writer().unresolvedLiveSave }).toEqual({ line: WRITE_ERROR, mark: true });
    return f;
  }
  /// A question open over equal texts: the editor could not hand its text
  /// over at the first snapshot, so what it holds is not known.
  async function askedOverEqualTexts() {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const authority = new Authority("hello");
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    const unregister = registerPendingEditFlush("writer", () => { throw new Error("editor commit failed"); });
    authority.attach(socket); await socket.drain();
    unregister();
    expect({ choice: session.firstAttachChoicePending(), ...marks() }).toEqual({
      choice: true, writes: [], tab: "hello", line: SENTENCES.choosing, unsaved: true, mark: true, push: false,
    });
    return { authority, session, socket };
  }

  test("a question open over equal texts, then the server's closed frame, another program's write of the file and a save that meets it over the files route, then a release: the release does not end the mark the stop left, so the tab reads unsaved while the conflict's question is open", async () => {
    const { authority, socket } = await askedOverEqualTexts();
    authority.closed = true;
    socket.inbound.push({ type: "closed", reason: "shutdown" });
    await socket.drain();
    const stopped = marks();
    authority.disk = "from disk";
    authority.touch();
    await save();
    const met = { dialog: conflictDialog.open, disk: authority.disk, ...marks() };
    releaseDocSession("writer", { immediate: true });
    expect({ stopped, met, released: { dialog: conflictDialog.open, ...marks() } }).toEqual({
      stopped: { writes: [], tab: "hello", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, push: false },
      met: { dialog: true, disk: "from disk", writes: ["hello"], tab: "hello", line: SENTENCES.stoppedUnwritten, unsaved: true,
        mark: true, push: false },
      released: { dialog: true, writes: ["hello"], tab: "hello", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true,
        push: false },
    });
  });

  test("a read-only tab's typed text held unsent at a save, then undone back to the server's written text, then a release: the end finds that text written and ends the mark", async () => {
    const f = await setup();
    writer().fsWritable = false;
    append(f.view, "X"); await micro();
    await save();
    const held = { line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    undo(f.view); await micro();
    releaseDocSession("writer", { immediate: true });
    expect({ held, ...marks() }).toEqual({
      held: { line: SENTENCES.readOnlyUnsent, unsaved: true, mark: true },
      writes: [], tab: "hello", line: null, unsaved: false, mark: false, push: false,
    });
  });

  const ENDS: [name: string, end: (authority: Authority, socket: Socket) => Promise<void>][] = [
    ["the server's closed frame", async (authority, socket) => {
      authority.closed = true;
      socket.inbound.push({ type: "closed", reason: "shutdown" });
      await socket.drain();
    }],
    ["an attach refused for good", async (_authority, socket) => {
      socket.inbound.push({ type: "error", reason: "attach-failed", message: "not found" });
      await socket.drain();
    }],
    ["a document refused for good as too large", async (_authority, socket) => {
      socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the document is too large" });
      await socket.drain();
    }],
    ["a CRLF document", async (authority, socket) => {
      socket.inbound.push({ ...authority.snapshot(), doc: "hello\r\nworld" });
      await socket.drain();
    }],
    ["the file removed, and the release its missing file makes", async (authority, socket) => {
      authority.removed(socket);
      await socket.drain();
      releaseDocSession("writer", { immediate: true });
    }],
  ];

  test.each(ENDS)("%s with a question open over equal texts: the mark is settled before the question ends, so it stays and says why, and the socket is closed", async (_name, end) => {
    const { authority, socket } = await askedOverEqualTexts();
    await end(authority, socket);
    expect({ owns: docSessionFor("writer")?.ownsSaves() ?? false, dialog: conflictDialog.open, socket: socket.readyState,
      ...marks() }).toEqual({
      owns: false, dialog: false, socket: 3, writes: [], tab: "hello", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true,
      push: false,
    });
  });

  test("a CRLF document while a push is on the wire: the push is left unanswered as a lost socket leaves it, and the files route's save stays held", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ ...f.authority.snapshot(), doc: "hello\r\nworld" });
    await f.socket.drain();
    await saveTab(writer());
    expect({ owns: docSessionFor("writer")?.ownsSaves() ?? false, socket: f.socket.readyState, ...marks() }).toEqual({
      owns: false, socket: 3, writes: [], tab: "helloY", line: SENTENCES.stopped, unsaved: true, mark: true, push: true,
    });
  });

  test.each([
    ["a push refused as too large", true],
    ["a document refused as too large with nothing on the wire", false],
  ] as const)("%s: nothing the server sends on that socket afterwards reaches the editor, and the files route's save lands once", async (_how, onTheWire) => {
    const f = await setup();
    if (onTheWire) {
      append(f.view, "A"); await micro();
      expect(f.socket.pushes()).toHaveLength(1);
      f.socket.outbound.length = 0;
    }
    // The error frame arrives and the server has not closed the socket yet.
    f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the document is too large" });
    await f.socket.drain();
    if (!onTheWire) { append(f.view, "A"); await micro(); }
    await saveTab(writer());
    expect({ socket: f.socket.readyState, editor: text(f.view), server: f.authority.text.toString(), ...marks() }).toEqual({
      socket: 3, editor: "helloA", server: "helloA", writes: ["helloA"], tab: "helloA", line: null, unsaved: false, mark: false,
      push: false,
    });
  });

  test("a push refused as too large after the editor was remounted: nothing is sent again on the dying socket, and the files route's save writes the text", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.socket.outbound.length = 0;
    await remountView(f);
    f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the document is too large" });
    await f.socket.drain();
    const refused = { pushes: f.socket.pushes().length, push: writer().unresolvedLivePush === true };
    // The server closes the socket.
    f.socket.drop();
    await saveTab(writer());
    expect({ refused, ...marks() }).toEqual({
      refused: { pushes: 1, push: false }, writes: ["helloY"], tab: "helloY", line: null, unsaved: false, mark: false, push: false,
    });
  });

  test("a redial that meets another server object while a batch given up for the server's text can still land, over text that server held unwritten: the tab keeps its text and asks", async () => {
    const f = await writeErrorReported();
    // Z goes out and is lost with its socket; the editor is remounted, so the
    // redial's snapshot cannot prove the batch, and the person takes the
    // server's text, which the server has not written.
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(2);
    f.authority.lose(f.socket);
    f.socket.drop();
    await remountView(f);
    await vi.advanceTimersByTimeAsync(500);
    const next = last();
    f.authority.attach(next); await next.drain();
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    expect({ fenced: f.session.isHoldingDiscardedBatch(), ...marks() }).toEqual({
      fenced: true, writes: [], tab: "helloY", line: SENTENCES.discardedWaiting, unsaved: true, mark: true, push: true,
    });
    // The server is rebuilt from the file, which lacks Y.
    const before = sockets.length;
    f.authority = f.authority.replacedBy("hello", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    for (const socket of sockets.slice(before)) { f.authority.attach(socket); await socket.drain(); }
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, editor: text(f.view),
      ...marks() }).toEqual({
      choice: true, reason: "unconfirmed", editor: "helloY", writes: [], tab: "helloY", line: SENTENCES.choosing, unsaved: true,
      mark: true, push: false,
    });
  });

  test("a tab loaded from a server in conflict with the disk, whose save is held before its session's first snapshot: a release leaves the mark", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloY", saved: "helloY", diskConflicted: true })]);
    const authority = new Authority("helloY");
    authority.disk = "from another program";
    authority.conflicted = true;
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    // The server greets the socket and is still reading the file.
    authority.open(socket); await socket.drain();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const held = marks();
    releaseDocSession("writer", { immediate: true });
    expect({ held, released: marks() }).toEqual({
      held: { writes: [], tab: "helloY", line: SENTENCES.disconnected, unsaved: true, mark: true, push: false },
      released: { writes: [], tab: "helloY", line: SENTENCES.stoppedUnwritten, unsaved: true, mark: true, push: false },
    });
  });

  test("a save while a push taken back out is on the wire and the editor is between mounts: the save is not read as flushed, and the mark stays", async () => {
    const f = await setup();
    // A save held at the cap over a push the server never reads marks the tab.
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.socket.outbound.length = 0;
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "cursor", id: 8, w: "another-window", anchor: 0, head: 0, version: 0 });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await saving;
    expect(marks()).toEqual({ writes: [], tab: "helloZ", line: SENTENCES.checking, unsaved: true, mark: true, push: false });
    // Z is taken back out, and the editor goes while Z is still on its way.
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect(marks()).toEqual({ writes: [], tab: "hello", line: SENTENCES.timedOut, unsaved: true, mark: true, push: true });
  });

  test("a write error the server reports with its document said clean: a later save is held with that error, not read as flushed", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    await f.authority.settle();
    f.socket.inbound.push({ type: "flush", dirty: false, error: "disk full" });
    await f.socket.drain();
    const reported = marks();
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    expect({ reported, saved: marks() }).toEqual({
      reported: { writes: [], tab: "helloY", line: WRITE_ERROR, unsaved: true, mark: true, push: false },
      saved: { writes: [], tab: "helloY", line: WRITE_ERROR, unsaved: true, mark: true, push: false },
    });
  });

  test("Overwrite over equal texts, the question asked because the editor could not hand its text over: nothing is sent, and the mark ends with the server's text written", async () => {
    const { session, socket } = await askedOverEqualTexts();
    expect(session.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    expect({ pushes: socket.pushes().length, choice: session.firstAttachChoicePending(), ...marks() }).toEqual({
      pushes: 0, choice: false, writes: [], tab: "hello", line: null, unsaved: false, mark: false, push: false,
    });
  });

  test("Use server text over a server that holds that text unwritten: the mark stays until the server's flush", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloY", saved: "helloY", unresolvedLiveSave: true,
      saveError: SENTENCES.stoppedUnwritten })]);
    const authority = new Authority("helloX");
    authority.disk = "hello";
    authority.dirty = true;
    server = authority;
    const session = acquireDocSession(readTab("writer")!)!;
    const socket = last();
    mount(readTab("writer")!, session);
    await micro();
    authority.attach(socket); await socket.drain();
    expect(session.firstAttachChoicePending()).toBe(true);
    expect(session.chooseFirstAttach("reload")).toBe(true);
    await micro();
    const chosen = marks();
    authority.flush();
    await socket.drain();
    expect({ chosen, written: { disk: authority.disk, ...marks() } }).toEqual({
      chosen: { writes: [], tab: "helloX", line: null, unsaved: true, mark: true, push: false },
      written: { disk: "helloX", writes: [], tab: "helloX", line: null, unsaved: false, mark: false, push: false },
    });
  });

  test("a flush during Hybrid Nav that says the text is written ends the mark, and the commit keeps the tab clean", async () => {
    const f = await writeErrorReported();
    enterPaneMode();
    // A peer's edit, and then the server writes the document.
    append(f.observer, "Z"); await micro();
    f.authority.failing = null;
    await f.authority.settle();
    commitPaneMode();
    expect({ editor: text(f.view), disk: f.authority.disk, saved: writer().saved, ...marks() }).toEqual({
      editor: "helloYZ", disk: "helloYZ", saved: "helloYZ", writes: [], tab: "helloYZ", line: null, unsaved: false, mark: false,
      push: false,
    });
  });

  test("a flush that says the server's text is written while a push taken back out is still on the wire: the mark stays", async () => {
    const f = await writeErrorReported();
    f.authority.failing = null;
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(2);
    // The server has not read Z yet; the person takes it back out.
    f.socket.outbound.length = 0;
    f.view.dispatch({ changes: { from: 6, to: 7 } }); await micro();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    expect({ disk: f.authority.disk, tab: writer().content, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true })
      .toEqual({ disk: "helloY", tab: "helloY", unsaved: true, mark: true });
  });

  test.each([
    ["a write error", WRITE_ERROR, async () => {
      const f = await writeErrorReported();
      return f;
    }],
    ["a disk conflict", SENTENCES.diskConflict, async () => {
      const f = await setup();
      f.authority.disk = "from another program";
      f.authority.conflict(true);
      await f.socket.drain(); await f.observerSocket.drain();
      await confirmed(f, "Y");
      await saveTab(writer());
      // The socket drops; a save asked while the page redials waits.
      f.authority.lose(f.socket);
      f.socket.drop();
      return f;
    }],
  ] as const)("a save that waits when the session is released, over %s on the save line: the line stands and the tab stays marked", async (_why, line, held) => {
    await held();
    expect(writer().saveError).toBe(line);
    const saving = saveTab(writer()).then(() => null, (e: Error) => e.message);
    await micro();
    releaseDocSession("writer", { immediate: true });
    await saving;
    expect({ line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true }).toEqual({
      line, unsaved: true, mark: true,
    });
  });

  const STANDING: [why: string, line: string, held: () => Promise<Fixture>][] = [
    ["a write error", WRITE_ERROR, writeErrorReported],
    ["a disk conflict", SENTENCES.diskConflict, async () => {
      const f = await setup();
      f.authority.disk = "from another program";
      f.authority.conflict(true);
      await f.socket.drain(); await f.observerSocket.drain();
      await confirmed(f, "Y");
      await saveTab(writer());
      return f;
    }],
  ];
  /// Each end, and the line a save then held by the push writes: on a tab
  /// with no session the bare reason, beside a stopped session's mirror its
  /// sentence.
  const PUSH_ENDS: [how: string, end: (f: Fixture) => Promise<void>, savedLine: string][] = [
    ["a release", async () => { releaseDocSession("writer", { immediate: true }); },
      "the previous live push has not been confirmed"],
    ["the server's closed frame", async f => {
      f.socket.inbound.push({ type: "closed", reason: "reset" });
      await f.socket.drain();
    }, SENTENCES.stopped],
  ];

  test("a disk conflict that has ended leaves its sentence nothing to stand on: a release with a push on the wire says the push", async () => {
    const f = await setup();
    f.authority.disk = "from another program";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    await confirmed(f, "Y");
    await saveTab(writer());
    expect(writer().saveError).toBe(SENTENCES.diskConflict);
    // The conflict is resolved on the server; the held save's line is left.
    f.authority.conflict(false);
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.view, "Z"); await micro();
    expect(f.socket.outbound.at(-1)?.type).toBe("push");
    releaseDocSession("writer", { immediate: true });
    expect({ line: writer().saveError ?? null, push: writer().unresolvedLivePush === true, unsaved: isDirty(writer()) }).toEqual({
      line: SENTENCES.stopped, push: true, unsaved: true,
    });
  });

  test.each(STANDING.flatMap(([why, line, held]) => PUSH_ENDS.map(([how, end, savedLine]) =>
    [how, why, line, held, end, savedLine] as const)))("%s that leaves a push on the wire unanswered, over %s on the save line: the line stands and the tab stays marked, and a save then says the push holds it", async (_how, _why, line, held, end, savedLine) => {
    const f = await held();
    expect(writer().saveError).toBe(line);
    append(f.view, "Z"); await micro();
    expect(f.socket.outbound.at(-1)?.type).toBe("push");
    await end(f);
    const ended = { owns: docSessionFor("writer")?.ownsSaves() ?? false, line: writer().saveError ?? null,
      push: writer().unresolvedLivePush === true, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    // A save then is held by the push, and its line says so.
    await save();
    expect({ ended, saved: { writes: [...writes], ...kept() } }).toEqual({
      ended: { owns: false, line, push: true, unsaved: true, mark: true },
      saved: { writes: [], line: savedLine, unsaved: true, pushUnanswered: true, held: true },
    });
  });
});

describe("a push on the wire when its session is released", () => {
  const marks = () => ({ writes: [...writes], tab: writer().content, line: writer().saveError ?? null, unsaved: isDirty(writer()),
    mark: writer().unresolvedLiveSave === true, push: writer().unresolvedLivePush === true });
  /// The tab is taken live again, as a switch back to a live mode or a
  /// remount does: a new session and editor, and the server's answer.
  async function takenAgain(f: Fixture) {
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    const session = acquireDocSession(writer())!;
    const socket = last();
    f.view = mount(writer(), session);
    await micro();
    f.authority.attach(socket); await socket.drain();
    f.session = session;
    f.socket = socket;
  }

  const ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["a switch to a mode with no live session", async () => { releaseDocSession("writer", { immediate: true }); }],
    ["a rename", async () => { rekeyTabsForRename("notes/a.md", "notes/b.md"); }],
    ["a file found missing", async f => {
      f.authority.removed(f.socket);
      await f.socket.drain();
      // The missing file makes the tab's editor release its session.
      releaseDocSession("writer", { immediate: true });
    }],
  ];

  test.each(ENDS)("%s with a push on the wire: the push stays unanswered and its socket closes, so the tab reads unsaved, a save is held with the sentence that says so and writes nothing, and the push's late answer reaches nobody", async (_how, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    const pushSocket = f.socket;
    await end(f);
    const ended = { owns: docSessionFor("writer")?.ownsSaves() ?? false, socket: pushSocket.readyState, ...marks() };
    // The server takes the push; its answer comes on the closed socket.
    f.authority.process(pushSocket);
    await pushSocket.drain();
    await saveTab(writer());
    expect({ ended, saved: { held: isDocSavePaused(writer()), ...marks() } }).toEqual({
      ended: { owns: false, socket: 3, writes: [], tab: "helloY", line: SENTENCES.stopped, unsaved: true, mark: true, push: true },
      saved: { held: true, writes: [], tab: "helloY", line: SENTENCES.stopped, unsaved: true, mark: true, push: true },
    });
  });

  test.each([
    ["holds the sent text: the push landed, and the tab takes it with nothing sent or asked", "landed"],
    ["is another server object with the push's base text: the push cannot land there, and the edit is sent once", "rebuilt"],
    ["is the same object at the push's own version with its base text: the push may still land, so the tab keeps its text and asks", "pending"],
    ["holds any other text: the tab keeps its text and asks", "other"],
  ] as const)("taken live again after a release with a push on the wire, where the server %s", async (_how, kind) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const pushSocket = f.socket;
    // The server's side of the push, before the release.
    if (kind === "landed") f.authority.process(pushSocket);
    if (kind === "rebuilt" || kind === "other") f.authority.lose(pushSocket);
    releaseDocSession("writer", { immediate: true });
    if (kind === "rebuilt") {
      f.authority = f.authority.replacedBy("hello", 0);
      server = f.authority;
    }
    if (kind === "other") {
      append(f.observer, "!"); await micro();
      await f.authority.settle();
    }
    await takenAgain(f);
    const pushes = f.socket.pushes().length;
    if (pushes > 0) await f.authority.settle();
    expect({ editor: text(f.view), choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, pushes,
      server: f.authority.text.toString(), push: writer().unresolvedLivePush === true, writes: [...writes] }).toEqual({
      landed: { editor: "helloY", choice: false, reason: null, pushes: 0, server: "helloY", push: false, writes: [] },
      rebuilt: { editor: "helloY", choice: false, reason: null, pushes: 1, server: "helloY", push: false, writes: [] },
      pending: { editor: "helloY", choice: true, reason: "unconfirmed", pushes: 0, server: "hello", push: true, writes: [] },
      other: { editor: "helloY", choice: true, reason: "unconfirmed", pushes: 0, server: "hello!", push: false, writes: [] },
    }[kind]);
  });

  /// The ends after which a session takes the tab again here.
  const RETAKEN = ENDS.slice(0, 2);
  /// A rename takes the tab from the path its session held, where the server
  /// writes what it took: over text not known written the tab is marked, with
  /// the sentence its text calls for. A release at the same path leaves that
  /// write to the server and marks nothing.
  const leftBehind = (how: string, line: string) => how === "a rename" ? { line, mark: true } : { line: null, mark: false };

  test.each(RETAKEN)("another writer's edit heard before %s: the push can no longer land, so it is not left unanswered, and the tab taken live again asks nothing and sends its edit once", async (how, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    // The observer's edit reaches the server first, and the writer hears it:
    // the server will answer the writer's push stale.
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    const typed = text(f.view);
    expect({ typed, server: f.authority.text.toString() }).toEqual({ typed: "hello!Y", server: "hello!" });
    const pushSocket = f.socket;
    await end(f);
    const ended = { socket: pushSocket.readyState, ...marks() };
    // The server reads the push now and answers it stale, to nobody.
    f.authority.process(pushSocket);
    await takenAgain(f);
    const judged = { choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    await f.authority.settle();
    expect({ ended, judged, saved: { editor: text(f.view), server: f.authority.text.toString(), disk: f.authority.disk,
      accepted: f.authority.accepted.length, ...marks() } }).toEqual({
      ended: { socket: 3, writes: [], tab: typed, unsaved: true, push: false, ...leftBehind(how, SENTENCES.stoppedUnsent) },
      judged: { choice: false, pushes: 1 },
      saved: { editor: typed, server: typed, disk: typed, accepted: 2, writes: [], tab: typed, line: null, unsaved: false,
        mark: false, push: false },
    });
  });

  test.each(RETAKEN)("the push's own echo heard and its push-ok not before %s: the push landed, so it is not left unanswered, and the tab taken live again takes the server's text with nothing sent or asked", async (how, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    // The echo arrives; the push-ok behind it has not when the session ends.
    f.socket.deliver(); await micro();
    expect(f.socket.inbound.map(frame => frame.type)).toEqual(["push-ok"]);
    const pushSocket = f.socket;
    await end(f);
    const ended = { socket: pushSocket.readyState, ...marks() };
    await takenAgain(f);
    const judged = { choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, editor: text(f.view) };
    await f.authority.settle();
    expect({ ended, judged, saved: { server: f.authority.text.toString(), disk: f.authority.disk,
      accepted: f.authority.accepted.length, ...marks() } }).toEqual({
      ended: { socket: 3, writes: [], tab: "helloY", unsaved: how === "a rename", push: false,
        ...leftBehind(how, SENTENCES.stoppedUnwritten) },
      judged: { choice: false, pushes: 0, editor: "helloY" },
      saved: { server: "helloY", disk: "helloY", accepted: 1, writes: [], tab: "helloY", line: null, unsaved: false,
        mark: false, push: false },
    });
  });

  test("the push's own echo heard, the editor remounted and text typed in it, then a release: the batch is forgotten with nothing sent on the ending session's socket, and the files route's save writes the text once", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    f.socket.deliver(); await micro();
    await remountView(f);
    append(f.view, "Z"); await micro();
    const pushSocket = f.socket;
    releaseDocSession("writer", { immediate: true });
    const ended = { pushes: pushSocket.pushes().length, ...marks() };
    await save();
    expect({ ended, saved: { server: f.authority.text.toString(), ...marks() } }).toEqual({
      ended: { pushes: 1, writes: [], tab: "helloYZ", line: null, unsaved: true, mark: false, push: false },
      saved: { server: "helloYZ", writes: ["helloYZ"], tab: "helloYZ", line: null, unsaved: false, mark: false, push: false },
    });
  });

  /// The observer's "!" taken by the server ahead of the writer's push and
  /// heard by the writer, so the server answers that push stale.
  async function anotherWritersEditHeard(f: Fixture) {
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
  }
  /// Y on the wire, the writer's editor remounted (a switch between source
  /// and wysiwyg, a move to another pane), then another writer's "!" heard:
  /// the remounted editor waits for Y's answer with text that descends from
  /// Y's base, and the tab, whose text no editor carries, goes on naming it.
  async function remountedThenOvertaken(f: Fixture) {
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    await remountView(f);
    await anotherWritersEditHeard(f);
    expect({ editor: text(f.view), saved: writer().saved, server: f.authority.text.toString() })
      .toEqual({ editor: "helloY", saved: "hello", server: "hello!" });
  }

  test("the editor remounted and another writer's edit heard, then the push's stale answer on the live session: the session keeps the remounted editor's text and asks which text to keep, sending nothing, and a release with the question open leaves its save to meet the other writer's edit (the control for the ends below)", async () => {
    const f = await setup();
    await remountedThenOvertaken(f);
    f.authority.process(f.socket);
    await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, editor: text(f.view),
      saved: writer().saved ?? null, version: writer().authorityVersion ?? null, pushes: f.socket.pushes().length };
    releaseDocSession("writer", { immediate: true });
    const released = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true,
      push: writer().unresolvedLivePush === true };
    await save();
    f.authority.flush();
    expect({ asked, released, saved: met(f) }).toEqual({
      asked: { choice: true, reason: "combine", editor: "helloY", saved: "hello", version: 0, pushes: 1 },
      released: { line: SENTENCES.stoppedUnsent, mark: true, push: false },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });

  test.each(RETAKEN)("the editor remounted and another writer's edit heard before %s: the end names the push's base as the text the tab's descends from, changes and sends nothing, and the files route's save meets the other writer's edit as a conflict, both texts kept", async (how, end) => {
    const f = await setup();
    await remountedThenOvertaken(f);
    const pushSocket = f.socket;
    await end(f);
    const ended = { editor: text(f.view), saved: writer().saved ?? null, version: writer().authorityVersion ?? null,
      pushes: pushSocket.pushes().length, ...marks() };
    // The server reads the push now and answers it stale, to nobody.
    f.authority.process(pushSocket);
    await save();
    f.authority.flush();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { editor: "helloY", saved: "hello", version: 0, pushes: 1, writes: [], tab: "helloY", unsaved: true,
        push: false, ...leftBehind(how, SENTENCES.stoppedUnsent) },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });

  test.each(RETAKEN)("the editor remounted and another writer's edit heard before %s, then the tab taken live again: the session finds the server past the base the tab names and asks which text to keep, sending nothing, and Overwrite sends the tab's text once", async (_how, end) => {
    const f = await setup();
    await remountedThenOvertaken(f);
    const pushSocket = f.socket;
    await end(f);
    f.authority.process(pushSocket);
    await takenAgain(f);
    const judged = { choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length };
    await overwriteOverObserver(f);
    await f.authority.settle();
    expect({ judged, pushes: f.socket.pushes().length, server: f.authority.text.toString(), disk: f.authority.disk,
      writes: [...writes] }).toEqual({
      judged: { choice: true, editor: "helloY", pushes: 0 }, pushes: 1, server: "helloY", disk: "helloY", writes: [],
    });
  });

  test("Y on the wire, the editor unmounted with none in its place, another writer's edit heard, then a release: the end names the push's base as the text the tab's descends from, and the files route's save meets the other writer's edit as a conflict", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    await anotherWritersEditHeard(f);
    expect({ tab: writer().content, saved: writer().saved }).toEqual({ tab: "helloY", saved: "hello" });
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null, ...marks() };
    await save();
    f.authority.flush();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0, writes: [], tab: "helloY", line: null, unsaved: true, mark: false, push: false },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });

  test("another writer's edit heard, then the editor remounted after a reconfiguration took its collab away, so its base is not proved, then a release: the end names the push's own base, and the files route's save meets the other writer's edit as a conflict; nothing is left unanswered", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await anotherWritersEditHeard(f);
    expect(text(f.view)).toBe("hello!Y");
    // The session's extension goes before its plugin is destroyed, so the
    // unmount cannot read which version the editor was synced to.
    f.view.dispatch({ effects: StateEffect.reconfigure.of([history()]) });
    await remountView(f);
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null, ...kept() };
    await save();
    f.authority.flush();
    expect({ ended, editor: text(f.view), saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0, line: null, unsaved: true, pushUnanswered: false, held: false },
      editor: "hello!Y",
      saved: { dialog: true, tab: "hello!Y", unsaved: true, server: "hello!", disk: "hello!", writes: ["hello!Y"] },
    });
  });

  test("the base not proved, then a release and the tab taken live again: the session asks with no fence over the push, and Overwrite sends the tab's text once", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await anotherWritersEditHeard(f);
    f.view.dispatch({ effects: StateEffect.reconfigure.of([history()]) });
    await remountView(f);
    const pushSocket = f.socket;
    releaseDocSession("writer", { immediate: true });
    f.authority.process(pushSocket);
    await takenAgain(f);
    const judged = { choice: f.session.firstAttachChoicePending(), fenced: f.session.isHoldingDiscardedBatch(),
      push: writer().unresolvedLivePush === true };
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    await f.authority.settle();
    expect({ judged, pushes: f.socket.pushes().length, editor: text(f.view), server: f.authority.text.toString() }).toEqual({
      judged: { choice: true, fenced: false, push: false }, pushes: 1, editor: "hello!Y", server: "hello!Y",
    });
  });

  test("the editor remounted, the socket lost and a redial whose snapshot opens a question over the push, another writer's edit heard, then a release: the end names the push's base, and the files route's save meets the other writer's edit as a conflict; nothing is left unanswered", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null })
      .toEqual({ choice: true, reason: "unconfirmed" });
    await anotherWritersEditHeard(f);
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null, ...kept() };
    await save();
    f.authority.flush();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0, line: SENTENCES.stoppedUnsent, unsaved: true, pushUnanswered: false, held: false },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });

  /// Y on the wire, the editor remounted, the page's socket closed with the
  /// server still holding the push, a redial whose snapshot opens a question
  /// over it, then the push landing late: its echo reaches the new socket and
  /// its answer the closed one.
  async function echoedUnderAQuestion(f: Fixture) {
    append(f.view, "Y"); await micro();
    await remountView(f);
    // The page closes the socket; the server still holds the push it sent.
    const old = f.socket;
    old.drop();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect(f.session.firstAttachChoicePending()).toBe(true);
    f.authority.process(old);
    await f.socket.drain();
  }

  test("the editor remounted, a redial's snapshot opening a question over the push, then the push landing late and its echo heard, Z typed, and a release: the tab names the text the push made on the server and its line says Z was never sent, so the files route's save writes the tab's text once where the server has written nothing since the tab last heard it write", async () => {
    const f = await setup();
    await echoedUnderAQuestion(f);
    append(f.view, "Z"); await micro();
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null, push: writer().unresolvedLivePush === true,
      line: writer().saveError ?? null };
    await save();
    f.authority.flush();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloY", version: 1, push: false, line: SENTENCES.stoppedUnpushed },
      saved: { dialog: false, tab: "helloYZ", unsaved: false, server: "helloYZ", disk: "helloYZ", writes: ["helloYZ"] },
    });
  });

  test("the same, with the server writing the document between the release and the save, as it does when the last attachment leaves: the files route's save names a file time the server has moved past and the text it wrote as its base, which the session takes, with nothing lost", async () => {
    const f = await setup();
    await echoedUnderAQuestion(f);
    append(f.view, "Z"); await micro();
    releaseDocSession("writer", { immediate: true });
    f.authority.flush();
    await save();
    expect(met(f)).toEqual({ dialog: false, tab: "helloYZ", unsaved: false, server: "helloYZ", disk: "helloYZ", writes: ["helloYZ"] });
  });

  test("the editor remounted, a redial's snapshot opening a question over the push, then the push landing late, its echo heard and written, Z typed, and the socket lost and dialed again before a release: the redial names the text the push made, so the files route's save writes the tab's text once", async () => {
    const f = await setup();
    await echoedUnderAQuestion(f);
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.view, "Z"); await micro();
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const dialed = { choice: f.session.firstAttachChoicePending(), saved: writer().saved ?? null,
      version: writer().authorityVersion ?? null, mtime: writer().savedMtimeNs ?? null };
    releaseDocSession("writer", { immediate: true });
    await save();
    expect({ dialed, saved: met(f) }).toEqual({
      dialed: { choice: true, saved: "helloY", version: 1, mtime: "2000000000" },
      saved: { dialog: false, tab: "helloYZ", unsaved: false, server: "helloYZ", disk: "helloYZ", writes: ["helloYZ"] },
    });
  });

  /// Nothing typed after the tab took a text, or Z typed then with no socket to
  /// send it on: the line a release leaves says what the tab holds past the
  /// text it names, and never that the server did not take edits the tab gave
  /// up or had taken.
  const AFTER = [
    ["nothing typed after", "the server has not confirmed writing the document", "", SENTENCES.stoppedUnwritten],
    ["Z typed after with the socket lost", "the server has not confirmed Z", "Z", SENTENCES.stoppedUnpushed],
  ] as const;

  test.each(AFTER)("the editor remounted and another writer's edit heard, the push's stale answer, then Use server text, %s, and a release over the server's unwritten text: the line says %s, not that it did not take edits the tab gave up", async (_how, _says, typed, line) => {
    const f = await setup();
    await remountedThenOvertaken(f);
    f.authority.process(f.socket);
    await f.socket.drain();
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    if (typed) {
      f.authority.lose(f.socket); f.socket.drop();
      append(f.view, typed); await micro();
    }
    releaseDocSession("writer", { immediate: true });
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: `hello!${typed}`, line, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test.each(AFTER)("the editor remounted and another writer's edit heard, the push's stale answer, then the disk's text taken through the resolve route, %s, and a save held before the next snapshot: a release says %s", async (_how, _says, typed, line) => {
    const f = await setup();
    await remountedThenOvertaken(f);
    f.authority.process(f.socket);
    await f.socket.drain();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    // The editor's value sync replaces its text with the tab's.
    f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content } });
    await micro();
    if (typed) { append(f.view, typed); await micro(); }
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: `hello!${typed}`, line, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test.each(AFTER)("the push's stale answer over another writer's edit, which that writer then makes the tab's, Overwrite over equal texts, the server's write, then another writer's edit heard, the socket lost, %s, and a save held: a release says %s", async (_how, _says, typed, line) => {
    const f = await setup();
    append(f.view, "!"); await micro();
    await remountView(f);
    await askedThenMadeEqual(f);
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view) }).toEqual({ choice: true, editor: "hello!" });
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    const written = { pushes: f.socket.pushes().length, mark: writer().unresolvedLiveSave === true };
    append(f.observer, "#"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    if (typed) { append(f.view, typed); await micro(); }
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ written, ended: { tab: writer().content, ...kept() } }).toEqual({
      written: { pushes: 1, mark: false },
      ended: { tab: `hello!#${typed}`, line, unsaved: true, pushUnanswered: false, held: false },
    });
  });

  test("the editor remounted and another writer's edit heard, the server's write, then a file found missing: the end names no base on the missing tab, which keeps no version or file time", async () => {
    const f = await setup();
    await remountedThenOvertaken(f);
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    f.authority.removed(f.socket);
    await f.socket.drain();
    const removed = { version: writer().authorityVersion ?? null, mtime: writer().savedMtimeNs ?? null };
    releaseDocSession("writer", { immediate: true });
    expect({ removed, ended: { missing: writer().fileMissing != null, version: writer().authorityVersion ?? null,
      mtime: writer().savedMtimeNs ?? null } }).toEqual({
      removed: { version: null, mtime: null }, ended: { missing: true, version: null, mtime: null },
    });
  });

  /// Y on the wire and its socket lost, so the tab carries the push's mark,
  /// and another writer's "!" heard, so the server answers Y stale.
  const LOST: [name: string, lost: (f: Fixture) => Promise<void>][] = [
    ["another writer's edit heard and the socket lost, then a release before the redial", async f => {
      await anotherWritersEditHeard(f);
      f.authority.lose(f.socket); f.socket.drop();
    }],
    ["the socket lost, the push sent again after the redial's snapshot, then another writer's edit heard and a release", async f => {
      f.authority.lose(f.socket); f.socket.drop();
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
      expect(f.socket.pushes()).toHaveLength(1);
      await anotherWritersEditHeard(f);
    }],
  ];

  test.each(LOST)("%s: the end forgets the batch the shadow answered with the push mark the lost socket left, so the files route's save writes both edits once", async (_how, lost) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await lost(f);
    expect({ editor: text(f.view), push: writer().unresolvedLivePush === true }).toEqual({ editor: "hello!Y", push: true });
    releaseDocSession("writer", { immediate: true });
    const ended = { push: writer().unresolvedLivePush === true, held: isDocSavePaused(writer()) };
    await save();
    expect({ ended, writes: [...writes], server: f.authority.text.toString(),
      saved: { unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true, line: writer().saveError ?? null } })
      .toEqual({ ended: { push: false, held: false }, writes: ["hello!Y"], server: "hello!Y",
        saved: { unsaved: false, mark: false, line: null } });
  });

  test.each(LOST)("%s: the end's line says the server did not take the edits, not that it has yet to confirm writing them", async (_how, lost) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await lost(f);
    releaseDocSession("writer", { immediate: true });
    expect({ line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true })
      .toEqual({ line: SENTENCES.stoppedUnsent, unsaved: true, mark: true });
  });

  test("the push's own echo heard and its socket lost before the push-ok, then a release: the server holds the edit, so the end's line says the server has not confirmed writing it", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    f.socket.deliver(); await micro();
    f.authority.lose(f.socket); f.socket.drop();
    expect(writer().unresolvedLivePush).toBe(true);
    releaseDocSession("writer", { immediate: true });
    const ended = { line: writer().saveError ?? null, push: writer().unresolvedLivePush === true, mark: writer().unresolvedLiveSave === true };
    await save();
    expect({ ended, writes: [...writes], disk: f.authority.disk, unsaved: isDirty(writer()) }).toEqual({
      ended: { line: SENTENCES.stoppedUnwritten, push: false, mark: true }, writes: ["helloY"], disk: "helloY", unsaved: false,
    });
  });

  test.each([
    ["Z typed after it", (view: EditorView) => append(view, "Z"), "helloYZ"],
    ["its edit taken back out", (view: EditorView) => view.dispatch({ changes: { from: 5, to: 6 } }), "hello"],
  ] as const)("the push landed and %s before the release: the tab taken live again sends that change once and asks nothing", async (_how, change, expected) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    // The server takes the push; its answer has not arrived.
    f.authority.process(f.socket);
    change(f.view); await micro();
    releaseDocSession("writer", { immediate: true });
    expect({ push: writer().unresolvedLivePush === true, tab: writer().content }).toEqual({ push: true, tab: expected });
    await takenAgain(f);
    const judged = { choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    await f.authority.settle();
    expect({ judged, saved: { editor: text(f.view), server: f.authority.text.toString(), disk: f.authority.disk,
      accepted: f.authority.accepted.length, ...marks() } }).toEqual({
      judged: { choice: false, pushes: 1 },
      saved: { editor: expected, server: expected, disk: expected, accepted: 2, writes: [], tab: expected, line: null,
        unsaved: false, mark: false, push: false },
    });
  });

  test("a push sent during Hybrid Nav whose answer is lost at a release after the commit: the tab keeps that push's sent text, so a server that holds it is taken with nothing asked", async () => {
    const f = await setup();
    enterPaneMode();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    // The server takes the push; its answer has not arrived.
    f.authority.process(f.socket);
    commitPaneMode();
    releaseDocSession("writer", { immediate: true });
    const released = { push: writer().unresolvedLivePush === true, sent: writer().lastLivePushText ?? null };
    await takenAgain(f);
    expect({ released, choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, editor: text(f.view),
      push: writer().unresolvedLivePush === true }).toEqual({
      released: { push: true, sent: "helloY" }, choice: false, pushes: 0, editor: "helloY", push: false,
    });
  });

  test.each([
    ["nothing typed after it", "the server has not confirmed writing the edits", "", SENTENCES.stoppedUnwritten],
    ["Z typed after it", "the server has not confirmed Z", "Z", SENTENCES.stoppedUnpushed],
  ] as const)("a push answered stale and sent again, which the server takes, then the socket lost, %s, and a save held: a release says %s, not that the server did not take the edits", async (_how, _says, typed, line) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await anotherWritersEditHeard(f);
    f.authority.process(f.socket);
    await f.socket.drain();
    expect(f.socket.pushes()).toHaveLength(2);
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    expect({ server: f.authority.text.toString(), push: writer().unresolvedLivePush === true }).toEqual({ server: "hello!Y", push: false });
    f.authority.lose(f.socket); f.socket.drop();
    if (typed) { append(f.view, typed); await micro(); }
    await save();
    expect(writer().unresolvedLiveSave).toBe(true);
    releaseDocSession("writer", { immediate: true });
    expect({ line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true }).toEqual({ line, mark: true });
  });

  test("another writer's edit heard and the socket lost, then the redial dialed before a release: the redial forgot the batch the shadow answered stale, so the end's line says the server did not take the edits", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await anotherWritersEditHeard(f);
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    releaseDocSession("writer", { immediate: true });
    expect({ line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
      push: writer().unresolvedLivePush === true }).toEqual({ line: SENTENCES.stoppedUnsent, unsaved: true, mark: true, push: false });
  });

  test.each([
    ["refused for good as too large", async (f: Fixture) => {
      f.socket.outbound.length = 0;
      f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the document is too large" });
      await f.socket.drain();
    }],
    ["answered stale by another writer's edit heard before the server's closed frame", async (f: Fixture) => {
      await anotherWritersEditHeard(f);
      f.authority.closed = true;
      f.socket.inbound.push({ type: "closed", reason: "shutdown" });
      await f.socket.drain();
    }],
  ] as const)("the socket lost and the push sent again after the redial's snapshot, then %s: the stopped session's line says the server did not take the edits, and still says so when a Hybrid Nav commit mirrors that session again", async (_how, stop) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect(f.socket.pushes()).toHaveLength(1);
    await stop(f);
    const stopped = { owns: f.session.ownsSaves(), registered: docSessionFor("writer") === f.session,
      line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true, push: writer().unresolvedLivePush === true };
    enterPaneMode();
    commitPaneMode();
    expect({ stopped, mirrored: writer().saveError ?? null }).toEqual({
      stopped: { owns: false, registered: true, line: SENTENCES.stoppedUnsent, mark: true, push: false },
      mirrored: SENTENCES.stoppedUnsent,
    });
  });

  test("a release with a push on the wire, then a session that asks over it at the push's own version and is released with the question open, then the push landing: the next session finds the push's sent text on the server and takes it with nothing asked or sent", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const first = f.socket;
    releaseDocSession("writer", { immediate: true });
    await takenAgain(f);
    const asked = { choice: f.session.firstAttachChoicePending(), push: writer().unresolvedLivePush === true,
      sent: writer().lastLivePushText ?? null };
    releaseDocSession("writer", { immediate: true });
    // The push the first session sent reaches the server only now.
    f.authority.process(first);
    await takenAgain(f);
    expect({ asked, choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      push: writer().unresolvedLivePush === true, server: f.authority.text.toString() }).toEqual({
      asked: { choice: true, push: true, sent: "helloY" }, choice: false, editor: "helloY", pushes: 0, push: false, server: "helloY",
    });
  });
});

describe("an editor whose text collab did not carry while its push waited, met by another writer's edit", () => {
  type Edit = (view: EditorView) => void;
  const at = (from: number, to: number, insert = ""): Edit => view => view.dispatch({ changes: { from, to, insert } });
  /// The other writer's edit, taken by the server ahead of the writer's push
  /// and heard by the writer: the server answers that push stale.
  async function heard(f: Fixture, edit: Edit) {
    edit(f.observer); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
  }
  /// Edits a diff of the two texts cannot place: the text, the tab's edit and
  /// the other writer's, and the text each makes alone.
  const PROBES: [name: string, initial: string, mine: Edit, theirs: Edit, typed: string, other: string][] = [
    ["a typed into aaa before its middle a, which the other writer replaces with B", "aaa", at(1, 1, "a"), at(1, 2, "B"),
      "aaaa", "aBa"],
    ["two deletes that overlap", "hello world", at(3, 7), at(4, 8), "helorld", "hellrld"],
    ["a line deleted while the other writer fixes a typo in it", "First\nSecnod line\nThird", at(6, 18),
      at(6, 12, "Second"), "First\nThird", "First\nSecond line\nThird"],
    ["four letters typed where the other writer types four", "hello", at(2, 2, "YYYY"), at(2, 2, "ZZZZ"), "heYYYYllo",
      "heZZZZllo"],
    ["four letters typed, and the two letters after them deleted by the other writer", "hello", at(1, 1, "YYYY"), at(3, 5),
      "hYYYYello", "hel"],
    ["one letter replaced beside one the other writer replaces", "hello", at(1, 2, "E"), at(2, 3, "L"), "hEllo", "heLlo"],
  ];
  /// The ends after which the files route's save is the tab's.
  const ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["a switch to a mode with no live session", async () => { releaseDocSession("writer", { immediate: true }); }],
    ["a rename", async () => { rekeyTabsForRename("notes/a.md", "notes/b.md"); }],
    ["the server's closed frame", async f => {
      // The server writes what it holds before it closes its sessions, and
      // the files route then writes the file itself, judged by its token.
      f.authority.flush();
      await f.socket.drain(); await f.observerSocket.drain();
      f.authority.closed = true;
      f.socket.inbound.push({ type: "closed", reason: "shutdown" });
      await f.socket.drain();
    }],
  ];
  /// The writer's edit on the wire, its editor remounted (a switch between
  /// source and wysiwyg, a move to another pane), and the other writer's
  /// edit heard: the remounted editor waits for the push's answer with text
  /// that descends from the push's base.
  async function remountedThenMet(initial: string, mine: Edit, theirs: Edit, typed: string, other: string) {
    const f = await setup(initial);
    mine(f.view); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    await remountView(f);
    await heard(f, theirs);
    expect({ editor: text(f.view), server: f.authority.text.toString() }).toEqual({ editor: typed, server: other });
    return f;
  }

  test.each(PROBES.flatMap(([probe, ...rest]) => ENDS.map(([how, end]) => [probe, how, ...rest, end] as const)))("%s, then %s: the tab names the push's base as the text its own descends from, nothing changes the editor or is sent, and the files route's save meets the other writer's edit as a conflict, both texts kept and nothing written", async (_probe, _how, initial, mine, theirs, typed, other, end) => {
    const f = await remountedThenMet(initial, mine, theirs, typed, other);
    const pushSocket = f.socket;
    await end(f);
    const ended = { editor: text(f.view), tab: writer().content, saved: writer().saved ?? null,
      version: writer().authorityVersion ?? null, pushes: pushSocket.pushes().length };
    // The server reads the push now and answers it stale, to nobody.
    if (!f.authority.closed) f.authority.process(pushSocket);
    await save();
    f.authority.flush();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { editor: typed, tab: typed, saved: initial, version: 0, pushes: 1 },
      saved: { dialog: true, tab: typed, unsaved: true, server: other, disk: other, writes: [typed] },
    });
  });

  test.each(PROBES)("%s, then the push's stale answer on the live session: the session keeps the remounted editor's text and asks which text to keep, with the push's base named and nothing sent", async (_probe, initial, mine, theirs, typed, other) => {
    const f = await remountedThenMet(initial, mine, theirs, typed, other);
    f.authority.process(f.socket);
    await f.socket.drain();
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      line: writer().saveError ?? null, editor: text(f.view), tab: writer().content, saved: writer().saved ?? null,
      version: writer().authorityVersion ?? null, pushes: f.socket.pushes().length, server: f.authority.text.toString(),
      writes: [...writes] }).toEqual({
      choice: true, reason: "combine", line: SENTENCES.choosing, editor: typed, tab: typed, saved: initial, version: 0,
      pushes: 1, server: other, writes: [],
    });
  });

  test.each(ENDS)("text typed into the remounted editor before %s stays the person's own to undo: the end changes nothing in the editor", async (_how, end) => {
    const f = await setup("hello world");
    append(f.view, "!"); await micro();
    await remountView(f);
    f.view.dispatch({ changes: { from: 5, insert: "Z" } }); await micro();
    await heard(f, at(0, 1, "H"));
    await end(f);
    const ended = text(f.view);
    const undone = undo(f.view);
    expect({ ended, undone, after: text(f.view) }).toEqual({ ended: "helloZ world!", undone: true, after: "hello world!" });
  });

  test("Y on the wire, the editor unmounted with none in its place, another writer's edit heard, then the push's stale answer: the session names the push's base and asks, and an editor mounted then sends nothing", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    await heard(f, at(5, 5, "!"));
    f.authority.process(f.socket);
    await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), saved: writer().saved ?? null,
      version: writer().authorityVersion ?? null };
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ asked, editor: text(f.view), pushes: f.socket.pushes().length, server: f.authority.text.toString() }).toEqual({
      asked: { choice: true, saved: "hello", version: 0 }, editor: "helloY", pushes: 1, server: "hello!",
    });
  });

  test("text typed into the remounted editor, then the push's stale answer on the live session: the question leaves it the person's own to undo", async () => {
    const f = await setup("hello world");
    append(f.view, "!"); await micro();
    await remountView(f);
    f.view.dispatch({ changes: { from: 5, insert: "Z" } }); await micro();
    await heard(f, at(0, 1, "H"));
    f.authority.process(f.socket);
    await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), editor: text(f.view) };
    const undone = undo(f.view);
    expect({ asked, undone, after: text(f.view) }).toEqual({
      asked: { choice: true, editor: "helloZ world!" }, undone: true, after: "hello world!",
    });
  });

  /// Y on the wire and another writer's "!" heard, with the editor's text
  /// not carried by collab, before the socket is lost and dialed again.
  const REDIALED: [name: string, before: (f: Fixture) => Promise<void>, typed: string][] = [
    ["the editor unmounted with none in its place", async f => {
      f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
      await heard(f, at(5, 5, "!"));
    }, "helloY"],
    ["the editor remounted after a reconfiguration took its collab away, so its base is not proved", async f => {
      await heard(f, at(5, 5, "!"));
      f.view.dispatch({ effects: StateEffect.reconfigure.of([history()]) });
      await remountView(f);
    }, "hello!Y"],
    ["the editor remounted and a redial's snapshot opening a question over the push", async f => {
      await remountView(f);
      f.authority.lose(f.socket); f.socket.drop();
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
      expect(f.session.firstAttachChoicePending()).toBe(true);
      await heard(f, at(5, 5, "!"));
    }, "helloY"],
  ];
  const REDIAL_ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["a release", async () => { releaseDocSession("writer", { immediate: true }); }],
    ["the redial answered and the server's closed frame", async f => {
      await redial(f);
      f.authority.flush();
      await f.socket.drain(); await f.observerSocket.drain();
      f.authority.closed = true;
      f.socket.inbound.push({ type: "closed", reason: "shutdown" });
      await f.socket.drain();
    }],
  ];

  test.each(REDIALED.flatMap(([name, before, typed]) => REDIAL_ENDS.map(([how, end]) => [name, how, before, typed, end] as const)))("%s, then the socket lost and dialed again before %s: the redial forgets the batch the shadow answered with the push's base named and the question asked, and the files route's save meets the other writer's edit as a conflict", async (_name, _how, before, typed, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await before(f);
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    const dialed = { choice: f.session.firstAttachChoicePending(), push: writer().unresolvedLivePush === true,
      saved: writer().saved ?? null, version: writer().authorityVersion ?? null };
    await end(f);
    await save();
    f.authority.flush();
    expect({ dialed, saved: met(f) }).toEqual({
      dialed: { choice: true, push: false, saved: "hello", version: 0 },
      saved: { dialog: true, tab: typed, unsaved: true, server: "hello!", disk: "hello!", writes: [typed] },
    });
  });

  test.each([ENDS[0], ENDS[2]])("a question open over the push from a redial's snapshot, then another writer's edit and its undoing heard, then %s: the tab names the push's base, which the server's text is again, so its save is taken, by the server's object or by the files route writing the file itself, with nothing lost", async (_how, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect(f.session.firstAttachChoicePending()).toBe(true);
    await heard(f, at(5, 5, "!"));
    await heard(f, at(5, 6));
    expect({ server: f.authority.text.toString(), version: f.authority.version }).toEqual({ server: "hello", version: 2 });
    await end(f);
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null };
    await save();
    // After the closed frame no session holds the path, and the files route
    // writes the file itself.
    const closed = f.authority.closed;
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0 },
      saved: { dialog: false, tab: "helloY", unsaved: false, server: closed ? "hello" : "helloY", disk: "helloY", writes: ["helloY"] },
    });
  });

  test.each(ENDS)("an editor remounted that has not yet filled with the tab's text, another writer's edit heard, then %s: the end reads nothing from the empty editor, and the save meets the conflict with the tab's text", async (_how, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    // The next editor mounts empty and fills from the tab's text later.
    f.view = new EditorView({ parent: document.body.appendChild(document.createElement("div")),
      state: EditorState.create({ doc: "", extensions: [history(), f.session.extension()] }) });
    editors.push(f.view);
    await micro();
    await heard(f, at(5, 5, "!"));
    await end(f);
    await save();
    f.authority.flush();
    expect(met(f)).toEqual({ dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] });
  });

  test("an editor remounted that has not yet filled with the tab's text, another writer's edit heard, then the push's stale answer on the live session: the session asks with the tab's text kept, and takes nothing from the empty editor", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.view = new EditorView({ parent: document.body.appendChild(document.createElement("div")),
      state: EditorState.create({ doc: "", extensions: [history(), f.session.extension()] }) });
    editors.push(f.view);
    await micro();
    await heard(f, at(5, 5, "!"));
    f.authority.process(f.socket);
    await f.socket.drain();
    expect({ choice: f.session.firstAttachChoicePending(), tab: writer().content, saved: writer().saved ?? null,
      pushes: f.socket.pushes().length, writes: [...writes] }).toEqual({ choice: true, tab: "helloY", saved: "hello", pushes: 1,
      writes: [] });
  });

  test.each([ENDS[0], ENDS[2]])("Hybrid Nav entered, the editor remounted and another writer's edit heard, then %s and the commit: the tab keeps the text the draft holds with the base it descends from, and its save meets the conflict", async (_how, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    enterPaneMode();
    await remountView(f);
    await heard(f, at(5, 5, "!"));
    await end(f);
    commitPaneMode();
    const committed = { tab: writer().content, saved: writer().saved ?? null, version: writer().authorityVersion ?? null,
      external: writer().externalChange === true };
    await save();
    f.authority.flush();
    expect({ committed, saved: met(f) }).toEqual({
      committed: { tab: "helloY", saved: "hello", version: 0, external: false },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });

  /// Y on the wire, the editor remounted and not yet filled with the tab's
  /// text, the socket lost, and another writer's delete of the whole text
  /// taken and written: the redial's snapshot holds the empty text, which the
  /// empty editor also shows.
  async function unfilledThenEmptied(f: Fixture) {
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.view = new EditorView({ parent: document.body.appendChild(document.createElement("div")),
      state: EditorState.create({ doc: "", extensions: [history(), f.session.extension()] }) });
    editors.push(f.view);
    await micro();
    f.authority.lose(f.socket); f.socket.drop();
    await heard(f, at(0, 5));
    f.authority.flush();
    await f.observerSocket.drain();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ server: f.authority.text.toString(), disk: f.authority.disk, tab: writer().content })
      .toEqual({ server: "", disk: "", tab: "helloY" });
  }

  test("an editor remounted that has not yet filled with the tab's text, the socket lost, and another writer's delete of the whole text written, then the redial's snapshot: the empty editor is not taken for the tab's text, so the session asks, and the editor filling then sends nothing", async () => {
    const f = await setup();
    await unfilledThenEmptied(f);
    const asked = { choice: f.session.firstAttachChoicePending(), saved: writer().saved ?? null,
      version: writer().authorityVersion ?? null, mtime: writer().savedMtimeNs ?? null };
    f.view.dispatch({ changes: { from: 0, insert: writer().content } });
    await micro();
    await f.authority.settle();
    expect({ asked, pushes: f.socket.pushes().length, server: f.authority.text.toString(), disk: f.authority.disk }).toEqual({
      asked: { choice: true, saved: "hello", version: 0, mtime: "1000000000" }, pushes: 0, server: "", disk: "",
    });
  });

  test.each(ENDS)("an editor remounted that has not yet filled with the tab's text, the socket lost, and another writer's delete of the whole text written, then the redial's snapshot and %s: the save meets the delete as a conflict, with the tab's text kept", async (_how, end) => {
    const f = await setup();
    await unfilledThenEmptied(f);
    await end(f);
    await save();
    f.authority.flush();
    expect(met(f)).toEqual({ dialog: true, tab: "helloY", unsaved: true, server: "", disk: "", writes: ["helloY"] });
  });

  test("Y on the wire, another writer's edit heard and written while collab carried the editor, the editor remounted, a second edit of theirs heard and written, then the server's closed frame: the tab names the base the unmount proved with its file time, so the save over the files route meets the second edit as a conflict", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await heard(f, at(5, 5, "!"));
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    expect({ editor: text(f.view), disk: f.authority.disk, mtime: writer().savedMtimeNs ?? null })
      .toEqual({ editor: "hello!Y", disk: "hello!", mtime: "2000000000" });
    await remountView(f);
    await heard(f, at(6, 6, "#"));
    await ENDS[2]![1](f);
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null, mtime: writer().savedMtimeNs ?? null };
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello!", version: 1, mtime: "2000000000" },
      saved: { dialog: true, tab: "hello!Y", unsaved: true, server: "hello!#", disk: "hello!#", writes: ["hello!Y"] },
    });
  });

  test("Y on the wire, the editor remounted, a redial's snapshot opening a question over the push, the push landing late with its echo heard and written, Z typed, another writer's edit heard and written, then the server's closed frame: the tab names the text the push made with the file time before it, so the save over the files route meets that edit as a conflict", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    const old = f.socket;
    old.drop();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect(f.session.firstAttachChoicePending()).toBe(true);
    f.authority.process(old);
    await f.socket.drain();
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.view, "Z"); await micro();
    await heard(f, at(6, 6, "#"));
    await ENDS[2]![1](f);
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null, mtime: writer().savedMtimeNs ?? null };
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloY", version: 1, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloYZ", unsaved: true, server: "helloY#", disk: "helloY#", writes: ["helloYZ"] },
    });
  });

  test("a typed into aaa before its middle a, the editor remounted, and the push's stale answer arriving ahead of the other writer's edit it waits on: the session asks which text to keep and sends nothing more", async () => {
    const f = await setup("aaa");
    at(1, 1, "a")(f.view); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    await remountView(f);
    at(1, 2, "B")(f.observer); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.process(f.socket);
    // The stale answer comes ahead of the update it names, which the page
    // must take in before it sends again.
    f.socket.inbound.reverse();
    await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString() }).toEqual({ choice: true, editor: "aaaa", pushes: 1, server: "aBa" });
  });

  test("Y on the wire, the editor unmounted with none in its place, and the push's stale answer arriving ahead of the other writer's edit it waits on: the session names the push's base and asks, so a release leaves the files route's save to meet that edit as a conflict", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    at(5, 5, "!")(f.observer); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.process(f.socket);
    f.socket.inbound.reverse();
    await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), saved: writer().saved ?? null,
      version: writer().authorityVersion ?? null };
    releaseDocSession("writer", { immediate: true });
    await save();
    f.authority.flush();
    expect({ asked, saved: met(f) }).toEqual({
      asked: { choice: true, saved: "hello", version: 0 },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });
});

describe("the person's own edits across a snapshot that replaces the shadow", () => {
  test("Z typed while the socket is down, and a snapshot from a rebuilt server whose text another writer changed beside it: Z is not mapped over that change, the session keeps it and asks, and Z is still the person's own to undo", async () => {
    const f = await setup("hello world");
    // The writer alone redials.
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    f.view.dispatch({ changes: { from: 5, insert: "Z" } }); await micro();
    f.authority = f.authority.replacedBy("Hello world", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const resynced = { editor: text(f.view), choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    const undone = undo(f.view);
    expect({ resynced, undone, after: text(f.view) }).toEqual({
      resynced: { editor: "helloZ world", choice: true, pushes: 0 }, undone: true, after: "hello world",
    });
  });
});

describe("a session that has ended installs nothing", () => {
  const collabOn = (view: EditorView) => {
    try { getSyncedVersion(view.state); return true; } catch { return false; }
  };

  test("the editor remounted with a push on the wire, another writer's edit heard, then the server's closed frame: text typed after the end does not attach the stopped session", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.socket.inbound.push({ type: "closed", reason: "shutdown" });
    await f.socket.drain();
    append(f.view, "Z"); await micro(); await micro();
    expect({ owns: f.session.ownsSaves(), collab: collabOn(f.view), editor: text(f.view), pushes: f.socket.pushes().length })
      .toEqual({ owns: false, collab: false, editor: "helloYZ", pushes: 1 });
  });

  test("an editor mounted on a session the server has closed does not attach it", async () => {
    const f = await setup();
    f.socket.inbound.push({ type: "closed", reason: "shutdown" });
    await f.socket.drain();
    await remountView(f);
    append(f.view, "Z"); await micro();
    expect({ owns: f.session.ownsSaves(), registered: docSessionFor("writer") === f.session, collab: collabOn(f.view),
      editor: text(f.view) }).toEqual({ owns: false, registered: true, collab: false, editor: "helloZ" });
  });

  test("a push refused for good as too large after the editor was remounted: the refusal stops the session before anything attaches the new editor", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ type: "error", reason: "doc-too-large", message: "the document is too large" });
    await f.socket.drain();
    expect({ owns: f.session.ownsSaves(), registered: docSessionFor("writer") === f.session, collab: collabOn(f.view),
      pushes: f.socket.pushes().length }).toEqual({ owns: false, registered: true, collab: false, pushes: 1 });
  });
});

describe("a push left unanswered where no session can take the tab again", () => {
  const DRAFT = "\u0000draft-1:untitled/draft.md";
  /// A session for the tab, as the tab's editor acquires one: its socket is
  /// upgraded and greeted, and `answer` is the server's answer to the attach.
  async function retake(f: Fixture, answer: Frame) {
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    const session = acquireDocSession(writer())!;
    const socket = last();
    f.view = mount(writer(), session);
    await micro();
    f.authority.open(socket);
    socket.inbound.push(answer);
    await socket.drain();
    f.session = session;
    f.socket = socket;
  }
  const released = async () => { releaseDocSession("writer", { immediate: true }); };
  const STATES: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["a rename to a draft's path", async () => { rekeyTabsForRename("notes/a.md", DRAFT); }],
    ["a rename to a kind that is not editable text", async () => { rekeyTabsForRename("notes/a.md", "notes/a.png"); }],
    ["a rename to a drawing", async () => { rekeyTabsForRename("notes/a.md", "notes/a.excalidraw"); }],
    ["content past the live size", async () => {
      await released();
      writer().content += "x".repeat(2 * 1024 * 1024);
      expect(acquireDocSession(writer())).toBeNull();
    }],
    ["live editing turned off", async () => {
      await released();
      localStorage.setItem("chan.docsync", "0");
      expect(acquireDocSession(writer())).toBeNull();
    }],
    ["a CRLF document at every attach", async f => {
      await released();
      await retake(f, { ...f.authority.snapshot(), doc: "hello\r\nY" });
    }],
    ["an attach refused for good at every attach", async f => {
      await released();
      await retake(f, { type: "error", reason: "attach-failed", message: "not found" });
    }],
    ["a document refused as too large at every attach", async f => {
      await released();
      await retake(f, { type: "error", reason: "doc-too-large", message: "the document is too large" });
    }],
    ["the server's closed frame, which leaves the stopped session registered", async f => {
      f.socket.inbound.push({ type: "closed", reason: "reset" });
      await f.socket.drain();
    }],
    ["an attach refused for good on the redial, which leaves the stopped session registered", async f => {
      f.authority.lose(f.socket);
      f.socket.drop();
      await vi.advanceTimersByTimeAsync(500);
      const next = last();
      f.authority.open(next);
      next.inbound.push({ type: "error", reason: "attach-failed", message: "not found" });
      await next.drain();
    }],
  ];

  test.each(STATES)("%s: the save is held, writes nothing, and its line says why", async (_name, end) => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    await end(f);
    await save();
    expect({ owns: docSessionFor("writer")?.ownsSaves() ?? false, tab: writer().content.slice(0, 6), writes: [...writes],
      ...kept() }).toEqual({
      owns: false, tab: "helloY", writes: [], line: SENTENCES.stopped, unsaved: true, pushUnanswered: true, held: true,
    });
  });
});

describe("a session that has not yet heard the server's first snapshot", () => {
  /// A new session and editor for the writer's tab, as a switch back to a
  /// live mode or a remount makes them; `answered` false leaves the socket
  /// greeted and the server still reading the file.
  async function takenLive(f: Fixture, answered: boolean) {
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session);
    await micro();
    if (answered) f.authority.attach(f.socket);
    else f.authority.open(f.socket);
    await f.socket.drain();
  }
  /// Y typed and taken by the server, which has not written it, and the
  /// session released with nothing held, so the tab reads saved over text the
  /// file lacks; then a new session takes the tab and a save is held before
  /// that session hears the server.
  async function heldBeforeTheSnapshot(f: Fixture) {
    await confirmed(f, "Y");
    releaseDocSession("writer", { immediate: true });
    expect({ unsaved: isDirty(writer()), disk: f.authority.disk }).toEqual({ unsaved: false, disk: "hello" });
    await takenLive(f, false);
    await save();
    expect({ mark: writer().unresolvedLiveSave === true, writes: [...writes] }).toEqual({ mark: true, writes: [] });
  }

  test("a save held there, then a release: the session never ends the mark as written, and the files route's save is what writes the text", async () => {
    const f = await setup();
    await heldBeforeTheSnapshot(f);
    releaseDocSession("writer", { immediate: true });
    const released = { ...kept(), mark: writer().unresolvedLiveSave === true };
    await save();
    expect({ released, saved: { disk: f.authority.disk, writes: [...writes], ...kept() } }).toEqual({
      released: { line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false, mark: true },
      saved: { disk: "helloY", writes: ["helloY"], line: null, unsaved: false, pushUnanswered: false, held: false },
    });
  });

  test("a save held there, then a release and a session that takes the tab again: the mark stays until the server says it wrote the text", async () => {
    const f = await setup();
    await heldBeforeTheSnapshot(f);
    releaseDocSession("writer", { immediate: true });
    await takenLive(f, true);
    const judged = { choice: f.session.firstAttachChoicePending(), mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) };
    f.authority.flush();
    await f.socket.drain();
    expect({ judged, written: { disk: f.authority.disk, writes: [...writes], ...clean() } }).toEqual({
      judged: { choice: false, mark: true, unsaved: true },
      written: { disk: "helloY", writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached" },
    });
  });
});

describe("an editor between mounts with no push waiting, met by another writer's edit", () => {
  /// The writer's editor unmounted with no push on the wire, and another
  /// writer's "!" taken and heard while no editor is bound: the tab's text
  /// descends from the server's text before that edit. With `typed`, Z was
  /// typed while the socket was down, so nothing carries it yet, and the edit
  /// is heard on the redial.
  async function unmountedThenMet(f: Fixture, typed: boolean) {
    if (typed) {
      f.authority.lose(f.socket); f.socket.drop();
      append(f.view, "Z"); await micro();
    }
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain();
    if (typed) {
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
    } else {
      await f.socket.drain();
    }
    expect({ tab: writer().content, server: f.authority.text.toString(), pushes: f.socket.pushes().length })
      .toEqual({ tab: typed ? "helloZ" : "hello", server: "hello!", pushes: 0 });
  }
  const tokens = () => ({ saved: writer().saved ?? null, version: writer().authorityVersion ?? null,
    mtime: writer().savedMtimeNs ?? null });

  test.each([
    ["nothing typed", "the tab, with nothing of its own past that text, takes the server's text with nothing asked or sent", false],
    ["Z typed while the socket was down", "the session asks which text to keep and sends nothing", true],
  ] as const)("%s, the editor unmounted and another writer's edit heard, then an editor mounted: the tab keeps naming the text before that edit until the bind, where %s", async (_how, _outcome, typed) => {
    const f = await setup();
    await unmountedThenMet(f, typed);
    const between = tokens();
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ between, choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, editor: text(f.view),
      pushes: f.socket.pushes().length, server: f.authority.text.toString() }).toEqual({
      between: { saved: "hello", version: 0, mtime: "1000000000" }, choice: typed, reason: typed ? "combine" : null,
      editor: typed ? "helloZ" : "hello!", pushes: 0, server: "hello!",
    });
  });

  test("Z typed while the socket was down, the editor unmounted and another writer's edit heard, then Overwrite disk: the answer replaces nothing and names nothing on the tab, and an editor mounted asks which text to keep", async () => {
    const f = await setup();
    await unmountedThenMet(f, true);
    // Another program writes the file, and the person chooses the server's
    // text over it.
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(writer().diskConflicted).toBe(true);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await overwriting;
    await micro();
    const after = { tab: writer().content, ...tokens(), conflicted: writer().diskConflicted };
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();

    expect({ after, choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      editor: text(f.view), pushes: f.socket.pushes().length, server: f.authority.text.toString(),
      disk: f.authority.disk }).toEqual({
      after: { tab: "helloZ", saved: "hello", version: 0, mtime: "1000000000", conflicted: false },
      choice: true, reason: "combine", editor: "helloZ", pushes: 0, server: "hello!", disk: "hello!",
    });
  });

  test("Z typed while the socket was down and the editor unmounted, then a redial that meets a server object rebuilt with another writer's text at the same version number: the tab keeps naming its base, and an editor mounted asks which text to keep, sending nothing", async () => {
    const f = await setup();
    // The writer alone redials.
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.authority = f.authority.replacedBy("hello!", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const between = tokens();
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ between, choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      pushes: f.socket.pushes().length, server: f.authority.text.toString() }).toEqual({
      between: { saved: "hello", version: 0, mtime: "1000000000" }, choice: true, reason: "combine", pushes: 0, server: "hello!",
    });
  });

  test("Z typed while the socket was down, the editor unmounted and another writer's edit heard, then an editor mounted and Overwrite chosen: the tab's text is sent once, by the person's choice", async () => {
    const f = await setup();
    await unmountedThenMet(f, true);
    f.view = mount(writer(), f.session); await micro();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    await overwriteOverObserver(f);
    await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length }).toEqual({ choice: false, pushes: 1 });
    converged(f, "helloZ");
  });

  test("the editor unmounted with no push waiting, then the disk's text taken through the resolve route and an editor mounted: the next snapshot is judged from the disk's text alone, with nothing asked or sent", async () => {
    const f = await setup();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const before = sockets.length;
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    const fresh = sockets[before]!;
    f.view = mount(writer(), f.session); await micro();
    f.authority.attach(fresh); await fresh.drain();
    f.socket = fresh;
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: fresh.pushes().length, ...clean() }).toEqual({
      choice: false, editor: "from disk", pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  const ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["a release", async () => { releaseDocSession("writer", { immediate: true }); }],
    ["the server's closed frame", async f => {
      // The server writes what it holds before it closes its sessions, and
      // the files route then writes the file itself, judged by its token.
      f.authority.flush();
      await f.socket.drain(); await f.observerSocket.drain();
      f.authority.closed = true;
      f.socket.inbound.push({ type: "closed", reason: "shutdown" });
      await f.socket.drain();
    }],
  ];

  test.each(ENDS)("Z typed while the socket was down, the editor unmounted and another writer's edit heard, then %s: the tab names the text before that edit, so the files route's save meets it as a conflict, both texts kept", async (_how, end) => {
    const f = await setup();
    await unmountedThenMet(f, true);
    await end(f);
    const ended = tokens();
    await save();
    f.authority.flush();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloZ"] },
    });
  });

  test("nothing typed, the editor unmounted and another writer's edit heard, then a release, as a lingering session's end makes, and a session that takes the tab again: the tab takes the server's text with nothing asked or sent", async () => {
    const f = await setup();
    await unmountedThenMet(f, false);
    releaseDocSession("writer", { immediate: true });
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session);
    await micro();
    f.authority.attach(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), ...clean() }).toEqual({
      choice: false, editor: "hello!", pushes: 0, server: "hello!",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Y on the wire and the editor unmounted with none in its place, Y taken, then another writer's edit heard and an editor mounted: the tab holds nothing past the text Y made, and takes the server's text with nothing asked or sent", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    const between = tokens();
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ between, choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString() }).toEqual({
      between: { saved: "helloY", version: 1, mtime: "1000000000" }, choice: false, editor: "helloY!", pushes: 1, server: "helloY!",
    });
  });

  test("Z typed while the socket was down and the editor unmounted, with no other writer, then an editor mounted after the redial: the session attaches it and sends Z once (the control)", async () => {
    const f = await setup();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloZ");
  });
});

/// The version, server object, saved text and file time the writer's tab
/// names: what its next classic write names as its precondition.
const named = () => ({ saved: writer().saved ?? null, version: writer().authorityVersion ?? null,
  epoch: writer().authorityEpoch ?? null, mtime: writer().savedMtimeNs ?? null });
/// The server's closed frame at a workspace-mode reset: the server writes
/// what the session holds and says so, then closes it (`Authority.close`),
/// and the writer's session stops for good and stays registered. Where the
/// closing write failed, the refilled workspace holds the text in a session
/// built from its record (`Authority.fromRecord`), which a classic save
/// then reaches; otherwise no session holds the path and the files route
/// writes the file itself.
async function closedByServer(f: Fixture) {
  f.authority.close("reset");
  await f.socket.drain();
  if (f.authority.disk !== f.authority.text.toString()) server = f.authority = f.authority.fromRecord();
}
/// The writer's editor destroyed with none in its place.
function unmount(f: Fixture) {
  f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
}
/// "!" on the wire with no editor's collab carrying it: another writer's "?"
/// taken first and heard, and the stale answer of "!", so the session asks;
/// then that writer turns its "?" into "!", so the question stands over a
/// tab whose text is the server's.
async function askedThenMadeEqual(f: Fixture) {
  append(f.observer, "?"); await micro();
  f.authority.process(f.observerSocket);
  await f.observerSocket.drain(); await f.socket.drain();
  f.authority.process(f.socket);
  await f.socket.drain();
  expect({ choice: f.session.firstAttachChoicePending(), stale: f.authority.refused.length }).toEqual({ choice: true, stale: 1 });
  f.observer.dispatch({ changes: { from: 5, to: 6, insert: "!" } }); await micro();
  f.authority.process(f.observerSocket);
  await f.observerSocket.drain(); await f.socket.drain();
  expect({ server: f.authority.text.toString(), tab: writer().content, choice: f.session.firstAttachChoicePending() })
    .toEqual({ server: "hello!", tab: "hello!", choice: true });
}

describe("a base named across another server object", () => {
  /// Y typed, taken and written by the first server object; the socket lost,
  /// Z typed and the editor unmounted; the server's session object built
  /// again from the file, with another writer's "!" taken by the new object
  /// at the version number Y had and not yet written; then the redial meets
  /// the new object while no editor is bound. The first object's id.
  async function rebuiltWhileUnbound(f: Fixture): Promise<string> {
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.flush(); await f.socket.drain();
    const first = f.authority.epoch;
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority = f.authority.replacedBy("helloY");
    f.authority.take("helloY!");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ tab: writer().content, server: f.authority.text.toString(), version: f.authority.version, disk: f.authority.disk })
      .toEqual({ tab: "helloYZ", server: "helloY!", version: 1, disk: "helloY" });
    return first;
  }

  test("then a release: the tab names the base's version with the server object it was read from, not the new object's, so the files route's save meets the other writer's edit as a conflict, both texts kept", async () => {
    const f = await setup();
    const first = await rebuiltWhileUnbound(f);
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloY", version: 1, epoch: first, mtime: "2000000000" },
      saved: { dialog: true, tab: "helloYZ", unsaved: true, server: "helloY!", disk: "helloY", writes: ["helloYZ"] },
    });
  });

  test("then an editor mounted, which asks, and a release before an answer: the tab names the base's server object at the question and after it, so the save of the marked tab meets the conflict", async () => {
    const f = await setup();
    const first = await rebuiltWhileUnbound(f);
    f.view = mount(writer(), f.session); await micro();
    const asked = { choice: f.session.firstAttachChoicePending(), ...named() };
    releaseDocSession("writer", { immediate: true });
    await save();
    expect({ asked, saved: met(f) }).toEqual({
      asked: { choice: true, saved: "helloY", version: 1, epoch: first, mtime: "2000000000" },
      saved: { dialog: true, tab: "helloYZ", unsaved: true, server: "helloY!", disk: "helloY", writes: ["helloYZ"] },
    });
  });

  test("Z typed while the socket was down and the editor unmounted, a redial that meets a server object rebuilt with another writer's text at the same version number, then a release: the tab names the first object, so the files route's save meets the conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    const first = f.authority.epoch;
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority = f.authority.replacedBy("hello!", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloZ"] },
    });
  });

  test("Z typed while the socket was down and the editor unmounted, then a redial that meets a server object rebuilt from the file with the same text at the same version number: an editor mounted asks, and a release names the first object, since another object's history is not the base's", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    const first = f.authority.epoch;
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority = f.authority.replacedBy("hello", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    const asked = { choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    releaseDocSession("writer", { immediate: true });
    expect({ asked, ended: named() }).toEqual({
      asked: { choice: true, pushes: 0 },
      ended: { saved: "hello", version: 0, epoch: first, mtime: "1000000000" },
    });
  });
});

describe("nothing stamps a tab no editor carries", () => {
  /// Z typed while the socket was down and the editor unmounted; another
  /// writer's "!" taken, heard on the redial and written while no editor is
  /// bound, which moves the file's time.
  async function unboundThenWritten(f: Fixture) {
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority.take("hello!");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.authority.flush(); await f.socket.drain();
    expect({ tab: writer().content, disk: f.authority.disk, time: f.authority.mtimeNs })
      .toEqual({ tab: "helloZ", disk: "hello!", time: "2000000000" });
  }

  test("a save held, the server's object built again from the file, whose redial asks over the mark, then its closed frame: the tab names the file time before the other writer's write throughout, so the files route's save meets it as a conflict", async () => {
    const f = await setup();
    await unboundThenWritten(f);
    const written = named();
    await save();
    f.authority = f.authority.replacedBy("hello!");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const asked = { choice: f.session.firstAttachChoicePending(), ...named() };
    await closedByServer(f);
    await save();
    expect({ written: written.mtime, asked: { choice: asked.choice, saved: asked.saved, version: asked.version, mtime: asked.mtime },
      saved: met(f) }).toEqual({
      written: "1000000000",
      asked: { choice: true, saved: "hello", version: 0, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloZ"] },
    });
  });

  test("Y taken, the editor unmounted, Y written while no editor is bound, then the server's closed frame, and Z typed in a new editor and saved over the files route: the end named the file time of that write, with the shadow still at the base, so the save writes with no conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    unmount(f);
    f.authority.flush(); await f.socket.drain();
    const unbound = named().mtime;
    await closedByServer(f);
    const ended = named();
    f.view = mount(writer(), f.session); await micro();
    append(f.view, "Z"); await micro();
    await save();
    expect({ unbound, ended: { saved: ended.saved, version: ended.version, mtime: ended.mtime }, saved: met(f) }).toEqual({
      unbound: "1000000000",
      ended: { saved: "helloY", version: 1, mtime: "2000000000" },
      saved: { dialog: false, tab: "helloYZ", unsaved: false, server: "helloY", disk: "helloYZ", writes: ["helloYZ"] },
    });
  });

  test("Y taken, the editor unmounted, Y written while no editor is bound, then a snapshot whose editor commit fails, which asks with the shadow still at the base: the hold names the file time of that write, so after the server's closed frame the files route's save writes Z with no conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    unmount(f);
    f.authority.flush(); await f.socket.drain();
    // A frame the page cannot apply: it dials again for a snapshot, from the
    // same object at the same text.
    f.socket.inbound.push({ type: "updates", version: 9, epoch: f.authority.epoch, updates: [] });
    const unregister = registerPendingEditFlush("writer", () => { throw new Error("editor commit failed"); });
    await f.socket.drain();
    await redial(f);
    unregister();
    const asked = { choice: f.session.firstAttachChoicePending(), ...named() };
    await closedByServer(f);
    f.view = mount(writer(), f.session); await micro();
    append(f.view, "Z"); await micro();
    await save();
    expect({ asked: { choice: asked.choice, saved: asked.saved, mtime: asked.mtime }, saved: met(f) }).toEqual({
      asked: { choice: true, saved: "helloY", mtime: "2000000000" },
      saved: { dialog: false, tab: "helloYZ", unsaved: false, server: "helloY", disk: "helloYZ", writes: ["helloYZ"] },
    });
  });
});

describe("a snapshot that replaces the shadow under an editor collab carries", () => {
  /// The writer alone, its socket lost, `edit` made in its editor while the
  /// socket was down, then a redial that meets a server object built again
  /// with `rebuilt` as its text.
  async function rebuiltUnderEdits(f: Fixture, edit: (view: EditorView) => void, rebuilt: string) {
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    edit(f.view); await micro();
    f.authority = f.authority.replacedBy(rebuilt);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
  }
  const deleteMiddleA = (view: EditorView) => view.dispatch({ changes: { from: 1, to: 2 } });

  test("the middle a deleted from aaa while the socket was down, and a rebuilt server whose text another writer changed to aBa: the deletion is kept, and the session asks which text to keep and sends nothing", async () => {
    const f = await setup("aaa");
    await rebuiltUnderEdits(f, deleteMiddleA, "aBa");
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, editor: text(f.view),
      tab: writer().content, pushes: f.socket.pushes().length, server: f.authority.text.toString() }).toEqual({
      choice: true, reason: "combine", editor: "aa", tab: "aa", pushes: 0, server: "aBa",
    });
  });

  test("the same, then a release with the question open: the tab names the text the editor took in, so the files route's save meets the other writer's edit as a conflict, both texts kept", async () => {
    const f = await setup("aaa");
    const first = f.authority.epoch;
    await rebuiltUnderEdits(f, deleteMiddleA, "aBa");
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "aaa", version: 0, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "aa", unsaved: true, server: "aBa", disk: "aBa", writes: ["aa"] },
    });
  });

  test("nothing typed while the socket was down, and a rebuilt server whose text another writer changed: the editor takes the server's text, with nothing asked or sent (the control)", async () => {
    const f = await setup("aaa");
    await rebuiltUnderEdits(f, () => {}, "aBa");
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, editor: "aBa", pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Z typed, taken and written, the socket lost, and a snapshot from a rebuilt server where another writer changed the same word: the editor, with nothing unconfirmed, takes the server's text, and Z is still the person's own to undo", async () => {
    const f = await setup("hello world");
    releaseDocSession("observer", { immediate: true });
    f.view.dispatch({ changes: { from: 5, insert: "Z" } }); await micro();
    f.authority.process(f.socket); await f.socket.drain();
    f.authority.flush(); await f.socket.drain();
    expect(writer().saved).toBe("helloZ world");
    await rebuiltUnderEdits(f, () => {}, "HelloZ world");
    const resynced = { editor: text(f.view), choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    const undone = undo(f.view);
    expect({ resynced, undone, after: text(f.view) }).toEqual({
      resynced: { editor: "HelloZ world", choice: false, pushes: 0 }, undone: true, after: "Hello world",
    });
  });

  test("Z typed while the socket was down, and a rebuilt server that holds the same text: Z is carried over as the change set it is and sent once (the control)", async () => {
    const f = await setup();
    await rebuiltUnderEdits(f, view => append(view, "Z"), "hello");
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), disk: f.authority.disk, ...clean() }).toEqual({
      choice: false, editor: "helloZ", pushes: 1, server: "helloZ", disk: "helloZ",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("a base named only where the editor's text is proved to descend from it", () => {
  /// Collab taken off the writer's editor while its plugin lives on, as a
  /// reconfiguration that removes it can leave it, then another writer's "!"
  /// sent to the writer: the editor cannot take it in, and the session dials
  /// again for a snapshot.
  async function collabDropped(f: Fixture) {
    releaseDocSession("observer", { immediate: true });
    const slot = (f.session as unknown as { slot: Compartment }).slot;
    f.view.dispatch({ effects: slot.reconfigure([]) });
    f.authority.take("hello!");
    await f.socket.drain();
    expect({ editor: text(f.view), redialing: last() !== f.socket }).toEqual({ editor: "hello", redialing: true });
  }

  test("then the editor unmounted and a release: the tab names the text the editor took in, so a later save over the files route meets the other writer's edit as a conflict", async () => {
    const f = await setup();
    await collabDropped(f);
    unmount(f);
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null };
    // The tab, in a mode with no live session, takes Z.
    writer().content = "helloZ";
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello", version: 0 },
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello", writes: ["helloZ"] },
    });
  });

  test("then the editor unmounted, the redial answered and an editor mounted: the session asks which text to keep and sends nothing, rather than push the text before the other writer's edit", async () => {
    const f = await setup();
    await collabDropped(f);
    unmount(f);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString() }).toEqual({ choice: true, editor: "hello", pushes: 0, server: "hello!" });
  });

  test("collab taken off the editor with no update since, the editor unmounted, Z taken by the tab with no editor bound and another mounted: the session asks, since the unbind could not prove the base", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    const slot = (f.session as unknown as { slot: Compartment }).slot;
    f.view.dispatch({ effects: slot.reconfigure([]) });
    unmount(f);
    writer().content = "helloZ";
    f.view = mount(writer(), f.session); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length })
      .toEqual({ choice: true, editor: "helloZ", pushes: 0 });
  });

  test("collab taken off the editor with no update since, the editor unmounted and another mounted with nothing typed: the editor's text is the server's, so it is taken with nothing asked or sent", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    const slot = (f.session as unknown as { slot: Compartment }).slot;
    f.view.dispatch({ effects: slot.reconfigure([]) });
    unmount(f);
    f.view = mount(writer(), f.session); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length })
      .toEqual({ choice: false, editor: "hello", pushes: 0 });
  });
});

describe("a clean tab at the bind", () => {
  test("nothing typed, the editor unmounted and another writer's edit heard, then an editor mounted and Y typed: the tab takes the server's text at the bind and reads clean, and Y goes out once on it", async () => {
    const f = await setup();
    unmount(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.view = mount(writer(), f.session); await micro();
    const bound = { choice: f.session.firstAttachChoicePending(), editor: text(f.view), ...named(), ...clean() };
    append(f.view, "Y"); await micro();
    await f.authority.settle();
    expect({ bound, pushes: f.socket.pushes().length }).toEqual({
      bound: { choice: false, editor: "hello!", saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000",
        line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached" },
      pushes: 1,
    });
    converged(f, "hello!Y");
  });

  test("nothing typed since a write error the server reported marked the tab, the editor unmounted and another writer's edit heard, then an editor mounted: the marked tab is asked", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.failing = "disk full";
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    f.authority.failing = null;
    expect(writer().unresolvedLiveSave).toBe(true);
    unmount(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.view = mount(writer(), f.session); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length })
      .toEqual({ choice: true, editor: "helloY", pushes: 1 });
  });

  test("nothing typed, the editor unmounted, then a redial that meets a server object rebuilt with another writer's text: an editor mounted asks, since the other object may not hold the base", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    unmount(f);
    f.authority = f.authority.replacedBy("hello!", 0);
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length })
      .toEqual({ choice: true, editor: "hello", pushes: 0 });
  });
});

describe("a session that has stopped keeps no base", () => {
  test("the server's closed frame, X typed and saved over the files route, then a switch between source and wysiwyg and a release: the tab keeps the save's tokens and reads saved, and its next save writes with no conflict", async () => {
    const f = await setup();
    await closedByServer(f);
    append(f.view, "X"); await micro();
    await save();
    const saved = named();
    await remountView(f);
    releaseDocSession("writer", { immediate: true });
    const released = { ...named(), unsaved: isDirty(writer()) };
    append(f.view, "!"); await micro();
    await save();
    expect({ saved, released, again: met(f) }).toEqual({
      saved: { saved: "helloX", version: null, epoch: null, mtime: "2000000000" },
      released: { saved: "helloX", version: null, epoch: null, mtime: "2000000000", unsaved: false },
      again: { dialog: false, tab: "helloX!", unsaved: false, server: "hello", disk: "helloX!", writes: ["helloX", "helloX!"] },
    });
  });

  test("the server's closed frame, X typed and saved over the files route, then a release: the tab keeps the save's tokens (the control)", async () => {
    const f = await setup();
    await closedByServer(f);
    append(f.view, "X"); await micro();
    await save();
    const saved = named();
    releaseDocSession("writer", { immediate: true });
    expect({ saved, released: { ...named(), unsaved: isDirty(writer()) } }).toEqual({
      saved: { saved: "helloX", version: null, epoch: null, mtime: "2000000000" },
      released: { saved: "helloX", version: null, epoch: null, mtime: "2000000000", unsaved: false },
    });
  });

  test("the editor unmounted, then the server's closed frame, X typed in a new editor and saved over the files route, then a release: the stop named the base once, and the release names nothing over the save's tokens", async () => {
    const f = await setup();
    unmount(f);
    await closedByServer(f);
    f.view = mount(writer(), f.session); await micro();
    append(f.view, "X"); await micro();
    await save();
    const saved = named();
    releaseDocSession("writer", { immediate: true });
    expect({ saved, released: { ...named(), unsaved: isDirty(writer()) } }).toEqual({
      saved: { saved: "helloX", version: null, epoch: null, mtime: "2000000000" },
      released: { saved: "helloX", version: null, epoch: null, mtime: "2000000000", unsaved: false },
    });
  });
});

describe("the bind names the base it judges from", () => {
  test("Z unsent, the editor unmounted, another writer's edit heard and written, then an editor mounted and asked, the server's closed frame and a save over the files route: the save meets the other writer's edit as a conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority.take("hello!");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.authority.flush(); await f.socket.drain();
    f.view = mount(writer(), f.session); await micro();
    const asked = f.session.firstAttachChoicePending();
    await closedByServer(f);
    await save();
    expect({ asked, saved: met(f) }).toEqual({
      asked: true,
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloZ"] },
    });
  });

  test("Y taken, the editor unmounted, Y written while no editor is bound, then an editor mounted, the server's closed frame, and Z typed and saved over the files route: the bind named the file time of that write, so the save writes with no conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    unmount(f);
    f.authority.flush(); await f.socket.drain();
    const unbound = named();
    f.view = mount(writer(), f.session); await micro();
    const bound = { choice: f.session.firstAttachChoicePending(), ...named() };
    await closedByServer(f);
    append(f.view, "Z"); await micro();
    await save();
    expect({ unbound: unbound.mtime, bound: { choice: bound.choice, saved: bound.saved, version: bound.version, mtime: bound.mtime },
      saved: met(f) }).toEqual({
      unbound: "1000000000",
      bound: { choice: false, saved: "helloY", version: 1, mtime: "2000000000" },
      saved: { dialog: false, tab: "helloYZ", unsaved: false, server: "helloY", disk: "helloYZ", writes: ["helloYZ"] },
    });
  });
});

describe("the save line of a held save says what is true", () => {
  test("Z typed while the socket was down and the editor unmounted, the redial answered and a save held: the line says the save waits for an editor; an editor mounted sends Z and the line says the push is being checked, and the server's write ends the hold", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await save();
    const held = kept();
    f.view = mount(writer(), f.session); await micro();
    const bound = { pushes: f.socket.pushes().length, ...kept() };
    await f.authority.settle();
    expect({ held, bound, healed: clean() }).toEqual({
      held: { line: SENTENCES.waitingForEditor, unsaved: true, pushUnanswered: false, held: true },
      bound: { pushes: 1, line: SENTENCES.checking, unsaved: true, pushUnanswered: false, held: true },
      healed: { line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached" },
    });
  });

  /// "!" typed and on its way, the editor remounted, another writer's "?"
  /// heard first and the push answered stale, so the session asks, and that
  /// writer's "?" then made "!": the question stands over equal texts, and
  /// Overwrite sends nothing.
  async function overwrittenOverEqualTexts(f: Fixture) {
    append(f.view, "!"); await micro();
    await remountView(f);
    await askedThenMadeEqual(f);
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view) }).toEqual({ choice: true, editor: "hello!" });
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    expect(f.socket.pushes()).toHaveLength(1);
  }

  test("the push's stale answer over another writer's edit, which that writer then makes the tab's, Overwrite over equal texts, then a release before the server's write: the line says the server has not confirmed writing the document, not that it did not take the edits", async () => {
    const f = await setup();
    await overwrittenOverEqualTexts(f);
    releaseDocSession("writer", { immediate: true });
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: "hello!", line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("the push's stale answer over another writer's edit, which that writer then makes the tab's, Overwrite over equal texts, then the socket lost, Z typed and a release: the line says the server has not confirmed Z, not that it did not take the edits Overwrite left behind", async () => {
    const f = await setup();
    await overwrittenOverEqualTexts(f);
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    releaseDocSession("writer", { immediate: true });
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: "hello!Z", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("Y on the wire, the editor remounted and Y deleted there, another writer's edit heard, the push's stale answer, then a release with the question open: the line says the server has not confirmed writing the document, since the tab holds no edit past the text it names", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket);
    await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), tab: writer().content, saved: writer().saved };
    releaseDocSession("writer", { immediate: true });
    expect({ asked, ended: kept() }).toEqual({
      asked: { choice: true, tab: "hello", saved: "hello" },
      ended: { line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false },
    });
  });
});

/// An editor mounted on the writer's tab before it has filled with the tab's
/// text, as one mounted mid-load is: it shows nothing until `fill`.
function mountUnfilled(tab: FileTab, session: DocSession) {
  const view = new EditorView({ parent: document.body.appendChild(document.createElement("div")),
    state: EditorState.create({ doc: "", extensions: [history(), session.extension(),
      EditorView.updateListener.of(u => { if (u.docChanged) (liveFileTabById(tab.id) ?? tab).content = u.state.doc.toString(); })] }) });
  editors.push(view);
  return view;
}
function fill(view: EditorView) {
  view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: writer().content } });
}
/// The writer's editor refuses the next remote transaction it is handed, as
/// one that cannot take an update in does. True once it has refused one.
function refuseNextRemoteUpdate(view: EditorView): () => boolean {
  const dispatch = view.dispatch.bind(view);
  let refused = false;
  (view as unknown as { dispatch: (...specs: unknown[]) => void }).dispatch = (...specs: unknown[]) => {
    const tr = specs[0] as { docChanged?: boolean; annotation?: unknown };
    if (!refused && tr && tr.docChanged === true && typeof tr.annotation === "function") {
      refused = true;
      throw new Error("editor refused the remote transaction");
    }
    return (dispatch as (...a: unknown[]) => void)(...specs);
  };
  return () => refused;
}

describe("a snapshot that answers a push while no editor carries the tab's text", () => {
  /// Y sent and taken, its echo and answer lost with the socket, Z typed and
  /// the editor unmounted with none in its place; the redial's snapshot holds
  /// Y, which answers the push by its sent text and leaves the tab's text
  /// descending from it; then another writer's "!" taken and heard while no
  /// editor is bound.
  async function answeredWhileUnbound(f: Fixture) {
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const answered = named();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    expect({ answered, tab: writer().content, server: f.authority.text.toString(), version: f.authority.version }).toEqual({
      answered: { saved: "helloY", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      tab: "helloYZ", server: "helloY!", version: 2,
    });
  }
  async function written(f: Fixture) {
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
  }

  const ENDS: [name: string, end: (f: Fixture) => Promise<void>, disk: string][] = [
    ["a release", async () => { releaseDocSession("writer", { immediate: true }); }, "hello"],
    ["the server's write, then a release", async f => {
      await written(f);
      releaseDocSession("writer", { immediate: true });
    }, "helloY!"],
    ["the server's write, then its closed frame", async f => {
      await written(f);
      await closedByServer(f);
    }, "helloY!"],
  ];

  test.each(ENDS)("then %s: the tab names the snapshot's text, version, object and file time, so the files route's save meets the other writer's edit as a conflict, both texts kept", async (_how, end, disk) => {
    const f = await setup();
    const first = f.authority.epoch;
    await answeredWhileUnbound(f);
    await end(f);
    const ended = named();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloY", version: 1, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloYZ", unsaved: true, server: "helloY!", disk, writes: ["helloYZ"] },
    });
  });

  const BINDS: [name: string, bind: (f: Fixture) => Promise<void>][] = [
    ["an editor mounted", async f => { f.view = mount(writer(), f.session); await micro(); }],
    ["the server's write, then an editor mounted", async f => {
      await written(f);
      f.view = mount(writer(), f.session); await micro();
    }],
    ["a release and a session that takes the tab again", async f => {
      releaseDocSession("writer", { immediate: true });
      f.session = acquireDocSession(writer())!;
      f.socket = last();
      f.view = mount(writer(), f.session); await micro();
      f.authority.attach(f.socket); await f.socket.drain();
    }],
  ];

  test.each(BINDS)("then %s: the session asks which text to keep and sends nothing, rather than push the text before the other writer's edit", async (_how, bind) => {
    const f = await setup();
    await answeredWhileUnbound(f);
    await bind(f);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), observer: text(f.observer) }).toEqual({
      choice: true, editor: "helloYZ", pushes: 0, server: "helloY!", observer: "helloY!",
    });
  });

  test("Y sent and taken by a server object built again from the file without it, the answers lost and the editor unmounted, the redial's snapshot holding Y's base, then another writer's edit heard and an editor mounted: the session asks and sends nothing", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    f.authority.lose(f.socket); f.socket.drop();
    unmount(f);
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.authority.take("hello!");
    await f.socket.drain();
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString() }).toEqual({ choice: true, editor: "helloY", pushes: 0, server: "hello!" });
  });

  test("Y on the wire and Z typed, the editor remounted with one still filling when Y's answer comes, then another writer's edit heard and the editor filled: the session asks which text to keep and sends nothing more", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.view = mountUnfilled(writer(), f.session); await micro();
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    fill(f.view); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), observer: text(f.observer) }).toEqual({
      choice: true, editor: "helloYZ", pushes: 1, server: "helloY!", observer: "helloY!",
    });
  });

  test("Y on the wire, Z typed and the editor remounted with one still filling, Y answered with no other writer, then the editor filled: the session attaches it and sends Z once (the control)", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.view = mountUnfilled(writer(), f.session); await micro();
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    fill(f.view); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, pushes: 2, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloYZ");
  });

  test("Y sent and taken, its answers lost, Z typed and the editor unmounted, the redial's snapshot holding Y and no other writer, then an editor mounted: the session attaches it and sends Z once (the control)", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloYZ");
  });
});

describe("a snapshot on the socket that carries a push no editor's collab tracks", () => {
  /// Y on the wire and `rebind` done to the writer's editor; another writer's
  /// "!" taken first, heard and written; a reload over the unchanged file then
  /// sends every attachment a snapshot, the writer's on the socket that
  /// carries Y; then Y's stale answer.
  async function snapshotOverThePush(f: Fixture, rebind: (f: Fixture) => Promise<void>) {
    append(f.view, "Y"); await micro();
    await rebind(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket);
    await f.socket.drain();
    expect({ stale: f.authority.refused.length, server: f.authority.text.toString() }).toEqual({ stale: 1, server: "hello!" });
  }

  test("the editor remounted: the session asks which text to keep, and Y's stale answer sends nothing over the other writer's edit", async () => {
    const f = await setup();
    await snapshotOverThePush(f, remountView);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), observer: text(f.observer) }).toEqual({
      choice: true, editor: "helloY", pushes: 1, server: "hello!", observer: "hello!",
    });
  });

  test("the editor unmounted with none in its place, then a release: the tab names Y's base, so the files route's save meets the other writer's edit as a conflict, both texts kept", async () => {
    const f = await setup();
    const first = f.authority.epoch;
    await snapshotOverThePush(f, async g => { unmount(g); });
    const asked = f.session.firstAttachChoicePending();
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    await save();
    expect({ asked, ended, saved: met(f) }).toEqual({
      asked: true,
      ended: { saved: "hello", version: 0, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloY"] },
    });
  });

  test("Y on the wire, another writer's edit taken in by the editor, collab then taken off and the editor remounted, so its base is not proved, then a reload over the unchanged file sending a snapshot on Y's socket: the session asks, and the tab names Y's own base", async () => {
    const f = await setup();
    const first = f.authority.epoch;
    append(f.view, "Y"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    const carried = named();
    const slot = (f.session as unknown as { slot: Compartment }).slot;
    f.view.dispatch({ effects: slot.reconfigure([]) });
    await remountView(f);
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    expect({ carried, choice: f.session.firstAttachChoicePending(), editor: text(f.view), asked: named() }).toEqual({
      carried: { saved: "hello!", version: 1, epoch: first, mtime: "1000000000" },
      choice: true, editor: "hello!Y",
      asked: { saved: "hello", version: 0, epoch: first, mtime: "1000000000" },
    });
  });

  test("the editor remounted and no other writer, a reload over the unchanged file before Y is read: Y's answer is still to come on that socket, and Y lands once (the control)", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    await remountView(f);
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloY");
  });
});

describe("a resync of an editor that has not taken the shadow in", () => {
  test("the middle a deleted from aaa while the socket was down, then another writer's aBa heard on the redial and refused by the editor: the snapshot that follows keeps the deletion and asks, sending nothing", async () => {
    const f = await setup("aaa");
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    f.view.dispatch({ changes: { from: 1, to: 2 } }); await micro();
    f.authority.take("aBa");
    const refused = refuseNextRemoteUpdate(f.view);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await f.authority.settle();
    expect({ refused: refused(), choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      editor: text(f.view), pushes: sockets.flatMap(s => s.pushes()).length, server: f.authority.text.toString() }).toEqual({
      refused: true, choice: true, reason: "combine", editor: "aa", pushes: 0, server: "aBa",
    });
  });

  test("nothing typed, and another writer's edit refused by the editor: the snapshot repairs the editor with nothing asked or sent (the control)", async () => {
    const f = await setup("aaa");
    releaseDocSession("observer", { immediate: true });
    const refused = refuseNextRemoteUpdate(f.view);
    f.authority.take("aBa");
    await f.socket.drain();
    await redial(f);
    await f.authority.settle();
    expect({ refused: refused(), choice: f.session.firstAttachChoicePending(), editor: text(f.view),
      pushes: sockets.flatMap(s => s.pushes()).length, ...clean() }).toEqual({
      refused: true, choice: false, editor: "aBa", pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("the base a tab names, pinned where a reviewer's mutant survived", () => {
  test("Y taken, Z on the wire, the editor remounted and another writer's edit heard, then a release, the server's object built again from the file and another writer's edit taken there: the tab names Z's base with the object that counted it, so the save meets the conflict", async () => {
    const f = await setup();
    const first = f.authority.epoch;
    await confirmed(f, "Y");
    append(f.view, "Z"); await micro();
    await remountView(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    f.authority = f.authority.replacedBy("hello");
    f.authority.take("hello!");
    server = f.authority;
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloY", version: 1, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloYZ", unsaved: true, server: "hello!", disk: "hello", writes: ["helloYZ"] },
    });
  });

  test("Y taken and not written, the editor unmounted, then a redial that meets a server of the previous release rebuilt with another writer's text: an editor mounted asks, since a server that names no object may not hold Y", async () => {
    const f = await setup("hello", false);
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    unmount(f);
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("hello!");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString() }).toEqual({ choice: true, editor: "helloY", pushes: 0, server: "hello!" });
  });

  test("a session whose first snapshot, of another writer's text the server had not written, the clean tab takes with no editor bound, then the server's write and its closed frame: the tab names that write's file time, so the files route's save writes with no conflict", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const authority = new Authority("hello");
    authority.take("helloY");
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    const judged = { tab: writer().content, ...named() };
    authority.flush(); await socket.drain();
    const written = named().mtime;
    authority.closed = true;
    socket.inbound.push({ type: "closed", reason: "shutdown" });
    await socket.drain();
    expect(session.ownsSaves()).toBe(false);
    writer().content = "helloYZ";
    await save();
    expect({ judged, written, disk: authority.disk, writes: [...writes], dialog: conflictDialog.open }).toEqual({
      judged: { tab: "helloY", saved: "helloY", version: 1, epoch: authority.epoch, mtime: "1000000000" },
      written: "2000000000", disk: "helloYZ", writes: ["helloYZ"], dialog: false,
    });
  });

  test("an empty tab loaded from a live document the server had not written, a save held before the first snapshot, then a release: the tab stays unsaved, since nothing said the empty text is in the file", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "", saved: "" })]);
    const authority = new Authority("");
    authority.disk = "prior bytes";
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(writer(), session);
    await micro();
    authority.open(socket); await socket.drain();
    await save();
    const held = kept();
    releaseDocSession("writer", { immediate: true });
    expect({ held, ended: { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) }, disk: authority.disk }).toEqual({
      held: { line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      ended: { mark: true, unsaved: true }, disk: "prior bytes",
    });
  });
});

describe("a recorded base goes where its text goes", () => {
  test("Z typed while the socket was down and the editor unmounted, then an editor mounted after the redial, which sends Z, and the server's write, then a release: the tab names that write, so a save of the next edit over the files route is taken with no conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    append(f.view, "!"); await micro();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloZ", version: 1, epoch: f.authority.epoch, mtime: "2000000000" },
      saved: { dialog: false, tab: "helloZ!", unsaved: false, server: "helloZ!", disk: "helloZ!", writes: ["helloZ!"] },
    });
  });

  test("the editor unmounted with no push waiting, then the disk's text taken through the resolve route and a release before an editor binds: the tab names the disk's text, so a save of the next edit over the files route is taken with no conflict", async () => {
    const f = await setup();
    unmount(f);
    f.authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const before = sockets.length;
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    const fresh = sockets[before]!;
    f.authority.attach(fresh); await fresh.drain();
    f.socket = fresh;
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null };
    writer().content = "from disk!";
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "from disk", version: 1 },
      saved: { dialog: false, tab: "from disk!", unsaved: false, server: "from disk!", disk: "from disk!", writes: ["from disk!"] },
    });
  });
});

describe("a bind and a resync that ask only where something would be lost", () => {
  test("Z typed while the socket was down and the editor unmounted, another writer's same Z heard on the redial, then an editor mounted: the tab's text is the server's, so it is taken with nothing asked or sent", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority.take("helloZ");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), ...clean() }).toEqual({
      choice: false, editor: "helloZ", pushes: 0, server: "helloZ", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Y typed and taken, not yet written, the socket lost and the server's object built again from the file without Y: the editor, with nothing unconfirmed, keeps Y and the session asks, since the other object lacks text the first took", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, editor: text(f.view),
      tab: writer().content, pushes: f.socket.pushes().length, server: f.authority.text.toString() }).toEqual({
      choice: true, reason: "first_attach", editor: "helloY", tab: "helloY", pushes: 0, server: "hello",
    });
  });

  test("Y typed, taken and written, the socket lost and the server's object built again from the file: the editor takes the new object's text with nothing asked (the control)", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.flush(); await f.socket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("helloY");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, editor: "helloY", pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("the save line a reviewer found untrue", () => {
  const UNCONFIRMED_LAST = "Save unconfirmed: live editing stopped before the server confirmed the last edits. Your text is still in this tab.";

  /// Y sent and taken, another writer's "!" taken after it, and every answer
  /// to the writer lost with its socket.
  async function takenThenLost(f: Fixture) {
    append(f.view, "Y"); await micro();
    f.authority.process(f.socket);
    await f.observerSocket.drain();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain();
    f.authority.lose(f.socket); f.socket.drop();
  }

  test.each([
    ["the editor remounted", async (f: Fixture) => { await remountView(f); }],
    ["the server's log no longer reaching the push's base", async (f: Fixture) => { f.authority.log.length = 0; }],
  ] as const)("Y taken and another writer's edit after it, the answers lost, %s, and a redial whose snapshot holds neither of Y's texts, which asks, then a release: the line says the server has not confirmed the last edits, not that it did not take them", async (_how, before) => {
    const f = await setup();
    await takenThenLost(f);
    await before(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const asked = f.session.firstAttachChoicePending();
    releaseDocSession("writer", { immediate: true });
    expect({ asked, server: f.authority.text.toString(), tab: writer().content, ...kept() }).toEqual({
      asked: true, server: "helloY!", tab: "helloY", line: UNCONFIRMED_LAST, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("against a server of the previous release, Z typed while the socket was down and the editor unmounted, the server closing the next dials past the reconnect grace, then a save: the line says the page is reconnecting, not that it waits for an editor", async () => {
    const f = await setup("hello", false);
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    for (const wait of [500, 1000]) {
      await vi.advanceTimersByTimeAsync(wait);
      last().drop();
    }
    const state = writer().doc?.state;
    await saveTab(writer());
    expect({ state, ...kept() }).toEqual({ state: "degraded", line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true });
  });

  test("Z typed while the socket was down and the editor unmounted, the redial answered and a save held, waiting for an editor, then the socket lost: the line says the page is reconnecting", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await save();
    const waiting = kept().line;
    f.authority.lose(f.socket); f.socket.drop();
    expect({ waiting, ...kept() }).toEqual({
      waiting: SENTENCES.waitingForEditor, line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  /// Y taken and not yet written, the socket lost, Z typed and the editor
  /// unmounted; a save held while the page redials, then the redial answered:
  /// the held save waits for an editor to push Z from.
  async function heldForAnEditor(f: Fixture) {
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    await saving;
    await redial(f);
    expect(kept()).toEqual({ line: SENTENCES.waitingForEditor, unsaved: true, pushUnanswered: false, held: true });
  }

  test("a save held for an editor over text the server has not written, then an editor mounted: Z goes out and the line says the sent edits are being checked, not that the server is writing", async () => {
    const f = await setup();
    await heldForAnEditor(f);
    f.view = mount(writer(), f.session); await micro();
    expect({ pushes: f.socket.pushes().length, ...kept() }).toEqual({
      pushes: 1, line: SENTENCES.checking, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("a save held for an editor, then the tab made read-only and an editor mounted: nothing goes out and the line says nothing was sent because the tab is read-only", async () => {
    const f = await setup();
    await heldForAnEditor(f);
    writer().readMode = true;
    f.view = mount(writer(), f.session); await micro();
    expect({ pushes: f.socket.pushes().length, ...kept() }).toEqual({
      pushes: 0, line: SENTENCES.readOnlyUnsent, unsaved: true, pushUnanswered: false, held: true,
    });
  });
});

describe("Overwrite names the server's text only once it has attached", () => {
  /// Z typed while the socket was down and the editor unmounted, another
  /// writer's "!" taken, then the redial and an editor mounted, which asks.
  async function askedOverAnotherWritersEdit(f: Fixture) {
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority.take("hello!");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    expect(f.session.firstAttachChoicePending()).toBe(true);
  }

  test.each([
    ["the editor's commit fails", (_f: Fixture) => registerPendingEditFlush("writer", () => { throw new Error("editor commit failed"); })],
    ["the editor's history cannot be mapped", (f: Fixture) => {
      const before = f.view.state;
      const update = EditorState.prototype.update;
      const spy = vi.spyOn(EditorState.prototype, "update").mockImplementation(function (this: EditorState, ...specs: TransactionSpec[]) {
        if (this === before && specs.some(spec => spec.changes instanceof ChangeSet)) throw new Error("history mapping refused");
        return update.apply(this, specs);
      });
      return () => spy.mockRestore();
    }],
  ] as const)("Overwrite chosen while %s: the question stays open and the tab goes on naming the base it named before the choice, so after a release the files route's save meets the other writer's edit as a conflict", async (_how, refuse) => {
    const f = await setup();
    const first = f.authority.epoch;
    await askedOverAnotherWritersEdit(f);
    const before = named();
    const restore = refuse(f);
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    const after = { choice: f.session.firstAttachChoicePending(), ...named() };
    restore();
    releaseDocSession("writer", { immediate: true });
    await save();
    expect({ before, after, saved: met(f) }).toEqual({
      before: { saved: "hello", version: 0, epoch: first, mtime: "1000000000" },
      after: { choice: true, saved: "hello", version: 0, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello", writes: ["helloZ"] },
    });
  });
});

describe("the files route as the model server judges a write", () => {
  /// The status the model answers a write with.
  async function status(write: () => Promise<unknown>): Promise<number> {
    try { await write(); return 200; } catch (e) { return e instanceof ApiError ? e.status : -1; }
  }

  test("a live session takes a write of the text it holds, and judges any other in chan-server's order: another object's id, no version (428), another version, no file time (428), then the file time, exact or in whole seconds", async () => {
    const f = await setup();
    const a = f.authority;
    const ns = a.mtimeNs;
    const secs = Math.floor(Number(ns) / 1e9);
    expect({
      equal: await status(() => a.http("hello", null, "object-9", null, null)),
      otherObject: await status(() => a.http("helloX", null, "object-9", null, null)),
      noVersion: await status(() => a.http("helloX", null, a.epoch, ns, null)),
      otherVersion: await status(() => a.http("helloX", 3, a.epoch, null, null)),
      noTime: await status(() => a.http("helloX", 0, a.epoch, null, null)),
      otherTime: await status(() => a.http("helloX", 0, a.epoch, "5000000000", null)),
      otherSeconds: await status(() => a.http("helloX", 0, a.epoch, null, secs + 1)),
      seconds: await status(() => a.http("helloX", 0, a.epoch, null, secs)),
    }).toEqual({ equal: 200, otherObject: 409, noVersion: 428, otherVersion: 409, noTime: 428, otherTime: 409, otherSeconds: 409, seconds: 200 });
  });

  test("the resolve route's reload as chan-server makes it: over the text the session holds, a snapshot to every attachment, after the end of a conflict where one stood; over other text, the file's text as an update, then a flush", async () => {
    const a = new Authority("hello");
    server = a;
    const socket = new Socket("ws://h/api/doc/ws?path=notes%2Fa.md");
    const seen: string[] = [];
    socket.readyState = 1;
    socket.onmessage = e => { seen.push((JSON.parse(e.data) as Frame).type); };
    a.attachments.add(socket);
    await a.resolveReload();
    const unchanged = seen.splice(0);
    a.conflicted = true;
    await a.resolveReload();
    const conflicted = seen.splice(0);
    a.disk = "from disk";
    await a.resolveReload();
    expect({ unchanged, conflicted, changed: seen, text: a.text.toString() }).toEqual({
      unchanged: ["snapshot"], conflicted: ["conflict", "snapshot"], changed: ["updates", "flush"], text: "from disk",
    });
  });

  test("a live session of a server of the previous release reads no object a write or a push names, and names none in its answers", async () => {
    const a = new Authority("hello", 0, false);
    server = a;
    const answer = await a.http("helloX", 0, "object-9", a.mtimeNs, null);
    const socket = new Socket("ws://h/api/doc/ws?path=notes%2Fa.md");
    a.attachments.add(socket);
    socket.readyState = 1;
    socket.send(JSON.stringify({ type: "push", version: 1, epoch: "object-9", updates: [{ clientID: "c", changes: replace("helloX", "helloXY") }] }));
    a.process(socket);
    expect({ epoch: answer.authority_epoch, text: a.text.toString(), frames: socket.inbound.map(fr => fr.type) })
      .toEqual({ epoch: null, text: "helloXY", frames: ["updates", "push-ok"] });
  });

  test("with no session the route writes the file itself: it refuses a file time named that is not the file's, exact or in whole seconds, and takes a write that names none", async () => {
    const f = await setup();
    const a = f.authority;
    const secs = Math.floor(Number(a.mtimeNs) / 1e9);
    expect({
      otherTime: await status(() => a.diskWrite("helloX", "5000000000")),
      otherSeconds: await status(() => a.diskWrite("helloX", null, secs + 1)),
      seconds: await status(() => a.diskWrite("helloX", null, secs)),
      none: await status(() => a.diskWrite("helloXY", null, null)),
    }).toEqual({ otherTime: 409, otherSeconds: 409, seconds: 200, none: 200 });
  });

  test("with no session a write the page bases on a text names that text's hash, which decides alone, as chan-server's disk path judges it: the hash of the file's text with its line ends as LF takes the write whatever file time it names, and another refuses it at the file's own time", async () => {
    const f = await setup();
    const a = f.authority;
    a.closed = true;
    a.disk = "hel\r\nlo";
    const ns = a.mtimeNs;
    expect({
      otherBase: await status(() => api.write("notes/a.md", "helloX", ns, null, 0, "hello")),
      noBase: await status(() => api.write("notes/a.md", "helloX", "5000000000", null, 0)),
      fileBaseOtherTime: await status(() => api.write("notes/a.md", "helloX", "5000000000", null, 0, "hel\nlo")),
      disk: a.disk,
    }).toEqual({ otherBase: 409, noBase: 409, fileBaseOtherTime: 200, disk: "helloX" });
  });
});

describe("a snapshot on the push's own socket that rules the push out settles it", () => {
  /// Y on the wire at hello@0; another writer's "!" taken first, which the
  /// writer's editor takes in, so the tab holds hello!Y; then `rebind` done to
  /// that editor, the server's write, and a reload over the unchanged file,
  /// whose snapshot of hello! reaches Y's socket before Y's stale answer.
  async function ruledOutOnItsSocket(f: Fixture, rebind: (f: Fixture) => Promise<void> | void) {
    append(f.view, "Y"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    await rebind(f);
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    expect({ tab: writer().content, server: f.authority.text.toString(), pushes: f.socket.pushes().length,
      read: f.authority.refused.length }).toEqual({ tab: "hello!Y", server: "hello!", pushes: 1, read: 0 });
  }
  const REBINDS: [name: string, rebind: (f: Fixture) => Promise<void> | void][] = [
    ["the editor still mounted", () => {}],
    ["the editor remounted", remountView],
    ["the editor unmounted with none in its place", unmount],
  ];

  test.each(REBINDS)("%s, then a release before Y's stale answer: no push is left unanswered, and the files route's save writes hello!Y with nothing asked", async (_how, rebind) => {
    const f = await setup();
    await ruledOutOnItsSocket(f, rebind);
    releaseDocSession("writer", { immediate: true });
    const ended = { ...kept(), ...named() };
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { line: null, unsaved: true, pushUnanswered: false, held: false, saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "2000000000" },
      saved: { dialog: false, tab: "hello!Y", unsaved: false, server: "hello!Y", disk: "hello!Y", writes: ["hello!Y"] },
    });
  });

  test.each(REBINDS)("%s, then a release before Y's stale answer and a session that takes the tab again: nothing is asked, Y is sent once more and every copy ends at hello!Y", async (_how, rebind) => {
    const f = await setup();
    await ruledOutOnItsSocket(f, rebind);
    releaseDocSession("writer", { immediate: true });
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session); await micro();
    f.authority.attach(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!Y");
  });

  test("the editor unmounted with none in its place, and the resolve route's Reload pressed in another window over the unchanged file, whose snapshot reaches Y's socket, then the socket lost before Y's stale answer: the save that follows is held with no push left unanswered", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    unmount(f);
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    await f.authority.resolveReload();
    f.authority.lose(f.socket); f.socket.drop();
    await save();
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: "hello!Y", line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("the editor unmounted with none in its place, then the socket lost before Y's stale answer, a save held and a release: no push is left unanswered, and the line says the server did not take the last sent edits", async () => {
    const f = await setup();
    await ruledOutOnItsSocket(f, unmount);
    f.authority.lose(f.socket); f.socket.drop();
    await save();
    const held = kept();
    releaseDocSession("writer", { immediate: true });
    expect({ held, ended: kept() }).toEqual({
      held: { line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true },
      ended: { line: SENTENCES.stoppedUnsent, unsaved: true, pushUnanswered: false, held: false },
    });
  });

  test("Y on the wire and the socket lost, the tab made read-only, the redial's snapshot at Y's base keeping Y in doubt, then another writer's edit and a reload over the unchanged file on that socket: the snapshot settles Y there too, so a release leaves no push unanswered", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.lose(f.socket); f.socket.drop();
    writer().readMode = true;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const kept0 = { pushUnanswered: kept().pushUnanswered, pushes: sockets.flatMap(s => s.pushes()).length };
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    expect({ kept0, tab: writer().content, ...kept() }).toEqual({
      kept0: { pushUnanswered: true, pushes: 1 },
      tab: "hello!Y", line: SENTENCES.stoppedUnsent, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  /// Y on the wire and the editor remounted, another writer's same Y taken
  /// first and written, and a reload over the unchanged file, whose snapshot
  /// of helloY on Y's socket holds the tab's own text.
  async function sameTextOnItsSocket(f: Fixture) {
    append(f.view, "Y"); await micro();
    await remountView(f);
    append(f.observer, "Y"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    expect({ editor: text(f.view), server: f.authority.text.toString(), choice: f.session.firstAttachChoicePending() })
      .toEqual({ editor: "helloY", server: "helloY", choice: false });
  }

  test("the editor remounted and another writer's same Y taken first, a reload over the unchanged file, then the socket lost before Y's stale answer and the redial: no push is left in doubt, so the tab reads clean and a save is answered with nothing written", async () => {
    const f = await setup();
    await sameTextOnItsSocket(f);
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await f.authority.settle();
    await save();
    expect({ writes, pushes: f.authority.accepted.length, ...clean() }).toEqual({
      writes: [], pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloY");
  });

  test("the same, with Y's stale answer read after the snapshot, then the socket lost, Z typed, a save held and a release: the line says the server has not confirmed Z, not that it did not take sent edits", async () => {
    const f = await setup();
    await sameTextOnItsSocket(f);
    f.authority.process(f.socket); await f.socket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: "helloYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });
});

describe("a push ruled out on its own socket by a text the tab's does not descend from", () => {
  /// Y on the wire at hello@0; another writer's "!" taken first and taken in
  /// by the writer's editor, then `rebind` done to that editor; where `undo`,
  /// the other writer deletes its "!" again; then the server's write, a
  /// reload over the unchanged file whose snapshot reaches Y's socket, and
  /// Y's stale answer.
  async function snapshotAfterTheRemount(f: Fixture, rebind: (f: Fixture) => Promise<void> | void, undo: boolean) {
    append(f.view, "Y"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    await rebind(f);
    if (undo) {
      f.observer.dispatch({ changes: { from: 5, to: 6 } }); await micro();
      f.authority.process(f.observerSocket);
      await f.observerSocket.drain(); await f.socket.drain();
    }
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    expect({ tab: writer().content, server: f.authority.text.toString(), stale: f.authority.refused.length })
      .toEqual({ tab: "hello!Y", server: undo ? "hello" : "hello!", stale: 1 });
  }

  test("the editor remounted and the other writer's \"!\" deleted again, so the snapshot holds Y's base text: the session asks which text to keep and sends nothing, so the deletion stands", async () => {
    const f = await setup();
    await snapshotAfterTheRemount(f, remountView, true);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), observer: text(f.observer) }).toEqual({
      choice: true, editor: "hello!Y", pushes: 1, server: "hello", observer: "hello",
    });
  });

  test("the editor unmounted with none in its place and the other writer's \"!\" deleted again, then a release: the tab names the text the editor took in, so the files route's save meets the deletion as a conflict, both texts kept", async () => {
    const f = await setup();
    const first = f.authority.epoch;
    await snapshotAfterTheRemount(f, unmount, true);
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello!", version: 1, epoch: first, mtime: "1000000000" },
      saved: { dialog: true, tab: "hello!Y", unsaved: true, server: "hello", disk: "hello", writes: ["hello!Y"] },
    });
  });

  test("the editor remounted and the other writer's edit left as it was, so the snapshot holds the text the editor took in: the session attaches it and sends Y once more (the control)", async () => {
    const f = await setup();
    await snapshotAfterTheRemount(f, remountView, false);
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, pushes: 2, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!Y");
  });

  test("the editor remounted and the other writer's same Y typed after its \"!\", so the snapshot holds the tab's own text: nothing is asked or sent again", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    await remountView(f);
    append(f.observer, "Y"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length, ...clean() }).toEqual({
      choice: false, editor: "hello!Y", pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!Y");
  });
});

describe("a save the session refuses holds as a held save does", () => {
  /// The writer alone, hello! typed over a saved hello with no editor mounted,
  /// against a session object that holds hello and has not written it: the
  /// file still holds older bytes. The first snapshot leaves the tab's text
  /// waiting for an editor to push it from.
  async function waitingForAnEditor() {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello" })]);
    const authority = new Authority("hello");
    authority.disk = "prior bytes";
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    expect(session.waitingForEditorAttach()).toBe(true);
    return { authority, socket };
  }

  test("a save refused while it waits for an editor, then the edit undone and a release: the tab stays unsaved and says the server has not confirmed writing the document, since the file still holds older bytes", async () => {
    const { authority } = await waitingForAnEditor();
    await save();
    const refused = { ...kept(), mark: writer().unresolvedLiveSave === true };
    writer().content = "hello";
    releaseDocSession("writer", { immediate: true });
    expect({ refused, ended: { ...kept(), mark: writer().unresolvedLiveSave === true }, disk: authority.disk, writes }).toEqual({
      refused: { line: SENTENCES.waitingForEditor, unsaved: true, pushUnanswered: false, held: true, mark: true },
      ended: { line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false, mark: true },
      disk: "prior bytes", writes: [],
    });
  });

  test("the socket lost, then a save refused while it waits for an editor: the line says the page is reconnecting, and the tab is marked unsaved", async () => {
    const { socket } = await waitingForAnEditor();
    socket.drop();
    await saveTab(writer());
    expect({ ...kept(), mark: writer().unresolvedLiveSave === true }).toEqual({
      line: SENTENCES.disconnected, unsaved: true, pushUnanswered: false, held: true, mark: true,
    });
  });

  test("a save refused while it waits for an editor, then an editor mounted: the edit goes out, and the server's write ends the mark", async () => {
    const { authority, socket } = await waitingForAnEditor();
    await save();
    mount(writer(), docSessionFor("writer")!); await micro();
    const bound = { pushes: socket.pushes().length, ...kept() };
    await authority.settle();
    expect({ bound, healed: clean(), disk: authority.disk }).toEqual({
      bound: { pushes: 1, line: SENTENCES.checking, unsaved: true, pushUnanswered: false, held: true },
      healed: { line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached" },
      disk: "hello!",
    });
  });

  test("a save refused while a choice is open, then the edit undone and a release: the tab stays unsaved, since nothing said its text is in the file", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello" })]);
    const authority = new Authority("hello");
    authority.take("helloZ");
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    const asked = session.firstAttachChoicePending();
    await saveTab(writer());
    const refused = { ...kept(), mark: writer().unresolvedLiveSave === true };
    writer().content = "hello";
    releaseDocSession("writer", { immediate: true });
    expect({ asked, refused, ended: { ...kept(), mark: writer().unresolvedLiveSave === true }, writes }).toEqual({
      asked: true,
      refused: { line: SENTENCES.choosing, unsaved: true, pushUnanswered: false, held: true, mark: true },
      ended: { line: SENTENCES.stoppedUnwritten, unsaved: true, pushUnanswered: false, held: false, mark: true },
      writes: [],
    });
  });
});

describe("a tab no editor carries meets another server object without text the first held unwritten", () => {
  /// Y typed and taken, not yet written, then `unbind` done to the writer's
  /// editor, the socket lost and the server's object built again from the
  /// file without Y: the redial's snapshot of hello comes while no editor
  /// carries the tab's text.
  async function rebuiltWithoutY(f: Fixture, unbind: (f: Fixture) => Promise<void>) {
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    await unbind(f);
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
  }
  const UNBINDS: [name: string, unbind: (f: Fixture) => Promise<void>][] = [
    ["none in its place", async f => { unmount(f); }],
    ["one still filling in its place", async f => {
      unmount(f);
      f.view = mountUnfilled(writer(), f.session); await micro();
    }],
  ];

  test.each(UNBINDS)("Y taken and not written, the editor unmounted with %s, the socket lost and the server's object built again from the file without Y: the tab keeps Y and reads unsaved, and the session asks which text to keep", async (_how, unbind) => {
    const f = await setup();
    await rebuiltWithoutY(f, unbind);
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, tab: writer().content,
      server: f.authority.text.toString(), mark: writer().unresolvedLiveSave === true, ...kept() }).toEqual({
      choice: true, reason: "first_attach", tab: "helloY", server: "hello", mark: true, line: SENTENCES.choosing,
      unsaved: true, pushUnanswered: false, held: true,
    });
  });

  test("Y taken and not written, the socket lost, Z typed and the editor unmounted, and the server's object built again from the file without Y: the tab keeps its text past the base it names, and the session asks whether to combine", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null, tab: writer().content,
      mark: writer().unresolvedLiveSave === true }).toEqual({ choice: true, reason: "combine", tab: "helloYZ", mark: true });
  });

  test("Y taken and not written, then deleted again while the socket was down, the editor unmounted and the server's object built again from the file without Y: the tab's text is the new object's, so nothing is asked (the control)", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    unmount(f);
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ choice: f.session.firstAttachChoicePending(), tab: writer().content, mark: writer().unresolvedLiveSave === true })
      .toEqual({ choice: false, tab: "hello", mark: false });
  });

  test.each(UNBINDS)("the same with %s, then a close: the close asks, and keeping the tab keeps Y", async (_how, unbind) => {
    const f = await setup();
    await rebuiltWithoutY(f, unbind);
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    const asked = confirmState.open;
    resolveConfirm(false);
    await closing;
    expect({ asked, open: readTab("writer") !== undefined, tab: readTab("writer")?.content ?? null, writes }).toEqual({
      asked: true, open: true, tab: "helloY", writes: [],
    });
  });

  // The tab names Y, which the first object took and the server then lost,
  // as its base: the file lacks it, so chan-server refuses the save by its
  // base hash and the person chooses, with both texts kept.
  test("the same with none in its place, then the server's closed frame: the tab stays unsaved with Y, and the files route's save meets the file without it as the write conflict", async () => {
    const f = await setup();
    await rebuiltWithoutY(f, UNBINDS[0]![1]);
    await closedByServer(f);
    const ended = { tab: writer().content, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { tab: "helloY", unsaved: true, mark: true },
      saved: { dialog: true, tab: "helloY", unsaved: true, server: "hello", disk: "hello", writes: ["helloY"] },
    });
  });

  test("Y taken and written, the editor unmounted, the socket lost and the server's object built again from the file: the tab takes the new object's text with nothing asked (the control)", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    f.authority.flush(); await f.socket.drain();
    unmount(f);
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("helloY");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ choice: f.session.firstAttachChoicePending(), tab: writer().content, unsaved: isDirty(writer()),
      mark: writer().unresolvedLiveSave === true }).toEqual({ choice: false, tab: "helloY", unsaved: false, mark: false });
  });
});

describe("the end and the attach say what the tab holds", () => {
  test("Z typed while the socket was down and the editor unmounted, another writer's same Z heard on the redial and written, then a release and the server's session gone: the tab names the server's text and reads saved, so the next edit's save is taken with nothing asked", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    f.authority.take("helloZ");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.authority.flush(); await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    f.authority.closed = true;
    const ended = { ...named(), unsaved: isDirty(writer()) };
    writer().content = "helloZ!";
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloZ", version: 1, epoch: f.authority.epoch, mtime: "2000000000", unsaved: false },
      saved: { dialog: false, tab: "helloZ!", unsaved: false, server: "helloZ", disk: "helloZ!", writes: ["helloZ!"] },
    });
  });

  test("X taken and not written, Y refused as a change set that does not fit, another writer's same Y heard, the redial's snapshot taken as the editor's text, then the socket lost, Z typed, a save held and a release: the line says the server has not confirmed Z, not that it did not take sent edits", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "X");
    append(f.view, "Y"); await micro();
    f.socket.outbound.shift();
    f.socket.inbound.push({ type: "error", reason: "bad-changeset", message: "the change set does not fit" });
    await f.socket.drain();
    f.authority.take("helloXY");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const adopted = { editor: text(f.view), choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ adopted, tab: writer().content, ...kept() }).toEqual({
      adopted: { editor: "helloXY", choice: false, pushes: 0 },
      tab: "helloXYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });
});

describe("lines that fail safe, pinned where a reviewer's mutant survived", () => {
  test("nothing typed, another writer's edit refused by the editor, and the server's object built again with the text that edit made: the snapshot repairs the editor with nothing asked or sent, since the new object holds the text the first one held", async () => {
    const f = await setup("aaa");
    releaseDocSession("observer", { immediate: true });
    const refused = refuseNextRemoteUpdate(f.view);
    f.authority.take("aBa");
    await f.socket.drain();
    f.authority = f.authority.replacedBy("aBa");
    server = f.authority;
    await redial(f);
    await f.authority.settle();
    expect({ refused: refused(), choice: f.session.firstAttachChoicePending(), editor: text(f.view),
      pushes: sockets.flatMap(s => s.pushes()).length, ...clean() }).toEqual({
      refused: true, choice: false, editor: "aBa", pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("a session whose first snapshot, of another writer's text the server had not written, the clean tab takes with an editor still filling, then the server's write and its closed frame: the tab names that write's file time, so the files route's save writes with no conflict", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const authority = new Authority("hello");
    authority.take("helloY");
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    mountUnfilled(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    const judged = { tab: writer().content, ...named() };
    authority.flush(); await socket.drain();
    const written = named().mtime;
    authority.closed = true;
    socket.inbound.push({ type: "closed", reason: "shutdown" });
    await socket.drain();
    expect(session.ownsSaves()).toBe(false);
    writer().content = "helloYZ";
    await save();
    expect({ judged, written, disk: authority.disk, writes: [...writes], dialog: conflictDialog.open }).toEqual({
      judged: { tab: "helloY", saved: "helloY", version: 1, epoch: authority.epoch, mtime: "1000000000" },
      written: "2000000000", disk: "helloYZ", writes: ["helloYZ"], dialog: false,
    });
  });
});

describe("the choices, the attach and the end with no editor carrying the text", () => {
  /// `typed` on the wire and the editor unmounted with none in its place,
  /// another writer's `theirs` taken ahead of it and heard, then the push's
  /// stale answer: the session asks over the tab's text.
  async function askedWhileUnbound(f: Fixture, typed: string, theirs: string) {
    append(f.view, typed); await micro();
    unmount(f);
    append(f.observer, theirs); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    expect({ choice: f.session.firstAttachChoicePending(), stale: f.authority.refused.length }).toEqual({ choice: true, stale: 1 });
  }

  test("Y on the wire and the editor unmounted with none in its place, another writer's edit heard and the push's stale answer, then Use server text, Z typed with the socket lost, and a release over the server's unwritten text: the line says the server has not confirmed Z, not that it did not take edits the tab gave up", async () => {
    const f = await setup();
    await askedWhileUnbound(f, "Y", "!");
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    f.authority.lose(f.socket); f.socket.drop();
    writer().content = "hello!Z";
    releaseDocSession("writer", { immediate: true });
    expect({ tab: writer().content, ...kept() }).toEqual({
      tab: "hello!Z", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("\"!\" on the wire and the editor unmounted with none in its place, another writer's \"?\" heard and the push's stale answer, that writer's \"?\" then made \"!\", then Overwrite over equal texts, Z typed with the socket lost, and a release: the line says the server has not confirmed Z, not that it did not take the edits Overwrite left behind", async () => {
    const f = await setup();
    append(f.view, "!"); await micro();
    unmount(f);
    await askedThenMadeEqual(f);
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    f.authority.lose(f.socket); f.socket.drop();
    writer().content = "hello!Z";
    releaseDocSession("writer", { immediate: true });
    expect({ pushes: f.socket.pushes().length, tab: writer().content, ...kept() }).toEqual({
      pushes: 1, tab: "hello!Z", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("Z typed while the socket was down and the editor unmounted, then an editor mounted after the redial, which sends Z, and the server's write, then the socket lost, ! typed and a release: the tab names that write, so the save of ! over the files route is taken with no conflict", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "!"); await micro();
    releaseDocSession("writer", { immediate: true });
    const ended = named();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "helloZ", version: 1, epoch: f.authority.epoch, mtime: "2000000000" },
      saved: { dialog: false, tab: "helloZ!", unsaved: false, server: "helloZ!", disk: "helloZ!", writes: ["helloZ!"] },
    });
  });

  test("the editor unmounted with no push waiting, then the disk's text taken through the resolve route and its snapshot heard, ! typed and a release before an editor binds: the tab names the disk's text, so the save of ! over the files route is taken with no conflict", async () => {
    const f = await setup();
    unmount(f);
    f.authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const before = sockets.length;
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    const fresh = sockets[before]!;
    f.authority.attach(fresh); await fresh.drain();
    f.socket = fresh;
    writer().content = "from disk!";
    releaseDocSession("writer", { immediate: true });
    const ended = { saved: writer().saved ?? null, version: writer().authorityVersion ?? null };
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "from disk", version: 1 },
      saved: { dialog: false, tab: "from disk!", unsaved: false, server: "from disk!", disk: "from disk!", writes: ["from disk!"] },
    });
  });

  test("the disk's text taken through the resolve route, ! typed before the next snapshot and the tab closed: the close's save waits for the snapshot, which takes ! and writes it, and the tab closes with nothing asked", async () => {
    const f = await setup();
    f.authority.disk = "from disk";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const before = sockets.length;
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    // The editor's value sync replaces its text with the tab's.
    f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content } });
    await micro();
    append(f.view, "!"); await micro();
    const fresh = sockets[before]!;
    const closing = closeTab("pane-test", "writer");
    await micro();
    f.authority.attach(fresh); await fresh.drain();
    f.socket = fresh;
    await f.authority.settle();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    await closing;
    expect({ asked, open: readTab("writer") !== undefined, writes, disk: f.authority.disk }).toEqual({
      asked: false, open: false, writes: [], disk: "from disk!",
    });
  });
});

/// The writer's tab as the layout the app shows holds it. While Hybrid Nav is
/// up that layout is the draft, whose panes hold the object the layout holds:
/// the tab an editor mounted then writes is the tab `writer()` reads.
function drafted(): FileTab {
  const node = Object.values(activeLayout().nodes).find(n => n.kind === "leaf" && n.tabs.some(t => t.id === "writer"));
  return (node?.kind === "leaf" ? node.tabs.find(t => t.id === "writer") : undefined) as FileTab;
}

describe("under Hybrid Nav the session reads and replaces the text the person sees", () => {
  /// Hybrid Nav entered over the writer alone, attached at hello; another
  /// writer's "!" taken and heard while the writer's editor carries the text,
  /// so it lands in the tab; where `typed`, the socket lost and Z typed; then
  /// the editor swapped out, with none bound in its place yet.
  async function swappedAfterAPeerEdit(f: Fixture, typed: boolean) {
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    f.authority.take("hello!");
    await f.socket.drain();
    if (typed) {
      f.authority.lose(f.socket); f.socket.drop();
      append(f.view, "Z"); await micro();
    }
    unmount(f);
    expect({ draft: drafted().content, layout: writer().content, ...named() }).toEqual({
      draft: typed ? "hello!Z" : "hello!", layout: typed ? "hello!Z" : "hello!", saved: "hello!", version: 1,
      epoch: f.authority.epoch, mtime: "1000000000",
    });
  }
  /// The other writer's "!" deleted again and the deletion written, heard on
  /// the writer's socket, or on its redial where `typed` lost that socket.
  async function deletedAndWritten(f: Fixture, typed: boolean) {
    f.authority.take("hello");
    f.authority.flush();
    if (typed) {
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
    } else {
      await f.socket.drain();
    }
    expect({ server: f.authority.text.toString(), disk: f.authority.disk, version: f.authority.version, mtime: f.authority.mtimeNs })
      .toEqual({ server: "hello", disk: "hello", version: 2, mtime: "2000000000" });
  }
  const ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["the server's closed frame", closedByServer],
    ["a release", async () => { releaseDocSession("writer", { immediate: true }); }],
  ];

  test.each(ENDS)("another writer's edit taken while the mode is up, the editor swapped out, that edit deleted again and written, then %s and the commit: the tab names the text its own descends from, so its save meets the deletion as a conflict, both texts kept", async (_how, end) => {
    const f = await setup();
    await swappedAfterAPeerEdit(f, false);
    await deletedAndWritten(f, false);
    await end(f);
    const ended = named();
    commitPaneMode();
    const committed = { tab: writer().content, unsaved: isDirty(writer()) };
    await save();
    expect({ ended, committed, saved: met(f) }).toEqual({
      ended: { saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      committed: { tab: "hello!", unsaved: false },
      saved: { dialog: true, tab: "hello!", unsaved: false, server: "hello", disk: "hello", writes: ["hello!"] },
    });
  });

  test.each(ENDS)("another writer's edit taken while the mode is up, the socket lost, Z typed and the editor swapped out, that edit deleted again, written and heard on the redial, then %s and the commit: the tab names the text its own descends from, so its save meets the deletion as a conflict, both texts kept", async (_how, end) => {
    const f = await setup();
    await swappedAfterAPeerEdit(f, true);
    await deletedAndWritten(f, true);
    await end(f);
    const ended = named();
    commitPaneMode();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      saved: { dialog: true, tab: "hello!Z", unsaved: true, server: "hello", disk: "hello", writes: ["hello!Z"] },
    });
  });

  test("another writer's edit taken while the mode is up, the editor swapped out and that edit deleted again, then a release, the commit and a session that takes the tab again: the tab holds nothing of its own past the deletion, so it takes the server's text with nothing asked or sent", async () => {
    const f = await setup();
    await swappedAfterAPeerEdit(f, false);
    f.authority.take("hello");
    await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    commitPaneMode();
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session); await micro();
    f.authority.attach(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), ...clean() }).toEqual({
      choice: false, editor: "hello", pushes: 0, server: "hello", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test.each(ENDS)("another writer's edit taken while the mode is up, the editor swapped out, that edit deleted, made again and written, then %s and the mode cancelled: the tab's text is the server's, so the session's end names the server's text and file time on it, and its save writes that text with nothing asked and loses nothing of the other writer's", async (_how, end) => {
    const f = await setup();
    await swappedAfterAPeerEdit(f, false);
    f.authority.take("hello");
    f.authority.take("hello!");
    f.authority.flush();
    await f.socket.drain();
    await end(f);
    const ended = named();
    cancelPaneMode();
    await save();
    // After the closed frame the files route writes the file itself, under
    // the file time the tab names; the live object takes a text it holds
    // already.
    expect({ ended, saved: met(f) }).toEqual({
      ended: { saved: "hello!", version: 3, epoch: f.authority.epoch, mtime: "2000000000" },
      saved: { dialog: false, tab: "hello!", unsaved: false, server: "hello!", disk: "hello!", writes: ["hello!"] },
    });
  });

  /// Hybrid Nav entered, Y typed, taken and not written,
  /// the editor swapped out, the socket lost and the server's object built
  /// again from the file without Y: the redial's snapshot of hello comes
  /// while no editor carries the tab's text.
  async function rebuiltWithoutYInTheDraft(f: Fixture) {
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    await confirmed(f, "Y");
    unmount(f);
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    expect({ draft: drafted().content, layout: writer().content }).toEqual({ draft: "helloY", layout: "helloY" });
  }

  test("Y typed while the mode is up, taken and not written, the editor swapped out, the socket lost and the server's object built again from the file without Y, then the commit: the tab keeps Y and reads unsaved, and a close asks", async () => {
    const f = await setup();
    await rebuiltWithoutYInTheDraft(f);
    const asked = { choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null };
    commitPaneMode();
    const committed = { tab: writer().content, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true };
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    const closeAsked = confirmState.open;
    resolveConfirm(false);
    await closing;
    expect({ asked, committed, closeAsked, open: readTab("writer") !== undefined, writes, disk: f.authority.disk }).toEqual({
      asked: { choice: true, reason: "first_attach" }, committed: { tab: "helloY", unsaved: true, mark: true },
      closeAsked: true, open: true, writes: [], disk: "hello",
    });
  });

  test("the same, then Use server text chosen before an editor binds, and the commit: the tab shows the new object's text and reads saved", async () => {
    const f = await setup();
    await rebuiltWithoutYInTheDraft(f);
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    const chosen = { draft: drafted().content, layout: writer().content };
    commitPaneMode();
    expect({ chosen, tab: writer().content, ...clean() }).toEqual({
      chosen: { draft: "hello", layout: "hello" }, tab: "hello",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  /// Hybrid Nav entered over the writer alone, the socket lost, Z typed, and
  /// the editor swapped out with none bound in its place: Z is in the tab,
  /// and nothing has carried it to the server.
  async function typedThenSwapped(f: Fixture) {
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    expect({ draft: drafted().content, layout: writer().content }).toEqual({ draft: "helloZ", layout: "helloZ" });
  }

  test("Z typed while the mode is up with the socket down, and the editor swapped out, then the redial and a save: Z counts as unflushed, the save is held waiting for an editor, and an editor bound to the tab sends Z once and the server's write ends the mark", async () => {
    const f = await setup();
    await typedThenSwapped(f);
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const unflushed = isDocUnflushed("writer");
    await save(drafted());
    const held = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true, writes: [...writes] };
    f.view = mount(drafted(), f.session); await micro();
    await f.authority.settle();
    commitPaneMode();
    expect({ unflushed, held, pushes: f.socket.pushes().length, server: f.authority.text.toString(), disk: f.authority.disk,
      editor: text(f.view), ...clean() }).toEqual({
      unflushed: true, held: { line: SENTENCES.waitingForEditor, mark: true, writes: [] },
      pushes: 1, server: "helloZ", disk: "helloZ", editor: "helloZ",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Z typed while the mode is up with the socket down, and the editor swapped out, a save held and a release, then the commit: the tab stays unsaved, and the line says the server has not confirmed Z", async () => {
    const f = await setup();
    await typedThenSwapped(f);
    await save(drafted());
    const waited = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true };
    releaseDocSession("writer", { immediate: true });
    commitPaneMode();
    expect({ waited, tab: writer().content, ...kept(), mark: writer().unresolvedLiveSave === true }).toEqual({
      waited: { line: SENTENCES.disconnected, mark: true },
      tab: "helloZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false, mark: true,
    });
  });

  test("another writer's edit taken while the mode is up, then the editor remounted on the tab by a swap: the editor attaches with nothing asked or sent, and what is typed next goes out once", async () => {
    const f = await setup();
    enterPaneMode();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.view = mount(drafted(), f.session); await micro();
    const bound = { choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    append(f.view, "X"); await micro();
    await f.authority.settle();
    commitPaneMode();
    expect({ bound, pushes: f.socket.pushes().length, ...clean() }).toEqual({
      bound: { choice: false, pushes: 0 }, pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!X");
  });

  test("Hybrid Nav entered over a tab with no session yet, which gets one, and Y typed in its editor before the first snapshot: the snapshot takes Y as the tab's own edit, which goes out once", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    enterPaneMode();
    const authority = new Authority("hello");
    server = authority;
    const session = acquireDocSession(drafted())!;
    const socket = last();
    const view = mount(drafted(), session); await micro();
    append(view, "Y"); await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    commitPaneMode();
    expect({ choice: session.firstAttachChoicePending(), pushes: socket.pushes().length, editor: text(view),
      server: authority.text.toString(), disk: authority.disk, ...clean() }).toEqual({
      choice: false, pushes: 1, editor: "helloY", server: "helloY", disk: "helloY",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Hybrid Nav entered over a tab with no session yet and no editor bound, whose first snapshot holds another writer's edit: the tab takes the server's text, a save then waits for the server's write and not for an editor, and an editor bound to it sends nothing", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    enterPaneMode();
    const authority = new Authority("hello");
    authority.take("hello!");
    server = authority;
    const session = acquireDocSession(drafted())!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    const judged = { draft: drafted().content, layout: writer().content };
    const saving = saveTab(drafted());
    await micro();
    const waiting = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true };
    authority.flush(); await socket.drain();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await saving;
    const saved = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true, writes: [...writes] };
    const view = mount(drafted(), session); await micro();
    await authority.settle();
    commitPaneMode();
    expect({ judged, waiting, saved, editor: text(view), pushes: socket.pushes().length, server: authority.text.toString(),
      ...clean() }).toEqual({
      judged: { draft: "hello!", layout: "hello!" }, waiting: { line: null, mark: false }, saved: { line: null, mark: false, writes: [] },
      editor: "hello!", pushes: 0, server: "hello!",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Y typed while the socket was down, then a redial that meets the server's object built again with another writer's text: the session holds the editor's text and asks, and the commit raises no change from outside", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Y"); await micro();
    f.authority = f.authority.replacedBy("hello!");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const asked = { choice: f.session.firstAttachChoicePending(), draft: drafted().content, layout: writer().content };
    commitPaneMode();
    expect({ asked, committed: { tab: writer().content, external: writer().externalChange === true,
      mark: writer().unresolvedLiveSave === true } }).toEqual({
      asked: { choice: true, draft: "helloY", layout: "helloY" },
      committed: { tab: "helloY", external: false, mark: true },
    });
  });
});

/// The writer in this window and another writer in another window, both
/// attached at hello to one session object. The other writer's tab is in no
/// layout of this page, so this window's Hybrid Nav does not reach it. Where
/// `bound` is false the writer has no editor and its first snapshot has not
/// come. `beside` are tabs in the writer's pane after it.
async function twoWindows(bound = true, beside: Tab[] = []): Promise<Fixture> {
  resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" }), ...beside]);
  const authority = new Authority("hello");
  server = authority;
  const session = acquireDocSession(writer())!;
  const socket = last();
  const elsewhere = fileTab({ id: "elsewhere", mode: "source", content: "hello", saved: "hello" });
  const observerSession = acquireDocSession(elsewhere)!;
  const observerSocket = last();
  const observer = mount(elsewhere, observerSession);
  const view = bound ? mount(writer(), session) : (null as unknown as EditorView);
  await micro();
  authority.attach(observerSocket); await observerSocket.drain();
  if (bound) {
    authority.attach(socket); await socket.drain();
    expect(writer().doc?.state).toBe("attached");
  }
  return { authority, tab: writer(), session, socket, view, observer, observerSocket };
}
/// The other writer's "!", taken by the server and heard by the writer.
async function exclaimedElsewhere(f: Fixture) {
  append(f.observer, "!"); await micro();
  f.authority.process(f.observerSocket);
  await f.observerSocket.drain(); await f.socket.drain();
}
/// What the pane does at either end of Hybrid Nav: it keys the editor's
/// component by tab id, so the component stays and is handed its tab from
/// the layout the app now shows, and the component's value effect applies
/// the tab's text to its editor through `createValueSync`, as `Source.svelte`
/// and `Wysiwyg.svelte` run it. It runs the same whenever the tab's text
/// changes. With collab installed on the editor, a text the effect applies is
/// an edit of the tab's own.
function handedTheShownCopy(view: EditorView) {
  createValueSync().applyExternal(view, drafted().content, { focus: false });
}
const SESSION_ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
  ["the server's closed frame", closedByServer],
  ["a release", async () => { releaseDocSession("writer", { immediate: true }); }],
];

describe("a cancel of Hybrid Nav keeps the text the person sees", () => {
  // The test hook ends the sessions and takes nothing from the tab: what an
  // editor writes while the mode is up is the tab's text.
  test("the sessions reset while the mode is up, Z typed before: the tab holds Z, and Escape keeps it", async () => {
    const f = await twoWindows();
    enterPaneMode();
    append(f.view, "Z"); await micro();
    const typed = drafted().content;
    resetDocSyncForTests();
    cancelPaneMode();
    expect({ typed, tab: writer().content, unsaved: isDirty(writer()) }).toEqual({ typed: "helloZ", tab: "helloZ", unsaved: true });
  });

  test("another writer's edit heard while the mode is up, then Escape: the tab keeps that edit under the base named for it, the editor has nothing to apply, and nothing is pushed, so the server and the other writer keep it", async () => {
    const f = await twoWindows();
    enterPaneMode();
    await exclaimedElsewhere(f);
    const heard = { draft: drafted().content, layout: writer().content, ...named() };
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    const escaped = { tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()), ...named() };
    await f.authority.settle();
    expect({ heard, escaped, pushes: f.socket.pushes().length, ...clean() }).toEqual({
      heard: { draft: "hello!", layout: "hello!", saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      escaped: { tab: "hello!", editor: "hello!", unsaved: false, saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!");
  });

  test("Z typed while the mode is up, its push not answered yet, then Escape: the tab keeps Z as its text past its base and reads unsaved, the editor has nothing to apply, and Z goes out once and stays", async () => {
    const f = await twoWindows();
    enterPaneMode();
    append(f.view, "Z"); await micro();
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    const escaped = { tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()), editor: text(f.view),
      pushes: f.socket.pushes().length };
    await f.authority.settle();
    expect({ escaped, pushes: f.socket.pushes().length, ...clean() }).toEqual({
      escaped: { tab: "helloZ", saved: "hello", unsaved: true, editor: "helloZ", pushes: 1 },
      pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloZ");
  });

  test("the socket lost, Z typed and a save held while the mode is up, then Escape: the tab keeps Z past its base with the unsaved mark, and the redial sends Z once, whose write ends the mark", async () => {
    const f = await twoWindows();
    enterPaneMode();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    // The save's window with no answered socket ends before the redial's
    // dial, made at the backoff, reaches its own bound.
    await save(drafted(), DOC_FLUSH_TIMEOUT_MS + 1);
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    const escaped = { tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()),
      mark: writer().unresolvedLiveSave === true, editor: text(f.view) };
    await redial(f);
    await f.authority.settle();
    expect({ escaped, pushes: f.socket.pushes().length, writes, ...clean() }).toEqual({
      escaped: { tab: "helloZ", saved: "hello", unsaved: true, mark: true, editor: "helloZ" },
      pushes: 1, writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "helloZ");
  });

  test("the first snapshot, holding another writer's edit, judged while the mode is up and no editor is bound, then Escape and an editor bound to the tab: the tab shows the server's text under the base named for it, and the editor attaches with nothing asked or sent", async () => {
    const f = await twoWindows(false);
    await exclaimedElsewhere(f);
    enterPaneMode();
    f.authority.attach(f.socket); await f.socket.drain();
    const judged = { draft: drafted().content, layout: writer().content, ...named() };
    cancelPaneMode();
    const escaped = { tab: writer().content, unsaved: isDirty(writer()), ...named() };
    f.view = mount(writer(), f.session); await micro();
    await f.authority.settle();
    expect({ judged, escaped, choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length,
      ...clean() }).toEqual({
      judged: { draft: "hello!", layout: "hello!", saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      escaped: { tab: "hello!", unsaved: false, saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      choice: false, pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!");
  });

  test("Y taken and not written, the mode entered and the server's object built again without Y, then Use server text chosen with the editor bound and Escape: the tab keeps the text the person chose, and Y is not pushed back", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    enterPaneMode();
    f.authority.lose(f.socket); f.socket.drop();
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const asked = { choice: f.session.firstAttachChoicePending(), draft: drafted().content, layout: writer().content };
    expect(f.session.chooseFirstAttach("reload")).toBe(true);
    await micro();
    const chosen = { draft: drafted().content, layout: writer().content, editor: text(f.view) };
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    await f.authority.settle();
    expect({ asked, chosen, tab: writer().content, editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), disk: f.authority.disk, ...clean() }).toEqual({
      asked: { choice: true, draft: "helloY", layout: "helloY" },
      chosen: { draft: "hello", layout: "hello", editor: "hello" },
      tab: "hello", editor: "hello", pushes: 0, server: "hello", disk: "hello",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test.each(SESSION_ENDS)("another writer's edit taken while the mode is up and written, the editor swapped out, then %s and the mode cancelled: the tab holds that edit under the base the session named for it, so a save writes nothing over that edit", async (_how, end) => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    f.authority.take("hello!");
    await f.socket.drain();
    f.authority.flush(); await f.socket.drain();
    unmount(f);
    await end(f);
    const ended = { layout: writer().content, ...named() };
    cancelPaneMode();
    await save();
    expect({ ended, saved: met(f) }).toEqual({
      ended: { layout: "hello!", saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "2000000000" },
      saved: { dialog: false, tab: "hello!", unsaved: false, server: "hello!", disk: "hello!", writes: ["hello!"] },
    });
  });

  test("a session that named a base on the tab while the mode was up and then ended, and a save of a sibling tab of its file, sent before the mode was entered, that lands after the end and mirrors its text into the tab: Escape keeps the sibling's text and base", async () => {
    const sibling = fileTab({ id: "sibling", mode: "source", content: "hello?", saved: "hello", savedMtimeNs: "2000000000" });
    const f = await twoWindows(true, [sibling]);
    let land!: () => void;
    const landed = new Promise<void>(resolve => { land = resolve; });
    vi.mocked(api.write).mockImplementationOnce(async (_path, content, mtimeNs, mtime, _version, loaded) => {
      await landed;
      return server!.diskWrite(content, mtimeNs ?? null, mtime ?? null, baseSha256(loaded));
    });
    const saving = saveTab(readTab("sibling")!);
    enterPaneMode();
    // The server writes the text it holds: the file's time moves, and the
    // session names it on the tab for the text the editor carries.
    f.authority.dirty = true;
    f.authority.flush();
    await f.socket.drain(); await f.observerSocket.drain();
    const renamed = named();
    await closedByServer(f);
    land(); await saving;
    const mirrored = { draft: drafted().content, layout: writer().content, saved: writer().saved };
    cancelPaneMode();
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ renamed, mirrored, tab: writer().content, unsaved: isDirty(writer()), dialog: conflictDialog.open,
      writes, disk: f.authority.disk }).toEqual({
      renamed: { saved: "hello", version: 0, epoch: f.authority.epoch, mtime: "2000000000" },
      mirrored: { draft: "hello?", layout: "hello?", saved: "hello?" },
      tab: "hello?", unsaved: false, dialog: false, writes: ["hello?"], disk: "hello?",
    });
  });

  test("a tab with no session, which a save of a sibling tab of its file, sent before the mode was entered, wrote while it was up, then Escape: the tab keeps the sibling's text and base, and autosave writes nothing", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" }),
      fileTab({ id: "sibling", mode: "source", content: "hello!", saved: "hello" })]);
    const saving = saveTab(readTab("sibling")!);
    enterPaneMode();
    await saving;
    const mirrored = { draft: drafted().content, layout: writer().content, saved: writer().saved };
    cancelPaneMode();
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ mirrored, tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()), writes }).toEqual({
      mirrored: { draft: "hello!", layout: "hello!", saved: "hello!" },
      tab: "hello!", saved: "hello!", unsaved: false, writes: ["hello!"],
    });
  });

  test("a tab with no session whose text took a change while the mode was up, then Escape: the tab keeps that text over its base and reads unsaved", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    enterPaneMode();
    // What an editor's value write leaves on the tab it shows.
    drafted().content = "helloZ";
    cancelPaneMode();
    expect({ tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()), writes }).toEqual({
      tab: "helloZ", saved: "hello", unsaved: true, writes: [],
    });
  });

  test("a tab whose session stopped for good before the mode was entered, whose text took a change while it was up, then Escape: the tab keeps that text over its base and reads unsaved, as a tab with no session's does", async () => {
    const f = await twoWindows();
    await closedByServer(f);
    enterPaneMode();
    // What an editor's value write leaves on the tab it shows.
    drafted().content = "helloZ";
    cancelPaneMode();
    expect({ tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()), writes }).toEqual({
      tab: "helloZ", saved: "hello", unsaved: true, writes: [],
    });
  });

  const ENDED_IN_THE_MODE = [
    ["taken by the server, then a release before its answer is heard", true,
      async () => { releaseDocSession("writer", { immediate: true }); }],
    ["not read yet, then the server's closed frame", false, closedByServer],
  ] as const;

  test.each(ENDED_IN_THE_MODE)("Z typed while the mode is up, its push %s, then Escape: the tab holds Z, so the editor has nothing to apply and the tab keeps Z, unsaved, with its push unanswered", async (_how, taken, end) => {
    const f = await twoWindows();
    enterPaneMode();
    append(f.view, "Z"); await micro();
    if (taken) f.authority.process(f.socket);
    await end(f);
    const ended = { draft: drafted().content, layout: writer().content, ...named() };
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    expect({ ended, tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()),
      pushUnanswered: writer().unresolvedLivePush === true, server: f.authority.text.toString(), writes }).toEqual({
      ended: { draft: "helloZ", layout: "helloZ", saved: "hello", version: 0, epoch: f.authority.epoch, mtime: "1000000000" },
      tab: "helloZ", editor: "helloZ", unsaved: true, pushUnanswered: true, server: taken ? "helloZ" : "hello", writes: [],
    });
  });

  test("Z typed while the mode is up and taken by the server, then a release before its answer is heard, Escape and a session that takes the tab again: the first snapshot finds Z as the push sent it, so nothing is asked or sent and the tab is clean", async () => {
    const f = await twoWindows();
    enterPaneMode();
    append(f.view, "Z"); await micro();
    f.authority.process(f.socket);
    releaseDocSession("writer", { immediate: true });
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    unmount(f);
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session); await micro();
    f.authority.attach(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length,
      server: f.authority.text.toString(), observer: text(f.observer), ...clean() }).toEqual({
      choice: false, editor: "helloZ", pushes: 0, server: "helloZ", observer: "helloZ",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("a resolution answered while Hybrid Nav is up", () => {
  /// Y taken and not written, then Use disk text over a disk conflict, chosen
  /// with the socket down past its grace and answered after the mode was
  /// entered, then the redial: the tab holds the disk's text, and the editor
  /// shows it. Where `heardFirst`, the mode is entered before the conflict
  /// and another writer's "?" is heard in it, so the session names a base on
  /// the tab before the resolution replaces its text.
  async function diskTextChosenInTheMode(f: Fixture, heardFirst = false) {
    await confirmed(f, "Y");
    if (heardFirst) {
      enterPaneMode();
      append(f.observer, "?"); await micro();
      f.authority.process(f.observerSocket);
      await f.observerSocket.drain(); await f.socket.drain();
      expect({ draft: drafted().content, layout: writer().content, saved: writer().saved }).toEqual({
        draft: "helloY?", layout: "helloY?", saved: "helloY?",
      });
    }
    // Another program wrote the file, and the server could not merge it.
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    // No working channel past the reconnect grace: still dialing.
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    f.authority.lose(f.socket);
    expect(writer().doc?.state).toBe("degraded");
    let answer!: () => void;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() =>
      new Promise(resolve => { answer = () => resolve(f.authority.resolveReload()); }));
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await micro();
    if (!heardFirst) enterPaneMode();
    answer();
    await reloading;
    await micro();
    const answered = { draft: drafted().content, layout: writer().content };
    handedTheShownCopy(f.view); await micro();
    await redial(f);
    await f.authority.settle();
    const redialed = { pushes: f.socket.pushes().length, server: f.authority.text.toString(), disk: f.authority.disk };
    return { answered, redialed };
  }
  /// Another writer's "!" on the disk's text, heard by the writer's editor
  /// and written: the session names that text's base on the tab.
  async function exclaimedOverTheDisksText(f: Fixture) {
    await exclaimedElsewhere(f);
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    expect({ draft: drafted().content, layout: writer().content, ...named() }).toEqual({
      draft: "from disk!", layout: "from disk!", saved: "from disk!", version: f.authority.version, epoch: f.authority.epoch,
      mtime: "3000000000",
    });
  }

  test.each([["Enter", commitPaneMode], ["Escape", cancelPaneMode]] as const)("Use disk text over a disk conflict, chosen with the socket down past its grace and answered after the mode was entered, then the redial and %s: the disk's text reaches the tab the person sees, nothing of the old buffer is pushed, and the tab keeps the disk's text with no change from outside", async (_key, end) => {
    const f = await twoWindows();
    const { answered, redialed } = await diskTextChosenInTheMode(f);
    end();
    handedTheShownCopy(f.view); await micro();
    await f.authority.settle();
    expect({ answered, redialed, tab: writer().content, editor: text(f.view), external: writer().externalChange === true,
      pushes: f.socket.pushes().length, server: f.authority.text.toString(), disk: f.authority.disk, ...clean() }).toEqual({
      answered: { draft: "from disk", layout: "from disk" },
      redialed: { pushes: 0, server: "from disk", disk: "from disk" },
      tab: "from disk", editor: "from disk", external: false,
      pushes: 0, server: "from disk", disk: "from disk",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "from disk");
  });

  test.each([
    ["live", null, false, 3],
    ["live, a base named in the mode before the resolution too", null, true, 4],
    ["stopped by the server's closed frame", closedByServer, false, 3],
  ] as const)("Use disk text answered in the mode, then another writer's edit heard and written, then Escape with the session %s and a save: the tab holds that edit under the base named for it, so nothing pushes or writes the disk's text back over that edit", async (_how, end, heardFirst, version) => {
    const f = await twoWindows();
    await diskTextChosenInTheMode(f, heardFirst);
    await exclaimedOverTheDisksText(f);
    if (end !== null) await end(f);
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    const escaped = { tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()), ...named() };
    await save();
    expect({ escaped, pushes: f.socket.pushes().length, saved: met(f), observer: text(f.observer) }).toEqual({
      escaped: { tab: "from disk!", editor: "from disk!", unsaved: false, saved: "from disk!", version,
        epoch: f.authority.epoch, mtime: "3000000000" },
      pushes: 0,
      saved: { dialog: false, tab: "from disk!", unsaved: false, server: "from disk!", disk: "from disk!",
        writes: end === null ? [] : ["from disk!"] },
      observer: "from disk!",
    });
  });

  test("Use disk text answered in the mode, then another writer's edit heard and written, then Enter: the tab keeps that edit under the base named for it, with no change from outside, and a save leaves it clean with nothing written", async () => {
    const f = await twoWindows();
    await diskTextChosenInTheMode(f);
    await exclaimedOverTheDisksText(f);
    commitPaneMode();
    handedTheShownCopy(f.view); await micro();
    const committed = { tab: writer().content, external: writer().externalChange === true, ...named() };
    await save();
    expect({ committed, pushes: f.socket.pushes().length, writes, ...clean() }).toEqual({
      committed: { tab: "from disk!", external: false, saved: "from disk!", version: 3, epoch: f.authority.epoch,
        mtime: "3000000000" },
      pushes: 0, writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "from disk!");
  });

  test.each([["Escape", cancelPaneMode], ["Enter", commitPaneMode]] as const)("Use disk text answered in the mode, another writer's edit heard and written, the server's closed frame, then another program writes the text the mode was entered with and the tab reloads it, confirmed, then %s: the Reload gives the tab that text and its base, so its save writes that text and no older one over it", async (_key, end) => {
    const f = await twoWindows();
    await diskTextChosenInTheMode(f);
    await exclaimedOverTheDisksText(f);
    await closedByServer(f);
    f.authority.disk = "helloY";
    const mtime = f.authority.touch();
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "helloY", mtime: Number(mtime) / 1e9,
      mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    const reloaded = { draft: drafted().content, layout: writer().content, ...named() };
    end();
    handedTheShownCopy(f.view); await micro();
    const ended = { tab: writer().content, editor: text(f.view), external: writer().externalChange === true };
    await save();
    expect({ reloaded, ended, saved: met(f) }).toEqual({
      reloaded: { draft: "helloY", layout: "helloY", saved: "helloY", version: null, epoch: null, mtime: "4000000000" },
      ended: { tab: "helloY", editor: "helloY", external: false },
      saved: { dialog: false, tab: "helloY", unsaved: false, server: "from disk!", disk: "helloY", writes: ["helloY"] },
    });
  });

  test("another writer's edit heard in the mode, a disk conflict ended by Overwrite disk, whose answer the session takes over the tab's text and whose flush and snapshot name the server's text on the tab, then another writer's edit heard, then Escape: the tab holds that edit under the base named for it, so nothing pushes a removal of that edit", async () => {
    const f = await twoWindows();
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    resolveConfirm(true);
    await overwriting;
    await micro();
    const overwritten = { draft: drafted().content, layout: writer().content, ...named() };
    append(f.observer, "?"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    await f.authority.settle();
    expect({ overwritten, tab: writer().content, editor: text(f.view), pushes: f.socket.pushes().length }).toEqual({
      overwritten: { draft: "hello!", layout: "hello!", saved: "hello!", version: 1, epoch: f.authority.epoch,
        mtime: "3000000000" },
      tab: "hello!?", editor: "hello!?", pushes: 0,
    });
    converged(f, "hello!?");
  });

  test("another writer's edit heard and written in the mode, the server's closed frame, then the tab reloads the file, which holds that edit, then Enter: the tab holds that text under the load's base with no change from outside, and a save writes that text with nothing asked", async () => {
    const f = await twoWindows();
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    await closedByServer(f);
    const mtime = f.authority.mtimeNs;
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "hello!", mtime: Number(mtime) / 1e9,
      mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    commitPaneMode();
    const committed = { tab: writer().content, external: writer().externalChange === true, ...named() };
    await save();
    expect({ committed, saved: met(f) }).toEqual({
      committed: { tab: "hello!", external: false, saved: "hello!", version: null, epoch: null, mtime },
      saved: { dialog: false, tab: "hello!", unsaved: false, server: "hello!", disk: "hello!", writes: ["hello!"] },
    });
  });

  test.each([["Escape", cancelPaneMode], ["Enter", commitPaneMode]] as const)("Use disk text answered in the mode, then Z typed and another writer's edit taken before the redial's snapshot, which asks which text to keep, then %s: the tab keeps Z over the disk's text under the base the resolution gave it, with no change from outside, and Overwrite sends it", async (_key, end) => {
    const f = await twoWindows();
    await confirmed(f, "Y");
    f.authority.disk = "from disk";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    enterPaneMode();
    // No working channel past the reconnect grace: still dialing.
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    f.authority.lose(f.socket);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    const reloading = forceReloadFromDisk("writer");
    await micro();
    resolveConfirm(true);
    await reloading;
    await micro();
    handedTheShownCopy(f.view); await micro();
    const answered = { draft: drafted().content, layout: writer().content, ...named() };
    append(f.view, "Z"); await micro();
    await exclaimedElsewhere(f);
    await redial(f);
    const asked = { choice: f.session.firstAttachChoicePending(), draft: drafted().content, layout: writer().content };
    end();
    handedTheShownCopy(f.view); await micro();
    const ended = { tab: writer().content, editor: text(f.view), external: writer().externalChange === true, ...named() };
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    await f.authority.settle();
    expect({ answered, asked, ended, server: f.authority.text.toString(), editor: text(f.view), ...clean() }).toEqual({
      answered: { draft: "from disk", layout: "from disk", saved: "from disk", version: 2, epoch: f.authority.epoch,
        mtime: "2000000000" },
      asked: { choice: true, draft: "from diskZ", layout: "from diskZ" },
      ended: { tab: "from diskZ", editor: "from diskZ", external: false, saved: "from disk", version: 2,
        epoch: f.authority.epoch, mtime: "2000000000" },
      server: "from diskZ", editor: "from diskZ",
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });
});

describe("a tmux window's commit, which keeps the layout as a cancel does", () => {
  /// The writer beside a terminal that shows a tmux pane: in this window the
  /// commit keeps the layout, and tmux's next layout shows what the draft
  /// staged.
  const tmuxPane = () => terminalTab({ id: "tmux-1", terminalSessionId: "tmux-session", tmuxPane: { connection: 1, pane: "%1" } });

  test("another writer's edit heard while the mode is up, then Enter: the tab keeps that edit under the base named for it, the editor has nothing to apply, and nothing is pushed, so the server and the other writer keep that edit", async () => {
    const f = await twoWindows(true, [tmuxPane()]);
    enterPaneMode();
    await exclaimedElsewhere(f);
    const heard = { draft: drafted().content, layout: writer().content, ...named() };
    commitPaneMode();
    handedTheShownCopy(f.view); await micro();
    const committed = { tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()), ...named() };
    await f.authority.settle();
    expect({ heard, committed, pushes: f.socket.pushes().length, ...clean() }).toEqual({
      heard: { draft: "hello!", layout: "hello!", saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "1000000000" },
      committed: { tab: "hello!", editor: "hello!", unsaved: false, saved: "hello!", version: 1, epoch: f.authority.epoch,
        mtime: "1000000000" },
      pushes: 0, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!");
  });

  test.each(SESSION_ENDS)("another writer's edit heard and written, then %s while the mode is up and autosave due in it, then Enter: the tab shows that edit, clean, so autosave writes nothing while the mode is up or after Enter", async (_how, end) => {
    const f = await twoWindows(true, [tmuxPane()]);
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    await end(f);
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const during = { writes: [...writes], disk: f.authority.disk };
    commitPaneMode();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ during, tab: writer().content, unsaved: isDirty(writer()), writes, disk: f.authority.disk,
      observer: text(f.observer) }).toEqual({
      during: { writes: [], disk: "hello!" },
      tab: "hello!", unsaved: false, writes: [], disk: "hello!", observer: "hello!",
    });
  });

  test("a JSON tab in pretty mode, which no session carries, edited while the mode is up, then Enter: the tab keeps the edit the mode showed, unsaved over the base it had", async () => {
    resetLayout([fileTab({ id: "writer", path: "notes/a.json", fileKind: "text", mode: "pretty", content: '{"a":1}',
      saved: '{"a":1}' }), tmuxPane()]);
    enterPaneMode();
    // The tree editor writes the tab its pane hands it: the one the mode shows.
    drafted().content = '{"a":2}';
    const shown = drafted().content;
    commitPaneMode();
    expect({ shown, tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()) }).toEqual({
      shown: '{"a":2}', tab: '{"a":2}', saved: '{"a":1}', unsaved: true,
    });
  });

  test.each([
    ["before", "hello"],
    ["after", "helloZ"],
  ] as const)("another writer's edit heard, the socket lost and the session released while the mode is up, Z typed %s a Reload that reads the file, then Enter: the tab holds the text the mode showed (%s), over the read's base", async (when, kept) => {
    const f = await twoWindows(true, [tmuxPane()]);
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.socket.drop();
    const typeZ = async () => { append(f.view, "Z"); await micro(); };
    if (when === "before") await typeZ();
    releaseDocSession("writer", { immediate: true });
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 1, mtime_ns: "1000000000",
      writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    await reloadTabFromDisk("writer");
    handedTheShownCopy(f.view); await micro();
    if (when === "after") await typeZ();
    const shown = { tab: drafted().content, editor: text(f.view) };
    commitPaneMode();
    handedTheShownCopy(f.view); await micro();
    const committed = { tab: writer().content, editor: text(f.view), saved: writer().saved, unsaved: isDirty(writer()) };
    expect({ shown, committed, enterKeptIt: committed.tab === shown.tab }).toEqual({
      shown: { tab: kept, editor: kept },
      committed: { tab: kept, editor: kept, saved: "hello", unsaved: kept !== "hello" },
      enterKeptIt: true,
    });
  });
});

describe("a classic save while Hybrid Nav is up runs as it does outside it", () => {
  test.each(SESSION_ENDS)("another writer's edit taken by the bound editor and written, then %s while the mode is up: the tab holds that edit, clean, so autosave writes nothing while the mode is up or after Enter", async (_how, end) => {
    const f = await twoWindows();
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    await end(f);
    const ended = { layout: writer().content, unsaved: isDirty(writer()), ...named() };
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const during = { writes: [...writes], disk: f.authority.disk, server: f.authority.text.toString() };
    commitPaneMode();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ ended, during, tab: writer().content, unsaved: isDirty(writer()), writes, disk: f.authority.disk,
      observer: text(f.observer) }).toEqual({
      ended: { layout: "hello!", unsaved: false, saved: "hello!", version: 1, epoch: f.authority.epoch, mtime: "2000000000" },
      during: { writes: [], disk: "hello!", server: "hello!" },
      tab: "hello!", unsaved: false, writes: [], disk: "hello!", observer: "hello!",
    });
  });

  test.each([["Enter", commitPaneMode], ["Escape", cancelPaneMode]] as const)("a tab with no session, unsaved before the mode, whose autosave falls due while it is up: the save writes the tab's text then, and %s writes nothing more", async (_key, end) => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello" })]);
    enterPaneMode();
    scheduleAutosave("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const during = { writes: [...writes], unsaved: isDirty(writer()) };
    end();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ during, writes, tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()) }).toEqual({
      during: { writes: ["hello!"], unsaved: false }, writes: ["hello!"], tab: "hello!", saved: "hello!", unsaved: false,
    });
  });

  test("a tab with no session, unsaved, closed while the mode is up: the close saves the tab's text and closes the tab, with nothing asked or said", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello" })]);
    const notice = vi.spyOn(notifications, "notify");
    enterPaneMode();
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    await closing;
    expect({ open: readTab("writer") !== undefined, asked: confirmState.open, writes, notices: notice.mock.calls }).toEqual({
      open: false, asked: false, writes: ["hello!"], notices: [],
    });
  });
});

describe("a save a session's end hands to the classic path while Hybrid Nav is up", () => {
  test.each(SESSION_ENDS)("the first snapshot, holding another writer's edit, judged with no editor bound while the mode is up, a save waiting on the server's write, then %s before it lands: the file holds the text the tab shows while the mode is up, which the server's closing write put there or the classic path writes, and Enter writes nothing more", async (how, end) => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    enterPaneMode();
    const authority = new Authority("hello");
    authority.take("hello!");
    server = authority;
    const session = acquireDocSession(drafted())!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    const f = { authority, tab: writer(), session, socket } as Fixture;
    const saving = saveTab(drafted());
    await micro();
    await end(f);
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    await saving;
    const during = { writes: [...writes], server: authority.text.toString(), disk: authority.disk,
      mark: writer().unresolvedLiveSave === true };
    // The server's closed frame comes after its closing write, which answers
    // the save; a release leaves the save to the files route.
    const released = how === "a release";
    commitPaneMode();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ during, tab: writer().content, unsaved: isDirty(writer()), writes, server: authority.text.toString(),
      disk: authority.disk }).toEqual({
      during: { writes: released ? ["hello!"] : [], server: "hello!", disk: "hello!", mark: false },
      tab: "hello!", unsaved: false, writes: released ? ["hello!"] : [], server: "hello!", disk: "hello!",
    });
  });

  test("Z typed while the socket was down in the mode and the editor swapped out, a save waiting, then a release: the classic path writes Z while the mode is up, which ends the mark, and Enter writes nothing more", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    unmount(f);
    const saving = saveTab(drafted());
    await micro();
    releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    await saving;
    const during = { writes: [...writes], mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) };
    commitPaneMode();
    const committed = { tab: writer().content, mark: writer().unresolvedLiveSave === true };
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ during, committed, tab: writer().content, writes, disk: f.authority.disk,
      mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) }).toEqual({
      during: { writes: ["helloZ"], mark: false, unsaved: false }, committed: { tab: "helloZ", mark: false },
      tab: "helloZ", writes: ["helloZ"], disk: "helloZ", mark: false, unsaved: false,
    });
  });

  test.each([["live", false], ["released after it", true]] as const)("another writer's edit heard and written while the mode is up, then Escape with the session %s and a save: the tab keeps that edit, and nothing writes the text the mode was entered with", async (_how, released) => {
    const f = await twoWindows();
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    if (released) releaseDocSession("writer", { immediate: true });
    await save();
    expect({ tab: writer().content, unsaved: isDirty(writer()), writes, server: f.authority.text.toString(),
      disk: f.authority.disk, observer: text(f.observer) }).toEqual({
      tab: "hello!", unsaved: false, writes: released ? ["hello!"] : [], server: "hello!", disk: "hello!", observer: "hello!",
    });
  });
});

describe("the unsaved mark at the server's closed frame after silence", () => {
  test("the socket lost, a redial greeted and silent past the snapshot bound, a save held, then the next redial greeted and closed with no snapshot: the mark stays, the tab reads unsaved, and the line says the server has not confirmed writing the text", async () => {
    const f = await setup();
    f.authority.lose(f.socket); f.socket.drop();
    // Another program replaced the file meanwhile.
    f.authority.disk = "replaced";
    await vi.advanceTimersByTimeAsync(500);
    const silent = last();
    expect(silent).not.toBe(f.socket);
    f.authority.open(silent); await silent.drain();
    await vi.advanceTimersByTimeAsync(DOC_SNAPSHOT_TIMEOUT_MS);
    await save(writer(), DOC_FLUSH_TIMEOUT_MS + 1);
    const before = { mark: writer().unresolvedLiveSave === true, line: writer().saveError ?? null };
    const closing = last();
    expect({ another: closing !== silent, dialing: closing.readyState }).toEqual({ another: true, dialing: 0 });
    f.authority.open(closing); await closing.drain();
    closing.inbound.push({ type: "closed", reason: "storage-reset" });
    await closing.drain();
    expect({ before, after: { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()),
      line: writer().saveError ?? null } }).toEqual({
      before: { mark: true, line: SENTENCES.timedOut },
      after: { mark: true, unsaved: true, line: SENTENCES.stoppedUnwritten },
    });
  });
});

describe("a stale answer that names a version the session has not heard", () => {
  /// Y typed and sent, then taken back out in the editor, which is swapped
  /// out: the tab's text is the shadow's again, with Y's push unanswered.
  async function sentThenTakenBack(f: Fixture) {
    append(f.view, "Y"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    unmount(f);
    expect(writer().content).toBe("hello");
  }

  test("Y sent and taken back out, the editor swapped out, then the stale answer, a save and silence: the save is not answered as written and the mark stays", async () => {
    const f = await setup();
    await sentThenTakenBack(f);
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ type: "push-stale", version: 1, epoch: f.authority.epoch });
    await f.socket.drain();
    f.authority.lose(f.socket);
    await save();
    expect({ writes, mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()),
      choice: f.session.firstAttachChoicePending(), socket: f.socket.readyState, line: writer().saveError ?? null }).toEqual({
      writes: [], mark: true, unsaved: true, choice: true, socket: 1, line: SENTENCES.choosing,
    });
  });

  test("a held save's mark standing, Y sent and taken back out with the editor bound, the stale answer, then a release before the update it names: the end keeps the mark, since the server's last word is still on its way", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.socket.outbound.length = 0;
    // The server never reads the push and relays a peer's caret, so the cap
    // ends the save's wait with the mark set.
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "cursor", id: 8, w: "another-window", anchor: 0, head: 0, version: 0 });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await saving;
    expect(writer().unresolvedLiveSave).toBe(true);
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    f.socket.inbound.push({ type: "push-stale", version: 1, epoch: f.authority.epoch });
    await f.socket.drain();
    const latched = { editor: text(f.view), mark: writer().unresolvedLiveSave === true };
    releaseDocSession("writer", { immediate: true });
    expect({ latched, mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) }).toEqual({
      latched: { editor: "hello", mark: true }, mark: true, unsaved: true,
    });
  });

  test("a held save's mark standing, Y sent and taken back out, the editor swapped out, the stale answer, then the update it names and an editor bound: the mark stands through the wait, and the session asks which text to keep rather than replace the tab's", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.socket.outbound.length = 0;
    // The server never reads the push and relays a peer's caret, so the cap
    // ends the save's wait with the mark set.
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "cursor", id: 8, w: "another-window", anchor: 0, head: 0, version: 0 });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await saving;
    expect(writer().unresolvedLiveSave).toBe(true);
    f.view.dispatch({ changes: { from: 5, to: 6 } }); await micro();
    unmount(f);
    // Another writer's "?" was taken first; its update comes after the answer.
    f.socket.inbound.push({ type: "push-stale", version: 1, epoch: f.authority.epoch });
    await f.socket.drain();
    const markAtLatch = writer().unresolvedLiveSave === true;
    f.authority.take("hello?");
    await f.socket.drain();
    f.view = mount(writer(), f.session); await micro();
    expect({ markAtLatch, choice: f.session.firstAttachChoicePending(), editor: text(f.view), tab: writer().content,
      pushes: f.socket.pushes().length, server: f.authority.text.toString() }).toEqual({
      markAtLatch: true, choice: true, editor: "hello", tab: "hello", pushes: 1, server: "hello?",
    });
  });
});

describe("an attach, a snapshot and a push's answer, pinned where a reviewer's mutant survived", () => {
  test("Y sent, the editor remounted and still filling, then another writer's deletion of the whole text heard and Y's stale answer: the session holds the tab's text and asks, names no empty text as the base, and the filled editor sends nothing", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.view = mount(writer(), f.session, ""); await micro();
    f.observer.dispatch({ changes: { from: 0, to: f.observer.state.doc.length } }); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    const judged = { choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      saved: writer().saved };
    createValueSync().applyExternal(f.view, writer().content, { focus: false }); await micro();
    await f.authority.settle();
    expect({ judged, editor: text(f.view), tab: writer().content, pushes: f.socket.pushes().length,
      server: f.authority.text.toString() }).toEqual({
      judged: { choice: true, reason: "combine", saved: "hello" }, editor: "helloY", tab: "helloY", pushes: 1, server: "",
    });
  });

  test("Y refused, another writer's same Y taken, then a snapshot of that text while the editor's commit fails: the session asks, and a release still says the server did not take the tab's last sent edits", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.socket.outbound.length = 0;
    f.socket.inbound.push({ type: "error", reason: "bad-changeset", message: "the change set does not fit" });
    await f.socket.drain();
    f.authority.lose(f.socket);
    f.authority.take("helloY");
    await f.observerSocket.drain();
    const unregister = registerPendingEditFlush("writer", () => { throw new Error("the commit failed"); });
    try {
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
    } finally {
      unregister();
    }
    const asked = { choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null };
    releaseDocSession("writer", { immediate: true });
    expect({ asked, line: writer().saveError ?? null }).toEqual({
      asked: { choice: true, reason: "commit" }, line: SENTENCES.stoppedUnsent,
    });
  });

  test("a save the cap ended while a push got no answer, then the push's late answer: the line stops saying the sent edits are being checked", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const saving = saveTab(writer());
    for (let elapsed = 0; elapsed < DOC_FLUSH_CAP_MS; elapsed += 2000) {
      f.socket.inbound.push({ type: "cursor", id: 8, w: "another-window", anchor: 0, head: 0, version: 0 });
      await f.socket.drain();
      await vi.advanceTimersByTimeAsync(2000);
    }
    await saving;
    const capped = writer().saveError ?? null;
    while (f.socket.outbound.length) f.authority.process(f.socket);
    await f.socket.drain();
    expect({ capped, answered: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true }).toEqual({
      capped: SENTENCES.checking, answered: SENTENCES.waitingForDisk, mark: true,
    });
  });
});

describe("the save line after a push's answer and while a socket connects", () => {
  test("Y on the wire and the editor unmounted with none in its place, another writer's edit heard and written, a reload over the unchanged file whose snapshot on Y's socket asks, then Overwrite chosen and a save refused for want of an editor before Y's stale answer: the line says the server is being checked while Y flies, and waits for the editor once Y is answered", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    unmount(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.reloadUnchanged();
    await f.observerSocket.drain(); await f.socket.drain();
    expect(f.session.firstAttachChoicePending()).toBe(true);
    await overwriteOverObserver(f);
    await saveTab(writer());
    const whileFlying = writer().saveError ?? null;
    f.authority.process(f.socket); await f.socket.drain();
    expect({ whileFlying, answered: writer().saveError ?? null, stale: f.authority.refused.length,
      mark: writer().unresolvedLiveSave === true }).toEqual({
      whileFlying: SENTENCES.checking, answered: SENTENCES.waitingForEditor, stale: 1, mark: true,
    });
  });

  /// Y sent, its socket lost while the server still holds Y unread, and the
  /// redial's snapshot at Y's base, after which the editor sends Y again
  /// unless the tab is read-only; then the server reads Y from the lost
  /// socket, where it lands, and echoes it on the new socket.
  async function landedLate(f: Fixture, readOnly: boolean) {
    releaseDocSession("observer", { immediate: true });
    append(f.view, "Y"); await micro();
    const lost = f.socket;
    lost.drop();
    if (readOnly) writer().readMode = true;
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const resent = f.socket.pushes().length;
    f.authority.process(lost);
    await f.socket.drain();
    expect({ resent, server: f.authority.text.toString(), editor: text(f.view) })
      .toEqual({ resent: readOnly ? 0 : 1, server: "helloY", editor: "helloY" });
  }

  test("Y landing late from its lost socket and echoed on the new one, the resend answered stale, then the socket lost, Z typed, a save held and a release: the line says the server has not confirmed Z, not that it did not take sent edits", async () => {
    const f = await setup();
    await landedLate(f, false);
    f.authority.process(f.socket); await f.socket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ stale: f.authority.refused.length, tab: writer().content, ...kept() }).toEqual({
      stale: 1, tab: "helloYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("the same with the tab made read-only, so Y is not sent again, then Z typed, a reload over the unchanged file on the new socket after Y landed, and a release: the snapshot settles a batch whose echo came under text past its own, so the line says the server has not confirmed Z", async () => {
    const f = await setup();
    await landedLate(f, true);
    append(f.view, "Z"); await micro();
    f.authority.flush(); await f.socket.drain();
    f.authority.reloadUnchanged(); await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    expect({ pushes: sockets.flatMap(s => s.pushes()).length, tab: writer().content, ...kept() }).toEqual({
      pushes: 1, tab: "helloYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test.each([
    ["holds text it has not written", "prior bytes"],
    ["has written its text", "hello"],
  ] as const)("against a server of the previous release whose session %s, a save refused while the tab's text waits for an editor, then the socket lost and a redial still connecting: the line says the page is reconnecting", async (_how, disk) => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello" })]);
    const authority = new Authority("hello", 0, false);
    authority.disk = disk;
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    await micro();
    authority.attach(socket); await socket.drain();
    expect(session.waitingForEditorAttach()).toBe(true);
    socket.drop();
    await saveTab(writer());
    const refused = writer().saveError ?? null;
    await vi.advanceTimersByTimeAsync(500);
    expect({ refused, connecting: last() !== socket && last().readyState === 0, line: writer().saveError ?? null,
      mark: writer().unresolvedLiveSave === true }).toEqual({
      refused: SENTENCES.disconnected, connecting: true, line: SENTENCES.disconnected, mark: true,
    });
  });

  test("Y on the wire and the editor unmounted, Y refused as a change set that does not fit, the redial's snapshot without Y, then another writer's same Y heard and an editor mounted, the socket lost, Z typed, a save held and a release: the attach over the server's text leaves no edit unsent, so the line says the server has not confirmed Z", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    append(f.view, "Y"); await micro();
    unmount(f);
    f.socket.outbound.shift();
    f.socket.inbound.push({ type: "error", reason: "bad-changeset", message: "the change set does not fit" });
    await f.socket.drain();
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    f.authority.take("helloY");
    await f.socket.drain();
    f.view = mount(writer(), f.session); await micro();
    const attached = { choice: f.session.firstAttachChoicePending(), editor: text(f.view), pushes: f.socket.pushes().length };
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ attached, tab: writer().content, ...kept() }).toEqual({
      attached: { choice: false, editor: "helloY", pushes: 0 },
      tab: "helloYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("X taken and not written, Y refused as a change set that does not fit, the editor unmounted, another writer's same Y heard on the redial while no editor carries the tab's text, then the socket lost, Z typed, a save held and a release: the line says the server has not confirmed Z, not that it did not take sent edits", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "X");
    append(f.view, "Y"); await micro();
    f.socket.outbound.shift();
    f.socket.inbound.push({ type: "error", reason: "bad-changeset", message: "the change set does not fit" });
    await f.socket.drain();
    unmount(f);
    f.authority.take("helloXY");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const adopted = { tab: writer().content, choice: f.session.firstAttachChoicePending(), pushes: f.socket.pushes().length };
    f.authority.lose(f.socket); f.socket.drop();
    writer().content = "helloXYZ";
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ adopted, tab: writer().content, ...kept() }).toEqual({
      adopted: { tab: "helloXY", choice: false, pushes: 0 },
      tab: "helloXYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });
});

describe("another writer's same edit leaves the tab nothing to ask", () => {
  /// Y on the wire and the editor unmounted with none in its place, then
  /// another writer's same Y taken first, heard and written: the tab, the
  /// server and the file all hold helloY while Y waits for its answer.
  async function sameEditWhileUnbound(f: Fixture) {
    append(f.view, "Y"); await micro();
    unmount(f);
    append(f.observer, "Y"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    expect({ tab: writer().content, server: f.authority.text.toString(), disk: f.authority.disk, stale: f.authority.refused.length })
      .toEqual({ tab: "helloY", server: "helloY", disk: "helloY", stale: 0 });
  }

  test("Y on the wire and the editor unmounted, another writer's same Y heard and written, then a save whose wait ends in silence and the redial: nothing is asked, and the server's write ends the mark", async () => {
    const f = await setup();
    await sameEditWhileUnbound(f);
    await save();
    const held = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true };
    f.authority.lose(f.socket);
    await redial(f);
    await f.authority.settle();
    expect({ held, choice: f.session.firstAttachChoicePending(), writes, ...clean() }).toEqual({
      held: { line: SENTENCES.timedOut, mark: true }, choice: false, writes: [],
      line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Y on the wire and the editor unmounted, another writer's same Y heard, the server's write of it failing once and then landing, then Y's stale answer: the mark the write error left ends with that answer, so the tab reads saved", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    unmount(f);
    append(f.observer, "Y"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.failing = "disk full";
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    const failed = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true };
    f.authority.failing = null;
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    const written = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true, disk: f.authority.disk };
    f.authority.process(f.socket); await f.socket.drain();
    expect({ failed, written, stale: f.authority.refused.length, choice: f.session.firstAttachChoicePending(), writes,
      ...clean() }).toEqual({
      failed: { line: "the server could not write it (disk full)", mark: true },
      written: { line: null, mark: true, disk: "helloY" },
      stale: 1, choice: false, writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the same with Y's stale answer heard while the save waits: nothing is asked, and the save is answered with nothing written", async () => {
    const f = await setup();
    await sameEditWhileUnbound(f);
    const saving = saveTab(writer());
    await micro();
    f.authority.process(f.socket); await f.socket.drain();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await saving;
    expect({ stale: f.authority.refused.length, choice: f.session.firstAttachChoicePending(), writes, ...clean() }).toEqual({
      stale: 1, choice: false, writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("the same, then the socket dropped before Y's answer: at the redial nothing is asked and no push is in doubt, and the tab reads unsaved until the server's answer, which ends the mark", async () => {
    const f = await setup();
    await sameEditWhileUnbound(f);
    f.authority.lose(f.socket); f.socket.drop();
    const dropped = { mark: writer().unresolvedLiveSave === true, pushUnanswered: writer().unresolvedLivePush === true };
    await vi.advanceTimersByTimeAsync(500);
    const dialing = { dialing: last() !== f.socket && last().readyState === 0, choice: f.session.firstAttachChoicePending(),
      line: writer().saveError ?? null, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
      pushUnanswered: writer().unresolvedLivePush === true };
    await redial(f);
    await f.authority.settle();
    expect({ dropped, dialing, writes, ...clean() }).toEqual({
      dropped: { mark: true, pushUnanswered: true },
      dialing: { dialing: true, choice: false, line: SENTENCES.disconnected, unsaved: true, mark: true, pushUnanswered: false },
      writes: [], line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("Y on the wire and the editor unmounted, another writer's same Y heard and not yet written, then Y's stale answer, the socket lost, Z typed, a save held and a release: the line says the server has not confirmed Z, not that it did not take sent edits", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    unmount(f);
    append(f.observer, "Y"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    const answered = { choice: f.session.firstAttachChoicePending(), stale: f.authority.refused.length };
    f.authority.lose(f.socket); f.socket.drop();
    writer().content = "helloYZ";
    await save();
    releaseDocSession("writer", { immediate: true });
    expect({ answered, tab: writer().content, ...kept() }).toEqual({
      answered: { choice: false, stale: 1 },
      tab: "helloYZ", line: SENTENCES.stoppedUnpushed, unsaved: true, pushUnanswered: false, held: false,
    });
  });

  test("Y on the wire under Hybrid Nav, the editor swapped out and another writer's same Y heard and written, then Y's stale answer and the commit: nothing is asked, and the tab reads saved", async () => {
    const f = await setup();
    enterPaneMode();
    append(f.view, "Y"); await micro();
    unmount(f);
    append(f.observer, "Y"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.flush(); await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    const answered = { choice: f.session.firstAttachChoicePending(), stale: f.authority.refused.length,
      draft: drafted().content, layout: writer().content };
    commitPaneMode();
    expect({ answered, tab: writer().content, ...clean() }).toEqual({
      answered: { choice: false, stale: 1, draft: "helloY", layout: "helloY" },
      tab: "helloY", line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
  });

  test("\"!\" on the wire and the editor remounted, another writer's same \"!\" heard first and the push answered stale: nothing is asked, and the remounted editor attaches with nothing to send", async () => {
    const f = await setup();
    append(f.view, "!"); await micro();
    await remountView(f);
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket);
    await f.observerSocket.drain(); await f.socket.drain();
    f.authority.process(f.socket); await f.socket.drain();
    await f.authority.settle();
    expect({ choice: f.session.firstAttachChoicePending(), stale: f.authority.refused.length, pushes: f.socket.pushes().length,
      ...clean() }).toEqual({
      choice: false, stale: 1, pushes: 1, line: null, unsaved: false, mark: false, pushUnanswered: false, state: "attached",
    });
    converged(f, "hello!");
  });
});

describe("the unbound hold's question, pinned where a reviewer's mutant survived", () => {
  test("Y taken and not written, another writer's edit refused by the editor, the editor unmounted with that update not taken in, and the server's object built again from the file without Y: the unbind proved no base, so the session asks whether to combine", async () => {
    const f = await setup();
    releaseDocSession("observer", { immediate: true });
    await confirmed(f, "Y");
    const refused = refuseNextRemoteUpdate(f.view);
    f.authority.take("helloY!");
    await f.socket.drain();
    unmount(f);
    f.authority = f.authority.replacedBy("hello");
    server = f.authority;
    await redial(f);
    expect({ refused: refused(), choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null,
      tab: writer().content, saved: writer().saved ?? null, mark: writer().unresolvedLiveSave === true }).toEqual({
      refused: true, choice: true, reason: "combine", tab: "helloY", saved: "helloY", mark: true,
    });
  });
});

describe("a disk conflict's resolution ends nothing that is not settled and erases no text", () => {
  async function overwriteDisk() {
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    expect(confirmState.open).toBe(true);
    resolveConfirm(true);
    await overwriting;
    await micro();
  }

  test("a push its released session left in doubt, the tab taken live again and Overwrite disk before the new socket's first snapshot, then the push landing after that snapshot: the push stays in doubt and is never sent twice", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    const pushSocket = f.socket;
    // Another program writes the file, and the server holds the conflict.
    f.authority.disk = "theirs";
    f.authority.conflict(true);
    await pushSocket.drain(); await f.observerSocket.drain();
    releaseDocSession("writer", { immediate: true });
    const released = { push: writer().unresolvedLivePush === true, conflicted: writer().diskConflicted };
    // The tab is taken live again; its socket is still dialing.
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    f.session = acquireDocSession(writer())!;
    const socket = last();
    f.view = mount(writer(), f.session);
    await micro();
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    await overwriteDisk();
    const resolved = { push: writer().unresolvedLivePush === true, mark: writer().unresolvedLiveSave === true };
    // The new socket's snapshot, of the text before the push; then the old
    // socket's push lands.
    f.authority.attach(socket); await socket.drain();
    f.socket = socket;
    f.authority.process(pushSocket);
    await f.authority.settle();
    expect({ released, resolved, server: f.authority.text.toString(), accepted: f.authority.accepted.length }).toEqual({
      released: { push: true, conflicted: true }, resolved: { push: true, mark: true }, server: "helloY", accepted: 1,
    });
  });

  test("Overwrite disk over an edit still on its way and a save the conflict held: the unsaved mark stands until the server writes the edit, so the tab never reads saved over a file that lacks it", async () => {
    const f = await setup();
    append(f.view, "Y"); await micro();
    f.authority.disk = "theirs";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const saving = saveTab(writer());
    await turns();
    await saving;
    const held = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true };
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    await overwriteDisk();
    const resolved = { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()), disk: f.authority.disk };
    // The edit lands; the server has not written it yet.
    f.authority.process(f.socket);
    await f.socket.drain(); await f.observerSocket.drain();
    const landed = { tab: writer().content, saved: writer().saved, mark: writer().unresolvedLiveSave === true,
      unsaved: isDirty(writer()), disk: f.authority.disk };
    await f.authority.settle();
    expect({ held, resolved, landed,
      written: { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()), disk: f.authority.disk } }).toEqual({
      held: { line: SENTENCES.diskConflict, mark: true },
      resolved: { mark: true, unsaved: true, disk: "hello" },
      landed: { tab: "helloY", saved: "helloY", mark: true, unsaved: true, disk: "hello" },
      written: { mark: false, unsaved: false, disk: "helloY" },
    });
  });

  test("a tab whose session was released holds edits the server lacks, its save meets the server's disk conflict and the person chooses Overwrite: the tab keeps its text and its base, and its next save meets the server that is settled now", async () => {
    const f = await setup();
    releaseDocSession("writer", { immediate: true });
    append(f.view, " and mine"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    f.authority.disk = "theirs";
    f.authority.conflict(true);
    await f.observerSocket.drain();
    await saveTab(writer());
    const asked = { open: conflictDialog.open, disk: conflictDialog.diskConflicted };
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    // Told no disk time for the conflict, the Overwrite reads the path first.
    vi.spyOn(api, "read").mockImplementation(async () => sessionRead(f.authority));
    await overwriteConflictedTab();
    await micro();
    const after = { tab: writer().content, saved: writer().saved, version: writer().authorityVersion ?? null,
      unsaved: isDirty(writer()) };
    await saveTab(writer());
    expect({ asked, after, next: { dialog: conflictDialog.open, disk: conflictDialog.diskConflicted, tab: writer().content },
      server: f.authority.text.toString(), file: f.authority.disk }).toEqual({
      asked: { open: true, disk: true },
      after: { tab: "hello and mine", saved: "hello", version: 0, unsaved: true },
      next: { dialog: true, disk: false, tab: "hello and mine" },
      server: "hello!", file: "hello!",
    });
  });

  // The session holds the tab and has heard nothing: a Reload that names
  // nothing would be judged with no guard, so none is sent.
  test("Reload from disk over an empty file before the session's first snapshot is not sent, and the tab names nothing new", async () => {
    await greeted("");
    const resolve = vi.spyOn(api, "resolveSessionConflict");
    const before = { saved: writer().saved, version: writer().authorityVersion ?? null, mtimeNs: writer().savedMtimeNs ?? null };
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    const t = writer();
    expect({ sent: resolve.mock.calls.length, after: { saved: t.saved, version: t.authorityVersion ?? null, mtimeNs: t.savedMtimeNs ?? null } })
      .toEqual({ sent: 0, after: before });
  });

  test("Hybrid Nav committed while Overwrite disk asks to confirm: the answer is adopted on the tab the layout holds after the commit", async () => {
    const f = await setup();
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    expect(writer().diskConflicted).toBe(true);
    // The answer comes before the frames that say the same.
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 3,
      mtime_ns: "3000000000", authority_version: 0, authority_epoch: f.authority.epoch, disk_conflicted: false, writable: true });
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    expect(confirmState.open).toBe(true);
    enterPaneMode();
    commitPaneMode();
    resolveConfirm(true);
    await overwriting;
    // The tab's conflict is its session's word, which the socket brings.
    const answered = { conflict: writer().diskConflicted, banner: writer().externalChange };
    f.authority.conflict(false);
    await f.socket.drain(); await f.observerSocket.drain();
    expect({ answered, heard: writer().diskConflicted }).toEqual({ answered: { conflict: true, banner: false }, heard: false });
  });

  test("the conflict ends while Overwrite disk asks to confirm: the answer to the question resolves nothing", async () => {
    const f = await setup();
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const resolve = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    expect(confirmState.open).toBe(true);
    // Another window resolves the conflict meanwhile.
    f.authority.conflict(false);
    await f.socket.drain(); await f.observerSocket.drain();
    resolveConfirm(true);
    await overwriting;
    expect({ conflicted: writer().diskConflicted, resolved: resolve.mock.calls.length }).toEqual({ conflicted: false, resolved: 0 });
  });

  test("Overwrite disk over a save the conflict held, whose answer comes after the conflict's end and before the server's flush and snapshot: the unsaved mark stands at the answer, since a conflict's end says nothing of the disk, and ends at the server's flush", async () => {
    const f = await setup();
    f.authority.disk = "theirs";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const saving = saveTab(writer());
    await turns();
    await saving;
    const held = { line: writer().saveError ?? null, mark: writer().unresolvedLiveSave === true };
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      // The server writes its text over the file and says the conflict
      // ended; its flush and snapshot have not arrived when it answers.
      const a = f.authority;
      a.disk = a.text.toString();
      a.conflicted = false;
      a.broadcast({ type: "conflict", active: false });
      for (const socket of a.attachments) await socket.drain();
      return { path: "notes/a.md", content: a.disk, mtime: Number(a.touch()) / 1e9, mtime_ns: a.mtimeNs,
        authority_version: a.version, authority_epoch: a.epoch, disk_conflicted: false, writable: true };
    });
    await overwriteDisk();
    const answered = { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) };
    // The flush that wrote the server's text, then the snapshot, as
    // chan-server's overwrite_conflict fans them.
    const a = f.authority;
    a.broadcast({ type: "flush", dirty: false, mtime_ns: a.mtimeNs, size: a.disk.length });
    a.broadcast(a.snapshot());
    for (const socket of a.attachments) await socket.drain();
    expect({ held, answered, flushed: { mark: writer().unresolvedLiveSave === true, unsaved: isDirty(writer()) } }).toEqual({
      held: { line: SENTENCES.diskConflict, mark: true },
      answered: { mark: true, unsaved: true },
      flushed: { mark: false, unsaved: false },
    });
  });

  // A guard: only a session that holds the tab's saves takes the answer.
  test("a session that stopped for good takes no resolution's answer: Overwrite disk over its clean tab adopts the server's text, version and file time", async () => {
    const f = await setup();
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    f.socket.inbound.push({ type: "closed", reason: "reset" });
    await f.socket.drain();
    const stopped = { owns: docSessionFor("writer")?.ownsSaves() ?? null, conflicted: writer().diskConflicted };
    append(f.observer, "?"); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    await overwriteDisk();
    expect({ stopped, tab: writer().content, saved: writer().saved, version: writer().authorityVersion ?? null,
      mtime: writer().savedMtimeNs ?? null }).toEqual({
      stopped: { owns: false, conflicted: true }, tab: "hello?", saved: "hello?", version: 1, mtime: f.authority.mtimeNs,
    });
  });
});

describe("Save here's create only and a session that names the file", () => {
  test("Save here finds a file the tab holds no token for, then a session takes the tab and names the server's text: the tab's later saves create only no longer", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtime: null,
      fileMissing: { path: "notes/a.md", fragment: null } })]);
    const authority = new Authority("hello");
    server = authority;
    vi.spyOn(api, "read").mockImplementation(async () => ({ path: "notes/a.md", content: authority.text.toString(),
      mtime: Number(authority.mtimeNs) / 1e9, mtime_ns: authority.mtimeNs, authority_version: authority.version,
      authority_epoch: authority.epoch, disk_conflicted: false, writable: true }));
    await saveMissingTabHere("writer");
    const asked = conflictDialog.open;
    dismissConflict();
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    const named = { tab: writer().content, saved: writer().saved, token: writer().savedMtimeNs != null, disk: authority.disk };
    // The session stops for good, and the classic path saves the tab.
    authority.closed = true;
    socket.inbound.push({ type: "closed", reason: "reset" });
    await socket.drain();
    append(view, "!"); await micro();
    await saveTab(writer());
    const call = vi.mocked(api.write).mock.calls.at(-1)!;
    expect({ asked, named, createOnly: call[7] ?? false, body: call[1] }).toEqual({
      asked: true, named: { tab: "helloZ", saved: "helloZ", token: true, disk: "helloZ" }, createOnly: false, body: "helloZ!",
    });
  });

  // A guard: a base with no file time names no file, so it ends nothing.
  test("Save here finds a file the tab holds no token for, then a session takes the tab and names the server's text with no file time: the tab's later saves still create only", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "", savedMtime: null,
      fileMissing: { path: "notes/a.md", fragment: null } })]);
    const authority = new Authority("hello");
    server = authority;
    vi.spyOn(api, "read").mockImplementation(async () => ({ path: "notes/a.md", content: authority.text.toString(),
      mtime: 1, mtime_ns: authority.mtimeNs, authority_version: authority.version,
      authority_epoch: authority.epoch, disk_conflicted: false, writable: true }));
    await saveMissingTabHere("writer");
    const asked = conflictDialog.open;
    dismissConflict();
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket);
    // This server's snapshot names no file time.
    for (const frame of socket.inbound) if (frame.type === "snapshot") frame.mtime_ns = null;
    await socket.drain();
    const named = { saved: writer().saved, version: writer().authorityVersion ?? null, token: writer().savedMtimeNs ?? null };
    authority.closed = true;
    socket.inbound.push({ type: "closed", reason: "reset" });
    await socket.drain();
    append(view, "!"); await micro();
    await saveTab(writer());
    const call = vi.mocked(api.write).mock.calls.at(-1)!;
    expect({ asked, named, createOnly: call[7] ?? false, body: call[1] }).toEqual({
      asked: true, named: { saved: "hello", version: 0, token: null }, createOnly: true, body: "hello!",
    });
  });

  // A guard: a base a session names while Hybrid Nav is up ends create only
  // on the tab the mode shows, and the commit keeps that tab.
  test("Save here finds a file the tab holds no token for, Hybrid Nav entered, then a session takes the tab and names the server's text with its file time, then Enter: the committed tab names that token, and its later saves create only no longer", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtime: null,
      fileMissing: { path: "notes/a.md", fragment: null } })]);
    const authority = new Authority("hello");
    server = authority;
    vi.spyOn(api, "read").mockImplementation(async () => ({ path: "notes/a.md", content: authority.text.toString(),
      mtime: Number(authority.mtimeNs) / 1e9, mtime_ns: authority.mtimeNs, authority_version: authority.version,
      authority_epoch: authority.epoch, disk_conflicted: false, writable: true }));
    await saveMissingTabHere("writer");
    const asked = conflictDialog.open;
    dismissConflict();
    enterPaneMode();
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(drafted(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    const named = { draft: drafted().createOnly === true, layout: writer().createOnly === true,
      token: writer().savedMtimeNs != null, disk: authority.disk };
    commitPaneMode();
    const committed = { tab: writer().content, createOnly: writer().createOnly === true, token: writer().savedMtimeNs != null };
    authority.closed = true;
    socket.inbound.push({ type: "closed", reason: "reset" });
    await socket.drain();
    append(view, "!"); await micro();
    await saveTab(writer());
    const call = vi.mocked(api.write).mock.calls.at(-1)!;
    expect({ asked, named, committed, createOnly: call[7] ?? false, body: call[1] }).toEqual({
      asked: true, named: { draft: false, layout: false, token: true, disk: "helloZ" },
      committed: { tab: "helloZ", createOnly: false, token: true }, createOnly: false, body: "helloZ!",
    });
  });
});

describe("Hybrid Nav over a tab whose session has ended, with text typed while the mode is up", () => {
  /// The ways the writer's session ends in the mode: it stops for good and
  /// stays registered, or it leaves the registry.
  const ENDS: [name: string, end: (f: Fixture) => Promise<void>][] = [
    ["the server's closed frame", async (f) => {
      f.socket.inbound.push({ type: "closed", reason: "reset" });
      await f.socket.drain();
    }],
    ["a release", async () => { releaseDocSession("writer", { immediate: true }); }],
  ];
  const KEYS = [["Escape", cancelPaneMode], ["Enter", commitPaneMode]] as const;
  const CASES = ENDS.flatMap(([name, endSession]) => KEYS.map(([key, endMode]) => [name, key, endSession, endMode] as const));

  test.each(CASES)("another program's write met as a disk conflict, then %s, Z typed and another writer's edit the writer no longer hears, then Overwrite disk and %s: the tab keeps Z past the base it descends from, and its save meets the server's text as the write conflict", async (_name, _key, endSession, endMode) => {
    const f = await twoWindows();
    enterPaneMode();
    f.authority.disk = "theirs";
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    await endSession(f);
    append(f.view, "Z"); await micro();
    append(f.observer, "!"); await micro();
    f.authority.process(f.observerSocket); await f.observerSocket.drain();
    const typed = { draft: drafted().content, layout: writer().content, owns: docSessionFor("writer")?.ownsSaves() ?? false,
      conflicted: writer().diskConflicted };
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveOverwrite());
    // A session that ended names no disk time: the Overwrite reads the path first.
    vi.spyOn(api, "read").mockImplementation(async () => sessionRead(f.authority));
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    resolveConfirm(true);
    await overwriting;
    await micro();
    endMode();
    handedTheShownCopy(f.view); await micro();
    const ended = { tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()) };
    await save();
    expect({ typed, ended, saved: met(f) }).toEqual({
      typed: { draft: "helloZ", layout: "helloZ", owns: false, conflicted: true },
      ended: { tab: "helloZ", editor: "helloZ", unsaved: true },
      saved: { dialog: true, tab: "helloZ", unsaved: true, server: "hello!", disk: "hello!", writes: ["helloZ"] },
    });
  });

  test.each(CASES)("%s, Z typed, then Reload from disk of a file another program wrote, then %s: the Reload asks first, and declined it leaves Z", async (_name, _key, endSession, endMode) => {
    const f = await twoWindows();
    enterPaneMode();
    f.authority.closed = true;
    await endSession(f);
    append(f.view, "Z"); await micro();
    f.authority.disk = "theirs";
    const mtime = f.authority.touch();
    const read = vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "theirs",
      mtime: Number(mtime) / 1e9, mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    await reloading;
    await micro();
    endMode();
    handedTheShownCopy(f.view); await micro();
    expect({ asked, reads: read.mock.calls.length, tab: writer().content, editor: text(f.view) }).toEqual({
      asked: true, reads: 0, tab: "helloZ", editor: "helloZ",
    });
  });

  test.each(CASES)("%s, Z typed, then Reload from disk of a file another program wrote, confirmed, then %s: the tab takes the file's text at once, and keeps it", async (_name, _key, endSession, endMode) => {
    const f = await twoWindows();
    enterPaneMode();
    f.authority.closed = true;
    await endSession(f);
    append(f.view, "Z"); await micro();
    f.authority.disk = "theirs";
    const mtime = f.authority.touch();
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "theirs",
      mtime: Number(mtime) / 1e9, mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    const asked = confirmState.open;
    if (asked) resolveConfirm(true);
    await reloading;
    await micro();
    const shownAtOnce = drafted().content;
    endMode();
    handedTheShownCopy(f.view); await micro();
    expect({ asked, shownAtOnce, tab: writer().content, saved: writer().saved, mtime: writer().savedMtimeNs ?? null,
      editor: text(f.view), unsaved: isDirty(writer()) }).toEqual({
      asked: true, shownAtOnce: "theirs", tab: "theirs", saved: "theirs", mtime, editor: "theirs", unsaved: false,
    });
  });
});

describe("text typed under Hybrid Nav wherever the tab's text is judged", () => {
  /// The writer alone in the mode, its socket lost past the reconnect grace,
  /// so its session is degraded and still the tab's writer, and `typed`
  /// typed.
  async function typedWhileDegraded(f: Fixture, typed = "Z") {
    const initial = writer().content;
    releaseDocSession("observer", { immediate: true });
    enterPaneMode();
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    append(f.view, typed); await micro();
    expect({ state: writer().doc?.state, owns: docSessionFor("writer")?.ownsSaves() ?? false, draft: drafted().content,
      layout: writer().content, saved: writer().saved })
      .toEqual({ state: "degraded", owns: true, draft: initial + typed, layout: initial + typed, saved: initial });
  }
  /// Another program replaced the file, and the files route reads it.
  function replacedOnDisk(f: Fixture, content: string) {
    f.authority.disk = content;
    const mtime = f.authority.touch();
    return vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content, mtime: Number(mtime) / 1e9,
      mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
  }

  test("Z typed while the mode is up and the session is degraded, then a refresh from disk after another program replaced the file, then Escape: the refresh reads nothing, and the tab and its editor keep Z", async () => {
    const f = await setup();
    await typedWhileDegraded(f);
    const read = replacedOnDisk(f, "theirs");
    const ended = await refreshTabFromDisk("writer");
    await micro();
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    expect({ ended, reads: read.mock.calls.length, tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()) })
      .toEqual({ ended: "unsaved", reads: 0, tab: "helloZ", editor: "helloZ", unsaved: true });
  });

  test("Z typed while the mode is up and the session is degraded, then a watcher's missing-file check that finds the file another program replaced, then Escape: the check only asks whether the file is there, and the tab and its editor keep Z", async () => {
    const f = await setup();
    await typedWhileDegraded(f);
    const read = replacedOnDisk(f, "theirs");
    const probe = vi.spyOn(api, "read").mockResolvedValue({ path: "notes/a.md", content: "theirs", mtime: 2,
      mtime_ns: f.authority.mtimeNs, writable: true } as Awaited<ReturnType<typeof api.read>>);
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(200);
    await micro();
    cancelPaneMode();
    handedTheShownCopy(f.view); await micro();
    expect({ loads: read.mock.calls.length, probes: probe.mock.calls.length, missing: writer().fileMissing ?? null,
      tab: writer().content, editor: text(f.view) })
      .toEqual({ loads: 0, probes: 1, missing: null, tab: "helloZ", editor: "helloZ" });
  });

  test("text the server holds unwritten and the session degraded, then Reload from disk confirmed: the reload goes through the resolve route, since the files route would serve the session's text back, and the tab takes the file's", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    expect({ state: writer().doc?.state, server: f.authority.text.toString(), disk: f.authority.disk })
      .toEqual({ state: "degraded", server: "helloY", disk: "hello" });
    const resolved = vi.spyOn(api, "resolveSessionConflict").mockImplementation(() => f.authority.resolveReload());
    // A session holds the path: the files route answers with its text.
    const read = vi.spyOn(api, "readStream").mockImplementation(async () => ({ path: "notes/a.md",
      content: f.authority.text.toString(), mtime: 1, mtime_ns: f.authority.mtimeNs, authority_version: f.authority.version,
      authority_epoch: f.authority.epoch, writable: true }) as Awaited<ReturnType<typeof api.readStream>>);
    const reloading = forceReloadFromDisk("writer");
    await micro();
    const asked = confirmState.open;
    if (asked) resolveConfirm(true);
    await reloading;
    await micro();
    expect({ asked, resolved: resolved.mock.calls.length, reads: read.mock.calls.length, tab: writer().content })
      .toEqual({ asked: true, resolved: 1, reads: 0, tab: "hello" });
  });

  test("Z typed while the mode is up and the session is degraded, then the tab's close: the session holds the close's save and says why, the close asks, and kept open, the tab and its editor keep Z after Escape, with nothing written", async () => {
    const f = await setup();
    await typedWhileDegraded(f);
    const notice = vi.spyOn(notifications, "notify");
    const closed = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    const asked = confirmState.open ? confirmState.message : null;
    if (confirmState.open) resolveConfirm(false);
    await closed;
    const closing = { asked, open: readTab("writer") !== undefined, said: notice.mock.calls.map(call => call[0]) };
    cancelPaneMode();
    if (readTab("writer") !== undefined) { handedTheShownCopy(f.view); await micro(); }
    expect({ closing, tab: readTab("writer")?.content ?? null, editor: text(f.view), writes }).toEqual({
      closing: { asked: `a.md: ${SENTENCES.disconnected} Its changes will be lost.`, open: true, said: [] },
      tab: "helloZ", editor: "helloZ", writes: [],
    });
  });

  test("a tab that opened empty, text typed while the mode is up and the session is degraded, then the tab's close: no delete is sent, the session holds the close's save and the close asks, and kept open, the tab keeps the text after Escape", async () => {
    const f = await setup("");
    writer().openedEmpty = true;
    await typedWhileDegraded(f, "important notes");
    const remove = vi.spyOn(api, "remove").mockResolvedValue(undefined);
    const notice = vi.spyOn(notifications, "notify");
    const closed = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    const asked = confirmState.open ? confirmState.message : null;
    if (confirmState.open) resolveConfirm(false);
    await closed;
    const closing = { removes: remove.mock.calls.length, asked, open: readTab("writer") !== undefined,
      said: notice.mock.calls.map(call => call[0]) };
    cancelPaneMode();
    if (readTab("writer") !== undefined) { handedTheShownCopy(f.view); await micro(); }
    expect({ closing, tab: readTab("writer")?.content ?? null, editor: text(f.view), writes }).toEqual({
      closing: { removes: 0, asked: `a.md: ${SENTENCES.disconnected} Its changes will be lost.`, open: true, said: [] },
      tab: "important notes", editor: "important notes", writes: [],
    });
  });

  test("Z typed while the mode is up and the session is degraded, in a tmux window, then a layout from another window that no longer holds the tab, which the window applies while the mode is up: the reconcile keeps the tab, and after Enter the tab and its editor keep Z", async () => {
    const tmuxPane = terminalTab({ id: "tmux-1", terminalSessionId: "tmux-session", tmuxPane: { connection: 1, pane: "%1" } });
    const f = await twoWindows(true, [tmuxPane]);
    await typedWhileDegraded(f);
    const live = serializeLayout({ terminalSessions: true }) as SerLeaf;
    const result = reconcileLayout({ ...live, t: live.t.filter(t => t.p === undefined) });
    const kept = readTab("writer") !== undefined;
    commitPaneMode();
    if (readTab("writer") !== undefined) { handedTheShownCopy(f.view); await micro(); }
    expect({ result, kept, tab: readTab("writer")?.content ?? null, editor: text(f.view), writes }).toEqual({
      result: "diverged", kept: true, tab: "helloZ", editor: "helloZ", writes: [],
    });
  });
});

describe("a Reload asked over text typed while Hybrid Nav is up", () => {
  /// The ways the person takes the file's text over the tab's, the file being
  /// another program's hello at `mtime`: the changed-on-disk banner's Reload,
  /// whose read installs it. The classic conflict dialog's Reload does the
  /// same through its resolution's answer (below). Each replaces the text the
  /// tab holds when it is asked.
  const WRITERS: [name: string, write: (mtime: string) => Promise<void>][] = [
    ["a Reload's read", async (mtime) => {
      vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: Number(mtime) / 1e9,
        mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
      await reloadTabFromDisk("writer");
    }],
  ];
  /// The answer of a disk conflict's resolution the classic dialog asked for,
  /// its Reload chosen, taken with no session to take it.
  async function reloadChosenInTheDialog(mtime: string) {
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ path: "notes/a.md", content: "hello",
      mtime: Number(mtime) / 1e9, mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.resolveSessionConflict>>);
    Object.assign(conflictDialog, { open: true, kind: "classic", tabId: "writer", path: "notes/a.md", diskConflicted: true });
    await reloadConflictedTab();
  }

  /// Hybrid Nav entered over the writer, another writer's "!" heard in it,
  /// whose base the session names on the tab, the socket lost and Z typed,
  /// then a release. No session holds the path then, and another program
  /// writes hello, the text the mode was entered with, back at a new file
  /// time, which `write` gives the tab; then Enter.
  async function revertedUnderTheDraftThenCommitted(f: Fixture, write: (mtime: string) => Promise<void>) {
    enterPaneMode();
    await exclaimedElsewhere(f);
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    releaseDocSession("writer", { immediate: true });
    const heard = { draft: drafted().content, layout: writer().content, saved: writer().saved };
    f.authority.closed = true;
    f.authority.disk = "hello";
    const mtime = f.authority.touch();
    await write(mtime);
    const read = { layout: writer().content, mtime: writer().savedMtimeNs ?? null };
    commitPaneMode();
    return { heard, read, mtime };
  }

  test.each(WRITERS)("another writer's edit heard in the mode and Z typed with the socket lost, then a release, the file written back by another program to the text the mode was entered with and taken by %s, then Enter: the Reload gives the tab the file's text and base, the committed tab holds them, and its save writes the file's text with nothing asked", async (_name, write) => {
    const f = await twoWindows();
    const { heard, read, mtime } = await revertedUnderTheDraftThenCommitted(f, write);
    const committed = { tab: writer().content, saved: writer().saved, mtime: writer().savedMtimeNs ?? null,
      banner: writer().externalChange === true };
    await save();
    expect({ heard, read, committed, saved: met(f) }).toEqual({
      heard: { draft: "hello!Z", layout: "hello!Z", saved: "hello!" },
      read: { layout: "hello", mtime },
      committed: { tab: "hello", saved: "hello", mtime, banner: false },
      saved: { dialog: false, tab: "hello", unsaved: false, server: "hello!", disk: "hello", writes: ["hello"] },
    });
  });

  test.each(WRITERS)("the same, taken by %s, then a session that takes the tab against a server object built from that file: its first snapshot finds hello, the text the Reload gave the tab under the file's base, so it asks nothing and sends nothing, and the server and the file keep hello", async (_name, write) => {
    const f = await twoWindows();
    await revertedUnderTheDraftThenCommitted(f, write);
    const committed = { tab: writer().content, ...named() };
    const rebuilt = new Authority("hello");
    rebuilt.mtimeNs = f.authority.mtimeNs;
    server = f.authority = rebuilt;
    unmount(f);
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session); await micro();
    rebuilt.attach(f.socket); await f.socket.drain();
    await rebuilt.settle();
    expect({ committed, choice: f.session.firstAttachChoicePending(), tab: writer().content, editor: text(f.view),
      pushes: f.socket.pushes().length, server: rebuilt.text.toString(), disk: rebuilt.disk }).toEqual({
      committed: { tab: "hello", saved: "hello", version: null, epoch: null, mtime: "2000000000" },
      choice: false, tab: "hello", editor: "hello", pushes: 0, server: "hello", disk: "hello",
    });
  });

  test("the same, taken by the conflict dialog's Reload, which discards the tab's edits: the tab takes the file's text at once, the commit holds it at the file's time, and a session that takes the tab against a server object built from that file takes it with nothing asked or sent", async () => {
    const f = await twoWindows();
    let shownAtOnce: { tab: string; saved: string; mtime: string | null } | null = null;
    const { heard, mtime } = await revertedUnderTheDraftThenCommitted(f, async (at) => {
      await reloadChosenInTheDialog(at);
      shownAtOnce = { tab: drafted().content, saved: drafted().saved, mtime: drafted().savedMtimeNs ?? null };
    });
    const committed = { tab: writer().content, saved: writer().saved, mtime: writer().savedMtimeNs ?? null,
      banner: writer().externalChange === true };
    const rebuilt = new Authority("hello");
    rebuilt.mtimeNs = f.authority.mtimeNs;
    server = f.authority = rebuilt;
    unmount(f);
    f.session = acquireDocSession(writer())!;
    f.socket = last();
    f.view = mount(writer(), f.session); await micro();
    rebuilt.attach(f.socket); await f.socket.drain();
    await rebuilt.settle();
    expect({ heard, shownAtOnce, committed, choice: f.session.firstAttachChoicePending(), tab: writer().content,
      editor: text(f.view), unsaved: isDirty(writer()), pushes: f.socket.pushes().length, server: rebuilt.text.toString(),
      disk: rebuilt.disk }).toEqual({
      heard: { draft: "hello!Z", layout: "hello!Z", saved: "hello!" },
      shownAtOnce: { tab: "hello", saved: "hello", mtime },
      committed: { tab: "hello", saved: "hello", mtime, banner: false },
      choice: false, tab: "hello", editor: "hello", unsaved: false, pushes: 0, server: "hello", disk: "hello",
    });
  });

  /// Z typed, then another program writes `back` at a new file time with no
  /// session to hold the path, a Reload's read gives it to the tab, and
  /// Enter: what the committed tab names, and what its save meets.
  async function revertedThenSaved(back: string) {
    drafted().content = `${drafted().content}Z`;
    server!.closed = true;
    server!.disk = back;
    const mtime = server!.touch();
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: back, mtime: Number(mtime) / 1e9,
      mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    // Reload from disk, answered yes: the tab's text may be its only copy,
    // so a read nobody chose over it would keep it.
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    const read = writer().content;
    commitPaneMode();
    const committed = { tab: writer().content, ...named() };
    await save();
    return { read, committed, dialog: conflictDialog.open, tab: writer().content, disk: server!.disk };
  }
  /// The write of a tab with no session, sent with "!" before Hybrid Nav is
  /// entered and answered while it is up, by `answer`.
  async function writtenAcrossTheEntry(answer: (content: string, mtimeNs: string | null, mtime: number | null,
    version: number | null, epoch: string | null, loaded: string | null) => Promise<Awaited<ReturnType<typeof api.write>>>) {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello", savedMtimeNs: "1000000000",
      authorityVersion: 0 })]);
    let land!: () => void;
    const landed = new Promise<void>(resolve => { land = resolve; });
    vi.mocked(api.write).mockImplementationOnce(async (_path, content, mtimeNs, mtime, version, loaded, epoch) => {
      await landed;
      return answer(content, mtimeNs ?? null, mtime ?? null, version ?? null, epoch ?? null, loaded ?? null);
    });
    const saving = saveTab(writer()).catch(() => {});
    enterPaneMode();
    land(); await saving;
    return { layout: { saved: writer().saved, version: writer().authorityVersion ?? null },
      draft: { saved: drafted().saved, version: drafted().authorityVersion ?? null } };
  }

  test("a tab with no session, its save of \"!\" sent before the mode was entered and taken while it is up, then Z typed, the file written back by another program to the text that save replaced and taken by a Reload's read, then Enter: the save's answer names the base it wrote on the tab the mode shows, the Reload gives the tab the file's text and base, and the next save writes the file's text with nothing asked", async () => {
    const authority = new Authority("hello");
    authority.closed = true;
    server = authority;
    const answered = await writtenAcrossTheEntry((content, mtimeNs, mtime, _version, _epoch, loaded) =>
      authority.diskWrite(content, mtimeNs, mtime, baseSha256(loaded)));
    expect({ answered, ...await revertedThenSaved("hello") }).toEqual({
      answered: { layout: { saved: "hello!", version: null }, draft: { saved: "hello!", version: null } },
      read: "hello",
      committed: { tab: "hello", saved: "hello", version: null, epoch: null, mtime: "3000000000" },
      dialog: false, tab: "hello", disk: "hello",
    });
  });

  test("a tab with no session, its save of \"!\" sent before the mode was entered and taken while it is up by a session that could not write it (503), then Z typed, the session gone, the file written back by another program and taken by a Reload's read, then Enter: the answer names the text and version the session held on the tab the mode shows, the Reload gives the tab the file's text and base, and the next save writes the file's text with nothing asked", async () => {
    const authority = new Authority("hello");
    authority.failing = "disk full";
    server = authority;
    const answered = await writtenAcrossTheEntry((content, mtimeNs, mtime, version, epoch) =>
      authority.http(content, version, epoch, mtimeNs, mtime));
    expect({ answered, ...await revertedThenSaved("hello") }).toEqual({
      answered: { layout: { saved: "hello!", version: 1 }, draft: { saved: "hello!", version: 1 } },
      read: "hello",
      committed: { tab: "hello", saved: "hello", version: null, epoch: null, mtime: "2000000000" },
      dialog: false, tab: "hello", disk: "hello",
    });
  });

  test("the file removed while the mode is up, Z typed after a release, then the file put back by another program and taken by a Reload's read, then Enter: the tab the mode shows names no token for the file that went, the Reload gives the tab the file's text and token, and its save names that token and the file's text as its base, not create only", async () => {
    const f = await twoWindows();
    enterPaneMode();
    f.authority.gone = true;
    f.authority.removed(f.socket); await f.socket.drain();
    releaseDocSession("writer", { immediate: true });
    const removed = { draft: drafted().savedMtimeNs ?? null, version: drafted().authorityVersion ?? null };
    const { committed } = await revertedThenSaved("hello");
    const call = vi.mocked(api.write).mock.calls.at(-1)!;
    expect({ removed, committed, createOnly: call[7] ?? false, base: call[5] ?? null }).toEqual({
      removed: { draft: null, version: null },
      committed: { tab: "hello", saved: "hello", version: null, epoch: null, mtime: "2000000000" },
      createOnly: false, base: "hello",
    });
  });
});

describe("a base named while Hybrid Nav is up is named on the tab the mode shows", () => {
  /// A write the page sends now, whose answer `land` hands back: the files
  /// route writes the file itself, judged and written when the request
  /// arrives.
  function writtenAtOnceAnsweredLater(authority: Authority) {
    let land!: () => void;
    const landed = new Promise<void>(resolve => { land = resolve; });
    vi.mocked(api.write).mockImplementationOnce(async (_path, content, mtimeNs, mtime, _version, loaded) => {
      const answer = authority.diskWrite(content, mtimeNs ?? null, mtime ?? null, baseSha256(loaded));
      await landed;
      return answer;
    });
    return () => land();
  }
  const missingTab = () => fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtime: null,
    fileMissing: { path: "notes/a.md", fragment: null } });

  test("a tab missing its file when the mode was entered, whose file a missing-file check finds back, then a session that takes the tab and names its text: the tab the mode shows is not missing and names that base", async () => {
    resetLayout([missingTab()]);
    enterPaneMode();
    const authority = new Authority("hello");
    server = authority;
    vi.spyOn(api, "read").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 1, mtime_ns: authority.mtimeNs,
      writable: true } as Awaited<ReturnType<typeof api.read>>);
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(200);
    await micro();
    const found = { layout: writer().fileMissing !== null, draft: drafted().fileMissing !== null };
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(drafted(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    expect({ found, layout: { saved: writer().saved, token: writer().savedMtimeNs != null },
      draft: { saved: drafted().saved, mtime: drafted().savedMtimeNs ?? null, version: drafted().authorityVersion ?? null } })
      .toEqual({
        found: { layout: false, draft: false },
        layout: { saved: "helloZ", token: true },
        draft: { saved: "helloZ", mtime: "2000000000", version: 1 },
      });
  });

  test("Save here of a tab missing its file, sent before the mode was entered and taken while it is up: the tab the mode shows names the answer's base and is not missing", async () => {
    resetLayout([missingTab()]);
    const authority = new Authority("hello");
    authority.closed = true;
    server = authority;
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found: notes/a.md"));
    const land = writtenAtOnceAnsweredLater(authority);
    const saving = saveMissingTabHere("writer");
    await micro();
    const sent = vi.mocked(api.write).mock.calls.length;
    enterPaneMode();
    land(); await saving;
    expect({ sent, layout: { saved: writer().saved, mtime: writer().savedMtimeNs ?? null, missing: writer().fileMissing !== null },
      draft: { saved: drafted().saved, mtime: drafted().savedMtimeNs ?? null, missing: drafted().fileMissing !== null } })
      .toEqual({
        sent: 1,
        layout: { saved: "helloZ", mtime: "2000000000", missing: false },
        draft: { saved: "helloZ", mtime: "2000000000", missing: false },
      });
  });

  test("a tab with no session, its save of \"!\" sent, then another program's text installed by a Reload's read before the mode was entered, and the save's answer heard while it is up: the tab the mode shows takes nothing of the answer, keeps the read's text and base and reads saved, and its next save names that base with nothing asked", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello!", saved: "hello", savedMtimeNs: "1000000000" })]);
    const authority = new Authority("hello");
    authority.closed = true;
    server = authority;
    const land = writtenAtOnceAnsweredLater(authority);
    const saving = saveTab(writer());
    await micro();
    authority.disk = "theirs";
    const mtime = authority.touch();
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "theirs", mtime: Number(mtime) / 1e9,
      mtime_ns: mtime, writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    await reloadTabFromDisk("writer");
    enterPaneMode();
    land(); await saving;
    const answered = { content: drafted().content, saved: drafted().saved, mtime: drafted().savedMtimeNs ?? null,
      unsaved: isDirty(drafted()) };
    await save();
    const next = vi.mocked(api.write).mock.calls.at(-1)!;
    expect({ read: mtime, answered, dialog: conflictDialog.open, tab: writer().content, disk: authority.disk,
      next: { body: next[1], token: next[2] ?? null, base: next[5] ?? null } }).toEqual({
      read: "3000000000",
      answered: { content: "theirs", saved: "theirs", mtime: "3000000000", unsaved: false },
      dialog: false, tab: "theirs", disk: "theirs",
      next: { body: "theirs", token: "3000000000", base: "theirs" },
    });
  });
});

describe("a resolution whose answer names no file time", () => {
  test.each(["named no time", "404"] as const)("text the server holds unwritten and the file deleted, met as a disk conflict, then Use disk text answered %s: the tab keeps its text, unsaved and missing its file, and a close leaves that text in the tab or the file", async (answer) => {
    const f = await twoWindows();
    await confirmed(f, "Y");
    // Another program deleted the file; the session holds Y, which the disk lacks.
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() =>
      f.authority.resolveReloadGone(answer) as ReturnType<typeof api.resolveSessionConflict>);
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found: notes/a.md"));
    const reloading = forceReloadFromDisk("writer");
    await micro();
    const asked = confirmState.open;
    if (asked) resolveConfirm(true);
    await reloading;
    await micro();
    const after = { missing: writer().fileMissing !== null, tab: writer().content, unsaved: isDirty(writer()) };
    releaseDocSession("writer", { immediate: true });
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    if (confirmState.open) resolveConfirm(false);
    await closing;
    // Y is let go by the server: past the close it is in the tab, or in the
    // file the close's save wrote again.
    const kept = readTab("writer")?.content === "helloY" || f.authority.disk === "helloY";
    expect({ asked, after, kept }).toEqual({ asked: true, after: { missing: true, tab: "helloY", unsaved: true }, kept: true });
  });

  test("text the server holds unwritten and the file deleted, met as a disk conflict, then the socket lost past the reconnect grace and Use disk text answered 404: the read finds the file gone, the tab keeps its text, unsaved and missing its file, and the conflict ends", async () => {
    const f = await twoWindows();
    await confirmed(f, "Y");
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const marked = writer().diskConflicted === true;
    // No working channel past the reconnect grace: still dialing, so none of
    // the server's words of the reload reach the writer.
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    f.authority.lose(f.socket);
    expect(writer().doc?.state).toBe("degraded");
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() =>
      f.authority.resolveReloadGone("404") as ReturnType<typeof api.resolveSessionConflict>);
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, "not found: notes/a.md"));
    const reloading = forceReloadFromDisk("writer");
    await micro();
    const asked = confirmState.open;
    if (asked) resolveConfirm(true);
    await reloading;
    await micro();
    expect({ marked, asked, missing: writer().fileMissing !== null, conflicted: writer().diskConflicted === true,
      tab: writer().content, unsaved: isDirty(writer()) }).toEqual({
      marked: true, asked: true, missing: true, conflicted: false, tab: "helloY", unsaved: true,
    });
  });
});

describe("a resolution answered by the file another program put at the path", () => {
  test("text the server holds unwritten and the file deleted, met as a disk conflict, then Use disk text answered with a file another program put there since: the tab takes that file as a load would, and its session lets go", async () => {
    const f = await twoWindows();
    await confirmed(f, "Y");
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(() =>
      f.authority.resolveReloadGone("recreated", "theirs") as ReturnType<typeof api.resolveSessionConflict>);
    const before = sockets.length;
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    expect({ tab: writer().content, saved: writer().saved, mtime: writer().savedMtimeNs ?? null,
      version: writer().authorityVersion ?? null, epoch: writer().authorityEpoch ?? null, missing: writer().fileMissing !== null,
      unsaved: isDirty(writer()), session: docSessionFor("writer") !== undefined, dials: sockets.length - before }).toEqual({
      tab: "theirs", saved: "theirs", mtime: f.authority.mtimeNs, version: null, epoch: null, missing: false,
      unsaved: false, session: false, dials: 0,
    });
  });
});

describe("a session that let its file go, met by a tab whose text a file at the path holds", () => {
  /// The ways the page puts a file at the path while the server's session
  /// still holds the text it let go, each leaving the writer clean with that
  /// file's text and time and no session: Save here's create-only write of
  /// text typed while the tab had no session, over a file another program
  /// deleted; and a disk conflict's Reload answered by a file another program
  /// put back after deleting the one the session held unwritten text for.
  const WAYS: [name: string, put: (f: Fixture) => Promise<string>][] = [
    ["Save here's write", async (f) => {
      releaseDocSession("writer", { immediate: true });
      unmount(f);
      writer().content = "helloZ";
      f.authority.deleted();
      await f.observerSocket.drain();
      vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found: notes/a.md"));
      scheduleMissingFileCheck("writer", "notes/a.md");
      await vi.advanceTimersByTimeAsync(200);
      expect(writer().fileMissing).not.toBeNull();
      await saveMissingTabHere("writer");
      return "helloZ";
    }],
    ["a Reload answered by the file another program put back", async (f) => {
      await confirmed(f, "Y");
      f.authority.conflict(true);
      await f.socket.drain(); await f.observerSocket.drain();
      vi.spyOn(api, "resolveSessionConflict").mockImplementation(() =>
        f.authority.resolveReloadGone("recreated", "theirs") as ReturnType<typeof api.resolveSessionConflict>);
      const reloading = forceReloadFromDisk("writer");
      await micro();
      if (confirmState.open) resolveConfirm(true);
      await reloading;
      await micro();
      unmount(f);
      return "theirs";
    }],
  ];
  const CASES = WAYS.flatMap(([name, put]) => ([
    ["the server's answer, the file folded in with its time", true],
    ["the answer of a server that attached the page as the session was, its let-go text with no file time and then removed", false],
  ] as const).map(([answer, folds]) => [name, answer, put, folds] as const));

  test.each(CASES)("%s, then the session taken again, met by %s: the tab keeps its text and its saved text, and nothing is sent", async (_way, _answer, put, folds) => {
    const f = await twoWindows();
    const kept = await put(f);
    const placed = { tab: writer().content, saved: writer().saved, missing: writer().fileMissing !== null,
      token: writer().savedMtimeNs === f.authority.mtimeNs, disk: f.authority.disk };
    f.authority.foldsAtAttach = folds;
    // FileEditorTab's effect takes a session for a tab no longer missing its
    // file, and releases it at once for one that is.
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    f.authority.attach(socket);
    const answer = socket.inbound.map(frame => frame.type);
    await socket.drain();
    if (writer().fileMissing !== null) releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ placed, answer, tab: writer().content, editor: text(view), saved: writer().saved, unsaved: isDirty(writer()),
      token: writer().savedMtimeNs ?? null, missing: writer().fileMissing !== null, attached: writer().doc?.state === "attached",
      pushes: socket.pushes().length, disk: f.authority.disk }).toEqual({
      placed: { tab: kept, saved: kept, missing: false, token: true, disk: kept },
      answer: folds ? ["hello", "snapshot"] : ["hello", "snapshot", "removed"],
      tab: kept, editor: kept, saved: kept, unsaved: false, token: folds ? f.authority.mtimeNs : null, missing: !folds,
      attached: folds, pushes: 0, disk: kept,
    });
  });
});

describe("a session that let its file go, met by a tab that holds an edit of its own", () => {
  /// The writer with Z typed over the text a file held, no session yet, and
  /// the server's session for the path, which let that file go when another
  /// program deleted it: its answer to an attach is the text it let go, clean
  /// and with no file time, and then `removed`. The answer waits in the
  /// socket's queue.
  async function editMeetsLetGoText() {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtimeNs: "1000000000" })]);
    const authority = new Authority("hello");
    server = authority;
    authority.deleted();
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket);
    return { authority, session, socket, view, answer: socket.inbound.map(frame => frame.type) };
  }

  test("the let-go text with no file time, then removed: nothing is pushed before the removed or after it, so the server's session takes no text to write the deleted file with again, and the tab keeps its edit, unsaved and missing its file, with no push in doubt", async () => {
    const f = await editMeetsLetGoText();
    // The hello and the snapshot, with the removed still to come.
    f.socket.deliver(); await micro();
    f.socket.deliver(); await micro();
    const judged = { pushes: f.socket.pushes().length, tab: writer().content, saved: writer().saved,
      token: writer().savedMtimeNs ?? null, missing: writer().fileMissing !== null };
    await f.socket.drain();
    // FileEditorTab's effect releases the session of a tab missing its file.
    if (writer().fileMissing !== null) releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    expect({ answer: f.answer, judged, pushes: f.socket.pushes().length, tab: writer().content, editor: text(f.view),
      saved: writer().saved, unsaved: isDirty(writer()), missing: writer().fileMissing !== null,
      pushUnanswered: writer().unresolvedLivePush === true, writes }).toEqual({
      answer: ["hello", "snapshot", "removed"],
      judged: { pushes: 0, tab: "helloZ", saved: "hello", token: "1000000000", missing: false },
      pushes: 0, tab: "helloZ", editor: "helloZ", saved: "hello", unsaved: true, missing: true,
      pushUnanswered: false, writes: [],
    });
  });

  // chan-server says removed at once. A session that names no file time and
  // has not said it within the bound let no file go: it holds a file whose
  // time no token carries.
  test("the text with no file time and no removed after it: nothing is pushed within the bound and a save asked for meanwhile is held; past the bound the edit is pushed as the tab's own, and the save is answered", async () => {
    const f = await editMeetsLetGoText();
    f.socket.deliver(); await micro();
    f.socket.deliver(); await micro();
    f.socket.inbound.length = 0;
    f.authority.gone = false;
    const saving = saveTab(writer());
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS - 1);
    const waiting = { pushes: f.socket.pushes().length, line: writer().saveError ?? null, held: isDocSavePaused(writer()),
      state: writer().doc?.state, missing: writer().fileMissing !== null };
    await vi.advanceTimersByTimeAsync(2);
    await micro();
    const judged = f.socket.pushes().length;
    await f.authority.settle();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await saving;

    expect({ waiting, judged, server: f.authority.text.toString(), disk: f.authority.disk, tab: writer().content,
      unsaved: isDirty(writer()), line: writer().saveError ?? null, state: writer().doc?.state }).toEqual({
      waiting: { pushes: 0, line: SENTENCES.waitingForEditor, held: true, state: "connecting", missing: false },
      judged: 1, server: "helloZ", disk: "helloZ", tab: "helloZ", unsaved: false, line: null, state: "attached",
    });
  });

  // A guard: the removed that comes within the bound still marks the tab,
  // and nothing is pushed once the bound has passed.
  test("the text with no file time, then removed within the bound: nothing is pushed once the bound has passed", async () => {
    const f = await editMeetsLetGoText();
    await f.socket.drain();
    if (writer().fileMissing !== null) releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);

    expect({ pushes: f.socket.pushes().length, missing: writer().fileMissing !== null, tab: writer().content }).toEqual({
      pushes: 0, missing: true, tab: "helloZ",
    });
  });

  test("a clean tab whose text is not the text with no file time, and no removed after it: past the bound it takes the server's text, as a clean tab does", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "older", saved: "older", savedMtimeNs: "1000000000" })]);
    const authority = new Authority("hello");
    server = authority;
    authority.deleted();
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket);
    socket.deliver(); await micro();
    socket.deliver(); await micro();
    socket.inbound.length = 0;
    authority.gone = false;
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS - 1);
    const waiting = { tab: writer().content, editor: text(view) };
    await vi.advanceTimersByTimeAsync(2);
    await micro();

    expect({ waiting, tab: writer().content, editor: text(view), pushes: socket.pushes().length, unsaved: isDirty(writer()) }).toEqual({
      waiting: { tab: "older", editor: "older" }, tab: "hello", editor: "hello", pushes: 0, unsaved: false,
    });
  });

  test("the let-go text with no file time, then a snapshot that names the file: the edit is judged against that snapshot and pushed as the tab's own", async () => {
    const f = await editMeetsLetGoText();
    f.socket.deliver(); await micro();
    f.socket.deliver(); await micro();
    const waiting = f.socket.pushes().length;
    // The file is back before the removed is said: the session holds it
    // again and says so with a snapshot to every attachment.
    f.socket.inbound.length = 0;
    f.authority.gone = false;
    f.authority.reloadUnchanged();
    await f.authority.settle();
    expect({ waiting, pushes: f.socket.pushes().length, server: f.authority.text.toString(), disk: f.authority.disk,
      tab: writer().content, unsaved: isDirty(writer()), missing: writer().fileMissing !== null,
      state: writer().doc?.state }).toEqual({
      waiting: 0, pushes: 1, server: "helloZ", disk: "helloZ", tab: "helloZ", unsaved: false, missing: false,
      state: "attached",
    });
  });
});

describe("the wait for a session's removed, once its socket is gone or the removed has come", () => {
  /// A writer with `content` over the saved text `saved`, and the server's
  /// session for the path, which let its file go: the hello and the snapshot
  /// of the text it let go, naming no file time, are delivered, and the
  /// `removed` that follows is not. The session waits for it.
  async function waitsForRemoved(content: string, saved: string) {
    resetLayout([fileTab({ id: "writer", mode: "source", content, saved, savedMtimeNs: "1000000000" })]);
    const authority = new Authority("hello");
    server = authority;
    authority.deleted();
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket);
    socket.deliver(); await micro();
    socket.deliver(); await micro();
    return { authority, session, socket, view };
  }
  const held = (view: EditorView) => ({ tab: writer().content, editor: text(view), saved: writer().saved,
    token: writer().savedMtimeNs ?? null });
  /// Deliver what the server sent on `socket` up to its `removed`.
  async function untilRemoved(socket: Socket) {
    while (socket.inbound.length > 0 && socket.inbound[0]!.type !== "removed") { socket.deliver(); await micro(); }
  }

  test("a clean tab whose socket is lost just before the bound takes nothing of the let-go text when the bound passes with no socket up", async () => {
    const f = await waitsForRemoved("theirs", "theirs");
    // The socket goes inside the reconnect's first backoff before the bound,
    // so the bound passes with no dial made yet.
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS - 200);
    f.authority.lose(f.socket);
    f.socket.drop();
    const dialed = sockets.length;
    await vi.advanceTimersByTimeAsync(300);
    await micro();

    expect({ dialedSince: sockets.length - dialed, ...held(f.view), unsaved: isDirty(writer()) }).toEqual({
      dialedSince: 0, tab: "theirs", editor: "theirs", saved: "theirs", token: "1000000000", unsaved: false,
    });
  });

  test("a clean tab whose socket is lost while it waits dials for a snapshot, not a resume, and takes nothing of the let-go text before the removed or after it", async () => {
    const f = await waitsForRemoved("theirs", "theirs");
    f.authority.lose(f.socket);
    f.socket.drop();
    // No dial is answered until the bound has passed.
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    const redial = last();
    f.authority.attach(redial);
    const answer = redial.inbound.map(frame => frame.type);
    await untilRemoved(redial);
    const beforeRemoved = held(f.view);
    await redial.drain();
    if (writer().fileMissing !== null) releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);

    expect({ another: redial !== f.socket, resumes: redial.query("version"), answer, beforeRemoved, after: held(f.view),
      missing: writer().fileMissing !== null, pushes: redial.pushes().length }).toEqual({
      another: true, resumes: null, answer: ["hello", "snapshot", "removed"],
      beforeRemoved: { tab: "theirs", editor: "theirs", saved: "theirs", token: "1000000000" },
      after: { tab: "theirs", editor: "theirs", saved: "theirs", token: null }, missing: true, pushes: 0,
    });
  });

  test("a tab that holds an edit and whose socket is lost while it waits pushes nothing into the session that let its file go, at the redial's answer or after it", async () => {
    const f = await waitsForRemoved("helloZ", "hello");
    f.authority.lose(f.socket);
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    const redial = last();
    f.authority.attach(redial);
    await untilRemoved(redial);
    const beforeRemoved = { pushes: redial.pushes().length, state: writer().doc?.state, tab: writer().content };
    await redial.drain();
    if (writer().fileMissing !== null) releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);

    expect({ resumes: redial.query("version"), beforeRemoved, pushes: redial.pushes().length, taken: f.authority.accepted.length,
      tab: writer().content, editor: text(f.view), unsaved: isDirty(writer()), missing: writer().fileMissing !== null }).toEqual({
      resumes: null, beforeRemoved: { pushes: 0, state: "connecting", tab: "helloZ" }, pushes: 0, taken: 0,
      tab: "helloZ", editor: "helloZ", unsaved: true, missing: true,
    });
  });

  // The removed ends the wait it was waited for. A session nobody released
  // by then (its tab's mount releases it on the missing state) attaches
  // nothing when the bound passes.
  test.each([
    ["a clean tab", "theirs", "theirs"],
    ["a tab that holds an edit", "helloZ", "hello"],
  ])("%s that heard the removed within the bound takes and pushes nothing once the bound has passed, released or not", async (_what, content, saved) => {
    const f = await waitsForRemoved(content, saved);
    await f.socket.drain();
    const missing = writer().fileMissing !== null;
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    await micro();

    expect({ missing, pushes: f.socket.pushes().length, tab: writer().content, editor: text(f.view), saved: writer().saved }).toEqual({
      missing: true, pushes: 0, tab: content, editor: content, saved,
    });
  });
});

describe("a read-only tab that holds text past its base", () => {
  /// The ways a tab is read-only, with what ends each.
  const READ_ONLY = [
    ["in read mode", { readMode: true }, (t: FileTab) => { t.readMode = false; }],
    ["of a file the disk refuses writes to", { fsWritable: false }, (t: FileTab) => { t.fsWritable = true; }],
  ] as const;
  /// The writer, read-only, with `content` over the saved text `saved`,
  /// attached to a server that holds `held`.
  async function readOnlyOver(how: Partial<FileTab>, content: string, saved: string, held: string) {
    resetLayout([fileTab({ id: "writer", mode: "source", content, saved, savedMtimeNs: "1000000000", ...how })]);
    const authority = new Authority(held);
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    return { authority, session, socket, view };
  }
  /// The edits the editor holds as its own and the server has not confirmed.
  const unconfirmed = (view: EditorView): number => {
    try { return sendableUpdates(view.state).length; } catch { return 0; }
  };

  // The judgment proved the tab's text descends from the server's, so the tab
  // names that text with its version and object, as a tab no editor is bound
  // to does.
  test.each(READ_ONLY)("a tab %s builds no edit of that text at its first snapshot, and builds and sends it once it can be written", async (_how, how, writable) => {
    const f = await readOnlyOver(how, "helloZ", "hello", "hello");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const readOnly = { unconfirmed: unconfirmed(f.view), pushes: f.socket.pushes().length, tab: writer().content, editor: text(f.view),
      unsaved: isDirty(writer()), asks: f.session.firstAttachChoicePending(),
      names: { saved: writer().saved, version: writer().authorityVersion ?? null, object: writer().authorityEpoch ?? null } };
    writable(writer());
    f.session.tabTurnedWritable();
    await micro();
    const sent = { unconfirmed: unconfirmed(f.view), pushes: f.socket.pushes().length };
    await f.authority.settle();

    expect({ readOnly, sent, server: f.authority.text.toString(), disk: f.authority.disk, unsaved: isDirty(writer()), writes }).toEqual({
      readOnly: { unconfirmed: 0, pushes: 0, tab: "helloZ", editor: "helloZ", unsaved: true, asks: false,
        names: { saved: "hello", version: 0, object: f.authority.epoch } },
      sent: { unconfirmed: 1, pushes: 1 }, server: "helloZ", disk: "helloZ", unsaved: false, writes: [],
    });
  });

  // No edit of the tab's waits in the editor for an update to meet: the
  // server's text moved past the tab's base, so the tab's text is judged
  // against it as at any first attach.
  test("another writer's edit heard while it is read-only reaches the editor in no part, and the session asks which text to keep", async () => {
    const f = await readOnlyOver({ readMode: true }, "helloZ", "hello", "hello");
    f.authority.take("hello\nthere");
    await f.socket.drain();

    expect({ editor: text(f.view), tab: writer().content, saved: writer().saved, asks: f.session.firstAttachChoicePending(),
      reason: writer().doc?.choiceReason ?? null, pushes: f.socket.pushes().length }).toEqual({
      editor: "helloZ", tab: "helloZ", saved: "hello", asks: true, reason: "first_attach", pushes: 0,
    });
  });

  test.each(READ_ONLY)("Overwrite server text chosen on a tab %s sends nothing and leaves the question open with the reason; once the tab can be written, it is taken", async (_how, how, writable) => {
    const f = await readOnlyOver(how, "mine", "base", "theirs");
    const asked = f.session.firstAttachChoicePending();
    chooseFirstAttachForTab("writer", "overwrite");
    await micro();
    const refused = { asks: f.session.firstAttachChoicePending(), line: writer().saveError ?? null, pushes: f.socket.pushes().length,
      unconfirmed: unconfirmed(f.view), editor: text(f.view), tab: writer().content };
    // Told so while the tab is still read-only, the session changes nothing.
    f.session.tabTurnedWritable();
    await micro();
    const stillReadOnly = writer().saveError ?? null;
    writable(writer());
    f.session.tabTurnedWritable();
    await micro();
    const writableAgain = { asks: f.session.firstAttachChoicePending(), line: writer().saveError ?? null, pushes: f.socket.pushes().length };
    chooseFirstAttachForTab("writer", "overwrite");
    await micro();
    await f.authority.settle();

    expect({ asked, refused, stillReadOnly, writableAgain, asks: f.session.firstAttachChoicePending(), server: f.authority.text.toString(),
      unsaved: isDirty(writer()) }).toEqual({
      asked: true,
      refused: { asks: true, line: SENTENCES.overwriteReadOnly, pushes: 0, unconfirmed: 0, editor: "mine", tab: "mine" },
      stillReadOnly: SENTENCES.overwriteReadOnly,
      writableAgain: { asks: true, line: SENTENCES.choosing, pushes: 0 },
      asks: false, server: "mine", unsaved: false,
    });
  });

  // Use server text sends nothing, so a read-only tab takes it, and the
  // reason an Overwrite was refused for ends with the question.
  test("Use server text is taken on a read-only tab, after an Overwrite it refused too, and the save line says nothing more", async () => {
    const f = await readOnlyOver({ readMode: true }, "mine", "base", "theirs");
    chooseFirstAttachForTab("writer", "overwrite");
    await micro();
    const refused = writer().saveError ?? null;
    chooseFirstAttachForTab("writer", "reload");
    await micro();

    expect({ refused, asks: f.session.firstAttachChoicePending(), editor: text(f.view), tab: writer().content, pushes: f.socket.pushes().length,
      unsaved: isDirty(writer()), line: writer().saveError ?? null }).toEqual({
      refused: SENTENCES.overwriteReadOnly, asks: false, editor: "theirs", tab: "theirs", pushes: 0, unsaved: false, line: null,
    });
  });

  // The question ends with the session too. The reason an Overwrite was
  // refused for is a sentence about the live channel, and none stays on a
  // tab with no session.
  test("the reason a refused Overwrite left on the save line ends with the session", async () => {
    const f = await readOnlyOver({ readMode: true }, "mine", "base", "theirs");
    chooseFirstAttachForTab("writer", "overwrite");
    await micro();
    const refused = { asks: f.session.firstAttachChoicePending(), line: writer().saveError ?? null };
    releaseDocSession("writer", { immediate: true });
    await micro();

    expect({ refused, line: writer().saveError ?? null, tab: writer().content, unsaved: isDirty(writer()) }).toEqual({
      refused: { asks: true, line: SENTENCES.overwriteReadOnly }, line: null, tab: "mine", unsaved: true,
    });
  });

  // What the person typed before the tab was read-only is an edit as typed,
  // which the editor goes on carrying: it is sent when the tab can be written.
  test("an edit typed before the tab turned read-only is sent when the tab can be written again, with nothing else to pump it", async () => {
    const f = await setup();
    writer().readMode = true;
    append(f.view, "Z"); await micro();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const readOnly = { pushes: f.socket.pushes().length, unconfirmed: unconfirmed(f.view) };
    writer().readMode = false;
    f.session.tabTurnedWritable();
    await micro();
    await f.authority.settle();

    expect({ readOnly, pushes: f.socket.pushes().length, server: f.authority.text.toString(), unsaved: isDirty(writer()) }).toEqual({
      readOnly: { pushes: 0, unconfirmed: 1 }, pushes: 1, server: "helloZ", unsaved: false,
    });
  });
});

describe("an unedited CRLF file", () => {
  test("a tab read from a file with CRLF line ends attaches to the session's LF text: it reads saved, sends nothing, and its close asks nothing", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "a\r\nb", saved: "a\r\nb" })]);
    const authority = new Authority("a\nb");
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    const attached = { unsaved: isDirty(writer()), tab: writer().content, saved: writer().saved, pushes: socket.pushes().length };
    const closing = closeTab("pane-test", "writer");
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);
    const asked = confirmState.open;
    if (asked) resolveConfirm(false);
    await closing;
    expect({ attached, asked, open: readTab("writer") !== undefined, writes }).toEqual({
      attached: { unsaved: false, tab: "a\nb", saved: "a\nb", pushes: 0 }, asked: false, open: false, writes: [],
    });
  });
});

describe("what a session's attach answer says again after it", () => {
  test("the tab's own edit meets a session that holds another writer's text and a write that failed: the choice's line stays over the error said again, and Use server text leaves that error as the line", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello mine", saved: "hello" })]);
    const authority = new Authority("hello");
    authority.take("hello theirs");
    authority.failing = "No space left on device";
    authority.flush();
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(writer(), session);
    await micro();
    authority.attach(socket);
    const answer = socket.inbound.map(frame => frame.type);
    await socket.drain();
    const asked = { choice: session.firstAttachChoicePending(), line: writer().saveError ?? null };
    session.chooseFirstAttach("reload");
    await micro();
    expect({ answer, asked, chosen: { tab: writer().content, line: writer().saveError ?? null, unsaved: isDirty(writer()) } })
      .toEqual({
        answer: ["hello", "snapshot", "flush"],
        asked: { choice: true, line: SENTENCES.choosing },
        chosen: { tab: "hello theirs", line: "the server could not write it (No space left on device)", unsaved: true },
      });
  });

  test.each(["a resume of the same session", "a new session's snapshot"] as const)("Y taken and not written, the tab marked unsaved and its socket lost, then the file deleted and the session made to let it go, then %s: its clean word before the removed said again ends nothing, and the tab keeps Y unsaved and missing its file", async (how) => {
    const f = await twoWindows();
    await confirmed(f, "Y");
    // The server says it could not write Y, which marks the tab.
    f.socket.inbound.push({ type: "flush", dirty: true, error: "No space left on device" });
    await f.socket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    const held = { mark: writer().unresolvedLiveSave === true, writes: [...writes] };
    // Another program deleted the file, and another window took the disk's side.
    f.authority.conflict(true);
    await f.observerSocket.drain();
    await f.authority.resolveReloadGone("404").catch(() => {});
    await f.observerSocket.drain();
    if (how === "a new session's snapshot") {
      releaseDocSession("writer", { immediate: true });
      acquireDocSession(writer());
      await micro();
    } else {
      await vi.advanceTimersByTimeAsync(500);
    }
    const next = last();
    const query = next.query("version") === null ? "snapshot" : "resume";
    f.authority.attach(next);
    const answer = next.inbound.map(frame => frame.type);
    await next.drain();
    expect({ held, query, answer, missing: writer().fileMissing !== null, mark: writer().unresolvedLiveSave === true,
      tab: writer().content, unsaved: isDirty(writer()) }).toEqual({
      held: { mark: true, writes: [] },
      query: how === "a resume of the same session" ? "resume" : "snapshot",
      answer: how === "a resume of the same session"
        ? ["hello", "updates", "conflict", "flush", "removed"]
        : ["hello", "snapshot", "removed"],
      missing: true, mark: true, tab: "helloY", unsaved: true,
    });
  });
});

describe("a write the session took and could not flush", () => {
  test("a tab with no session saves into a session whose flush fails, then saves again once the disk takes writes: the 503 names the version the session holds the sent text at, so the next save lands and is not met as the tab's own conflict", async () => {
    const f = await setup();
    // The page's session for the writer ends; the server's goes on, for the
    // observer.
    releaseDocSession("writer", { immediate: true });
    f.authority.failing = "No space left on device";
    writer().content = "helloY";
    const first = await saveTab(writer()).then(() => "saved", (e: Error) => e.message);
    const after = { saved: writer().saved, version: writer().authorityVersion ?? null, mark: writer().unresolvedLiveSave === true,
      unsaved: isDirty(writer()) };
    f.authority.failing = null;
    writer().content = "helloYZ";
    const second = await saveTab(writer()).then(() => "saved", (e: Error) => e.message);
    expect({ first, after, second, dialog: conflictDialog.open, server: f.authority.text.toString(), disk: f.authority.disk,
      writes, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true }).toEqual({
      first: "doc session accepted the write but the disk flush failed; retry",
      after: { saved: "helloY", version: 1, mark: true, unsaved: true }, second: "saved",
      dialog: false, server: "helloYZ", disk: "helloYZ", writes: ["helloY", "helloYZ"], unsaved: false, mark: false,
    });
  });
});

// chan-server takes no push into a session that let its file go: it answers
// the push with an error named `removed` and closes the socket. The page
// keeps what the push carried as unsent text, marks the tab missing its file
// and leaves no push in doubt, so Save here is the person's way to write the
// text again, and it dials no socket to send the edit into the same refusal.
describe("a push refused by a session that let its file go", () => {
  /// What FileEditorTab's effect does for a tab missing its file: it
  /// releases the tab's session at once.
  function host() {
    if (writer().fileMissing !== null && docSessionFor("writer") !== undefined) releaseDocSession("writer", { immediate: true });
  }
  /// Deliver what waits on `socket`, the host acting after each frame.
  async function hear(socket: Socket, frames = socket.inbound.length) {
    for (let i = 0; i < frames && socket.inbound.length > 0; i++) { socket.deliver(); await micro(); host(); }
  }
  const tabState = () => ({ tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()),
    missing: writer().fileMissing !== null, pushUnanswered: writer().unresolvedLivePush === true });
  const KEPT = { tab: "helloA", saved: "hello", unsaved: true, missing: true, pushUnanswered: false };

  /// "A" typed and on the wire as another program deletes the file. The
  /// session lets the file go and says `removed`, then reads the push and
  /// refuses it. chan-server forwards what it queued for a socket unless that
  /// socket's push is there to read first, and then the refusal's close
  /// leaves the queued `removed` unsent: `heard` says which the page gets.
  async function refused(heard: "removed, then the refusal" | "the refusal alone") {
    const f = await setup();
    append(f.view, "A"); await micro();
    expect(f.socket.pushes(), "fixture: the edit is on the wire").toHaveLength(1);
    f.authority.deleted();
    if (heard === "the refusal alone") f.socket.inbound.length = 0;
    f.authority.process(f.socket);
    expect(f.socket.inbound.map(frame => frame.reason ?? frame.type)).toEqual(
      heard === "the refusal alone" ? ["removed"] : ["removed", "removed"]);
    return f;
  }

  /// Save here, with the path read as gone, then a session takes the tab
  /// again over the file that write made.
  async function saveHereAndAttach(f: Fixture) {
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found: notes/a.md"));
    await saveMissingTabHere("writer");
    const call = vi.mocked(api.write).mock.calls.at(-1);
    const saved = { body: call?.[1] ?? null, createOnly: call?.[7] ?? false, unsaved: isDirty(writer()),
      missing: writer().fileMissing !== null };
    unmount(f);
    f.session = acquireDocSession(writer())!;
    f.view = mount(writer(), f.session);
    await micro();
    const socket = last();
    f.authority.attach(socket); await socket.drain();
    await f.authority.settle();
    return { saved, sent: socket.pushes().length, accepted: f.authority.accepted.length, server: f.authority.text.toString(),
      disk: f.authority.disk, tab: text(f.view), unsaved: isDirty(writer()) };
  }

  test.each(["removed, then the refusal", "the refusal alone"] as const)("%s: the text stays in the tab unsaved, the tab is missing its file with no push in doubt and no dial, and Save here writes it once", async (heard) => {
    const f = await refused(heard);
    const dials = sockets.length;
    // Before the push is answered, a `removed` marks nothing: the answer says
    // whether the push was taken.
    const waiting = heard === "the refusal alone" ? null : (await hear(f.socket, 1), writer().fileMissing !== null);
    await hear(f.socket);
    const answered = tabState();
    // The server closes the socket after its error frame.
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const settled = { ...tabState(), dials: sockets.length - dials, pushes: f.socket.pushes().length, paused: isDocSavePaused(writer()) };
    const after = await saveHereAndAttach(f);

    expect({ waiting, answered, settled, after }).toEqual({
      waiting: heard === "the refusal alone" ? null : false,
      answered: KEPT,
      settled: { ...KEPT, dials: 0, pushes: 1, paused: false },
      after: { saved: { body: "helloA", createOnly: true, unsaved: false, missing: false },
        sent: 0, accepted: 0, server: "helloA", disk: "helloA", tab: "helloA", unsaved: false },
    });
  });

  // A guard: the session dials nothing after the refusal by itself, before
  // the tab's host has released it. A dial would attach to the same session
  // and send the edits into the same refusal.
  test("the refusal alone, with the session not yet released: no socket is dialed and nothing is sent again", async () => {
    const f = await refused("the refusal alone");
    const dials = sockets.length;
    await f.socket.drain();
    f.socket.drop();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);

    expect({ ...tabState(), session: docSessionFor("writer") !== undefined, dials: sockets.length - dials,
      pushes: f.socket.pushes().length }).toEqual({ ...KEPT, session: true, dials: 0, pushes: 1 });
  });

  test("a resume that sends the edits typed while its socket was down, into a session that let its file go meanwhile: refused, kept, missing, nothing in doubt", async () => {
    const f = await setup();
    f.socket.drop();
    f.authority.attachments.delete(f.socket);
    append(f.view, "A"); await micro();
    f.authority.deleted();
    await vi.advanceTimersByTimeAsync(500);
    const resumed = last();
    expect([resumed.query("version"), resumed.query("epoch")]).toEqual(["0", f.authority.epoch]);
    f.authority.attach(resumed);
    expect(resumed.inbound.map(frame => frame.type)).toEqual(["hello", "updates", "conflict", "flush", "removed"]);
    // The edits leave at the answer's first frame, before the rest is read.
    await hear(resumed, 2);
    expect(resumed.pushes(), "fixture: the edits left at the resumed answer").toHaveLength(1);
    f.authority.process(resumed);
    const dials = sockets.length;
    await hear(resumed);
    resumed.drop();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);

    expect({ ...tabState(), dials: sockets.length - dials, refused: f.authority.refused.length, accepted: f.authority.accepted.length,
      paused: isDocSavePaused(writer()) }).toEqual({ ...KEPT, dials: 0, refused: 1, accepted: 0, paused: false });
  });

  // A server of the previous release takes the push all the same. The tab is
  // missing its file once the push is answered, with nothing sent after it.
  test("removed, then the push taken by a server that refuses none: the tab is missing once the push is answered, and nothing more is sent", async () => {
    const f = await setup();
    f.authority.refusesRemoved = false;
    append(f.view, "A"); await micro();
    f.authority.deleted();
    await hear(f.socket, 1);
    // Typed while the push is unanswered: unsent text behind it.
    append(f.view, "B"); await micro();
    const waiting = { missing: writer().fileMissing !== null, pushes: f.socket.pushes().length };
    f.authority.process(f.socket);
    await hear(f.socket);

    expect({ waiting, pushes: f.socket.pushes().length, accepted: f.authority.accepted.length, tab: writer().content,
      missing: writer().fileMissing !== null, pushUnanswered: writer().unresolvedLivePush === true }).toEqual({
      waiting: { missing: false, pushes: 1 }, pushes: 1, accepted: 1, tab: "helloAB", missing: true, pushUnanswered: false,
    });
  });

  // Nothing answered the push: it stays in doubt, as a push whose socket was
  // lost does, and the tab is marked missing all the same.
  test.each([
    ["the socket lost before the push is answered", async (f: Fixture) => { f.socket.drop(); await micro(); }],
    ["no answer within the bound", async (_f: Fixture) => { await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1); }],
    ["the session released before the push is answered", async (_f: Fixture) => { releaseDocSession("writer", { immediate: true }); }],
  ] as const)("removed, then %s: the tab is missing its file and the push stays in doubt", async (_what, then) => {
    const f = await setup();
    append(f.view, "A"); await micro();
    f.authority.deleted();
    await hear(f.socket, 1);
    const waiting = writer().fileMissing !== null;
    await then(f);
    host();
    await micro();

    expect({ waiting, ...tabState() }).toEqual({ waiting: false, ...KEPT, pushUnanswered: true });
  });
});


describe("a file that goes while the page cannot hear the session that holds its tab", () => {
  /// The files route's answers for the path: the file's text, or not found
  /// once the file is gone. `loads` counts the reads that load the tab,
  /// `probes` the ones that only ask whether the file is there.
  function filesRoute(file: { gone: boolean }) {
    const answer = () => {
      if (file.gone) throw new ApiError(404, "not found: notes/a.md");
      return { path: "notes/a.md", content: "helloY", mtime: 2, mtime_ns: "2000000000", writable: true };
    };
    const loads = vi.spyOn(api, "readStream").mockImplementation(async () => answer() as Awaited<ReturnType<typeof api.readStream>>);
    const probes = vi.spyOn(api, "read").mockImplementation(async () => answer() as Awaited<ReturnType<typeof api.read>>);
    vi.spyOn(api, "search").mockResolvedValue([]);
    return { reads: () => loads.mock.calls.length + probes.mock.calls.length, loads: () => loads.mock.calls.length };
  }
  /// What a person sees: whether the tab is missing its file, its text, and
  /// whether it reads saved.
  const reads = () => ({ missing: writer().fileMissing !== null, tab: writer().content, unsaved: isDirty(writer()) });
  /// Y typed, taken by the server and written, so the tab reads saved over
  /// "helloY"; then the socket is lost.
  async function savedThenLost(f: Fixture) {
    await confirmed(f, "Y");
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    f.authority.lose(f.socket); f.socket.drop();
    await micro();
    expect({ state: writer().doc?.state, ...reads() }, "fixture: the tab reads saved while its session redials")
      .toEqual({ state: "reconnecting", missing: false, tab: "helloY", unsaved: false });
  }
  /// The server answers the redial: it holds no session for the path and
  /// finds no file there.
  async function refused() {
    const next = last();
    next.open();
    next.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not found: notes/a.md" });
    await next.drain();
    next.drop();
    await micro();
  }

  test("the watcher's removal heard while the session redials, then the redial refused: the removal is not dropped, and the tab is missing its file", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    // The server closed its session and the file was removed, neither heard.
    file.gone = true;
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(400);
    const redialing = { state: writer().doc?.state, read: route.reads(), ...reads() };
    await vi.advanceTimersByTimeAsync(200);
    await refused();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ redialing, ended: reads() }).toEqual({
      redialing: { state: "reconnecting", read: 0, missing: false, tab: "helloY", unsaved: false },
      ended: { missing: true, tab: "helloY", unsaved: true },
    });
  });

  test("the watcher's removal heard while the session redials, and no redial answered: once the session is past its grace the files route is asked, and the tab is missing its file", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    file.gone = true;
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(500);
    const redialing = { state: writer().doc?.state, read: route.reads(), missing: writer().fileMissing !== null };
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ redialing, ended: reads() }).toEqual({
      redialing: { state: "reconnecting", read: 0, missing: false },
      ended: { missing: true, tab: "helloY", unsaved: false },
    });
  });

  test("the watcher's removal heard while the session redials, and the session's own word on the redial: its removed marks the tab, and the files route is not asked", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    file.gone = true;
    f.authority.deleted();
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ ...reads(), read: route.reads() }).toEqual({ missing: true, tab: "helloY", unsaved: false, read: 0 });
  });

  test("the watcher's removal heard while the session redials, and a redial the server answers with the file's text: the tab is not missing, and the removal heard is forgotten", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    // Another program replaced the file: gone for a moment, then back.
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(500);
    await redial(f);
    const answered = { state: writer().doc?.state, ...reads() };
    // The session ends later, for another reason: nothing is read then.
    releaseDocSession("writer", { immediate: true });
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ answered, ended: reads(), read: route.reads() }).toEqual({
      answered: { state: "attached", missing: false, tab: "helloY", unsaved: false },
      ended: { missing: false, tab: "helloY", unsaved: false }, read: 0,
    });
  });

  test("the watcher's removal heard while the session redials, then its word that the file is back: nothing is asked when the redials fail", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    scheduleMissingFileCheck("writer", "notes/a.md");
    cancelMissingFileCheck("writer");
    await vi.advanceTimersByTimeAsync(500);
    last().drop();
    await vi.advanceTimersByTimeAsync(1000);
    last().drop();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ state: writer().doc?.state, ...reads(), read: route.reads() }).toEqual({
      state: "degraded", missing: false, tab: "helloY", unsaved: false, read: 0,
    });
  });

  test("the watcher's removal heard on an attached tab, then the server's closed frame with no removed: the tab is missing its file", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await confirmed(f, "Y");
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    file.gone = true;
    scheduleMissingFileCheck("writer", "notes/a.md");
    await vi.advanceTimersByTimeAsync(400);
    const attached = { state: writer().doc?.state, read: route.reads(), missing: writer().fileMissing !== null };
    f.authority.close("reset");
    await f.socket.drain();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ attached, ended: reads() }).toEqual({
      attached: { state: "attached", read: 0, missing: false },
      ended: { missing: true, tab: "helloY", unsaved: false },
    });
  });

  test("a redial refused with no word from the watcher, the file gone: the files route is asked, and the tab is missing its file", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    file.gone = true;
    await vi.advanceTimersByTimeAsync(500);
    await refused();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ ...reads(), state: writer().doc?.state ?? null, loads: route.loads() }).toEqual({
      missing: true, tab: "helloY", unsaved: true, state: "degraded", loads: 0,
    });
  });

  test("a redial refused with no word from the watcher, and a files route that fails another way: the tab is not marked missing", async () => {
    const f = await setup();
    await savedThenLost(f);
    const probe = vi.spyOn(api, "read").mockRejectedValue(new ApiError(503, "the workspace is closing"));
    await vi.advanceTimersByTimeAsync(500);
    await refused();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ ...reads(), probes: probe.mock.calls.length }).toEqual({ missing: false, tab: "helloY", unsaved: true, probes: 1 });
  });

  test("a redial refused with no word from the watcher, the file still there: the files route is asked once, nothing is loaded, and the tab keeps its text", async () => {
    const f = await setup();
    const file = { gone: false };
    const route = filesRoute(file);
    await savedThenLost(f);
    await vi.advanceTimersByTimeAsync(500);
    await refused();
    await vi.advanceTimersByTimeAsync(400);
    await micro();

    expect({ ...reads(), state: writer().doc?.state ?? null, read: route.reads(), loads: route.loads() }).toEqual({
      missing: false, tab: "helloY", unsaved: true, state: "degraded", read: 1, loads: 0,
    });
  });
});

describe("a session the server refuses for good at a redial", () => {
  /// The server's answer to the redial: a refusal no later dial changes.
  async function refused(reason: string, message: string) {
    const next = last();
    next.open();
    next.inbound.push({ type: "hello" }, { type: "error", reason, message });
    await next.drain();
    next.drop();
    await micro();
  }
  const marked = () => ({ tab: writer().content, saved: writer().saved, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
    line: writer().saveError ?? null, held: isDocSavePaused(writer()), state: writer().doc?.state ?? null });

  // The session that took the text is not there to write it, and no other
  // will be: nothing says the file holds what the tab names as saved.
  test.each([
    ["attach-failed", "not found: notes/a.md"],
    ["doc-too-large", "this document is too large to keep a recovery copy of its unsaved text"],
  ])("Y taken by the server and not written, the socket lost, and the redial refused as %s: the tab reads unsaved, and its saves are the files route's", async (reason, message) => {
    const f = await setup();
    vi.spyOn(api, "read").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 1, mtime_ns: "1000000000",
      writable: true } as Awaited<ReturnType<typeof api.read>>);
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    await micro();
    const before = marked();
    await vi.advanceTimersByTimeAsync(500);
    await refused(reason, message);

    expect({ before, after: marked() }).toEqual({
      before: { tab: "helloY", saved: "helloY", unsaved: false, mark: false, line: null, held: true, state: "reconnecting" },
      after: { tab: "helloY", saved: "helloY", unsaved: true, mark: true, line: SENTENCES.stoppedUnwritten, held: false, state: "degraded" },
    });
  });

  test("text typed since the server's last word, the socket lost, and the redial refused: the tab reads unsaved, and the line says the server did not confirm those edits", async () => {
    const f = await setup();
    vi.spyOn(api, "read").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 1, mtime_ns: "1000000000",
      writable: true } as Awaited<ReturnType<typeof api.read>>);
    await confirmed(f, "Y");
    f.authority.lose(f.socket); f.socket.drop();
    append(f.view, "Z"); await micro();
    await vi.advanceTimersByTimeAsync(500);
    await refused("attach-failed", "not found: notes/a.md");
    const m = marked();

    expect({ tab: m.tab, saved: m.saved, unsaved: m.unsaved, mark: m.mark, held: m.held }).toEqual({
      tab: "helloYZ", saved: "helloY", unsaved: true, mark: true, held: false,
    });
    expect(m.line).toMatch(/^Save unconfirmed: /);
  });

  // A guard: a first dial the server refuses has heard nothing of a server
  // that held the tab's text, and the tab's saved text is the files route's.
  test("a first dial refused for good: the tab reads saved, as the files route left it", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    vi.spyOn(api, "read").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 1, mtime_ns: "1000000000",
      writable: true } as Awaited<ReturnType<typeof api.read>>);
    acquireDocSession(readTab("writer")!);
    const socket = last();
    socket.open();
    socket.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not editable text" });
    await socket.drain();
    socket.drop();
    await micro();
    const m = marked();

    expect({ unsaved: m.unsaved, mark: m.mark, line: m.line, state: m.state }).toEqual({ unsaved: false, mark: false, line: null, state: "degraded" });
  });
});

describe("a rename that takes a tab from a session holding text the server has not written", () => {
  /// The tab at its new path, taken by a session whose server object was
  /// built from the file the move put there, which holds `moved`.
  async function takenAt(moved: string) {
    const tab = readTab("writer")!;
    const authority = new Authority(moved);
    server = authority;
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    return { authority, session, socket, view };
  }
  const reads = () => ({ path: writer().path, tab: writer().content, unsaved: isDirty(writer()), mark: writer().unresolvedLiveSave === true,
    line: writer().saveError ?? null });

  // The server writes the text to the file at the path the tab left, and
  // the file that moved never holds it: nothing says the tab's text is in the
  // file the tab is on now.
  test.each([
    ["the file", "notes/a.md", "notes/b.md", "notes/b.md"],
    ["its folder", "notes", "docs", "docs/a.md"],
  ])("Y taken by the server and not written, then the rename of %s: the tab reads unsaved, and the session at the new path keeps its text and asks", async (_what, from, to, path) => {
    const f = await setup();
    await confirmed(f, "Y");
    const before = reads();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    rekeyTabsForRename(from, to);
    const renamed = reads();
    const next = await takenAt("hello");

    expect({ before, renamed, taken: { ...reads(), editor: text(next.view), asks: next.session.firstAttachChoicePending(),
      pushes: next.socket.pushes().length, server: next.authority.text.toString() } }).toEqual({
      before: { path: "notes/a.md", tab: "helloY", unsaved: false, mark: false, line: null },
      renamed: { path, tab: "helloY", unsaved: true, mark: true, line: SENTENCES.stoppedUnwritten },
      taken: { path, tab: "helloY", unsaved: true, mark: true, line: "Saving paused: choose which text to keep.",
        editor: "helloY", asks: true, pushes: 0, server: "hello" },
    });
  });

  test("the same over a file the move brought with the text in it: the session at the new path takes the tab with nothing asked, and its mark ends", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    rekeyTabsForRename("notes/a.md", "notes/b.md");
    const next = await takenAt("helloY");

    expect({ ...reads(), editor: text(next.view), asks: next.session.firstAttachChoicePending(), pushes: next.socket.pushes().length }).toEqual({
      path: "notes/b.md", tab: "helloY", unsaved: false, mark: false, line: null, editor: "helloY", asks: false, pushes: 0,
    });
  });

  // A guard: text the server said it wrote went with the file.
  test("Y taken and written, then the rename: the tab reads saved at its new path", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    f.authority.flush(); await f.socket.drain(); await f.observerSocket.drain();
    f.view.destroy(); editors.splice(editors.indexOf(f.view), 1);
    rekeyTabsForRename("notes/a.md", "notes/b.md");

    expect(reads()).toEqual({ path: "notes/b.md", tab: "helloY", unsaved: false, mark: false, line: null });
  });

  // A guard: a release that leaves the tab at its path leaves the write to
  // the server, as before.
  test("Y taken and not written, then a release at the same path: the tab reads saved", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    releaseDocSession("writer", { immediate: true });

    expect(reads()).toEqual({ path: "notes/a.md", tab: "helloY", unsaved: false, mark: false, line: null });
  });
});

describe("a move this page asked for, whose server says removed at the path the file leaves before the move is answered", () => {
  const FROM = "notes/a.md";
  const TO = "notes/b.md";
  /// What the file browser does at a move's answer: its tabs follow the file,
  /// and the move is no longer on its way.
  function moveAnswered() {
    for (const view of editors.splice(0)) view.destroy();
    rekeyTabsForRename(FROM, TO);
    for (const id of ["writer", "observer"]) clearMovedTabMissing(id);
    ownMoveIsOut([FROM], false);
  }
  /// The writer at its new path, taken by a session whose server object was
  /// built from the file the move put there, which holds `moved`.
  async function takenAt(moved: string) {
    const tab = readTab("writer")!;
    const authority = new Authority(moved);
    server = authority;
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    return { authority, session, socket, view };
  }
  const reads = (id = "writer") => {
    const t = readTab(id)!;
    return { path: t.path, tab: t.content, missing: t.fileMissing !== null, unsaved: isDirty(t), mark: t.unresolvedLiveSave === true,
      line: t.saveError ?? null, token: t.savedMtimeNs ?? null };
  };

  test("the removed reaches a clean tab first: the tab is not missing its file and keeps what it names, and at the answer the session at the new path takes it with nothing asked or sent", async () => {
    const f = await setup();
    ownMoveIsOut([FROM], true);
    f.authority.moveWrites();
    f.authority.moveRenamed();
    await f.socket.drain(); await f.observerSocket.drain();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    const during = { writer: reads(), observer: reads("observer"), version: writer().authorityVersion ?? null,
      redials: sockets.length - 2 };
    moveAnswered();
    const next = await takenAt("hello");

    expect({ during, after: reads(), out: { editor: text(next.view), asks: next.session.firstAttachChoicePending(),
      pushes: next.socket.pushes().length, state: writer().doc?.state } }).toEqual({
      during: {
        writer: { path: FROM, tab: "hello", missing: false, unsaved: false, mark: false, line: null, token: "1000000000" },
        observer: { path: FROM, tab: "hello", missing: false, unsaved: false, mark: false, line: null, token: "1000000000" },
        version: 0, redials: 0,
      },
      after: { path: TO, tab: "hello", missing: false, unsaved: false, mark: false, line: null, token: "1000000000" },
      out: { editor: "hello", asks: false, pushes: 0, state: "attached" },
    });
  });

  test("text the server took before the move's write goes with the file: the removed marks nothing, and the tab reads saved at its new path", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    ownMoveIsOut([FROM], true);
    f.authority.moveWrites();
    f.authority.moveRenamed();
    await f.socket.drain(); await f.observerSocket.drain();
    const during = reads();
    moveAnswered();
    const renamed = reads();
    const next = await takenAt("helloY");

    expect({ during: { missing: during.missing, unsaved: during.unsaved, mark: during.mark, tab: during.tab },
      renamed: { path: renamed.path, missing: renamed.missing, unsaved: renamed.unsaved, mark: renamed.mark, line: renamed.line },
      after: { ...reads(), editor: text(next.view), asks: next.session.firstAttachChoicePending(), pushes: next.socket.pushes().length } }).toEqual({
      during: { missing: false, unsaved: false, mark: false, tab: "helloY" },
      renamed: { path: TO, missing: false, unsaved: false, mark: false, line: null },
      after: { path: TO, tab: "helloY", missing: false, unsaved: false, mark: false, line: null, token: next.authority.mtimeNs,
        editor: "helloY", asks: false, pushes: 0 },
    });
  });

  // The refusal says nothing of the file: the session dials again at once,
  // and that dial waits for the move, which the page then follows.
  test("Z typed while the move is on its way, its push read after the move's write and refused as moving: Z stays the tab's, the tab is not missing its file, and the session at the new path sends Z once", async () => {
    const f = await setup();
    ownMoveIsOut([FROM], true);
    f.authority.moveWrites();
    append(f.view, "Z"); await micro();
    f.authority.process(f.socket);
    await f.socket.drain();
    f.socket.drop();
    f.authority.moveRenamed();
    await f.observerSocket.drain();
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + 1);
    const during = { ...reads(), editor: text(f.view), refused: f.authority.refused.length, pushUnanswered: writer().unresolvedLivePush === true,
      redials: sockets.length - 2 };
    moveAnswered();
    const next = await takenAt("hello");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);

    expect({ during, after: { ...reads(), token: null }, out: { editor: text(next.view), asks: next.session.firstAttachChoicePending(),
      pushes: next.socket.pushes().length, taken: next.authority.accepted.length, server: next.authority.text.toString(),
      disk: next.authority.disk, writes } }).toEqual({
      during: { path: FROM, tab: "helloZ", missing: false, unsaved: true, mark: false, line: null, token: "1000000000",
        editor: "helloZ", refused: 1, pushUnanswered: false, redials: 1 },
      after: { path: TO, tab: "helloZ", missing: false, unsaved: false, mark: false, line: null, token: null },
      out: { editor: "helloZ", asks: false, pushes: 1, taken: 1, server: "helloZ", disk: "helloZ", writes: [] },
    });
  });

  test("Z typed after the removed was heard is not sent to the session that said it, and the session at the new path sends it once", async () => {
    const f = await setup();
    ownMoveIsOut([FROM], true);
    f.authority.moveWrites();
    f.authority.moveRenamed();
    await f.socket.drain(); await f.observerSocket.drain();
    append(f.view, "Z"); await micro();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const during = { ...reads(), sent: f.socket.pushes().length, redials: sockets.length - 2 };
    moveAnswered();
    const next = await takenAt("hello");
    await vi.advanceTimersByTimeAsync(SETTLE_MS);

    expect({ during, after: { ...reads(), token: null }, out: { asks: next.session.firstAttachChoicePending(),
      pushes: next.socket.pushes().length, taken: next.authority.accepted.length, server: next.authority.text.toString() } }).toEqual({
      during: { path: FROM, tab: "helloZ", missing: false, unsaved: true, mark: false, line: null, token: "1000000000", sent: 0, redials: 0 },
      after: { path: TO, tab: "helloZ", missing: false, unsaved: false, mark: false, line: null, token: null },
      out: { asks: false, pushes: 1, taken: 1, server: "helloZ" },
    });
  });

  // The rename failed after the move's write: the server's session is as it
  // was, and said nothing but the refusal of the push it read meanwhile. The
  // session's dial after that refusal waits for the move, and meets the
  // session as the failed rename left it.
  test("a push refused as moving by a move whose rename then failed: the session's dial again takes a snapshot and sends the edit to the session it was refused by, once", async () => {
    const f = await setup();
    ownMoveIsOut([FROM], true);
    f.authority.moveWrites();
    append(f.view, "Z"); await micro();
    f.authority.process(f.socket);
    await f.socket.drain();
    f.socket.drop();
    f.authority.moveFailed();
    const during = { ...reads(), redials: sockets.length - 2 };
    ownMoveIsOut([FROM], false);
    await vi.advanceTimersByTimeAsync(500);
    const redial = last();
    const asked = { another: redial !== f.socket && redial !== f.observerSocket, resumes: redial.query("version") };
    f.authority.attach(redial); await redial.drain();
    await f.authority.settle();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);

    expect({ during, asked, after: reads(), out: { editor: text(f.view), taken: f.authority.accepted.length,
      server: f.authority.text.toString(), disk: f.authority.disk, state: writer().doc?.state, writes } }).toEqual({
      during: { path: FROM, tab: "helloZ", missing: false, unsaved: true, mark: false, line: null, token: "1000000000", redials: 0 },
      asked: { another: true, resumes: null },
      after: { path: FROM, tab: "helloZ", missing: false, unsaved: false, mark: false, line: null, token: f.authority.mtimeNs },
      out: { editor: "helloZ", taken: 1, server: "helloZ", disk: "helloZ", state: "attached", writes: [] },
    });
  });

  // The file moved and the page never heard the move's answer: the tab did
  // not follow, so the word that its file went stands.
  test("the removed heard, then the move ends with no answer the page could follow: the session asks the server again, and the tab is missing its file with its text", async () => {
    const f = await setup();
    append(f.view, "Z"); await micro();
    ownMoveIsOut([FROM], true);
    f.authority.moveWrites();
    f.authority.process(f.socket);
    await f.socket.drain();
    f.socket.drop();
    f.authority.moveRenamed();
    await f.observerSocket.drain();
    const during = { writer: reads().missing, observer: reads("observer").missing };
    ownMoveIsOut([FROM], false);
    await micro();
    // The writer's push was refused as moving, which says nothing of the
    // file: its session dials again on its own timer, as the observer, told
    // the file went, does at the move's end.
    await vi.advanceTimersByTimeAsync(500);
    // Each session's answer is the text the server's session let go, then
    // `removed`. The writer's editor still carries Z, which it sends nothing
    // of over that text.
    for (const socket of sockets.slice(2)) {
      f.authority.attach(socket); await socket.drain();
      while (socket.outbound.length) f.authority.process(socket);
      await socket.drain();
    }
    for (const id of ["writer", "observer"]) if (readTab(id)!.fileMissing !== null) releaseDocSession(id, { immediate: true });
    await vi.advanceTimersByTimeAsync(DOC_FLUSH_TIMEOUT_MS + SETTLE_MS);

    expect({ during, redials: sockets.length - 2, asked: sockets.slice(2).map(socket => socket.query("version")),
      writer: { ...reads(), token: null }, observer: reads("observer").missing, pushUnanswered: writer().unresolvedLivePush === true,
      taken: f.authority.accepted.length, writes }).toEqual({
      during: { writer: false, observer: false }, redials: 2, asked: [null, null],
      writer: { path: FROM, tab: "helloZ", missing: true, unsaved: true, mark: false, line: null, token: null },
      observer: true, pushUnanswered: false, taken: 0, writes: [],
    });
  });

  // A guard: the server refused the move (409 `unwritten_edits`) and marked
  // nothing, so no session heard of it.
  test("a move the server refused leaves the tab as it was: its session goes on, and what is typed is sent to it", async () => {
    const f = await setup();
    ownMoveIsOut([FROM], true);
    append(f.view, "Z"); await micro();
    ownMoveIsOut([FROM], false);
    await f.authority.settle();

    expect({ ...reads(), redials: sockets.length - 2, taken: f.authority.accepted.length, server: f.authority.text.toString(),
      state: writer().doc?.state }).toEqual({
      path: FROM, tab: "helloZ", missing: false, unsaved: false, mark: false, line: null, token: f.authority.mtimeNs,
      redials: 0, taken: 1, server: "helloZ", state: "attached",
    });
  });

  // The tab's dial is answered only once the move has let go of the path,
  // where no session and no file are left.
  test.each([
    ["the move is answered", true],
    ["the move ends with no answer the page could follow", false],
  ])("an attach refused for good while the move is on its way asks the files route nothing until %s", async (_how, answered) => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello", savedMtimeNs: "1000000000" })]);
    const read = vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found: notes/a.md"));
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(writer(), session);
    await micro();
    ownMoveIsOut([FROM], true);
    socket.open();
    socket.inbound.push({ type: "hello" }, { type: "error", reason: "attach-failed", message: "not found" });
    await socket.drain();
    await vi.advanceTimersByTimeAsync(SETTLE_MS);
    const during = { missing: reads().missing, asked: read.mock.calls.length };
    if (answered) moveAnswered();
    else ownMoveIsOut([FROM], false);
    await vi.advanceTimersByTimeAsync(SETTLE_MS);

    expect({ during, path: writer().path, missing: reads().missing, asked: read.mock.calls.map(call => call[0]) }).toEqual({
      during: { missing: false, asked: 0 }, path: answered ? TO : FROM, missing: !answered, asked: answered ? [] : [FROM],
    });
  });
});

// chan-server sends a Reload's update on the socket before it answers the
// request. The update is the Reload's own change, and text the person typed
// before choosing, which the editor lays over it, is the text the person
// gave up: neither is an edit since the choice, and the answer is adopted.
describe("a Reload from disk whose own update reaches the editor before its answer", () => {
  test("Z typed while the socket was down, given up by Reload from disk, and laid over the update by the redial: the tab takes the file's text and Z is never sent", async () => {
    const f = await setup();
    f.authority.lose(f.socket);
    f.socket.drop();
    append(f.view, "Z"); await micro();
    f.authority.disk = "DISK";
    const notice = vi.spyOn(notifications, "notify");
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      // The socket comes back while the request is out, and the server
      // sends the Reload's update before it answers.
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
      return f.authority.resolveReload();
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    // The host's value sync brings the tab's text to the editor.
    if (text(f.view) !== writer().content) {
      f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content }, annotations: externalValue.of(true) });
    }
    await micro();
    await f.authority.settle();

    expect({ editor: text(f.view), tab: writer().content, server: f.authority.text.toString(),
      notApplied: notice.mock.calls.some(([m]) => String(m).includes("was not applied")) }).toEqual({
      editor: "DISK", tab: "DISK", server: "DISK", notApplied: false,
    });
  });

  // Another writer's edit after the Reload, whose update reaches the editor
  // before the answer, is no edit of the person's: the answer is adopted, Z,
  // given up by the Reload, goes with what the session held for the text
  // given up and is never sent, and the session's snapshot then brings that
  // writer's newer text to the tab.
  test("Z typed while the socket was down, given up by Reload from disk, then a peer's edit after the Reload heard before the answer: Z is never sent, nothing says the reload was not applied, and the tab ends on the peer's text", async () => {
    const f = await setup();
    f.authority.lose(f.socket);
    f.socket.drop();
    append(f.view, "Z"); await micro();
    f.authority.disk = "DISK";
    const notice = vi.spyOn(notifications, "notify");
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      await vi.advanceTimersByTimeAsync(500);
      await redial(f);
      const answered = await f.authority.resolveReload();
      // Another window's edit, which the server takes after the Reload.
      f.authority.take("DISKP");
      await f.observerSocket.drain(); await f.socket.drain();
      return answered;
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    // The host's value sync brings the tab's text to the editor.
    if (text(f.view) !== writer().content) {
      f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content }, annotations: externalValue.of(true) });
    }
    await micro();
    // The session, told the tab took the disk's text, dials for a snapshot.
    await vi.advanceTimersByTimeAsync(500);
    const fresh = last();
    if (fresh !== f.socket && fresh.readyState === 0) {
      f.authority.attach(fresh); await fresh.drain();
      f.socket = fresh;
    }
    await f.authority.settle();

    expect({ editor: text(f.view), tab: writer().content, server: f.authority.text.toString(),
      sent: f.authority.accepted.filter((push) => JSON.stringify(push.updates).includes("Z")).length,
      notApplied: notice.mock.calls.some(([m]) => String(m).includes("was not applied")) }).toEqual({
      editor: "DISKP", tab: "DISKP", server: "DISKP", sent: 0, notApplied: false,
    });
  });

  // A guard: Z typed while the request is out is the person's edit since the
  // choice, and is kept, whatever the update brought first.
  test("Z typed while the request is out, after the update: the tab keeps it and it is sent once the answer is in", async () => {
    const f = await setup();
    f.authority.disk = "DISK";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      const answered = await f.authority.resolveReload();
      append(f.view, "Z"); await micro();
      return answered;
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    await f.authority.settle();

    expect({ editor: text(f.view), server: f.authority.text.toString() }).toEqual({ editor: "DISKZ", server: "DISKZ" });
  });

  // The person's own edit made through the tab's text, as "Remove trailing
  // whitespace" makes it, reaches the editor as text applied from outside,
  // and is an edit since the choice all the same, as the same edit typed in
  // the editor is.
  test.each([
    ["Remove trailing whitespace run", "command"],
    ["the same edit typed in the editor", "typed"],
  ] as const)("%s while the request is out, after the update: the tab keeps it and it is sent once the answer is in", async (_what, how) => {
    const f = await setup();
    f.authority.disk = "DISK  \nX";
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      const answered = await f.authority.resolveReload();
      await micro();
      if (how === "command") {
        commandById("app.editor.stripTrailingWs")!.run();
        // The host's value sync brings the tab's text to the editor.
        f.view.dispatch({ changes: { from: 0, to: f.view.state.doc.length, insert: writer().content },
          annotations: externalValue.of(true) });
      } else {
        f.view.dispatch({ changes: { from: 4, to: 6 } });
      }
      await micro();
      return answered;
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    await f.authority.settle();

    expect({ editor: text(f.view), tab: writer().content, server: f.authority.text.toString() }).toEqual({
      editor: "DISK\nX", tab: "DISK\nX", server: "DISK\nX",
    });
  });
});

// The session's own changes to the editor while a Reload's request is out
// (its replace of the editor's text at an attach, its replay of an edit over
// the text it attached at) are not the person's edits: the answer is
// adopted all the same. The server is built again while the request is out,
// so the page's redial meets another object and takes its snapshot.
describe("a Reload from disk whose redial attaches while its request is out", () => {
  async function alone(initial: string) {
    resetLayout([fileTab({ id: "writer", mode: "source", content: initial, saved: initial })]);
    const authority = new Authority(initial);
    server = authority;
    const tab = readTab("writer")!;
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    authority.attach(socket); await socket.drain();
    return { authority, session, socket, view };
  }
  /// Reload from disk, answered yes, whose request the server, built again
  /// from the file `restarted` with the disk holding `disk`, takes once the
  /// page's redial has attached to it.
  async function reloadAcrossRestart(restarted: string, disk: string) {
    let fresh: Authority | null = null;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      fresh = new Authority(restarted);
      fresh.disk = disk;
      server = fresh;
      await vi.advanceTimersByTimeAsync(500);
      const next = last();
      fresh.attach(next); await next.drain();
      return fresh.resolveReload();
    });
    const notice = vi.spyOn(notifications, "notify");
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    await micro();
    // The host's value sync brings the tab's text to the editor.
    const view = editors.at(-1)!;
    if (text(view) !== writer().content) {
      view.dispatch({ changes: { from: 0, to: view.state.doc.length, insert: writer().content }, annotations: externalValue.of(true) });
    }
    await micro();
    await fresh!.settle();
    return { fresh: fresh!, notApplied: notice.mock.calls.some(([m]) => String(m).includes("was not applied")) };
  }

  test("the snapshot replaces the editor's text, which is no edit of the person's: the answer is adopted", async () => {
    const f = await alone("hello");
    f.authority.lose(f.socket);
    f.socket.drop();
    const { fresh, notApplied } = await reloadAcrossRestart("DISK", "DISK");

    expect({ editor: text(f.view), tab: writer().content, epoch: writer().authorityEpoch, notApplied }).toEqual({
      editor: "DISK", tab: "DISK", epoch: fresh.epoch, notApplied: false,
    });
  });

  test("an edit the person gave up, its push lost with the socket, is replayed at the snapshot of the text it was built on, and is no edit since: the answer is adopted and the edit never sent", async () => {
    const f = await alone("hello\nworld");
    append(f.view, "Z"); await micro();
    expect(f.socket.pushes()).toHaveLength(1);
    f.authority.lose(f.socket);
    f.socket.drop();
    const { fresh, notApplied } = await reloadAcrossRestart("hello\nworld", "DISK\nworld");

    expect({ editor: text(f.view), tab: writer().content, server: fresh.text.toString(), taken: fresh.accepted.length, notApplied }).toEqual({
      editor: "DISK\nworld", tab: "DISK\nworld", server: "DISK\nworld", taken: 0, notApplied: false,
    });
  });
});

// An Overwrite of the disk decides over the disk side the session's
// conflict holds, as the person was shown it. The freshest word of it is the
// session's: a conflict frame, a snapshot that reports the conflict, or a
// read of the path that names it (the server moves that time with no frame
// where another program rewrites the file with the same bytes).
describe("the disk side a document's conflict holds, as the session last heard it", () => {
  test("a snapshot that reports a conflict names its disk side, its time and its name, which the session takes", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "hello", saved: "hello" })]);
    const authority = new Authority("hello");
    server = authority;
    authority.conflict(true);
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();

    expect({ conflicted: writer().diskConflicted, disk: session.diskConflictAt() }).toEqual({
      conflicted: true, disk: { mtimeNs: authority.conflictDisk, side: authority.conflictSide },
    });
  });

  test("a read that asks Overwrite disk again and names a later disk side gives the session that side, its time and its name", async () => {
    const f = await setup();
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const framed = f.session.diskConflictAt();
    const error = "the document changed since this choice was asked; nothing was resolved";
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(409, error, { error, code: "stale_resolution" }));
    vi.spyOn(api, "read").mockResolvedValue({ path: "notes/a.md", content: "hello", mtime: 1, mtime_ns: f.authority.mtimeNs,
      authority_version: f.authority.version, authority_epoch: f.authority.epoch, disk_conflicted: true,
      conflict_disk_mtime_ns: "9000000000", conflict_disk_side: "side(9000000000)", writable: true });
    const overwriting = overwriteDiskConflict("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && !(confirmState.open && confirmState.message.includes("changed after")); i++) await micro();
    const askedAgain = { open: confirmState.open, disk: f.session.diskConflictAt() };
    if (confirmState.open) resolveConfirm(false);
    await overwriting;

    expect({ framed: framed !== undefined && framed.mtimeNs !== "9000000000", askedAgain }).toEqual({
      framed: true, askedAgain: { open: true, disk: { mtimeNs: "9000000000", side: "side(9000000000)" } },
    });
  });
});

// A server text another writer takes apart and puts back between the base a
// tab's edit was built over and the snapshot that judges it is not that base
// any more, whatever its text: the edit was not made over the text put back.
describe("a server text taken apart and put back under an edit of the tab's", () => {
  /// The writer alone at a server holding `initial`, its first snapshot taken.
  async function alone(content: string, saved: string, initial: string) {
    resetLayout([fileTab({ id: "writer", mode: "source", content, saved })]);
    const authority = new Authority(initial);
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    return { authority, session, socket, view };
  }
  /// The tab's session released and taken again by a fresh editor, whose
  /// first snapshot the server answers.
  async function retaken(authority: Authority, view: EditorView) {
    releaseDocSession("writer", { immediate: true });
    view.destroy(); editors.splice(editors.indexOf(view), 1);
    const session = acquireDocSession(writer())!;
    const socket = last();
    mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    await authority.settle();
    return session;
  }

  test("Overwrite server text, then another writer takes the line it replaces out and puts it back, and the session is released before the question asked again is answered: the next session asks, and nothing is sent over the line put back", async () => {
    const f = await alone("hello\n[T1]", "hello", "[P1]\nhello");
    expect(f.session.firstAttachChoicePending(), "fixture: both texts moved from the base").toBe(true);
    expect(f.session.chooseFirstAttach("overwrite")).toBe(true);
    await micro();
    const chosen = { saved: writer().saved, version: writer().authorityVersion ?? null };
    f.authority.take("hello");
    f.authority.take("[P1]\nhello");
    f.authority.process(f.socket); await f.socket.drain();
    const asked = { choice: f.session.firstAttachChoicePending(), reason: writer().doc?.choiceReason ?? null };
    const next = await retaken(f.authority, f.view);

    expect({ chosen, asked, again: next.firstAttachChoicePending(), server: f.authority.text.toString(),
      taken: f.authority.accepted.length }).toEqual({
      chosen: { saved: "hello", version: null }, asked: { choice: true, reason: "combine" }, again: true,
      server: "[P1]\nhello", taken: 0,
    });
  });

  test("a line the person took out with the socket down, which another writer takes out and puts back meanwhile: the next session asks, and the line put back stays", async () => {
    const f = await alone("[P1]\nhello", "[P1]\nhello", "[P1]\nhello");
    f.authority.lose(f.socket);
    f.socket.drop();
    f.view.dispatch({ changes: { from: 0, to: 5 } }); await micro();
    f.authority.take("hello");
    f.authority.take("[P1]\nhello");
    const next = await retaken(f.authority, f.view);

    expect({ asks: next.firstAttachChoicePending(), server: f.authority.text.toString(), tab: writer().content }).toEqual({
      asks: true, server: "[P1]\nhello", tab: "hello",
    });
  });
});

describe("what a Reload from disk names for a tab that holds no version of its own", () => {
  /// The writer with Z typed over text it read from the files route, which
  /// named no session's version, meets a session whose text another writer
  /// has changed: the session holds the tab's text and asks.
  async function heldWithNoVersion() {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtimeNs: "1000000000" })]);
    const authority = new Authority("theirs");
    server = authority;
    const session = acquireDocSession(writer())!;
    const socket = last();
    const view = mount(writer(), session);
    await micro();
    authority.attach(socket); await socket.drain();
    expect({ asks: session.firstAttachChoicePending(), version: writer().authorityVersion ?? null },
      "fixture: the tab asks, and names no version").toEqual({ asks: true, version: null });
    return { authority, session, socket, view };
  }
  /// Reload from disk, answered yes: what its request names.
  async function reloadNames(authority: Authority) {
    const named: unknown[] = [];
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async (_path, _action, chosen) => {
      named.push(chosen);
      return authority.resolveReload();
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    await reloading;
    return named;
  }

  // The tab shows its own text, and none of the session's: the server's text,
  // and another writer's edit the server took since, are text the person
  // never saw, which a Reload would discard.
  test("a held tab sends nothing, and the status line says why: the server keeps text the tab never showed", async () => {
    const f = await heldWithNoVersion();
    f.authority.take("theirs\nlater");
    const notice = vi.spyOn(notifications, "notify");

    expect({ named: await reloadNames(f.authority), server: f.authority.text.toString(), tab: writer().content,
      said: notice.mock.calls.at(-1)?.[0] }).toEqual({
      named: [], server: "theirs\nlater", tab: "helloZ",
      said: "Reload from disk was not sent: this tab has not shown the live text of notes/a.md, which it would decide over. Choose it again once the tab shows that text (live editing connected, or Use server text chosen).",
    });
  });

  // A guard: once the tab takes the session's text, its Reload names the
  // version of the text it shows.
  test("a held tab that took the server's text names the version it shows", async () => {
    const f = await heldWithNoVersion();
    chooseFirstAttachForTab("writer", "reload");
    await f.socket.drain();
    await micro();
    const shown = { version: writer().authorityVersion ?? null, epoch: writer().authorityEpoch ?? null };

    expect(shown.version).not.toBeNull();
    expect(await reloadNames(f.authority)).toEqual([shown]);
  });

  // A guard: with no session that has heard the server, there is nothing to
  // name, and the resolution is judged as one from the previous release.
  test("with no session that has heard the server, it names nothing", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtimeNs: "1000000000", diskConflicted: true })]);
    const authority = new Authority("hello");
    server = authority;

    expect(await reloadNames(authority)).toEqual([{ version: null, epoch: null }]);
  });

  // That session can take an edit before the request reaches the server,
  // which would judge a request that names nothing with no guard.
  test("with a session that holds the tab and has heard nothing yet, it sends nothing", async () => {
    resetLayout([fileTab({ id: "writer", mode: "source", content: "helloZ", saved: "hello", savedMtimeNs: "1000000000", diskConflicted: true })]);
    const authority = new Authority("hello");
    server = authority;
    acquireDocSession(writer());
    await micro();

    expect(await reloadNames(authority)).toEqual([]);
  });

  // A guard: a tab that names a version names that one, whatever its session
  // has heard since.
  test("a tab that names a version names it, not what its session heard since", async () => {
    const f = await setup();
    await confirmed(f, "Y");
    const named = { version: writer().authorityVersion ?? null, epoch: writer().authorityEpoch ?? null };

    expect(named).toEqual({ version: 1, epoch: f.authority.epoch });
    expect(await reloadNames(f.authority)).toEqual([named]);
  });
});

describe("text typed while a Reload's request to the resolve route is on its way", () => {
  /// Reload from disk on the attached writer, its request held on its way:
  /// the server has not seen it until `arrive` runs, and the page hears the
  /// answer then.
  async function reloadOnItsWay(f: Fixture) {
    let arrive: (() => void) | undefined;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      await new Promise<void>((resolve) => { arrive = resolve; });
      return f.authority.resolveReload();
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && arrive === undefined; i++) await micro();
    return { arrive: arrive!, reloading };
  }
  /// The server reads every frame the page has sent it so far, which is
  /// before the Reload's request reaches it, and each socket hears the
  /// answers.
  async function readBeforeTheReload(authority: Authority, sent: Socket, ...others: Socket[]) {
    while (sent.outbound.length) authority.process(sent);
    for (const socket of [sent, ...others]) await socket.drain();
  }

  // The server discards what its session holds unwritten when the Reload
  // reaches it. Text typed after the Reload was asked for is not what the
  // person gave up, so it is not at the server to be discarded.
  test("Z typed while the request is out is sent only once the answer is in: the server's Reload takes none of it, and the tab keeps it", async () => {
    const f = await setup();
    const { arrive, reloading } = await reloadOnItsWay(f);
    append(f.view, "Z"); await micro();
    const out = { pushes: f.socket.pushes().length, editor: text(f.view) };
    await readBeforeTheReload(f.authority, f.socket, f.observerSocket);
    arrive();
    await reloading;
    await f.authority.settle();

    expect({ out, pushes: f.socket.pushes().length, editor: text(f.view), tab: writer().content, server: f.authority.text.toString() }).toEqual({
      out: { pushes: 0, editor: "helloZ" }, pushes: 1, editor: "helloZ", tab: "helloZ", server: "helloZ",
    });
  });

  // A guard: with no Reload out, what is typed goes at once.
  test("Z typed with no request out is sent at once", async () => {
    const f = await setup();
    append(f.view, "Z"); await micro();

    expect(f.socket.pushes()).toHaveLength(1);
  });

  // A guard: a Reload that fails lets the session send again.
  test("a Reload the server refuses lets what was typed meanwhile go", async () => {
    const f = await setup();
    let arrive: (() => void) | undefined;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      await new Promise<void>((resolve) => { arrive = resolve; });
      throw new ApiError(503, "the workspace is closing");
    });
    const reloading = forceReloadFromDisk("writer");
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && arrive === undefined; i++) await micro();
    append(f.view, "Z"); await micro();
    const out = f.socket.pushes().length;
    arrive!();
    await reloading;
    await micro();

    expect({ out, pushes: f.socket.pushes().length, editor: text(f.view) }).toEqual({ out: 0, pushes: 1, editor: "helloZ" });
  });

  // The server's Reload acts on the document at the path it names, whichever
  // tab asked for it: a second tab of the file sends into that document too.
  test("Z typed in a second tab of the file while the request is out is held as well, and that tab keeps it", async () => {
    const f = await setup();
    const { arrive, reloading } = await reloadOnItsWay(f);
    append(f.observer, "Z"); await micro();
    const out = { pushes: f.observerSocket.pushes().length, editor: text(f.observer) };
    await readBeforeTheReload(f.authority, f.observerSocket, f.socket);
    arrive();
    await reloading;
    await f.authority.settle();

    expect({ out, pushes: f.observerSocket.pushes().length, editor: text(f.observer), tab: readTab("observer")!.content,
      server: f.authority.text.toString() }).toEqual({
      out: { pushes: 0, editor: "helloZ" }, pushes: 1, editor: "helloZ", tab: "helloZ", server: "helloZ",
    });
  });

  // A rename releases the tab's session, and the one that takes the tab once
  // it is back at the path is another object: the request names the path, so
  // that session holds what is typed too.
  test("Z typed after the tab was renamed away and back while the request is out is held by the session that takes it there", async () => {
    const f = await setup();
    const { arrive, reloading } = await reloadOnItsWay(f);
    for (const view of [f.view, f.observer]) { view.destroy(); editors.splice(editors.indexOf(view), 1); }
    rekeyTabsForRename("notes/a.md", "notes/b.md");
    rekeyTabsForRename("notes/b.md", "notes/a.md");
    const tab = writer();
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    f.authority.attach(socket); await socket.drain();
    append(view, "Z"); await micro();
    const out = { path: tab.path, state: tab.doc?.state, pushes: socket.pushes().length, editor: text(view) };
    await readBeforeTheReload(f.authority, socket);
    arrive();
    await reloading;
    await f.authority.settle();

    expect({ out, pushes: socket.pushes().length, editor: text(view), tab: writer().content, server: f.authority.text.toString() }).toEqual({
      out: { path: "notes/a.md", state: "attached", pushes: 0, editor: "helloZ" }, pushes: 1, editor: "helloZ", tab: "helloZ", server: "helloZ",
    });
  });

  // A guard: a Reload out for one file holds nothing of another file's tab.
  test("Z typed in a tab renamed to another path while the request is out is sent at once", async () => {
    const f = await setup();
    const { arrive, reloading } = await reloadOnItsWay(f);
    for (const view of [f.view, f.observer]) { view.destroy(); editors.splice(editors.indexOf(view), 1); }
    rekeyTabsForRename("notes/a.md", "notes/b.md");
    const tab = writer();
    const authority = new Authority("hello");
    server = authority;
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    authority.attach(socket); await socket.drain();
    append(view, "Z"); await micro();
    const out = { path: tab.path, pushes: socket.pushes().length };
    arrive();
    await reloading;

    expect(out).toEqual({ path: "notes/b.md", pushes: 1 });
  });

  // The hold ends for the path the request named, wherever the tab that
  // asked is by then: a session that takes a tab at that path later sends.
  test("once the answer is in, a session at the path sends at once, though the tab that asked had left the path when it came", async () => {
    const f = await setup();
    const { arrive, reloading } = await reloadOnItsWay(f);
    for (const view of [f.view, f.observer]) { view.destroy(); editors.splice(editors.indexOf(view), 1); }
    rekeyTabsForRename("notes/a.md", "notes/b.md");
    arrive();
    await reloading;
    rekeyTabsForRename("notes/b.md", "notes/a.md");
    const tab = writer();
    const session = acquireDocSession(tab)!;
    const socket = last();
    const view = mount(tab, session);
    await micro();
    f.authority.attach(socket); await socket.drain();
    append(view, "Z"); await micro();

    expect({ path: tab.path, state: tab.doc?.state, pushes: socket.pushes().length }).toEqual({ path: "notes/a.md", state: "attached", pushes: 1 });
  });

  /// A resolution `choose` asks for, its request held on its way as
  /// `reloadOnItsWay`'s is; the server answers it as its `action`.
  async function choiceOnItsWay(f: Fixture, choose: () => Promise<void>, action: "reload" | "overwrite") {
    let arrive: (() => void) | undefined;
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      await new Promise<void>((resolve) => { arrive = resolve; });
      return action === "reload" ? f.authority.resolveReload() : f.authority.resolveOverwrite();
    });
    const choosing = choose();
    await micro();
    if (confirmState.open) resolveConfirm(true);
    for (let i = 0; i < 10 && arrive === undefined; i++) await micro();
    return { arrive: arrive!, choosing };
  }

  /// The conflict dialog open on the writer over the server's disk conflict,
  /// as a classic save that met it opens it.
  function dialogOverTheWriter(): void {
    Object.assign(conflictDialog, { open: true, kind: "classic", tabId: "writer", path: "notes/a.md", currentMtime: null,
      currentMtimeNs: null, currentAuthorityVersion: null, currentAuthorityEpoch: null, diskConflicted: true });
  }

  // The conflict dialog's Use disk text sends the request Reload from disk
  // sends, and holds the path the same: a second tab of the file that types
  // while it is out keeps its text.
  test("Z typed in a second tab of the file while the conflict dialog's Reload is out is held, and that tab keeps it", async () => {
    const f = await setup();
    dialogOverTheWriter();
    const { arrive, choosing } = await choiceOnItsWay(f, () => reloadConflictedTab(), "reload");
    append(f.observer, "Z"); await micro();
    const out = { pushes: f.observerSocket.pushes().length, editor: text(f.observer) };
    await readBeforeTheReload(f.authority, f.observerSocket, f.socket);
    arrive();
    await choosing;
    await f.authority.settle();

    expect({ out, pushes: f.observerSocket.pushes().length, editor: text(f.observer), tab: readTab("observer")!.content,
      server: f.authority.text.toString() }).toEqual({
      out: { pushes: 0, editor: "helloZ" }, pushes: 1, editor: "helloZ", tab: "helloZ", server: "helloZ",
    });
  });

  // An Overwrite writes what the session holds when its request arrives, and
  // is refused where the session moved past what the choice named: an edit
  // typed after the choice waits for the answer, and goes then.
  test.each([
    ["the conflict dialog's Overwrite", () => { dialogOverTheWriter(); return overwriteConflictedTab(); }],
    ["the banner's Overwrite disk", () => overwriteDiskConflict("writer")],
  ] as const)("Z typed in a second tab of the file while %s is out is held, and sent once the answer is in", async (_choice, choose) => {
    const f = await setup();
    f.authority.conflict(true);
    await f.socket.drain(); await f.observerSocket.drain();
    const { arrive, choosing } = await choiceOnItsWay(f, choose, "overwrite");
    append(f.observer, "Z"); await micro();
    const out = f.observerSocket.pushes().length;
    await readBeforeTheReload(f.authority, f.observerSocket, f.socket);
    arrive();
    await choosing;
    await f.authority.settle();

    expect({ out, pushes: f.observerSocket.pushes().length, editor: text(f.observer), server: f.authority.text.toString() })
      .toEqual({ out: 0, pushes: 1, editor: "helloZ", server: "helloZ" });
  });
});

describe("a tab the layout closed while Hybrid Nav's draft still shows it", () => {
  /// The writer holding text it has not saved, with no session; Hybrid Nav
  /// up; then the layout lets go of the tab and the draft keeps it, so its
  /// editor could still be mounted.
  function closedUnderTheDraft(): FileTab {
    const pane = resetLayout([fileTab({ id: "writer", mode: "source", content: "hello\ndiscarded", saved: "hello" })]);
    const tab = readTab("writer")!;
    enterPaneMode();
    pane.tabs.splice(0, 1);
    expect({ held: readTab("writer") ?? null, shown: drafted() === tab }).toEqual({ held: null, shown: true });
    return tab;
  }

  test("does not qualify for a session", () => {
    expect(isDocSyncEligible(closedUnderTheDraft())).toBe(false);
  });

  test("is given none when one is asked for, and nothing dials", () => {
    const tab = closedUnderTheDraft();

    expect({ session: acquireDocSession(tab), dialed: sockets.length }).toEqual({ session: null, dialed: 0 });
  });

  test("takes one again once the mode is over and a layout holds it", () => {
    const tab = closedUnderTheDraft();
    cancelPaneMode();
    resetLayout([tab]);

    expect({ eligible: isDocSyncEligible(tab), session: acquireDocSession(tab) !== null, dialed: sockets.length })
      .toEqual({ eligible: true, session: true, dialed: 1 });
  });
});
