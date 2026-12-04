// Recovery entries across windows of one origin. Each simulated window is its
// own instance of the editorBuffer module (its own SESSION_ID and same-page
// owner registry) over the one shared localStorage and one shared fake lock
// manager; `kill` ends a window the way a closed or crashed page ends. No
// test here reads a clock or waits for time to pass: a writer is gone only
// when its lock is released.
//
// The module takes its page's `window` when it loads, for its `storage` and
// `pageshow` listeners. Each simulated window loads with a stand-in window
// that forwards every other property to the real one and keeps listeners of
// its own, so an event reaches one window and not another. A browser fires
// `storage` in every other document of the origin and never in the one that
// wrote, so `deliver` dispatches it to every open window but the writer.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { FakeLockManager, settleLocks, type FakeLockClient } from "../__tests__/fakeLocks";
import { loadLockName } from "./editorLiveness";

type BufferModule = typeof import("./editorBuffer");
type Offer = import("./editorBuffer").RecoveryOffer | null;

const PATH = "notes/plan.md";
const SAVED = "# Plan\n";

let manager: FakeLockManager;

interface Win {
  id: string;
  mod: BufferModule;
  lock: string;
  page: PageEvents;
  kill(): void;
}

/// A window's own listeners, counted by event type.
class PageEvents extends EventTarget {
  readonly counts = new Map<string, number>();
  override addEventListener(type: string, listener: EventListenerOrEventListenerObject | null, options?: AddEventListenerOptions | boolean): void {
    super.addEventListener(type, listener, options);
    this.counts.set(type, (this.counts.get(type) ?? 0) + 1);
  }
  override removeEventListener(type: string, listener: EventListenerOrEventListenerObject | null, options?: EventListenerOptions | boolean): void {
    super.removeEventListener(type, listener, options);
    this.counts.set(type, (this.counts.get(type) ?? 0) - 1);
  }
}

let opened: Win[] = [];
const KEY = `chan:editor-buffer:${PATH}`;

/// The storage event for `PATH`'s entry, as the browser fires it after a
/// write by `writer` (null: a window this test does not model as a module).
function deliver(writer: Win | null): void {
  for (const win of opened) {
    if (win !== writer) win.page.dispatchEvent(new StorageEvent("storage", { key: KEY }));
  }
}

function restore(win: Win): void {
  win.page.dispatchEvent(Object.assign(new Event("pageshow"), { persisted: true }));
}

/// Opens a window: a fresh module instance whose page sees `locks` as its
/// lock manager (the shared fake's view for this window by default, none
/// when null).
async function openWindow(id: string, locks: FakeLockClient | null | "default" = "default"): Promise<Win> {
  vi.resetModules();
  const view = locks === "default" ? manager.client(id) : locks;
  Object.defineProperty(globalThis.navigator, "locks", { value: view ?? undefined, configurable: true });
  const page = new PageEvents();
  const real = globalThis.window;
  const standIn = new Proxy(real, {
    get(target, prop) {
      if (prop === "addEventListener" || prop === "removeEventListener" || prop === "dispatchEvent") {
        return (page[prop] as (...args: unknown[]) => unknown).bind(page);
      }
      return Reflect.get(target, prop, target);
    },
  });
  Object.defineProperty(globalThis, "window", { value: standIn, configurable: true, writable: true });
  let mod: BufferModule;
  try {
    mod = await import("./editorBuffer");
  } finally {
    Object.defineProperty(globalThis, "window", { value: real, configurable: true, writable: true });
  }
  await settleLocks();
  const win = { id, mod, lock: loadLockName(mod.SESSION_ID), page, kill: () => manager.kill(id) };
  opened.push(win);
  return win;
}

/// Every decision a window's tab is handed for `PATH`, newest last.
function watch(win: Win, saved = SAVED) {
  const seen: Offer[] = [];
  const stop = win.mod.watchRecoveryOffer(PATH, PATH, saved, (offer) => void seen.push(offer));
  return {
    seen,
    stop,
    get last(): Offer | undefined {
      return seen.at(-1);
    },
  };
}

