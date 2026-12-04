import { clientHolder, clientDetached, markClientDetached, onClientDetached } from "./clientSession";
// API transport: HTTP+WebSocket against chan-server.
//
// `chan serve` runs a real loopback server. The Tauri desktop spawns the
// same server in-process and points its WebView at it via the same loopback
// URL. One transport implementation, one wire format, one auth model - there
// is no platform-specific path.
//
// This transport lives in a single module so client.ts can stay focused
// on the typed API surface (file ops, search, graph, ...) and leave
// wire mechanics (token plumbing, fetch shape, WebSocket reconnect)
// here.
//
// Desktop local windows load this SPA from the embedded loopback server, while
// remote windows load a tunnel origin through the connecting screen. Paths stay
// origin-relative and WebSocket URLs select `ws:` or `wss:` from the page
// protocol, so HTTP and WebSocket traffic use the same origin on both surfaces.

import { ApiError, UncertainOutcomeError, apiErrorFromText, readApiError } from "./errors";
import { createConnectionProbe, type ConnectionProbe } from "./connectionProbe";
import { onMobileTransportReplaced } from "./mobileRecovery";
import { isWindowDiscarded } from "./windowDiscard";
import type { WsClientFrame, WsPingFrame } from "./types";
import { installResumeWakeListeners, installWakeGapDetector } from "../wakeGap";

export type WsStatus = "connecting" | "open" | "reconnecting" | "closed";

/// Handle for the watcher socket. `send` pushes a client -> server frame
/// (the scope sub/unsub path); it is best-effort: a frame queued while the
/// socket is connecting or reconnecting is dropped, so subscription state is
/// re-established on reconnect by the owner, not buffered here. `close`
/// closes the socket and stops reconnecting. The handle is also directly
/// callable as the disposer for backward compatibility with the original
/// `() => void` return.
export interface WatchSocket {
  (): void;
  send(frame: WsClientFrame): void;
  probe(): void;
  close(): void;
}

const TOKEN_KEY = "chan.token";

function readPrefix(): string {
  if (typeof document === "undefined") return "";
  const m = document.querySelector('meta[name="chan-prefix"]');
  const v = m?.getAttribute("content")?.trim() ?? "";
  // The server only injects the tag when a prefix is set, but be
  // defensive: a stray empty / non-canonical value collapses to "".
  if (!v || !v.startsWith("/")) return "";
  return v.replace(/\/+$/, "");
}

/// Server URL prefix when `chan serve --prefix=/foo` mounts the
/// API under a path. Read once at module load from the
/// `<meta name="chan-prefix">` tag the server injects into the SPA
/// shell. Empty string when no prefix.
const PREFIX = readPrefix();

/// Prepend the server URL prefix to an in-app path. Pass paths with
/// a leading slash (`/api/foo`); the result is the absolute path the
/// browser should fetch. Used by `request`, `withTokenQuery`, and
/// any direct `fetch` outside the request helper (multipart upload,
/// `<img>` URLs).
export function apiPath(path: string): string {
  if (!PREFIX) return path;
  if (!path.startsWith("/")) return `${PREFIX}/${path}`;
  return `${PREFIX}${path}`;
}

/// Resolve an in-app path to the ROOT origin, IGNORING the tenant `chan-prefix`.
/// For surface-level resources mounted ONLY on the root launcher router, not
/// under tenant prefixes -- the library's own pane-highlight colour
/// (`/api/library/local-color`). A window served under a prefix
/// (`serve.rs` mints `{prefix}/index.html`) would otherwise have `apiPath`
/// prepend that prefix and 404 the route. The bearer still travels (the
/// Authorization header via `requestRoot`, or `?t=` via `rootTokenQuery` for the
/// watch WS), so the surface still authenticates as the window's tenant.
export function rootPath(path: string): string {
  return path.startsWith("/") ? path : `/${path}`;
}

function loadToken(): string | null {
  if (typeof window === "undefined") return null;
  const url = new URL(window.location.href);
  const t = url.searchParams.get("t");
  if (t) {
    sessionStorage.setItem(TOKEN_KEY, t);
    url.searchParams.delete("t");
    window.history.replaceState({}, "", url.toString());
    return t;
  }
  return sessionStorage.getItem(TOKEN_KEY);
}

const token = loadToken();

/// Whether this page's token is still in session storage, where a reload of
/// the page looks for it. WebKit can lose session storage with its network
/// process while the page runs on with its token in memory; chan-desktop is
/// told with a Reload, so it navigates a local window to its tokened URL
/// rather than reloading it in page. False when storage cannot be read.
export function hasStoredToken(): boolean {
  try {
    return Boolean(sessionStorage.getItem(TOKEN_KEY));
  } catch {
    return false;
  }
}

/// Append the auth token as a `?t=...` query and apply the server
/// URL prefix. Use only for paths that can't carry an Authorization
/// header (WebSocket upgrade, `<img src>` rendered by the browser).
export function withTokenQuery(path: string): string {
  const full = apiPath(path);
  if (!token) return full;
  const sep = full.includes("?") ? "&" : "?";
  return `${full}${sep}t=${encodeURIComponent(token)}`;
}

/// Like `withTokenQuery`, but at the ROOT origin (`rootPath`, ignoring the
/// tenant prefix). For a surface-level watch WS (`/api/library/local-color/watch`)
/// a prefixed window must reach at root; a browser WS can't set the
/// Authorization header, so the bearer rides as `?t=`.
export function rootTokenQuery(path: string): string {
  const full = rootPath(path);
  if (!token) return full;
  const sep = full.includes("?") ? "&" : "?";
  return `${full}${sep}t=${encodeURIComponent(token)}`;
}

