/// Whether the page load that wrote an editor recovery entry is still open,
/// read across windows of one origin through the Web Locks API.
///
/// Each page load holds one exclusive lock named after its SESSION_ID for as
/// long as the page lives: the request's callback returns a promise that
/// never settles, so only the browser releases the lock, when the page goes
/// (closed, reloaded, crashed or discarded). Another window learns that the
/// writer is gone by reading the manager's snapshot (no held lock of that
/// name), or by a queued request that the browser grants when the holder
/// goes. No clock, heartbeat or timestamp is part of the signal.
///
/// The lock manager is a parameter so tests can drive several simulated
/// windows over one fake; production passes `navigator.locks`, which exists
/// only in a secure context (https, or http on a loopback host) of a browser
/// that ships the API. Where it is missing, liveness is unknown.

/// The part of the Web Locks API this module uses: `request` to hold a load's
/// lock and to wait on a writer's, `query` to read whether a writer holds its.
export type LockManagerLike = Pick<LockManager, "request" | "query">;

/// The page's own lock manager, or null where the page has none.
export function browserLockManager(): LockManagerLike | null {
  try {
    const locks = (globalThis as { navigator?: { locks?: LockManagerLike } }).navigator?.locks;
    return locks && typeof locks.request === "function" ? locks : null;
  } catch {
    return null;
  }
}

/// The lock a page load holds for its life.
export function loadLockName(sessionId: string): string {
  return `chan:editor-load:${sessionId}`;
}

export interface LoadLock {
  /// The lock was granted and has not been seen lost since.
  readonly held: boolean;
}

/// Request this load's lock and hold it for the page's life. `onGranted`
/// runs each time it is granted. A page restored from the back/forward cache
/// queues a request for it again. A browser that kept the lock leaves that
/// request waiting behind the page's own hold for the page's life; one that
/// released it while the page was cached grants it, after any other window
/// that took the name meanwhile lets go, and `onGranted` runs. An
/// `ifAvailable` request would not do: another window's queued request on
/// the name, granted at that instant, would make the page conclude it still
/// holds a lock it lost. Each
/// restore withdraws the previous restore's request if it still waits, so at
/// most one is pending.
///
/// A manager that throws, or answers with something that is not a promise,
/// leaves the lock unheld: the page's entries then carry no stamp and read
/// as of unknown liveness, and the page still loads.
export function holdLoadLock(
  locks: LockManagerLike | null,
  sessionId: string,
  onGranted: () => void,
  page: EventTarget | null,
): LoadLock {
  const state = { held: false };
  if (!locks) return state;
  const name = loadLockName(sessionId);
  const keep = (): Promise<never> => {
    state.held = true;
    try {
      onGranted();
    } catch (error) {
      console.error("[chan] editor recovery: restamping this page's entries failed", error);
    }
    return new Promise<never>(() => {});
  };
  const ask = (options: LockOptions, onRefused: () => void): void => {
    try {
      const answer: unknown = locks.request(name, options, keep);
      if (typeof (answer as Promise<unknown> | undefined)?.catch === "function") (answer as Promise<unknown>).catch(onRefused);
    } catch {
      onRefused();
    }
  };
  ask({}, () => {
    state.held = false;
  });
  if (page) {
    let pending: AbortController | null = null;
    page.addEventListener("pageshow", (event) => {
      if (!(event as PageTransitionEvent).persisted) return;
      pending?.abort();
      const request = new AbortController();
      pending = request;
      ask({ signal: request.signal }, () => {});
    });
  }
  return state;
}

/// Whether the writer load `sessionId` still holds its lock, read from the
/// manager's snapshot: "alive" when a held lock has its name, "gone" when
/// none has. Reading takes no lock, so a probe never makes the writer's name
/// look held to another window's probe. An aborted probe rejects with the
/// signal's reason.
export async function probeWriter(
  locks: LockManagerLike,
  sessionId: string,
  signal: AbortSignal,
): Promise<"alive" | "gone"> {
  const snapshot = await locks.query();
  signal.throwIfAborted();
  // A snapshot with no held list says nothing about the writer: read it as
  // a refusal, which leaves liveness unknown, never as "gone".
  if (!Array.isArray(snapshot?.held)) throw new TypeError("lock manager snapshot has no held list");
  const name = loadLockName(sessionId);
  return snapshot.held.some((lock) => lock.name === name) ? "alive" : "gone";
}

/// Resolves once the writer load `sessionId` has gone: a request queued on
/// its lock is granted when the browser releases it, and is released at once.
/// Rejects with the signal's reason when aborted first.
export async function writerGone(locks: LockManagerLike, sessionId: string, signal: AbortSignal): Promise<void> {
  await locks.request(loadLockName(sessionId), { signal }, () => undefined);
}