const stored = () => {
  const raw = localStorage.getItem(`chan:editor-buffer:${PATH}`);
  return raw === null ? null : (JSON.parse(raw) as Record<string, unknown>);
};

beforeEach(() => {
  manager = new FakeLockManager();
  opened = [];
  localStorage.clear();
});

afterEach(() => {
  delete (globalThis.navigator as { locks?: unknown }).locks;
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("a writer's liveness", () => {
  test("each window holds its own load lock, and stamps what it writes once the lock is granted", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);

    expect({ a: manager.holder(a.lock), b: manager.holder(b.lock), stamp: stored()?.liveness, session: stored()?.sessionId }).toEqual({
      a: "a",
      b: "b",
      stamp: "lock",
      session: a.mod.SESSION_ID,
    });
  });

  test("a live writer's text is not offered; when the writer goes, the offer appears without a new decision and can be restored", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);

    const tab = watch(b);
    await settleLocks();
    const whileAlive = { last: tab.last, waiting: manager.waiting(a.lock) };
    a.kill();
    await settleLocks();

    expect(whileAlive).toEqual({ last: null, waiting: 1 });
    expect(tab.last?.writer).toBe("gone");
    expect(tab.last?.buffer.content).toBe("unsaved in a");
    expect(manager.holder(a.lock), "the reader released the writer's name at once").toBeNull();
  });

  test("a writer gone before the reader looks is offered as gone", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");

    const tab = watch(b);
    await settleLocks();
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "left by a" });
  });

  test("lock handoff: every reader waiting on a writer decides once the writer goes, and none keeps its lock", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    const c = await openWindow("c");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);

    const inB = watch(b);
    const inC = watch(c);
    await settleLocks();
    const before = { b: inB.last, c: inC.last, waiting: manager.waiting(a.lock) };
    a.kill();
    await settleLocks();

    expect(before).toEqual({ b: null, c: null, waiting: 2 });
    expect([inB.last?.writer, inC.last?.writer]).toEqual(["gone", "gone"]);
    expect({ holder: manager.holder(a.lock), waiting: manager.waiting(a.lock) }).toEqual({ holder: null, waiting: 0 });
  });

  test("simultaneous windows on one path: the newest writer's text is offered to neither while both live, and to the survivor once it goes", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    b.mod.writeEditorBuffer(PATH, "unsaved in b", PATH);

    const inA = watch(a);
    const inB = watch(b);
    await settleLocks();
    const bothLive = { a: inA.last, b: inB.last };
    b.kill();
    await settleLocks();

    expect(bothLive).toEqual({ a: null, b: null });
    expect({ writer: inA.last?.writer, content: inA.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in b" });
  });

  test.each(["after the reader reads storage", "between the reader's probe and its queued request"] as const)(
    "a writer that disappears %s is offered as gone",
    async (when) => {
      const a = await openWindow("a");
      // B's lock manager kills A as the probe's snapshot comes back, so the
      // probe sees A alive and the request queued after it finds A gone.
      const plain = manager.client("b");
      const racing: FakeLockClient = {
        query: async () => {
          const snapshot = await plain.query();
          if (when === "between the reader's probe and its queued request") a.kill();
          return snapshot;
        },
        request: plain.request,
      };
      const b = await openWindow("b", racing);
      a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);

      const tab = watch(b);
      if (when === "after the reader reads storage") a.kill();
      await settleLocks();
      expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in a" });
      expect(manager.holder(a.lock)).toBeNull();
    },
  );

  test("a decision that is superseded withdraws its queued request and hands nothing over", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);

    const tab = watch(b);
    await settleLocks();
    tab.stop();
    await settleLocks();
    const waitingAfterStop = manager.waiting(a.lock);
    const seenAtStop = tab.seen.length;
    a.kill();
    await settleLocks();

    expect({ waitingAfterStop, more: tab.seen.length - seenAtStop }).toEqual({ waitingAfterStop: 0, more: 0 });
  });

  test("a write before the lock is granted is restamped on the grant", async () => {
    // A's lock manager holds A's first request until the test lets it through.
    const plain = manager.client("a");
    let grant: () => void = () => {};
    const gated: FakeLockClient = {
      query: plain.query,
      request: ((name: string, a: LockOptions | ((l: Lock | null) => unknown), b?: (l: Lock | null) => unknown) => {
        const options = typeof a === "function" ? {} : a;
        const callback = (typeof a === "function" ? a : b)!;
        return new Promise<unknown>((resolve, reject) => {
          grant = () => void plain.request(name, options, callback).then(resolve, reject);
        });
      }) as LockManager["request"],
    };
    const a = await openWindow("a", gated);
    a.mod.writeEditorBuffer(PATH, "written before the grant", PATH);
    const before = { stamp: stored()?.liveness ?? null, updatedAt: stored()?.updatedAt };
    const b = await openWindow("b");
    const early = watch(b);
    await settleLocks();
    const earlyWriter = early.last?.writer;
    early.stop();

    grant();
    await settleLocks();
    const after = { stamp: stored()?.liveness ?? null, updatedAt: stored()?.updatedAt, content: stored()?.content };
    const late = watch(b);
    await settleLocks();
    const lateLast = late.last;
    a.kill();
    await settleLocks();

    expect({ before: before.stamp, earlyWriter }).toEqual({ before: null, earlyWriter: "unknown" });
    expect(after).toEqual({ stamp: "lock", updatedAt: before.updatedAt, content: "written before the grant" });
    expect(lateLast, "once restamped, the live writer is not offered").toBeNull();
    expect(late.last?.writer).toBe("gone");
  });

  test("a page restored from the back/forward cache takes its lock again if the browser let it go", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    manager.release(a.lock);
    const dropped = manager.holder(a.lock);

    restore(a);
    await settleLocks();
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();

    expect({ dropped, held: manager.holder(a.lock), offered: tab.last }).toEqual({ dropped: null, held: "a", offered: null });
  });
});