/// Raw auth token. Exposed for the few call sites that build URLs
/// outside the request helper (image src, multipart upload).
/// Returns null on a `--no-token` server.
export function authToken(): string | null {
  return token;
}

function cookieValue(name: string): string {
  if (typeof document === "undefined") return "";
  const prefix = `${name}=`;
  for (const part of document.cookie.split(";")) {
    const s = part.trim();
    if (s.startsWith(prefix)) {
      try {
        return decodeURIComponent(s.slice(prefix.length));
      } catch {
        return "";
      }
    }
  }
  return "";
}

function isUnsafeMethod(method: string): boolean {
  const normalized = method.toUpperCase();
  return (
    normalized === "POST" ||
    normalized === "PUT" ||
    normalized === "PATCH" ||
    normalized === "DELETE"
  );
}

export type GatewayCsrfTokenReader = () => Promise<string | null>;

let gatewayCsrfTokenReader: GatewayCsrfTokenReader | null = null;
// `undefined` is the one cold-cache state. `null` is a completed native read
// with no gateway token, so browser cookies and loopback can stay synchronous.
let cachedGatewayCsrfToken: string | null | undefined = null;
let gatewayCsrfHydration: Promise<void> | null = null;

function hydrateGatewayCsrfToken(): Promise<void> {
  const reader = gatewayCsrfTokenReader;
  if (!reader) {
    cachedGatewayCsrfToken = null;
    return Promise.resolve();
  }

  let read: Promise<string | null>;
  try {
    // Start the invoke now. Registration uses this path once at module init so
    // steady-state mutations do not wait for a new microtask before dispatch.
    read = reader();
  } catch {
    cachedGatewayCsrfToken = null;
    return Promise.resolve();
  }
  const hydration = read.then(
    (csrf) => {
      if (gatewayCsrfTokenReader === reader) cachedGatewayCsrfToken = csrf || null;
    },
    () => {
      if (gatewayCsrfTokenReader === reader) cachedGatewayCsrfToken = null;
    },
  );
  gatewayCsrfHydration = hydration;
  void hydration.then(() => {
    if (gatewayCsrfHydration === hydration) gatewayCsrfHydration = null;
  });
  return hydration;
}

/// Install the native gateway-token reader and eagerly hydrate its cache once.
/// Passing null clears both the reader and cache; browser cookie and loopback
/// requests then retain their synchronous path.
export function setGatewayCsrfTokenReader(
  reader: GatewayCsrfTokenReader | null,
): void {
  gatewayCsrfTokenReader = reader;
  cachedGatewayCsrfToken = reader ? undefined : null;
  gatewayCsrfHydration = null;
  if (reader) void hydrateGatewayCsrfToken();
}

function headersWithValue(
  headers: HeadersInit | undefined,
  name: string,
  value: string,
): HeadersInit {
  if (headers instanceof Headers) {
    const next = new Headers(headers);
    next.set(name, value);
    return next;
  }
  if (Array.isArray(headers)) {
    const lower = name.toLowerCase();
    return [
      ...headers.filter(([key]) => key.toLowerCase() !== lower),
      [name, value],
    ];
  }
  return { ...(headers ?? {}), [name]: value };
}

type GatewayCsrfSource = "desktop" | "cookie" | "absent";

interface GatewayCsrfHeaders {
  pairs: [string, string][];
  source: GatewayCsrfSource;
}

function cachedGatewayCsrfHeaders(): GatewayCsrfHeaders {
  if (cachedGatewayCsrfToken) {
    return {
      pairs: [["x-chan-csrf", cachedGatewayCsrfToken]],
      source: "desktop",
    };
  }
  const csrf = cookieValue("__Host-devserver_csrf");
  if (!csrf) return { pairs: [], source: "absent" };
  return { pairs: [["x-chan-csrf", csrf]], source: "cookie" };
}

function resolveGatewayCsrfHeaders(
  method: string,
): GatewayCsrfHeaders | Promise<GatewayCsrfHeaders> {
  if (!isUnsafeMethod(method)) return { pairs: [], source: "absent" };
  if (cachedGatewayCsrfToken !== undefined || !gatewayCsrfTokenReader) {
    return cachedGatewayCsrfHeaders();
  }
  // Only the first unsafe call can land here, if it races the eager desktop
  // hydration. Once the read settles, every steady-state request is sync.
  return (gatewayCsrfHydration ?? hydrateGatewayCsrfToken()).then(
    cachedGatewayCsrfHeaders,
  );
}

/// Resolve the gateway's double-submit mirror for one request. Desktop gateway
/// windows read the live native token first; browsers fall back to their
/// readable cookie; loopback has neither and gets an empty list.
export async function gatewayCsrfHeaderPairs(
  method: string,
): Promise<[string, string][]> {
  return (await resolveGatewayCsrfHeaders(method)).pairs;
}

/// Add the gateway CSRF mirror when a request can mutate state. The cookie is
/// absent on loopback, so this is a no-op outside the gateway.
export async function withGatewayCsrf(init: RequestInit = {}): Promise<RequestInit> {
  const pairs = await gatewayCsrfHeaderPairs(init.method ?? "GET");
  if (pairs.length === 0) return init;
  let headers = init.headers;
  for (const [name, value] of pairs) {
    headers = headersWithValue(headers, name, value);
  }
  return { ...init, headers };
}

