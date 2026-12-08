// @vitest-environment jsdom

// Bound-editor tests for DocSession narrow post-wake reconnection and mobile
// transport-replacement redial.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import "../api/desktop";
import { api } from "../api/client";
import { setSocketFactory } from "../api/transport";
import {
  acquireDocSession,
  releaseDocSession,
  resetDocSyncForTests,
  type DocSession,
} from "./docSync.svelte";
import { fileTab as harnessFileTab, readTab, resetLayout } from "../__tests__/tabs";
import { isDirty, saveTab, type FileTab } from "./tabs.svelte";
import { WAKE_GAP_MS, WAKE_PROBE_MS } from "../wakeGap";

class FakeSocket {
  url: string;
  readyState = 0;
  sent: string[] = [];
  closedByClient = false;
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(url: string) {
    this.url = url;
    sockets.push(this);
  }

  send(s: string): void {
    this.sent.push(s);
  }

  close(): void {
    this.closedByClient = true;
    this.readyState = 3;
  }

  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }

  frame(f: unknown): void {
    this.onmessage?.({ data: JSON.stringify(f) });
  }

  drop(): void {
    this.readyState = 3;
    this.onclose?.();
  }

  frames(type?: string): Record<string, unknown>[] {
    const all = this.sent.map((s) => JSON.parse(s) as Record<string, unknown>);
    return type === undefined ? all : all.filter((f) => f.type === type);
  }
}

const sockets: FakeSocket[] = [];
let visibility: DocumentVisibilityState = "visible";
const tauriListeners = new Map<string, Set<(e: { payload: unknown }) => void>>();

function installTauriEventStub(): void {
  tauriListeners.clear();
  Object.defineProperty(window, "__TAURI__", {
    configurable: true,
    value: {
      event: {
        listen: async (event: string, handler: (e: { payload: unknown }) => void) => {
          let set = tauriListeners.get(event);
          if (!set) {
            set = new Set();
            tauriListeners.set(event, set);
          }
          set.add(handler);
          return () => {
            set?.delete(handler);
          };
        },
      },
    },
  });
}

function emitTauriEvent(event: string, payload: unknown): void {
  for (const handler of tauriListeners.get(event) ?? []) {
    handler({ payload });
  }
}

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function dispatchPersistedPageshow(): void {
  const ev = new Event("pageshow") as Event & { persisted: boolean };
  Object.defineProperty(ev, "persisted", { value: true });
  window.dispatchEvent(ev);
}

async function flushMicro(): Promise<void> {
  for (let i = 0; i < 8; i++) await Promise.resolve();
}

function snap(doc: string, version = 0, path = "notes/a.md") {
  return {
    type: "snapshot",
    path,
    version,
    doc,
    dirty: false,
    mtime_ns: "1000000000",
    size: doc.length,
    conflicted: false,
    cursors: [],
  };
}

function mountEditor(tab: FileTab, session: DocSession) {
  const target = document.createElement("div");
  document.body.append(target);
  const view = new EditorView({
    state: EditorState.create({
      doc: tab.content,
      extensions: [
        session.extension(),
        EditorView.updateListener.of((u) => {
          if (u.docChanged) tab.content = u.state.doc.toString();
        }),
      ],
    }),
    parent: target,
  });
  return {
    view,
    cleanup() {
      view.destroy();
      target.remove();
    },
  };
}

function typeAtEnd(view: EditorView, text: string): void {
  const pos = view.state.doc.length;
  view.dispatch({
    changes: { from: pos, insert: text },
    selection: { anchor: pos + text.length },
  });
}

async function openAttachedBoundDoc(path = "notes/a.md", doc = "hello") {
  const tab = harnessFileTab({
    id: `tab-${path}`,
    path,
    content: doc,
    saved: doc,
    savedMtimeNs: "1000000000",
    mode: "source",
  });
  const session = acquireDocSession(tab)!;
  const mounted = mountEditor(tab, session);
  await flushMicro();
  const s0 = sockets.at(-1)!;
  s0.open();
  s0.frame({ type: "hello" });
  s0.frame(snap(doc, 0, path));
  await flushMicro();
  return { tab, session, s0, view: mounted.view, cleanup: mounted.cleanup };
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  localStorage.setItem("chan.docsync", "1");
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  installTauriEventStub();
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetDocSyncForTests();
});