describe("a page restored from the back/forward cache", () => {
  test("takes its lock back from a reader that holds the name at the restore, and stamps its entries", async () => {
    const a = await openWindow("a");
    // The browser let A's lock go while A sat in the cache, and an entry of
    // A's is unstamped (as one written before a grant is).
    manager.release(a.lock);
    localStorage.setItem(
      `chan:editor-buffer:${PATH}`,
      JSON.stringify({ content: "unsaved in a", updatedAt: 1, path: PATH, sessionId: a.mod.SESSION_ID }),
    );
    // A reader holds A's name at the instant of the restore.
    let letGo: () => void = () => {};
    void manager.client("reader").request(a.lock, () => new Promise<void>((resolve) => { letGo = resolve; }));
    await settleLocks();
    const atRestore = manager.holder(a.lock);

    restore(a);
    await settleLocks();
    const whileReaderHolds = { holder: manager.holder(a.lock), waiting: manager.waiting(a.lock) };
    letGo();
    await settleLocks();

    expect({ atRestore, whileReaderHolds }).toEqual({ atRestore: "reader", whileReaderHolds: { holder: "reader", waiting: 1 } });
    expect({ holder: manager.holder(a.lock), stamp: stored()?.liveness }).toEqual({ holder: "a", stamp: "lock" });
  });

  test("keeps at most one request waiting across restores while it still holds its lock", async () => {
    const a = await openWindow("a");
    for (let i = 0; i < 3; i++) {
      restore(a);
      await settleLocks();
    }

    expect({ holder: manager.holder(a.lock), waiting: manager.waiting(a.lock) }).toEqual({ holder: "a", waiting: 1 });
  });
});