function sendWithGatewayCsrfRetry<T extends { status: number }>(
  first: GatewayCsrfHeaders,
  send: (pairs: [string, string][]) => Promise<T>,
): Promise<T> {
  // `send` is intentionally called before this function returns. Pagehide and
  // other keepalive callers require the browser request to exist synchronously.
  const response = send(first.pairs);
  // Browser-cookie and loopback requests never retry, so return their original
  // promise too. Besides preserving dispatch timing, this keeps their response
  // microtask schedule byte-for-byte equivalent to the pre-desktop path.
  if (first.source !== "desktop") return response;
  return response.then((settled) => {
    if (settled.status !== 403) return settled;
    return hydrateGatewayCsrfToken().then(() =>
      send(cachedGatewayCsrfHeaders().pairs),
    );
  });
}

/// Run an unsafe request with the best available CSRF mirror. The hydrated
/// desktop, cookie, and absent paths dispatch synchronously. Only a cold native
/// cache may defer the first dispatch; a desktop-token 403 re-invokes the
/// reader, updates the cache, and retries exactly once.
export function withGatewayCsrfRetry<T extends { status: number }>(
  method: string,
  send: (pairs: [string, string][]) => Promise<T>,
): Promise<T> {
  const first = resolveGatewayCsrfHeaders(method);
  if (first instanceof Promise) {
    return first.then((resolved) => sendWithGatewayCsrfRetry(resolved, send));
  }
  return sendWithGatewayCsrfRetry(first, send);
}

/// Injectable HTTP, WebSocket and XMLHttpRequest primitives. All default to the
/// real browser globals, so the production path is unchanged. The seam exists
/// for the tests: the component tests that mount the real `App` install the
/// in-memory mock from `src/demo/install.ts` before mounting, so the whole API
/// surface is served with no backend, and the transport, sync and upload unit
/// tests swap a single primitive for a fake the same way.
///
/// The seam sits at `fetch`, not the typed api methods, on purpose: it catches
/// the streaming NDJSON readers and multipart uploads that call `fetch`
/// directly (bypassing `request`) as well as every `request`/`requestRoot`
/// call, so a single override covers the entire wire surface.
export type FetchImpl = (input: string, init?: RequestInit) => Promise<Response>;
export type SocketFactory = (url: string) => WebSocket;
export type XhrFactory = () => XMLHttpRequest;

let fetchImpl: FetchImpl = (input, init) => fetch(input, init);
let socketFactory: SocketFactory = (url) => new WebSocket(url);
let xhrFactory: XhrFactory = () => new XMLHttpRequest();

/// Install a replacement fetch (or `null` to restore the real one). The mock
/// router (`src/demo/router.ts`) and `transport.test.ts` install through it.
export function setFetchImpl(impl: FetchImpl | null): void {
  fetchImpl = impl ?? ((input, init) => fetch(input, init));
}

/// Install a replacement WebSocket factory (or `null` to restore the real
/// one). The mock sockets (`src/demo/socket.ts`) and the FakeSocket of the
/// sync, heartbeat and reload-from-disk tests install through it.
export function setSocketFactory(factory: SocketFactory | null): void {
  socketFactory = factory ?? ((url) => new WebSocket(url));
}

/// Install a replacement XMLHttpRequest factory (or `null` to restore the real
/// one). The multipart upload helpers use XHR directly (for upload progress),
/// which the fetch seam does not cover; the mock's XHR (`src/demo/upload.ts`)
/// writes uploads into the in-memory store, and `uploadCsrf.test.ts` installs
/// one that records the headers the helpers set.
export function setXhrFactory(factory: XhrFactory | null): void {
  xhrFactory = factory ?? (() => new XMLHttpRequest());
}

/// The fetch every API call routes through: typed api methods, streaming
/// NDJSON, and multipart uploads alike. Defaults to the global fetch.
export function chanFetch(input: string, init: RequestInit = {}): Promise<Response> {
  const resume = new URL(input, window.location.href).pathname.endsWith("/api/session/resume");
  if (clientDetached() && !resume) return Promise.reject(new Error("client session detached"));
  init = { ...init, headers: headersWithValue(init.headers, "x-chan-holder", clientHolder()) };
  const method = init.method ?? "GET";
  return withGatewayCsrfRetry(method, (pairs) => {
    if (clientDetached() && !resume) return Promise.reject(new Error("client session detached"));
    if (pairs.length === 0) return fetchImpl(input, init);
    let headers = init.headers;
    for (const [name, value] of pairs) {
      headers = headersWithValue(headers, name, value);
    }
    return fetchImpl(input, { ...init, headers });
  });
}

/// The WebSocket constructor every socket routes through: the watcher, the
/// terminal PTY, and the local-color watch. Defaults to `new WebSocket`.
const clientSockets = new Set<WebSocket>();
onClientDetached(() => {
  for (const socket of clientSockets) {
    socket.onclose = null;
    socket.onmessage = null;
    socket.onopen = null;
    socket.onerror = null;
    socket.close();
  }
  clientSockets.clear();
});

export function createSocket(url: string): WebSocket {
  if (clientDetached()) throw new Error("client session detached");
  const target = new URL(url, window.location.href);
  target.searchParams.set("h", clientHolder());
  const socket = socketFactory(target.href);
  clientSockets.add(socket);
  socket.addEventListener?.("close", (event) => {
    if (event.code === 4001) markClientDetached();
    clientSockets.delete(socket);
  });
  return socket;
}

/// The XMLHttpRequest the multipart upload helpers route through. Defaults to
/// `new XMLHttpRequest`.
export function createXhr(): XMLHttpRequest {
  if (clientDetached()) throw new Error("client session detached");
  return xhrFactory();
}

