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

    // Only the socket's own close starts ordinary drop recovery (fresh dial after backoff).
    await vi.advanceTimersByTimeAsync(3_000);
    s0.drop();
    await vi.advanceTimersByTimeAsync(500);
    expect(sockets).toHaveLength(2);
    const s1 = sockets[1]!;
    expect(s1.url).not.toContain("version=");

    // While s1 is awaiting its initial snapshot (and still has unresolved push outcome),
    // another replaced event must not close s1; once snapshot lands, local edits converge.
    s1.open();
    s1.frame({ type: "hello" });
    emitTauriEvent("mobile-recovery-state", { phase: "ready", sequence: 13, replaced: true, affectsCurrentPage: true });
    expect(s1.closedByClient).toBe(false);
    expect(sockets).toHaveLength(2);

    typeAtEnd(view, "B");
    await flushMicro();
    expect(s1.frames("push")).toHaveLength(0);

    s1.frame(snap("hello", 0, "mobile-inflight-close.md"));
    await flushMicro();
    const pushes = s1.frames("push");
    expect(pushes).toHaveLength(1);
    const updates = pushes[0]!.updates as { clientID: string; changes: unknown }[];
    s1.frame({ type: "updates", version: 0, updates });
    s1.frame({ type: "push-ok", version: updates.length });
    await flushMicro();

    expect(view.state.doc.toString()).toBe("helloAB");
    expect(tab.saved).toBe("helloAB");
    cleanup();
    releaseDocSession(tab.id);
  });

  test("mobile replaced event does not close a doc socket while a prior push outcome is still unresolved", async () => {
    const { tab, s0, view, cleanup } = await openAttachedBoundDoc("mobile-unresolved.md");

    typeAtEnd(view, "A");
    await flushMicro();
    expect(s0.frames("push")).toHaveLength(1);
    // Mid-session snapshot on the same socket leaves pushInFlight/pushOutcomeUnresolved live.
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