describe("liveness that cannot be read", () => {
  test.each([
    ["the reader's page has no Web Locks", true, false],
    ["the writer's page had no Web Locks", false, true],
    ["neither page has Web Locks", false, false],
  ] as const)("%s: the entry is offered as unknown and the reader's clean tab keeps it", async (_case, writerLocks, readerLocks) => {
    const a = await openWindow("a", writerLocks ? "default" : null);
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    const b = await openWindow("b", readerLocks ? "default" : null);

    const tab = watch(b);
    await settleLocks();
    b.mod.clearCleanEditorBuffer(PATH, SAVED);

    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content, kept: stored()?.content }).toEqual({
      writer: "unknown",
      content: "unsaved in a",
      kept: "unsaved in a",
    });
  });

  test("an entry written before entries carried a stamp is read as a valid entry of unknown liveness", async () => {
    localStorage.setItem(
      `chan:editor-buffer:${PATH}`,
      JSON.stringify({ content: "from an older release", updatedAt: 1_700_000_000_000, path: PATH, sessionId: "older-release-load" }),
    );
    const b = await openWindow("b");

    const read = b.mod.readEditorBuffer(PATH);
    const tab = watch(b);
    await settleLocks();
    b.mod.clearCleanEditorBuffer(PATH, SAVED);

    expect({ read: read?.content, liveness: read?.liveness, writer: tab.last?.writer, kept: stored()?.content }).toEqual({
      read: "from an older release",
      liveness: undefined,
      writer: "unknown",
      kept: "from an older release",
    });
  });
});

describe("a clean tab's clear", () => {
  test("keeps another window's entry whose text differs from the saved text, alive or gone", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    b.mod.clearCleanEditorBuffer(PATH, SAVED);
    const whileAlive = stored()?.content;
    a.kill();
    b.mod.clearCleanEditorBuffer(PATH, SAVED);

    expect({ whileAlive, afterKill: stored()?.content }).toEqual({ whileAlive: "unsaved in a", afterKill: "unsaved in a" });
  });

  test("clears an entry whose text the saved text now holds, from either window", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "saved since", PATH);
    b.mod.clearCleanEditorBuffer(PATH, "saved since");
    const byReader = stored();
    b.mod.writeEditorBuffer(PATH, "saved again", PATH);
    a.mod.clearCleanEditorBuffer(PATH, "saved again");

    expect({ byReader, byWriter: stored() }).toEqual({ byReader: null, byWriter: null });
  });

  test("clears this window's own entry once no owner here is dirty, and keeps it while one is", async () => {
    const a = await openWindow("a");
    const owner = Symbol("dirty tab");
    a.mod.writeEditorBuffer(PATH, "unsaved here", PATH);
    a.mod.setBufferOwnerContent(PATH, owner, "unsaved here");
    a.mod.clearCleanEditorBuffer(PATH, SAVED);
    const whileDirty = stored()?.content;
    a.mod.setBufferOwnerContent(PATH, owner, null);
    a.mod.cancelPendingBufferWrite(PATH);
    a.mod.clearCleanEditorBuffer(PATH, SAVED);

    expect({ whileDirty, after: stored() }).toEqual({ whileDirty: "unsaved here", after: null });
  });
});

describe("Discard", () => {
  test("removes the entry it was offered", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();

    expect(b.mod.discardRecoveryOffer(PATH, tab.last!.buffer)).toBe(true);
    expect(stored()).toBeNull();
  });

  test("leaves a different entry that storage holds now, and says so", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    const c = await openWindow("c");
    c.mod.writeEditorBuffer(PATH, "unsaved in c", PATH);

    expect(b.mod.discardRecoveryOffer(PATH, tab.last!.buffer)).toBe(false);
    expect(stored()?.content).toBe("unsaved in c");
  });
});