/// Issue a JSON-shaped request. Returns parsed JSON, or undefined
/// for 204 / empty responses. Throws ApiError on non-2xx, or on
/// the wall-clock timeout (10 s by default) so the UI never
/// deadlocks behind a hung fetch.
///
/// The timeout matters specifically on iOS WKWebView: the first
/// connect attempt to loopback can occasionally stall indefinitely
/// (we've seen "Network is down" recoverable errors that the
/// underlying NSURLSession doesn't always surface back to fetch).
/// Without an upper bound, restoreLayout's `await
/// loadTabContent(...)` for a stuck tab would block bootstrap
/// forever and the user would see "loading..." with no way out.
///
/// Pass `timeoutMs: 0` to disable the cap. Reserve that for
/// endpoints that legitimately run for minutes and rely on the
/// caller-supplied AbortSignal for user-initiated cancel.
export async function request<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  timeoutMs: number = REQUEST_TIMEOUT_MS,
): Promise<T> {
  return requestTo<T>(apiPath(path), method, path, body, signal, timeoutMs);
}

/// Like `request`, for a mutation whose stored result the server announces
/// as a watch frame: at the answer deadline it throws `UncertainOutcomeError`
/// rather than a plain timeout, since the server keeps working past the
/// page's abort and the change may have been made.
export async function requestMutation<T>(
  method: string,
  path: string,
  body?: unknown,
): Promise<T> {
  return requestTo<T>(apiPath(path), method, path, body, undefined, REQUEST_TIMEOUT_MS, true);
}

/// Like `request`, but resolves `path` at the ROOT origin (`rootPath`, ignoring
/// the tenant `chan-prefix`) while still sending the Authorization bearer. For
/// surface-level routes mounted ONLY on the root launcher router (the library's
/// own pane-highlight colour) that a prefixed window would otherwise 404.
export async function requestRoot<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  timeoutMs: number = REQUEST_TIMEOUT_MS,
): Promise<T> {
  return requestTo<T>(rootPath(path), method, path, body, signal, timeoutMs);
}

async function requestTo<T>(
  url: string,
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  timeoutMs: number = REQUEST_TIMEOUT_MS,
  uncertainAtDeadline = false,
): Promise<T> {
  const headers: Record<string, string> = {};
  if (token) headers.authorization = `Bearer ${token}`;
  const init: RequestInit = { method, headers };
  if (body !== undefined) {
    init.body = JSON.stringify(body);
    headers["content-type"] = "application/json";
  }

  // Compose the caller's signal (if any) with our timeout signal so
  // either an explicit caller abort or the timeout cancels the
  // fetch. Target WebViews support AbortSignal.any.
  const timeoutCtl = new AbortController();
  const timer =
    timeoutMs > 0 ? setTimeout(() => timeoutCtl.abort(), timeoutMs) : null;
  const sigs: AbortSignal[] = [];
  if (timer !== null) sigs.push(timeoutCtl.signal);
  if (signal) sigs.push(signal);
  if (sigs.length > 0) init.signal = AbortSignal.any(sigs);

  // The answer's status, once the server has given one: a refusal answered
  // before the deadline stays that refusal when its body crosses it.
  let answered: Response | null = null;
  try {
    const res = await chanFetch(url, init);
    answered = res;
    if (!res.ok) {
      throw await readApiError(res);
    }
    const text = await res.text();
    if (!text) return undefined as T;
    return JSON.parse(text) as T;
  } catch (e) {
    // Differentiate between the caller's abort, our timeout, and
    // any other fetch error. The caller's AbortError stays opaque;
    // our own timeout becomes a dedicated message so the UI can
    // surface "request timed out" instead of "AbortError".
    if (timeoutCtl.signal.aborted && (signal === undefined || !signal.aborted)) {
      if (answered !== null && !answered.ok) {
        throw e instanceof ApiError ? e : apiErrorFromText(answered.status, answered.statusText, "");
      }
      if (uncertainAtDeadline) throw new UncertainOutcomeError(method, path, timeoutMs);
      throw new ApiError(0, `request timed out after ${timeoutMs} ms: ${method} ${path}`);
    }
    throw e;
  } finally {
    if (timer !== null) clearTimeout(timer);
  }
}

/// Default wall-clock cap on a single request. Generous so
/// legitimately slow operations (large file read, model download
/// on first search) still complete, tight enough that a hung
/// fetch on loopback fails the UI fast instead of locking it up.
/// Callers that need a different cap pass `timeoutMs` to
/// `request`; `0` disables.
const REQUEST_TIMEOUT_MS = 10_000;