afterEach(() => {
  resetDocSyncForTests();
  setSocketFactory(null);
  delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
  tauriListeners.clear();
  vi.useRealTimers();
});

describe("docSync narrow post-wake reconnection", () => {
  test("generic wake signals never close an OPEN, CONNECTING, or pre-snapshot doc socket", async () => {
    const { tab, s0, view, cleanup } = await openAttachedBoundDoc("narrow-open.md");
    // Even with an in-flight push, generic wake must leave the OPEN socket alone.
    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    cleanup();
    releaseDocSession(tab.id);

    // Also check a CONNECTING socket and a socket waiting for its first snapshot.
    sockets.length = 0;
    const tab2 = harnessFileTab({
      id: "tab-connecting",
      path: "narrow-connecting.md",
      content: "hi",
      saved: "hi",
      mode: "source",
    });
    const session2 = acquireDocSession(tab2)!;
    const mounted2 = mountEditor(tab2, session2);
    await flushMicro();
    const connectingSock = sockets[0]!;
    setVisibility("hidden");
    setVisibility("visible");
    window.dispatchEvent(new Event("online"));
    expect(connectingSock.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Open + hello, still awaiting initial snapshot.
    connectingSock.open();
    connectingSock.frame({ type: "hello" });
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    expect(connectingSock.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    mounted2.cleanup();
    releaseDocSession(tab2.id);
  });

  test("generic wake expedites reconnect backoff once across a burst of wake signals", async () => {
    const { tab, s0, cleanup } = await openAttachedBoundDoc("narrow-backoff.md");
    s0.drop();
    expect(sockets).toHaveLength(1);

    // Burst of all four wake signals while in backoff must open ONE replacement
    // and must not cancel that CONNECTING replacement.
    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    dispatchPersistedPageshow();
    window.dispatchEvent(new Event("online"));
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(sockets).toHaveLength(2);
    expect(sockets[1]!.closedByClient).toBe(false);
    cleanup();
    releaseDocSession(tab.id);
  });

  test("mobile-recovery-state ready redials an OPEN doc socket once only when replaced and affectsCurrentPage are both true, ignoring lower sequences", async () => {
    const { tab, s0, cleanup } = await openAttachedBoundDoc("narrow-mobile.md");

    // Ready without replaced / affectsCurrentPage -> leave OPEN socket alone.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 1 });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 2, replaced: true, affectsCurrentPage: false });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 3, replaced: false, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Lower or equal sequence after sequence 3 must be ignored even with replaced+affectsCurrentPage.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 2, replaced: true, affectsCurrentPage: true });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 3, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // listeners-ready with replaced: true never redials documents; only ready does.
    emitTauriEvent("mobile-recovery-state", { phase: "listeners-ready", sequence: 4, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Ready with replaced: true && affectsCurrentPage: true and higher sequence -> versioned redial of OPEN idle socket once.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 5, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);
    expect(sockets[1]!.url, "idle replaced redial must stay incremental (versioned)").toContain("version=0");

    // A second ready event while the replacement is CONNECTING must NOT cancel it.
    const s1 = sockets[1]!;
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 6, replaced: true, affectsCurrentPage: true });
    expect(s1.closedByClient).toBe(false);
    expect(sockets).toHaveLength(2);

    cleanup();
    releaseDocSession(tab.id);
  });

  test("mobile replaced event never closes a healthy doc socket with a push in flight; the ack saves cleanly on one socket", async () => {
    const tab = harnessFileTab({
      id: "tab-inflight-ack",
      path: "mobile-inflight-ack.md",
      content: "hello",
      saved: "hello",
      savedMtimeNs: "1000000000",
      mode: "source",
    });
    resetLayout([tab]);
    const live = readTab(tab.id)!;
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    const session = acquireDocSession(live)!;
    const mounted = mountEditor(live, session);
    await flushMicro();
    const s0 = sockets.at(-1)!;
    s0.open();
    s0.frame({ type: "hello" });
    s0.frame(snap("hello", 0, "mobile-inflight-ack.md"));
    await flushMicro();

    typeAtEnd(mounted.view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);

    // Emit replaced while push A is in flight; even past 30 s and repeated signals,
    // we must never close s0 ourselves.
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 10, replaced: true, affectsCurrentPage: true });
    await vi.advanceTimersByTimeAsync(120_000);
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 11, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient, "must never close socket while a push is in flight").toBe(false);
    expect(sockets).toHaveLength(1);

    // The healthy socket acknowledges and flushes cleanly on that single socket.
    const updates = s0.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    const saving = saveTab(live);
    s0.frame({ type: "updates", version: 0, updates });
    s0.frame({ type: "push-ok", version: updates.length });
    s0.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 6 });
    await flushMicro();
    await saving;

    expect(write).not.toHaveBeenCalled();
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    expect(mounted.view.state.doc.toString()).toBe("helloA");
    expect(live.saved).toBe("helloA");
    expect(isDirty(live)).toBe(false);
    expect(live.doc?.state).toBe("attached");
    mounted.cleanup();
    releaseDocSession(live.id);
  });

  test("mobile replaced event lets a doc socket with a push in flight take its own close and recover normally", async () => {
    const { tab, s0, view, cleanup } = await openAttachedBoundDoc("mobile-inflight-close.md");

    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);

    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 12, replaced: true, affectsCurrentPage: true });
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);

    // Only the socket's own close starts ordinary drop recovery (versioned dial for batch judgment after backoff).
    await vi.advanceTimersByTimeAsync(3_000);
    s0.drop();
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    expect(s1.url).toContain("version=0");

    // While s1 is awaiting its initial answer (and still has unresolved push outcome),
    // another replaced event must not close s1; edits typed before the snapshot stay held.
    s1.open();
    s1.frame({ type: "hello" });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 13, replaced: true, affectsCurrentPage: true });
    expect(s1.closedByClient).toBe(false);
    expect(sockets).toHaveLength(2);

    typeAtEnd(view, "B");
    await flushMicro();
    expect(s1.frames("push")).toHaveLength(0);

    // Unchanged-base snapshot keeps the unanswered batch prefix "A" first under
    // its original clientID, then pushes "B" once "A" settles.
    const originalPush = s0.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    s1.frame(snap("hello", 0, "mobile-inflight-close.md"));
    await flushMicro();
    expect(s1.frames("push")).toHaveLength(1);
    const firstRetry = s1.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    expect(firstRetry).toEqual(originalPush);
    expect(tab.unresolvedLivePush).toBe(true);
    expect(tab.unresolvedLiveSave).toBe(true);
    s1.frame({ type: "updates", version: 0, updates: firstRetry });
    s1.frame({ type: "push-ok", version: firstRetry.length });
    await flushMicro();

    expect(s1.frames("push")).toHaveLength(2);
    const secondPush = s1.frames("push")[1]!.updates as { clientID: string; changes: unknown }[];
    s1.frame({ type: "updates", version: firstRetry.length, updates: secondPush });
    s1.frame({ type: "push-ok", version: firstRetry.length + secondPush.length });
    await flushMicro();

    expect(view.state.doc.toString()).toBe("helloAB");
    expect(tab.saved).toBe("helloAB");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("wake with an unanswered batch dials for a fresh snapshot, keeps the batch for judgment, never applies accepted text twice, and preserves timeout sentences", async () => {
    // Case 1: server accepted "A" at v1; wake expedites a fresh snapshot dial,
    // holds "B" typed pre-snapshot, and pushes it at v1 as the whole line it
    // changed, which replaces the line the server holds: "A" is in the
    // document once.
    const { tab: t1, s0: a0, view: v1, cleanup: c1 } = await openAttachedBoundDoc("wake-batch-accepted.md");
    typeAtEnd(v1, "A");
    await flushMicro();
    expect(a0.frames("push")).toHaveLength(1);
    a0.drop();
    expect(t1.unresolvedLivePush).toBe(true);
    expect(t1.saveError).toBe("Save unconfirmed: reconnecting. Your text is still in this tab.");

    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    expect(sockets).toHaveLength(2);
    const a1 = sockets[1]!;
    expect(a1.url, "wake with unanswered batch dials for a fresh snapshot").not.toContain("version=");

    a1.open();
    a1.frame({ type: "hello" });
    typeAtEnd(v1, "B");
    await flushMicro();
    expect(a1.frames("push"), "edit typed pre-snapshot held by push guard").toHaveLength(0);

    a1.frame(snap("helloA", 1, "wake-batch-accepted.md"));
    await flushMicro();
    expect(a1.frames("push")).toHaveLength(1);
    expect(a1.frames("push")[0]!.version).toBe(1);
    const line = a1.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    expect(line.map((u) => u.changes)).toEqual([[[6, "helloAB"]]]);
    a1.frame({ type: "updates", version: 1, updates: line });
    a1.frame({ type: "push-ok", version: 2 });
    a1.frame({ type: "flush", dirty: false, mtime_ns: "2000000000", size: 7 });
    await flushMicro();
    expect(v1.state.doc.toString()).toBe("helloAB");
    expect(t1.saved).toBe("helloAB");
    expect(t1.saveError).toBeNull();
    c1();
    releaseDocSession(t1.id);

    // Case 2: unchanged base on wake keeps batch in doubt (clean-clear does NOT
    // clear unresolvedLiveSave) and preserves timeout sentence across wake redial.
    sockets.length = 0;
    const { tab: t2, s0: b0, view: v2, cleanup: c2 } = await openAttachedBoundDoc("wake-batch-doubt.md");
    typeAtEnd(v2, "A");
    await flushMicro();
    const sentUpdates = b0.frames("push")[0]!.updates as { clientID: string; changes: unknown }[];
    b0.drop();

    await vi.advanceTimersByTimeAsync(500);
    const b1 = sockets[1]!;
    b1.open();
    b1.frame({ type: "hello" });
    // Let the 30 s snapshot/answer timeout fire while batch is in doubt.
    await vi.advanceTimersByTimeAsync(30_050);
    expect(t2.doc?.answerTimedOut).toBe(true);
    const timeoutLine = t2.saveError;
    expect(timeoutLine).toContain("Save unconfirmed:");

    // Wake during post-timeout backoff dials fresh without clearing answerTimedOut or saveError.
    setVisibility("hidden");
    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 5_000);
    setVisibility("visible");
    vi.advanceTimersByTime(WAKE_PROBE_MS);
    const b2 = sockets.at(-1)!;
    expect(b2).not.toBe(b1);
    expect(b2.url).not.toContain("version=");
    expect(t2.doc?.answerTimedOut).toBe(true);
    expect(t2.saveError).toBe(timeoutLine);

    // Clean snapshot at unchanged v0 must NOT clear the batch in doubt and keeps the original clientID.
    b2.open();
    b2.frame({ type: "hello" });
    b2.frame(snap("hello", 0, "wake-batch-doubt.md"));
    await flushMicro();
    expect(t2.unresolvedLivePush).toBe(true);
    expect(t2.unresolvedLiveSave).toBe(true);
    expect(b2.frames("push")).toHaveLength(1);
    expect(b2.frames("push")[0]!.updates).toEqual(sentUpdates);
    c2();
    releaseDocSession(t2.id);
  });

  test("mobile replaced event does not close a doc socket while a prior push is still in flight, even one a snapshot has settled", async () => {
    const { tab, s0, view, cleanup } = await openAttachedBoundDoc("mobile-unresolved.md");

    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    // A mid-session snapshot on the same socket past the push's base settles
    // the push's outcome, and leaves it in flight until its stale answer.
    s0.frame(snap("Phello", 7, "mobile-unresolved.md"));
    await flushMicro();

    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 14, replaced: true, affectsCurrentPage: true });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(s0.closedByClient).toBe(false);
    expect(sockets).toHaveLength(1);
    cleanup();
    releaseDocSession(tab.id);
  });
});