describe("a decision that hears the entry change", () => {
  test("a reader that looked before the entry existed offers it once its writer goes, with no reload", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    const atMount = { last: tab.last, waiting: manager.waiting(a.lock) };
    a.mod.writeEditorBuffer(PATH, "written after b looked", PATH);
    deliver(a);
    await settleLocks();
    const whileAlive = { last: tab.last, waiting: manager.waiting(a.lock) };
    a.kill();
    await settleLocks();

    expect({ atMount, whileAlive }).toEqual({ atMount: { last: null, waiting: 0 }, whileAlive: { last: null, waiting: 1 } });
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "written after b looked" });
  });

  test("an entry replaced by a third window while the reader waits on the first is waited on in its place", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    const c = await openWindow("c");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    const tab = watch(b);
    await settleLocks();
    c.mod.writeEditorBuffer(PATH, "unsaved in c", PATH);
    deliver(c);
    await settleLocks();
    const waiting = { a: manager.waiting(a.lock), c: manager.waiting(c.lock) };
    c.kill();
    await settleLocks();

    expect(waiting).toEqual({ a: 1, c: 1 });
    expect({ writer: tab.last?.writer, content: tab.last?.buffer.content }).toEqual({ writer: "gone", content: "unsaved in c" });
  });

  test("a change by the writer the reader already waits on queues no second request", async () => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "first text", PATH);
    const tab = watch(b);
    await settleLocks();
    a.mod.writeEditorBuffer(PATH, "second text", PATH);
    deliver(a);
    await settleLocks();
    const waiting = manager.waiting(a.lock);
    a.kill();
    await settleLocks();

    expect(waiting).toBe(1);
    expect(tab.last?.buffer.content).toBe("second text");
  });

  test.each(["discarded", "restored"] as const)("an offer is withdrawn when another window %s the entry", async (how) => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");
    const c = await openWindow("c");
    const tab = watch(b);
    await settleLocks();
    const offered = tab.last?.writer;
    // Restore in another window stores that window's text under its own live load.
    if (how === "discarded") c.mod.clearEditorBuffer(PATH);
    else c.mod.writeEditorBuffer(PATH, "left by a", PATH);
    deliver(c);
    await settleLocks();

    expect({ offered, now: tab.last }).toEqual({ offered: "gone", now: null });
  });

  test("an offer shown as unknown whose entry gains the stamp is decided again", async () => {
    const plain = manager.client("a");
    let grant: () => void = () => {};
    const gated: FakeLockClient = {
      query: plain.query,
      request: ((name: string, o: LockOptions | ((l: Lock | null) => unknown), cb?: (l: Lock | null) => unknown) => {
        const options = typeof o === "function" ? {} : o;
        const callback = (typeof o === "function" ? o : cb)!;
        return new Promise<unknown>((resolve, reject) => {
          grant = () => void plain.request(name, options, callback).then(resolve, reject);
        });
      }) as LockManager["request"],
    };
    const a = await openWindow("a", gated);
    a.mod.writeEditorBuffer(PATH, "written before the grant", PATH);
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    const before = tab.last?.writer;
    grant();
    await settleLocks();
    deliver(a);
    await settleLocks();
    const stamped = tab.last;
    a.kill();
    await settleLocks();

    expect({ before, stamped }).toEqual({ before: "unknown", stamped: null });
    expect(tab.last?.writer).toBe("gone");
  });

  test("an unstamped entry arriving by the event alone raises no offer", async () => {
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    const a = await openWindow("a", null);
    a.mod.writeEditorBuffer(PATH, "written without Web Locks", PATH);
    deliver(a);
    await settleLocks();

    expect(tab.seen).toEqual([null]);
  });

  test("the storage listener goes with the decision", async () => {
    const b = await openWindow("b");
    const before = b.page.counts.get("storage") ?? 0;
    const tab = watch(b);
    const during = b.page.counts.get("storage") ?? 0;
    tab.stop();
    const after = b.page.counts.get("storage") ?? 0;

    expect({ during: during - before, after: after - before }).toEqual({ during: 1, after: 0 });
  });
});