/// Heartbeat cadence for the SPA's long-lived sockets. The `/ws` watcher and
/// the terminal PTY socket (TerminalTab.svelte) share ONE liveness kit, and
/// these exported constants are its single source so the two cannot drift. A
/// `ping` every WS_PING_MS keeps an inbound frame (the server's `pong`)
/// flowing, so the gateway proxy's idle bridge never cuts a live but quiet
/// socket and the read-deadline below always has something to observe.
export const WS_PING_MS = 20_000;
/// If no frame arrives for WS_READ_DEADLINE_MS -- not even a pong -- the
/// socket is a half-open zombie the browser has not reported as closed (the
/// post-sleep case). Retire it and schedule a redial without waiting for close.
/// Kept well
/// under the proxy's idle cut and above the ping cadence so a healthy socket
/// always refreshes it in time.
export const WS_READ_DEADLINE_MS = 45_000;
/// The watcher's ping cadence while any page is visible and focused and a
/// socket served by its probe has answered a ping. The user is looking at the
/// window, so a connection that stops answering has to show within seconds, and a
/// ping this often is one small frame each way. A hidden or unfocused page,
/// and a probe that has never received a pong, keep WS_PING_MS.
export const WS_FAST_PING_MS = 3_000;
/// The remote watcher's read deadline on the fast ping cadence. Several pings
/// leave inside it, so only a connection that answered none loses its socket. A
/// local window keeps WS_READ_DEADLINE_MS even while pinging every 3 s.
export const WS_FAST_READ_DEADLINE_MS = 15_000;
/// A dial stuck in CONNECTING produces no frame and no onclose, so the
/// read-deadline (armed only on open) never covers it: give the attempt its
/// own deadline, superseded by the read-deadline the moment the socket opens.
/// Kept above any sane dial time and well under the read-deadline.
export const WS_CONNECT_DEADLINE_MS = 10_000;
/// A wake or visibility return probes an OPEN watcher before replacing it.
/// Only a pong settles the probe's deadline; queued event frames do not. The
/// wire has no ping id, so a pre-freeze heartbeat pong can also settle it.
/// The ordinary read deadline remains the backstop in that case.
///
/// The deadline follows the socket's latest round-trip time, so a connection known
/// to be slow does not lose a working socket to a probe: this is its floor,
/// and the whole deadline of a socket with no round trip measured.
export const WS_PROBE_DEADLINE_MS = 3_000;
/// The probe deadline's cap. A probe usually finds a socket the sleep killed,
/// and the user is waiting on its redial, so no measured round trip buys more
/// than this.
export const WS_PROBE_DEADLINE_MAX_MS = 10_000;
/// The probe deadline as a multiple of the latest round-trip time, between
/// the floor and the cap: on a poor connection a pong a few times later than the
/// last one is jitter, not a dead socket.
export const WS_PROBE_DEADLINE_RTT_FACTOR = 4;
/// The app's resume hook is debounced by 300 ms after the transport's wake
/// detector. Keep one successful wake probe from immediately causing another.
const WS_PROBE_COALESCE_MS = 1_000;
/// Reconnect backoff for the same sockets: the first redial fires after the
/// MIN delay, doubling per attempt up to the MAX cap.
export const WS_RECONNECT_BACKOFF_MIN_MS = 500;
export const WS_RECONNECT_BACKOFF_MAX_MS = 8_000;

/// Why an open watcher lost its socket, with its last inbound frame captured
/// before the socket's probe is reset.
export type WatchDrop = { reason: "deadline" | "closed"; lastFrameAt: number | null };
/// Whether this watcher reaches a remote server. Only a remote watcher uses
/// the shorter focused read deadline; all focused answered watchers ping fast.
export type WatchOptions = {
  remote?: boolean;
  /// Read on every dial because a control window can become an ordinary terminal.
  managedLibrary?: () => string | null;
};

/// The heartbeat `pong` is liveness-only: the transport counts it against the
/// read-deadline but does not forward it to the event sink (the store dispatcher
/// would ignore it anyway).
function isPongFrame(frame: unknown): boolean {
  return (
    typeof frame === "object" &&
    frame !== null &&
    (frame as { type?: unknown }).type === "pong"
  );
}

/// Whether the page is in front of the user: visible and holding the focus.
function pageInFront(): boolean {
  return document.visibilityState === "visible" && document.hasFocus();
}

/// The wake probe's deadline for a socket whose latest round trip took
/// `rttMs`, or that has none measured.
export function probeDeadlineMs(rttMs: number | null): number {
  if (rttMs === null) return WS_PROBE_DEADLINE_MS;
  return Math.min(
    WS_PROBE_DEADLINE_MAX_MS,
    Math.max(WS_PROBE_DEADLINE_MS, WS_PROBE_DEADLINE_RTT_FACTOR * rttMs),
  );
}

