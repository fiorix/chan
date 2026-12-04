// A deterministic stand-in for the Web Locks API shared by several simulated
// windows of one origin. Each window gets its own client view; `kill` ends a
// window the way a closed or crashed page ends: every lock it holds is
// released and its pending requests are dropped without settling. Only the
// exclusive mode is modelled; the recovery liveness code uses no other.
//
// Grants run their callback in a microtask, as the browser runs it in a later
// task, so a test observes a grant only after awaiting. Nothing here reads a
// clock.

type Callback = (lock: Lock | null) => unknown;

interface Pending {
  client: string;
  name: string;
  callback: Callback;
  resolve: (value: unknown) => void;
  reject: (reason: unknown) => void;
  signal?: AbortSignal;
  onAbort?: () => void;
}

interface Held {
  client: string;
  name: string;
}

export type FakeLockClient = Pick<LockManager, "request" | "query">;

export class FakeLockManager {
  #held = new Map<string, Held>();
  #queues = new Map<string, Pending[]>();
  #dead = new Set<string>();

  /// The lock manager one simulated window sees.
  client(id: string): FakeLockClient {
    const request = ((name: string, a: LockOptions | Callback, b?: Callback) => {
      const options = typeof a === "function" ? {} : a;
      const callback = (typeof a === "function" ? a : b) as Callback;
      return this.#request(id, name, options, callback);
    }) as LockManager["request"];
    return { request, query: async () => this.#snapshot() };
  }

  /// Ends the window `id`: its held locks are released, its queued requests
  /// leave the queues and never settle, and it can request nothing more.
  kill(id: string): void {
    this.#dead.add(id);
    for (const queue of this.#queues.values()) {
      for (const pending of [...queue]) {
        if (pending.client !== id) continue;
        queue.splice(queue.indexOf(pending), 1);
        if (pending.onAbort) pending.signal?.removeEventListener("abort", pending.onAbort);
      }
    }
    for (const [name, held] of [...this.#held]) {
      if (held.client === id) this.#release(name);
    }
  }

  /// Releases `name` while its holder lives on, as a browser may for a page
  /// it puts in the back/forward cache.
  release(name: string): void {
    this.#release(name);
  }

  /// Which window holds `name`, if any.
  holder(name: string): string | null {
    return this.#held.get(name)?.client ?? null;
  }

  /// How many requests wait for `name`.
  waiting(name: string): number {
    return this.#queues.get(name)?.length ?? 0;
  }

  #snapshot(): LockManagerSnapshot {
    const held = [...this.#held.values()].map((h) => ({ name: h.name, mode: "exclusive" as const, clientId: h.client }));
    const pending = [...this.#queues.values()].flat().map((p) => ({ name: p.name, mode: "exclusive" as const, clientId: p.client }));
    return { held, pending };
  }

  #request(client: string, name: string, options: LockOptions, callback: Callback): Promise<unknown> {
    if (this.#dead.has(client)) return new Promise(() => {});
    // The option combinations the Web Locks request() steps refuse, refused
    // the same way: a promise rejected with the same DOMException.
    if (name.startsWith("-")) {
      return Promise.reject(new DOMException("lock names starting with '-' are reserved", "NotSupportedError"));
    }
    if (options.steal && options.ifAvailable) {
      return Promise.reject(new DOMException("steal and ifAvailable cannot both be set", "NotSupportedError"));
    }
    if (options.steal && (options.mode ?? "exclusive") !== "exclusive") {
      return Promise.reject(new DOMException("steal needs the exclusive mode", "NotSupportedError"));
    }
    if (options.signal && (options.steal || options.ifAvailable)) {
      return Promise.reject(new DOMException("signal cannot be used with steal or ifAvailable", "NotSupportedError"));
    }
    if (options.signal?.aborted) {
      return Promise.reject(options.signal.reason ?? new DOMException("aborted", "AbortError"));
    }
    return new Promise((resolve, reject) => {
      const pending: Pending = { client, name, callback, resolve, reject, signal: options.signal };
      const queue = this.#queues.get(name) ?? [];
      if (options.ifAvailable && (this.#held.has(name) || queue.length > 0)) {
        queueMicrotask(() => this.#run(pending, null));
        return;
      }
      if (options.signal) {
        // An abort rejects the request while it waits in the queue, and
        // also after it is granted but before its callback runs; the
        // callback then never runs and the lock is released.
        pending.onAbort = () => {
          const at = queue.indexOf(pending);
          if (at >= 0) queue.splice(at, 1);
          reject(options.signal!.reason ?? new DOMException("aborted", "AbortError"));
        };
        options.signal.addEventListener("abort", pending.onAbort, { once: true });
      }
      queue.push(pending);
      this.#queues.set(name, queue);
      this.#grantNext(name);
    });
  }

  #grantNext(name: string): void {
    if (this.#held.has(name)) return;
    const queue = this.#queues.get(name);
    const next = queue?.shift();
    if (!next) return;
    this.#held.set(name, { client: next.client, name });
    queueMicrotask(() => this.#run(next, { name, mode: "exclusive" } as Lock));
  }

  #run(pending: Pending, lock: Lock | null): void {
    if (lock && this.#held.get(pending.name)?.client !== pending.client) return;
    if (pending.onAbort) pending.signal?.removeEventListener("abort", pending.onAbort);
    if (lock && pending.signal?.aborted) {
      this.#releaseFrom(pending);
      return;
    }
    let result: unknown;
    try {
      result = pending.callback(lock);
    } catch (error) {
      if (lock) this.#releaseFrom(pending);
      pending.reject(error);
      return;
    }
    Promise.resolve(result).then(
      (value) => {
        if (lock) this.#releaseFrom(pending);
        pending.resolve(value);
      },
      (error) => {
        if (lock) this.#releaseFrom(pending);
        pending.reject(error);
      },
    );
  }

  #releaseFrom(pending: Pending): void {
    if (this.#held.get(pending.name)?.client === pending.client) this.#release(pending.name);
  }

  #release(name: string): void {
    this.#held.delete(name);
    this.#grantNext(name);
  }
}

/// Lets every queued microtask and lock grant run.
export async function settleLocks(turns = 10): Promise<void> {
  for (let i = 0; i < turns; i += 1) await Promise.resolve();
}
