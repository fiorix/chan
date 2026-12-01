// @vitest-environment jsdom

// Post-wake reconnection for DocSession: a document socket left half-open over
// a sleep or background cycle, or waiting in reconnect backoff when the page
// resumes, must redial cleanly without needing a window reload.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { setSocketFactory } from "../api/transport";
import {
  acquireDocSession,
  releaseDocSession,
  resetDocSyncForTests,
} from "./docSync.svelte";
import { fileTab as harnessFileTab, resetLayout } from "../__tests__/tabs";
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
}

const sockets: FakeSocket[] = [];
let visibility: DocumentVisibilityState = "visible";

function setVisibility(state: DocumentVisibilityState): void {
  visibility = state;
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  document.dispatchEvent(new Event("visibilitychange"));
}

function openAttachedDoc(path = "note.md") {
  const tab = harnessFileTab({ id: `tab-${path}`, path, content: "hello", saved: "hello" });
  const session = acquireDocSession(tab);
  const s0 = sockets.at(-1)!;
  s0.open();
  s0.frame({ type: "hello" });
  s0.frame({
    type: "snapshot",
    version: 1,
    doc: "hello",
    mtime_ns: "1",
    size: 5,
    conflicted: false,
    cursors: [],
  });
  return { tab, session, s0 };
}

beforeEach(() => {
  vi.useFakeTimers();
  sockets.length = 0;
  visibility = "visible";
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    get: () => visibility,
  });
  setSocketFactory((url) => new FakeSocket(url) as unknown as WebSocket);
  resetLayout();
  resetDocSyncForTests();
});

afterEach(() => {
  resetDocSyncForTests();
  setSocketFactory(null);
  vi.useRealTimers();
});

describe("docSync post-wake reconnection", () => {
  test("redials a half-open socket after a wall-clock wake gap", () => {
    const { tab, s0 } = openAttachedDoc("wake-gap.md");
    expect(sockets).toHaveLength(1);

    vi.setSystemTime(Date.now() + WAKE_GAP_MS + 4_000);
    vi.advanceTimersByTime(WAKE_PROBE_MS);

    expect(s0.closedByClient, "the stale socket is closed on wake").toBe(true);
    expect(sockets, "a replacement doc socket dials immediately").toHaveLength(2);
    releaseDocSession(tab.id);
  });

  test("redials after returning from hidden to visible", () => {
    const { tab, s0 } = openAttachedDoc("visibility.md");
    setVisibility("hidden");
    expect(sockets).toHaveLength(1);

    setVisibility("visible");

    expect(s0.closedByClient).toBe(true);
    expect(sockets).toHaveLength(2);
    releaseDocSession(tab.id);
  });

  test("skips reconnect backoff when online fires", () => {
    const { tab, s0 } = openAttachedDoc("backoff.md");
    s0.drop();
    expect(sockets).toHaveLength(1);

    window.dispatchEvent(new Event("online"));

    expect(sockets, "online cancels backoff and redials at once").toHaveLength(2);
    releaseDocSession(tab.id);
  });
});