/// Open the watcher subscription. Auto-reconnects with capped
/// exponential backoff (500 ms ramping to 8 s). The status callback
/// fires on connect/reconnect transitions so the UI can show the
/// disconnect overlay when the channel drops. Returns a disposer
/// that closes the socket and stops reconnecting.
///
/// The disposer detaches every WS event handler before calling
/// `close()`, so its queued `onclose` cannot schedule a redial.
///
/// Every ping and pong is reported to `connectionProbe`, which times them. A caller that
/// follows the connection, as the window's outage does, passes its own probe and
/// reads it; the watcher reads the same probe to pick its cadence and its probe
/// deadline.
/// Every focused window takes fast pings after its first pong; only a remote
/// window takes the fast read deadline.
export function openWatch(
  onEvent: (e: unknown) => void,
  onStatus: (s: WsStatus, attempt: number, drop?: WatchDrop) => void = () => {},
  onOpen: () => void = () => {},
  windowId?: string,
  holder?: string,
  connectionProbe: ConnectionProbe = createConnectionProbe(),
  options: WatchOptions = {},
): WatchSocket {
  let closed = false;
  let ws: WebSocket | null = null;
  let backoff = WS_RECONNECT_BACKOFF_MIN_MS;
  // Reconnect attempt counter: 0 on the initial connect and while open, then
  // 1, 2, ... on each successive reconnect, so the disconnect overlay can show
  // "attempt N" the way the desktop connecting screen does.
  let attempt = 0;
  // Per-connection liveness: a heartbeat ping and a read-deadline that retires
  // a socket gone silent (a half-open zombie the browser never reports closed).
  // Wake and visibility nudges first probe an OPEN socket.
  let pingTimer: ReturnType<typeof setInterval> | null = null;
  let deadlineTimer: ReturnType<typeof setTimeout> | null = null;
  let deadlineDueAt: number | null = null;
  let backoffTimer: ReturnType<typeof setTimeout> | null = null;
  let probePending = false;
  let lastProbeAt = Number.NEGATIVE_INFINITY;
  let nudgeOnClose = false;
  let disposeWakeGap: (() => void) | null = null;
  // The open socket's ping cadence: fast in front of the user after this
  // probe has received a pong. Only a remote socket gets the fast deadline.
  let fast = false;
  let inFront = pageInFront();

  const clearLiveness = () => {
    if (pingTimer !== null) {
      clearInterval(pingTimer);
      pingTimer = null;
    }
    if (deadlineTimer !== null) {
      clearTimeout(deadlineTimer);
      deadlineTimer = null;
    }
    deadlineDueAt = null;
    probePending = false;
    fast = false;
    // The next socket starts with no timings.
    connectionProbe.reset();
  };

  const scheduleReconnect = (drop?: WatchDrop) => {
    if (closed || isWindowDiscarded()) return;
    attempt += 1;
    onStatus("reconnecting", attempt, drop);
    // A status observer may synchronously nudge this watcher. Its new dial
    // already owns `ws`, so do not schedule another one behind it.
    if (ws !== null) {
      nudgeOnClose = false;
      return;
    }
    const delay = backoff;
    backoff = Math.min(backoff * 2, WS_RECONNECT_BACKOFF_MAX_MS);
    if (nudgeOnClose) {
      nudgeOnClose = false;
      connect();
    } else {
      backoffTimer = setTimeout(connect, delay);
    }
  };

  // Retire the socket at the deadline. A half-open connection can stay in
  // CLOSING without an event, so its close handshake cannot gate the redial.
  const forceReconnect = () => {
    const stale = ws;
    if (!stale || closed || isWindowDiscarded()) return;
    const drop: WatchDrop = { reason: "deadline", lastFrameAt: connectionProbe.lastFrameAt };
    ws = null;
    clearLiveness();
    scheduleReconnect(drop);
    try {
      stale.close();
    } catch {
      // A stale socket can already be CLOSING/CLOSED; the redial is scheduled.
    }
  };

  const readDeadlineMs = () => fast && options.remote === true
    ? WS_FAST_READ_DEADLINE_MS : WS_READ_DEADLINE_MS;

  // Re-arm the read deadline, at this window's current length. Any
  // inbound frame counts outside a wake probe; only a pong settles an active
  // probe, without correlating it to the newly sent ping.
  const armDeadline = () => {
    if (deadlineTimer !== null) clearTimeout(deadlineTimer);
    probePending = false;
    const length = readDeadlineMs();
    deadlineDueAt = Date.now() + length;
    deadlineTimer = setTimeout(forceReconnect, length);
  };

  // The ping rides a raw `ws.send` (it is not part of the scope-control
  // `WsClientFrame` union) but uses the same OPEN-only guard as `send`.
  const sendPing = () => {
    if (!ws || ws.readyState !== WebSocket.OPEN || isWindowDiscarded()) return;
    // Reported first: a socket that answers in place delivers the pong
    // inside `send`.
    connectionProbe.pingSent();
    try {
      ws.send(JSON.stringify({ type: "ping" } satisfies WsPingFrame));
    } catch {
      // Socket flipped to CLOSING between the check and here; the
      // reconnect path re-establishes the heartbeat.
    }
  };

  const startHeartbeat = () => {
    if (pingTimer !== null) clearInterval(pingTimer);
    pingTimer = setInterval(sendPing, fast ? WS_FAST_PING_MS : WS_PING_MS);
  };

  // With a waiting ping, a cadence change may shorten the current deadline,
  // never extend it. With no ping waiting, a cadence change re-arms the deadline
  // at the new length. This compares timer due times, not wall-clock silence,
  // which can include a page sleep. A wake probe keeps its own deadline until
  // a pong settles it.
  const syncCadence = (hadPendingPing = connectionProbe.hasPendingPing) => {
    if (pingTimer === null) return;
    const next = inFront && connectionProbe.everAnswered;
    if (next === fast) return;
    fast = next;
    startHeartbeat();
    if (
      !probePending &&
      (!hadPendingPing || deadlineDueAt === null || Date.now() + readDeadlineMs() < deadlineDueAt)
    ) {
      armDeadline();
    }
  };

  const onFrontChange = () => {
    if (closed || isWindowDiscarded()) return;
    const was = inFront;
    const hadPendingPing = connectionProbe.hasPendingPing;
    inFront = pageInFront();
    // The user is back at the window: read the connection now, not at the next
    // heartbeat.
    if (inFront && !was) sendPing();
    syncCadence(hadPendingPing);
  };

  const connect = () => {
    if (clientDetached() || isWindowDiscarded()) return;
    if (closed) return;
    if (backoffTimer !== null) {
      clearTimeout(backoffTimer);
      backoffTimer = null;
    }
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    // withTokenQuery applies the server prefix and the ?t= token to
    // the path; the caller stitches on proto+host to produce the
    // absolute WS URL. `w=<windowId>` tags the socket with this
    // window's session id so the server's WindowPresence (and thus
    // GET /api/windows + `cs window list`) knows the window is
    // connected. The caller supplies the id (client.ts owns the
    // sessionWindowId logic; importing it here would cycle).
    // `h=<holder>` names whose page the socket is, so the window's
    // record lists it among its holders. Both ride every dial: the
    // server counts a socket, not a page, and a redial is a new one.
    let path = withTokenQuery("/ws");
    const clientName = new URLSearchParams(window.location.search).get("client_name");
    for (const [key, value] of [["w", windowId], ["h", holder], ["client_name", clientName], ["managed", options.managedLibrary?.()]] as const) {
      if (!value) continue;
      const sep = path.includes("?") ? "&" : "?";
      path = `${path}${sep}${key}=${encodeURIComponent(value)}`;
    }
    const url = `${proto}//${window.location.host}${path}`;
    const socket = createSocket(url);
    ws = socket;
    // The dial's own deadline: a socket stuck in CONNECTING would otherwise
    // sit untimed until the browser gives up on it. onopen's armDeadline
    // below supersedes it with the read-deadline; onclose's clearLiveness
    // clears it; expiry retires the socket into the normal backoff reconnect.
    if (deadlineTimer !== null) clearTimeout(deadlineTimer);
    deadlineDueAt = Date.now() + WS_CONNECT_DEADLINE_MS;
    deadlineTimer = setTimeout(forceReconnect, WS_CONNECT_DEADLINE_MS);
    onStatus("connecting", attempt);
    socket.onopen = () => {
      if (closed || ws !== socket) return;
      backoff = WS_RECONNECT_BACKOFF_MIN_MS;
      attempt = 0;
      onStatus("open", attempt);
      // Later focused sockets ping fast from open once this probe has seen a pong.
      fast = inFront && connectionProbe.everAnswered;
      armDeadline();
      startHeartbeat();
      // One ping now, ahead of the frames the owner sends from `onOpen`, so
      // the socket has its first reading a round trip after it opens and not
      // a heartbeat later.
      sendPing();
      // The server's scope registry is per-socket, so a fresh socket
      // starts with no subscriptions. The owner re-establishes its
      // active scopes here (the File Browser instances wire that in);
      // the transport does not buffer pre-open frames.
      onOpen();
    };
    socket.onmessage = (m) => {
      if (closed || ws !== socket) return;
      connectionProbe.frameReceived();
      // Outside a probe, any frame refreshes the ordinary read deadline.
      // During a probe, queued pre-wake events are still delivered but only
      // a pong settles the short deadline. The wire cannot tell whether that
      // pong answered this probe or an earlier heartbeat.
      if (!probePending) armDeadline();
      let frame: unknown;
      try {
        frame = JSON.parse(m.data);
      } catch {
        // Drop malformed frames; the server controls the wire format.
        return;
      }
      // The heartbeat pong is liveness-only (already counted above); it is not
      // an app event, so do not forward it to the sink.
      if (isPongFrame(frame)) {
        connectionProbe.pongReceived();
        if (probePending) armDeadline();
        // A pong may change cadence after focus or answer history changes.
        syncCadence();
        return;
      }
      onEvent(frame);
    };
    socket.onclose = () => {
      if (ws !== socket) return;
      const drop: WatchDrop = { reason: "closed", lastFrameAt: connectionProbe.lastFrameAt };
      ws = null;
      clearLiveness();
      scheduleReconnect(drop);
    };
  };

  const probe = () => {
    if (closed || isWindowDiscarded()) return;
    if (backoffTimer !== null || ws === null) {
      connect();
      return;
    }
    if (ws.readyState === WebSocket.CONNECTING) return;
    if (ws.readyState !== WebSocket.OPEN) {
      // A close is underway; let its onclose retire the old subscription
      // before dialing, but skip its backoff after this explicit nudge.
      nudgeOnClose = true;
      return;
    }
    if (probePending) return;
    const now = Date.now();
    if (now - lastProbeAt < WS_PROBE_COALESCE_MS) return;
    lastProbeAt = now;
    probePending = true;
    if (deadlineTimer !== null) clearTimeout(deadlineTimer);
    const length = probeDeadlineMs(connectionProbe.rttMs);
    deadlineDueAt = Date.now() + length;
    deadlineTimer = setTimeout(forceReconnect, length);
    // A socket that changes state during the send keeps the same deadline.
    sendPing();
  };

  const onPageshow = (event: Event) => {
    if ((event as PageTransitionEvent).persisted) {
      connectionProbe.forgetTimings();
      probe();
    }
  };
  const onOnline = () => {
    connectionProbe.forgetTimings();
    probe();
  };

  const close = () => {
    closed = true;
    clearLiveness();
    if (backoffTimer !== null) {
      clearTimeout(backoffTimer);
      backoffTimer = null;
    }
    nudgeOnClose = false;
    disposeWakeGap?.();
    disposeWakeGap = null;
    window.removeEventListener("focus", onFrontChange);
    window.removeEventListener("blur", onFrontChange);
    document.removeEventListener("visibilitychange", onFrontChange);
    window.removeEventListener("pageshow", onPageshow);
    window.removeEventListener("online", onOnline);
    const w = ws;
    ws = null;
    if (w) {
      // Defuse the handlers BEFORE close() so a queued `onclose`
      // event doesn't fire after the next `connect()` already set
      // the status to "connecting".
      w.onopen = null;
      w.onclose = null;
      w.onerror = null;
      w.onmessage = null;
      try {
        w.close();
      } catch {
        // close() can throw if the socket is already in CLOSED
        // state; that's exactly what we wanted, swallow it.
      }
    }
  };

  const send = (frame: WsClientFrame) => {
    // Best-effort: only push on an OPEN socket. A sub/unsub queued
    // while connecting/reconnecting is dropped on purpose; the owner
    // re-subscribes from `onOpen` after the reconnect, so buffering
    // here would risk replaying stale subscription intent.
    if (ws && ws.readyState === WebSocket.OPEN) {
      try {
        ws.send(JSON.stringify(frame));
      } catch {
        // A send can throw if the socket flipped to CLOSING between
        // the readyState check and here; the reconnect path will
        // re-establish subscriptions.
      }
    }
  };

  connect();
  // One wake-gap detector for the watcher lifetime. An answering socket keeps
  // the same subscription; a silent one closes into redial. A ping in flight
  // across the sleep cannot be timed: its pong would count the sleep as
  // round-trip time.
  disposeWakeGap = installWakeGapDetector(() => {
    connectionProbe.forgetTimings();
    probe();
  });
  window.addEventListener("focus", onFrontChange);
  window.addEventListener("blur", onFrontChange);
  document.addEventListener("visibilitychange", onFrontChange);
  window.addEventListener("pageshow", onPageshow);
  window.addEventListener("online", onOnline);

  // Callable disposer with typed scope-control methods.
  const handle = (() => close()) as WatchSocket;
  handle.send = send;
  handle.probe = probe;
  handle.close = close;
  return handle;
}