describe("pinned decision arms", () => {
  test("a lock manager that refuses the reader's request reads unknown, never gone", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    const refusing: FakeLockClient = {
      query: () => Promise.reject(new DOMException("not fully active", "InvalidStateError")),
      request: (() => Promise.reject(new DOMException("not fully active", "InvalidStateError"))) as LockManager["request"],
    };
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const b = await openWindow("b", refusing);
    const tab = watch(b);
    await settleLocks();

    expect(tab.seen.map((offer) => offer?.writer ?? null)).toEqual(["unknown"]);
  });

  test.each(["rewrote", "cleared"] as const)("storage is read again when the writer goes: the writer %s its entry while the reader waited", async (how) => {
    const a = await openWindow("a");
    const b = await openWindow("b");
    a.mod.writeEditorBuffer(PATH, "first text", PATH);
    const tab = watch(b);
    await settleLocks();
    // No event is delivered here: the reader learns of the change only by
    // reading storage at the writer's death.
    if (how === "rewrote") a.mod.writeEditorBuffer(PATH, "last text", PATH);
    else a.mod.clearEditorBuffer(PATH);
    a.kill();
    await settleLocks();

    expect(tab.last?.buffer.content ?? null).toBe(how === "rewrote" ? "last text" : null);
  });

  test("Discard keeps a newer entry of the same writer", async () => {
    const a = await openWindow("a", null);
    a.mod.writeEditorBuffer(PATH, "older text", PATH);
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    const offer = tab.last!;
    a.mod.writeEditorBuffer(PATH, "newer text of the same writer", PATH);

    expect({ writer: offer.writer, dropped: b.mod.discardRecoveryOffer(PATH, offer.buffer), stored: stored()?.content }).toEqual({
      writer: "unknown",
      dropped: false,
      stored: "newer text of the same writer",
    });
  });

  test("two decisions on one gone writer in the same instant both read gone, with nothing between", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");
    const first = watch(b);
    const second = watch(b);
    await settleLocks();

    expect([first.seen.map((o) => o?.writer ?? null), second.seen.map((o) => o?.writer ?? null)]).toEqual([["gone"], ["gone"]]);
  });
});

describe("a page load's identity and its lock manager", () => {
  test("two loads in one millisecond without crypto.randomUUID get different ids", async () => {
    const real = globalThis.crypto;
    vi.stubGlobal("crypto", { getRandomValues: real.getRandomValues.bind(real) });
    vi.spyOn(Date, "now").mockReturnValue(1_700_000_000_000);
    const a = await openWindow("a");
    const b = await openWindow("b");

    expect(a.mod.SESSION_ID).not.toBe(b.mod.SESSION_ID);
    expect(a.mod.SESSION_ID).toMatch(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);
  });

  test.each(["throws", "returns no promise"] as const)("a lock manager that %s at the load leaves the module loaded and its entries of unknown liveness", async (how) => {
    const broken: FakeLockClient = {
      query: () => Promise.resolve({ held: [], pending: [] }),
      request: (() => {
        if (how === "throws") throw new TypeError("a partial polyfill");
        return undefined;
      }) as unknown as LockManager["request"],
    };
    const a = await openWindow("a", broken);
    a.mod.writeEditorBuffer(PATH, "unsaved in a", PATH);
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();

    expect({ stamp: stored()?.liveness ?? null, writer: tab.last?.writer }).toEqual({ stamp: null, writer: "unknown" });
  });
});

describe("the fake lock manager", () => {
  test("an abort between the grant and the callback runs no callback, rejects, and releases", async () => {
    const fake = new FakeLockManager();
    void fake.client("holder").request("n", () => new Promise<void>(() => {}));
    await settleLocks();
    const controller = new AbortController();
    let ran = false;
    const outcome = fake.client("waiter").request("n", { signal: controller.signal }, () => { ran = true; }).then(() => "resolved", () => "rejected");
    // Ending the holder grants the waiter at once; its callback is still to run.
    fake.kill("holder");
    const granted = fake.holder("n");
    controller.abort();
    await settleLocks();
    expect(granted).toBe("waiter");

    expect({ ran, outcome: await outcome, holder: fake.holder("n") }).toEqual({ ran: false, outcome: "rejected", holder: null });
  });
});