/// Shared self-contained root watch socket for `/api/library/local-color/watch`
/// and `/api/library/local-theme/watch`. Both push the current value on connect
/// and on each change. Generic wake expedites sockets already in reconnect
/// backoff; mobile transport replacement (`replaced && affectsCurrentPage`)
/// redials an open synced watch once without cancelling a connecting dial.
function openRootPushWatch(
  rootPath: string,
  onMessage: (raw: string) => void,
): () => void {
  let closed = false;
  let ws: WebSocket | null = null;
  let sawMessageOnSocket = false;
  let backoff = WS_RECONNECT_BACKOFF_MIN_MS;
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;

  const clearReconnectTimer = () => {
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
  };

  const closeSocket = () => {
    const w = ws;
    ws = null;
    sawMessageOnSocket = false;
    if (!w) return;
    w.onopen = null;
    w.onclose = null;
    w.onerror = null;
    w.onmessage = null;
    try {
      w.close();
    } catch {
      // close() can throw if the socket is already CLOSED, the desired end
      // state, so swallow it.
    }
  };

  const connect = () => {
    if (clientDetached() || closed || isWindowDiscarded()) return;
    clearReconnectTimer();
    closeSocket();
    const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
    // ROOT path (NOT `withTokenQuery`/prefixed): these routes live only on the
    // root launcher router, so a window served under a tenant prefix must reach
    // them at root or it 404s. Bearer rides as `?t=` (WS can't header).
    const path = rootTokenQuery(rootPath);
    const socket = createSocket(`${proto}//${window.location.host}${path}`);
    ws = socket;
    sawMessageOnSocket = false;
    socket.onopen = () => {
      backoff = WS_RECONNECT_BACKOFF_MIN_MS;
    };
    socket.onmessage = (m) => {
      if (ws === socket) sawMessageOnSocket = true;
      onMessage(String(m.data));
    };
    socket.onclose = () => {
      if (closed || ws !== socket || isWindowDiscarded()) return;
      ws = null;
      sawMessageOnSocket = false;
      const delay = backoff;
      backoff = Math.min(backoff * 2, WS_RECONNECT_BACKOFF_MAX_MS);
      reconnectTimer = setTimeout(() => {
        reconnectTimer = null;
        connect();
      }, delay);
    };
  };

  const disposeWake = installResumeWakeListeners(() => {
    if (closed || clientDetached() || isWindowDiscarded()) return;
    // Generic wake only expedites a socket already waiting in reconnect
    // backoff; never close an OPEN, CONNECTING, or pre-first-message watch.
    if (reconnectTimer === null || ws !== null) return;
    backoff = WS_RECONNECT_BACKOFF_MIN_MS;
    connect();
  });

  const disposeTransportReplaced = onMobileTransportReplaced(() => {
    if (closed || clientDetached() || isWindowDiscarded()) return;
    if (reconnectTimer !== null && ws === null) {
      backoff = WS_RECONNECT_BACKOFF_MIN_MS;
      connect();
      return;
    }
    if (ws?.readyState !== WebSocket.OPEN || !sawMessageOnSocket) return;
    backoff = WS_RECONNECT_BACKOFF_MIN_MS;
    connect();
  });

  const close = () => {
    closed = true;
    disposeWake();
    disposeTransportReplaced();
    clearReconnectTimer();
    closeSocket();
  };

  connect();
  return close;
}

/// Wire frame for the per-library focus-colour watch
/// (`GET /api/library/local-color/watch`): `{ color }`, a hex string or null,
/// mirroring the GET/PUT `LocalColor` shape. Pushed on connect + on each change.
interface LocalColorFrame {
  color: string | null;
}

/// Open the per-library focus-colour watch. A dedicated, self-contained
/// WebSocket to `/api/library/local-color/watch` (bearer via `?t=`) that calls
/// `onColor` with each pushed colour (hex or null) -- push-on-connect + on change.
/// Auto-reconnects with the same capped backoff as `openWatch` (500 ms -> 8 s).
export function openLocalColorWatch(
  onColor: (color: string | null) => void,
): () => void {
  return openRootPushWatch("/api/library/local-color/watch", (raw) => {
    try {
      const frame = JSON.parse(raw) as LocalColorFrame;
      onColor(frame?.color ?? null);
    } catch {
      // Drop malformed frames; the server controls the wire format.
    }
  });
}

/// Wire frame for the launcher-theme watch (`GET /api/library/local-theme/watch`):
/// `{ theme }`, `"dark"` / `"light"` / null (follow OS), mirroring the GET/PUT
/// `LocalTheme` shape. Pushed on connect + on each change.
interface LocalThemeFrame {
  theme: string | null;
}

/// Open the launcher-theme watch. A dedicated WebSocket to
/// `/api/library/local-theme/watch` (bearer via `?t=`) that calls `onTheme` with
/// each pushed theme (`"dark"` / `"light"` / null): push-on-connect + on change.
/// Only a local standalone terminal window subscribes.
export function openLocalThemeWatch(
  onTheme: (theme: string | null) => void,
): () => void {
  return openRootPushWatch("/api/library/local-theme/watch", (raw) => {
    try {
      const frame = JSON.parse(raw) as LocalThemeFrame;
      onTheme(frame?.theme ?? null);
    } catch {
      // Drop malformed frames; the server controls the wire format.
    }
  });
}