describe("the listener's arms", () => {
  test("a snapshot without a held list reads as a refusal: a live writer's entry is offered as unknown", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "unsaved in live a", PATH);
    const plain = manager.client("b");
    const partial: FakeLockClient = {
      query: (() => Promise.resolve({})) as unknown as LockManager["query"],
      request: plain.request,
    };
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const b = await openWindow("b", partial);
    const tab = watch(b);
    await settleLocks();

    expect({ seen: tab.seen.map((o) => o?.writer ?? null), holder: manager.holder(a.lock) }).toEqual({ seen: ["unknown"], holder: "a" });
  });

  test("a null-key event with localStorage unchanged keeps the unknown offer", async () => {
    const a = await openWindow("a", null);
    a.mod.writeEditorBuffer(PATH, "left on plain http", PATH);
    const b = await openWindow("b", null);
    const tab = watch(b);
    b.page.dispatchEvent(new StorageEvent("storage", { key: null }));
    await settleLocks();

    expect({ seen: tab.seen.map((o) => o?.writer ?? null), stored: stored()?.content }).toEqual({ seen: ["unknown"], stored: "left on plain http" });
  });

  test("an event for another store keeps the offer", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    // The entry leaves without its own event reaching b, then a
    // sessionStorage clear in a same-origin frame fires a null-key event.
    localStorage.removeItem(KEY);
    b.page.dispatchEvent(new StorageEvent("storage", { key: null, storageArea: sessionStorage }));
    await settleLocks();

    expect(tab.seen.map((o) => o?.writer ?? null)).toEqual(["gone"]);
  });

  test("a real clear of the store withdraws a shown offer", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "left by a", PATH);
    a.kill();
    const b = await openWindow("b");
    const tab = watch(b);
    await settleLocks();
    localStorage.clear();
    b.page.dispatchEvent(new StorageEvent("storage", { key: null }));
    await settleLocks();

    expect(tab.seen.map((o) => o?.writer ?? null)).toEqual(["gone", null]);
  });

  test("on an origin without Web Locks, an unknown offer is withdrawn when another window restored the entry", async () => {
    const a = await openWindow("a", null);
    a.mod.writeEditorBuffer(PATH, "left on plain http", PATH);
    const b = await openWindow("b", null);
    const c = await openWindow("c", null);
    const tab = watch(b);
    await settleLocks();
    // Restore in c stores the same text under c's own load.
    c.mod.writeEditorBuffer(PATH, "left on plain http", PATH);
    deliver(c);
    await settleLocks();

    expect(tab.seen.map((o) => o?.writer ?? null)).toEqual(["unknown", null]);
  });

  test("a shown offer is withdrawn when a writer already waited on replaces the entry", async () => {
    const w = await openWindow("w");
    const b = await openWindow("b");
    w.mod.writeEditorBuffer(PATH, "unsaved in w", PATH);
    const tab = watch(b);
    await settleLocks();
    const x = await openWindow("x");
    x.mod.writeEditorBuffer(PATH, "left by x", PATH);
    x.kill();
    deliver(x);
    await settleLocks();
    const offered = tab.last?.buffer.content;
    w.mod.writeEditorBuffer(PATH, "unsaved in w again", PATH);
    deliver(w);
    await settleLocks();

    expect({ offered, last: tab.last, waiting: manager.waiting(w.lock) }).toEqual({ offered: "left by x", last: null, waiting: 1 });
  });

  test("an event that supersedes an unanswered first decision still hands the tab a decision", async () => {
    const a = await openWindow("a");
    a.mod.writeEditorBuffer(PATH, "unsaved in live a", PATH);
    const b = await openWindow("b");
    const tab = watch(b);
    // Before the mount decision's probe answers, a window without Web Locks
    // stores an unstamped entry.
    localStorage.setItem(KEY, JSON.stringify({ content: "unstamped text of x", updatedAt: 1, path: PATH, sessionId: "x-load" }));
    deliver(null);
    await settleLocks();

    expect(tab.seen.map((o) => (o ? `${o.writer}:${o.buffer.content}` : null))).toEqual(["unknown:unstamped text of x"]);
  });
});
