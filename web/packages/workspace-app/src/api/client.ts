// API client. The typed surface lives here; wire mechanics
// (token plumbing, fetch shape, WebSocket reconnect) live in
// `./transport.ts`. Both `chan serve` and the Tauri desktop shell
// reach the same in-process server over loopback HTTP+WS, so there
// is one transport implementation rather than platform-specific clients.

import type { MetricsView } from "./metrics";
import type { TmuxRequest } from "../state/tmux";
import { holderTagOf } from "@chan/web-shared/window-holder";
import type {
  BuildInfo,
  ConfigPatchRequest,
  ContentSearchResponse,
  DraftInspectResponse,
  DraftList,
  DraftPromoteResponse,
  ExcludedDirsView,
  ExtensionInfo,
  FileResponse,
  FileWriteResponse,
  FsGraphResponse,
  PreflightSnapshot,
  PreflightDecisionRequest,
  GlobalConfig,
  GraphEdge,
  GraphView,
  GraphViewEdge,
  GraphViewNode,
  HeadingRow,
  HealthResponse,
  InspectorPayload,
  IndexStatus,
  IndexerStatus,
  IndexingStateResponse,
  LanguageGraphResponse,
  LinkTarget,
  MetadataExportDownload,
  MetadataImportReport,
  MoveResponse,
  TransferOp,
  TransferResponse,
  ReportFileStats,
  ReportPrefix,
  ResetMode,
  ResetResponse,
  SearchHit,
  SemanticState,
  SemanticModelRegistry,
  TerminalRestartRequest,
  TerminalShellsResponse,
  TerminalRosterEntry,
  TerminalSpawnRequest,
  TerminalSpawnResponse,
  TreeEntry,
  WorkspaceInfo,
  WorkspaceLinkEdge,
  WorkspaceReadiness,
  BubbleOverlayMode,
  FsContext,
} from "./types";
import {
  ApiError,
  NO_DOCUMENT_MESSAGE,
  apiErrorCode,
  apiErrorFromText,
  readApiError,
} from "./errors";
import { updateGlobalConfigSerial } from "./preferenceWrite";
import { clientHolder, onClientDetached } from "./clientSession";
import {
  apiPath,
  authToken as transportAuthToken,
  chanFetch,
  createXhr,
  openWatch,
  request,
  requestMutation,
  requestRoot,
  withGatewayCsrfRetry,
  withTokenQuery as transportWithTokenQuery,
} from "./transport";
import type { WatchSocket } from "./transport";
import type { ConnectionProbe } from "./connectionProbe";
import type { WatchScopeDir } from "./types";

import {
  clientPathOf,
  fileIdentityOf,
  isDraftClientPath,
  type FileIdentity,
} from "./fileIdentity";

export { ApiError } from "./errors";

/// Auth token for the current session (or null on a `--no-token`
/// server). Exported for the few call sites that build URLs outside
/// the api wrapper (e.g. `<img src>` in the editor's image extension,
/// the multipart upload helper).
export function authToken(): string | null {
  return transportAuthToken();
}

/// Append the auth token as a `?t=...` query. Use only for paths
/// that cannot carry an `Authorization` header (WebSocket upgrade,
/// `<img>` rendered by the browser).
///
/// The query IS the credential: chan-server reads `t=` before the
/// Authorization header, so the whole bearer travels in the URL and
/// anything that keeps that URL keeps the session. A URL from here may
/// therefore be given only to a sink inside this window: an element the
/// browser loads (`<img>`, `<video>`, `<audio>`, `<embed>`), a socket it
/// opens, a fetch it makes, or the desktop host over IPC.
///
/// It may not reach a sink that leaves the app. The clipboard, a drag
/// payload the OS can read, and any exported or rendered document are not
/// among the permitted sinks: strip the query before the URL is written
/// there (`editor/copy_html.ts` does this in `toAbsoluteUrl`).
export function withTokenQuery(path: string): string {
  return transportWithTokenQuery(path);
}

/// The URL that loads a workspace file's bytes into an element the browser
/// fetches by itself (an image, a media element, an embedded viewer): the
/// files route for `path`, each segment percent-encoded, with the token
/// query, since such a fetch cannot carry an Authorization header.
export function fileUrl(path: string): string {
  return withTokenQuery(fsRoute(path));
}

/// The files route for `path` with its query. A draft's client path gives
/// its server path to the route and its root and lifetime id to the query;
/// a workspace path adds nothing. Throws for a marked string that is not a
/// whole draft path, so one is never sent.
function fsRoute(path: string, params: URLSearchParams = new URLSearchParams()): string {
  const identity = fileIdentityOf(path);
  if (identity.root === "draft") {
    params.set("root", "draft");
    params.set("draft_id", identity.draft_id ?? "");
  }
  const query = params.toString();
  return `/api/fs/${encPath(identity.path)}${query ? `?${query}` : ""}`;
}

const BROWSER_SESSION_WINDOW_KEY = "chan.session.window";
let sessionStorageWarningShown = false;

function randomBrowserSessionId(): string {
  const bytes = new Uint8Array(4);
  if (typeof crypto !== "undefined" && crypto.getRandomValues) {
    crypto.getRandomValues(bytes);
  } else {
    for (let i = 0; i < bytes.length; i++) {
      bytes[i] = Math.floor(Math.random() * 256);
    }
  }
  return [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function browserSessionWindowId(): string | null {
  if (typeof window === "undefined") return null;
  try {
    const existing = window.sessionStorage.getItem(BROWSER_SESSION_WINDOW_KEY);
    if (existing?.trim()) return existing.trim();
    const generated = randomBrowserSessionId();
    window.sessionStorage.setItem(BROWSER_SESSION_WINDOW_KEY, generated);
    return generated;
  } catch {
    if (!sessionStorageWarningShown) {
      sessionStorageWarningShown = true;
      console.warn("[chan] sessionStorage unavailable; falling back to shared session key");
    }
    return null;
  }
}

/// Session blob key for this browser/webview window. chan-desktop
/// appends `?w=<window-label>` to each workspace window URL; plain browser
/// tabs get a per-tab sessionStorage key so they do not overwrite
/// each other. If storage is unavailable, windows share the `default` key.
export function sessionWindowId(): string {
  if (typeof window === "undefined") return "default";
  const raw = new URL(window.location.href).searchParams.get("w");
  const trimmed = raw?.trim();
  if (trimmed) return trimmed;
  return browserSessionWindowId() ?? "default";
}

/// Per-SPA-instance client nonce, carried as `&client=` on every
/// session-blob request. The server echoes it in the `session_changed`
/// broadcast so co-viewers of the same `?w=` can tell whose write a
/// notification describes; this window drops frames carrying its own
/// nonce. Module-level on purpose: one nonce per SPA instance, minted
/// fresh on each load (a reloaded window refetches the blob anyway).
const clientNonceValue: string =
  typeof crypto !== "undefined" && typeof crypto.randomUUID === "function"
    ? crypto.randomUUID()
    : [randomBrowserSessionId(), randomBrowserSessionId(), randomBrowserSessionId(), randomBrowserSessionId()].join("-");

export function clientNonce(): string {
  return clientNonceValue;
}

/// Whether this window's file operations go to the STANDALONE filesystem
/// surface -- the shared terminal tenant's, over the server machine's disk --
/// rather than to a workspace. True in a standalone terminal window whose
/// tenant mounted that surface, which the served shell declares as
/// `<meta name="chan-files">`. A control terminal is excluded: it is the
/// singleton window running a devserver's connect script, one PTY and no file
/// surface, which is the same answer `capsForMode` gives. Read straight off
/// the URL and the document, like `?w=` and `?lib=`, so the api layer stays
/// independent of the state modules.
export function usesStandaloneFiles(): boolean {
  if (typeof window === "undefined") return false;
  if (new URL(window.location.href).searchParams.get("kind") !== "terminal") return false;
  try {
    return document.querySelector('meta[name="chan-files"]') !== null;
  } catch {
    return false;
  }
}

function isWorkspaceWindow(): boolean {
  if (typeof window === "undefined") return false;
  const kind = new URL(window.location.href).searchParams.get("kind");
  return kind === null || kind === "";
}

/// Digest the exact UTF-8 text a file writer loaded for the standalone write precondition.
export async function sha256Text(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return Array.from(new Uint8Array(digest), (byte) => byte.toString(16).padStart(2, "0")).join("");
}
/// Query suffix for a workspace or standalone Files mutation. `w` names
/// the writing window so the server can tell every window whose request
/// made a change. `app=files` selects the standalone contract when asked.
/// A window with a kind and no file surface carries neither marker.
export function filesMutationSuffix(
  existingQuery: boolean,
  opts: { app?: boolean } = {},
): string {
  const standalone = usesStandaloneFiles();
  if (!standalone && !isWorkspaceWindow()) return "";
  const params = new URLSearchParams();
  if (opts.app && standalone) params.set("app", "files");
  params.set("w", sessionWindowId());
  return `${existingQuery ? "&" : "?"}${params.toString()}`;
}

export function sessionPath(): string {
  let base = `/api/session?w=${encodeURIComponent(sessionWindowId())}&client=${encodeURIComponent(clientNonceValue)}`;
  const managed = managedWindowLibraryId();
  if (managed !== null) base += `&managed=${encodeURIComponent(managed)}`;
  // A window holding browser/editor tabs keeps its layout in its own blob
  // namespace, so the same window booted against a host that serves no
  // filesystem can never restore tabs whose routes are not there.
  return usesStandaloneFiles() ? `${base}&app=files` : base;
}

/// Explicit library ownership from a managed page's URL. A browser's generated
/// session id and the default local library do not establish a registry row.
/// Control pages include those identities but boot before their optional row;
/// the separate terminal application is also a control page and has no row.
function managedWindowLibraryId(): string | null {
  if (typeof window === "undefined") return null;
  const params = new URL(window.location.href).searchParams;
  if (params.get("kind") === "control") return null;
  const library = params.get("lib")?.trim();
  return library && params.get("w")?.trim() ? library : null;
}

/// The chan-library this window belongs to. The library backend appends
/// `?lib=<library_id>` to each window URL next to `?w=`/`?kind=` (the local
/// disk library stamps `local`, a devserver stamps `lib-<hex>`); when absent
/// (plain browser tab, no library plumbing) we default to `local` to match the
/// backend default for the local library. Guarded for non-browser (test)
/// contexts where `window` is undefined.
export function windowLibraryId(): string {
  if (typeof window === "undefined") return "local";
  const raw = new URL(window.location.href).searchParams.get("lib");
  const trimmed = raw?.trim();
  return trimmed ? trimmed : "local";
}

/// Cross-window tab-DnD compatibility key. Two chan-desktop windows may
/// exchange tabs only when these match. Keyed on the owning CHAN-LIBRARY, the
/// window KIND, and the WORKSPACE IDENTITY the SPA actually loaded, NOT the
/// `?w=` window label, which is an opaque per-window id (`w-<hex>`, set by the
/// desktop window watcher) that differs between two windows of the SAME
/// workspace. A standalone window scopes as `lib:{id}|terminal` (every
/// standalone window in one library shares its `/terminal` tenant -- and its
/// filesystem surface, where there is one -- so moves between them stay
/// allowed within the same library); a workspace
/// window scopes as `lib:{id}|workspace:{key}` keyed on its stable identity, so
/// two windows of one workspace share a scope while different workspaces, and
/// terminal-to-workspace, get distinct scopes. The `library_id` prefix makes both
/// rules library-aware by string equality: a terminal accepts a drop only from
/// the same library, and a workspace tab only within the same workspace AND the
/// same library (so a workspace-key collision across libraries stays rejected).
/// The caller supplies the identity (`workspace.info`'s `metadata_key`/`root`)
/// and the library id because this module is below the workspace store.
export function windowDragScope(scope: {
  libraryId: string;
  standalone: boolean;
  workspaceKey: string | null;
}): string {
  if (scope.standalone) return `lib:${scope.libraryId}|terminal`;
  return `lib:${scope.libraryId}|workspace:${scope.workspaceKey ?? "unknown"}`;
}

/// MIME-safe encoding of a drag scope for use as a DataTransfer TYPE string.
/// The scope rides a MIME TYPE (not a value) because only `types`, not values,
/// are readable during `dragover`. But `windowDragScope` is human-readable and
/// carries `:` and `|`, which are not MIME-type token characters; WKWebView
/// normalizes/mangles such a type, so the string the source stamps does NOT come
/// back byte-identically through `dataTransfer.types` at dragover -- the equality
/// check then fails for EVERY drop, intra-window pane moves included. Hex-encoding
/// the UTF-8 bytes yields only `[0-9a-f]`, which survives normalization unchanged,
/// so the source's stamped type equals the target's recomputed one for the same
/// scope. The scope is only ever compared for EQUALITY, never parsed back, so a
/// one-way bijective encoding is sufficient and collision-free.
export function dragScopeMimeToken(scope: string): string {
  let out = "";
  for (const byte of new TextEncoder().encode(scope)) {
    out += byte.toString(16).padStart(2, "0");
  }
  return out;
}

/// What a draft call sends to name its draft: the tagged identity for a
/// draft's client path, the bare path on the path-only wire a standalone
/// window speaks.
function draftSource(path: string): { source: FileIdentity } | { path: string } {
  return isDraftClientPath(path) ? { source: fileIdentityOf(path) } : { path };
}

/// The path a draft answer names: the client path of its tagged primary,
/// or the path as sent on the path-only wire.
function draftAnswerPath(answer: { path: string; primary?: FileIdentity }): string {
  return answer.primary ? clientPathOf(answer.primary) : answer.path;
}

const DRAFT_BUSY_RETRIES = 3;

/// Run a draft lifecycle call, sending it again while the server answers
/// that a writer still holds the draft. The draft is alive and the call is
/// unchanged, so the retry is the same request after the server's delay. A
/// stale lifetime, or any other refusal, is final.
async function whileDraftBusy<T>(call: () => Promise<T>): Promise<T> {
  for (let attempt = 0; ; attempt += 1) {
    try {
      return await call();
    } catch (error) {
      if (attempt >= DRAFT_BUSY_RETRIES || apiErrorCode(error) !== "draft_busy") throw error;
      const seconds = error instanceof ApiError ? (error.retryAfterSeconds ?? 1) : 1;
      await new Promise((resolve) => setTimeout(resolve, seconds * 1000));
    }
  }
}

type DraftCreateAnswer = { path: string; name: string; primary?: FileIdentity };

function req<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  timeoutMs?: number,
): Promise<T> {
  return request<T>(method, path, body, signal, timeoutMs);
}

/// A mutation the server stores and announces as a watch frame: past the
/// answer deadline it rejects with `UncertainOutcomeError`, which its caller
/// reports as possibly made. A POST that only reads goes through `req`.
function mutate<T>(method: string, path: string, body?: unknown): Promise<T> {
  return requestMutation<T>(method, path, body);
}

type IndexStatusWire = IndexerStatus & {
  readiness: WorkspaceReadiness;
};

/// Progress fields do not determine recovery: the readiness tag alone does.
export function workspaceIsRecovering(
  readiness: WorkspaceReadiness,
): readiness is Extract<WorkspaceReadiness, { state: "recovering" }> {
  return readiness.state === "recovering";
}

function readIndexStatus(response: IndexStatusWire): IndexStatus {
  if (workspaceIsRecovering(response.readiness)) {
    return {
      state: "recovering",
      readiness: response.readiness,
    };
  }
  const { readiness: _readiness, ...status } = response;
  return status;
}

function readContentSearch(
  response: ContentSearchResponse,
): ContentSearchResponse {
  if (!workspaceIsRecovering(response.readiness)) return response;
  return {
    ...response,
    ready: false,
    hits: [],
  };
}

function directAuthHeaders(): Record<string, string> {
  const headers: Record<string, string> = {};
  const tk = transportAuthToken();
  if (tk) headers.authorization = `Bearer ${tk}`;
  return headers;
}

async function responseTextError(res: Response): Promise<never> {
  throw await readApiError(res);
}

function xhrTextError(status: number, statusText: string, text: string): never {
  throw apiErrorFromText(status, statusText, text, { allowBlankMessage: false });
}

export type TransferRoot = "workspace" | "filesystem";

interface UploadProgressOptions {
  signal?: AbortSignal;
  onProgress?: (progress: {
    loaded: number;
    total: number | null;
    lengthComputable: boolean;
  }) => void;
  /// Opt this request into server admission reporting. Supplying it sends the
  /// window and transfer headers, which is what makes the server emit queue
  /// frames for this transfer and lets an abort withdraw it on the server
  /// (`cancelTrackedTransfer`). Omitting it changes nothing about admission:
  /// the request is still admitted and still obeys the same bound, it simply
  /// reports no position and its abort only closes the connection. Untracked
  /// is a normal case, not a degraded one.
  transferId?: string;
  root?: TransferRoot;
  /// The export job this upload commits for, sent as `x-chan-export-job`.
  /// The server refuses the write once the job has ended, or when the path
  /// is not the job's output.
  exportJob?: string;
}

export function transferSuffix(root: TransferRoot | undefined, includeFilesApp: boolean): string {
  const standalone = filesMutationSuffix(false, { app: includeFilesApp });
  if (root !== "filesystem") return standalone;
  return standalone ? `${standalone}&root=filesystem` : "?root=filesystem";
}

interface XhrResponse {
  status: number;
  statusText: string;
  responseText: string;
}

/// The server's answer to a tracked upload's cancel. `cancel_requested`: the
/// request was live and is withdrawn, or is ending. `not_found`: no live
/// request holds the pair, which is what the abort's own close leaves when it
/// ended the request first, or what a cancel finds after the request
/// finished, so its file may have landed. `not_cancellable`: the request's
/// writer had already published, so the file landed. `unknown`: no answer the
/// page could read (a refusal, a network failure).
export type TransferCancelOutcome =
  | "cancel_requested"
  | "not_found"
  | "not_cancellable"
  | "unknown";

/// The rejection of an aborted upload. A tracked one carries the server's
/// answer to its cancel, which arrives after the rejection; an untracked one,
/// or one aborted before it was sent, carries none.
export class UploadAbortError extends Error {
  constructor(readonly cancelOutcome: Promise<TransferCancelOutcome> | null) {
    super("upload cancelled");
    this.name = "AbortError";
  }
}

/// Ask the server to withdraw the tracked upload under this window and
/// `transferId`: a queued request leaves the queue at once, so the next one
/// moves up, and an active one ends through its writer's discard. The pair is
/// the one the upload's own headers carry.
async function cancelTrackedTransfer(transferId: string): Promise<TransferCancelOutcome> {
  try {
    const res = await chanFetch(apiPath("/api/transfers/cancel"), {
      method: "POST",
      // The page's own teardown cancels its transfers, and the cancel must
      // reach the server after the page has gone.
      keepalive: true,
      headers: {
        ...directAuthHeaders(),
        "x-chan-window-id": sessionWindowId(),
        "x-chan-transfer-id": transferId,
      },
    });
    // A refusal's body names none of the three answers, and a body that is
    // not JSON throws: both read as unknown.
    const body = (await res.json()) as { status?: unknown };
    switch (body.status) {
      case "cancel_requested":
      case "not_found":
      case "not_cancellable":
        return body.status;
      default:
        return "unknown";
    }
  } catch {
    return "unknown";
  }
}

function uploadXhrAttempt(
  form: FormData,
  opts: UploadProgressOptions,
  csrfHeaders: [string, string][],
): Promise<XhrResponse> {
  return new Promise((resolve, reject) => {
    const xhr = createXhr();
    xhr.open(
      "POST",
      apiPath(`/api/fs/upload${transferSuffix(opts.root, true)}`),
    );
    xhr.setRequestHeader("x-chan-holder", clientHolder());
    for (const [name, value] of Object.entries(directAuthHeaders())) {
      xhr.setRequestHeader(name, value);
    }
    for (const [name, value] of csrfHeaders) {
      xhr.setRequestHeader(name, value);
    }
    // Both headers or neither: the server tracks a transfer only when it can
    // name the window to route frames to AND the transfer to echo back.
    if (opts.transferId) {
      xhr.setRequestHeader("x-chan-window-id", sessionWindowId());
      xhr.setRequestHeader("x-chan-transfer-id", opts.transferId);
    }
    if (opts.exportJob) {
      xhr.setRequestHeader("x-chan-export-job", opts.exportJob);
    }
    xhr.upload.onprogress = (event) => {
      opts.onProgress?.({
        loaded: event.loaded,
        total: event.lengthComputable ? event.total : null,
        lengthComputable: event.lengthComputable,
      });
    };
    xhr.onload = () => {
      resolve({
        status: xhr.status,
        statusText: xhr.statusText,
        responseText: xhr.responseText,
      });
    };
    xhr.onerror = () => reject(new ApiError(xhr.status || 0, "upload failed"));
    // The cancel's answer settles after the abort rejects, so the rejection
    // carries it as a promise.
    let settleCancel: (outcome: TransferCancelOutcome | Promise<TransferCancelOutcome>) => void = () => {};
    const cancelOutcome = opts.transferId
      ? new Promise<TransferCancelOutcome>((resolve) => {
          settleCancel = resolve;
        })
      : null;
    xhr.onabort = () => reject(new UploadAbortError(cancelOutcome));
    const abort = () => {
      // The abort goes first: on local HTTP/1.1 the cancel shares the
      // browser's few connections to the host with the uploads, and the one
      // this request held is the one it can take. The page does not wait for
      // the answer to show the cancel.
      xhr.abort();
      if (opts.transferId) settleCancel(cancelTrackedTransfer(opts.transferId));
    };
    opts.signal?.addEventListener("abort", abort, { once: true });
    const stopWatchingDetach = onClientDetached(abort);
    xhr.onloadend = () => {
      opts.signal?.removeEventListener("abort", abort);
      stopWatchingDetach();
    };
    if (opts.signal?.aborted) {
      // Never sent, so the server holds nothing to cancel. An XHR aborted
      // before send() fires no abort event, so the rejection is made here.
      xhr.abort();
      stopWatchingDetach();
      settleCancel("not_found");
      reject(new UploadAbortError(cancelOutcome));
      return;
    }
    xhr.send(form);
  });
}

async function uploadMultipart(
  form: FormData,
  opts: UploadProgressOptions,
): Promise<{ path: string; size: number }> {
  const response = await withGatewayCsrfRetry("POST", (csrfHeaders) =>
    uploadXhrAttempt(form, opts, csrfHeaders),
  );
  // A refusal fails with its sender's own sentence and code, a 503 included:
  // the transfer bound, a stopping or restoring devserver and a proxy in
  // front of either each answer one, and each says something different.
  if (response.status < 200 || response.status >= 300) {
    xhrTextError(response.status, response.statusText, response.responseText);
  }
  return JSON.parse(response.responseText) as { path: string; size: number };
}

function contentDispositionFilename(value: string | null): string | null {
  if (!value) return null;
  const match = /filename="([^"]+)"/i.exec(value) ?? /filename=([^;]+)/i.exec(value);
  return match?.[1]?.trim() || null;
}

function numericHeader(res: Response, name: string): number | null {
  const raw = res.headers.get(name);
  if (!raw) return null;
  const parsed = Number(raw);
  return Number.isFinite(parsed) ? parsed : null;
}

type FileStreamMeta = Omit<FileResponse, "content"> & { size?: number };

/// What a person was shown of a live session when they chose a conflict's
/// resolution: its version and the id of the session object that counts it,
/// null where the page holds none. An Overwrite also names the disk side its
/// conflict holds: its file time (`diskMtimeNs`: null where that conflict is
/// over a file that is gone, absent where the page was told none) and its
/// name (`diskSide`, absent where the page was told none). The server writes
/// over the disk only while the file is still that one, and only while its
/// conflict holds the side of that name, so an Overwrite chosen before the
/// conflict took in another side, at the same time included, writes nothing.
export type ChosenOver = {
  version: number | null;
  epoch: string | null;
  diskMtimeNs?: string | null;
  diskSide?: string;
};

/// The disk side a live session's conflict holds, as an answer that told the
/// page of the conflict named it: the file's time (`mtimeNs`, null for a file
/// that is gone) and the side's name (`side`), which moves with the side's
/// bytes or its time and so tells apart two sides at one time. A server of
/// the previous release names no side.
export type ConflictDisk = { mtimeNs: string | null; side?: string };

export type FileReadStreamProgress = {
  loadedBytes: number;
  totalBytes: number | null;
};

type FileReadStreamOptions = {
  signal?: AbortSignal;
  onMeta?: (meta: FileStreamMeta) => void;
  onChunk?: (chunk: string, progress: FileReadStreamProgress) => void;
};

export type ReportFileStreamEvent =
  | { type: "meta"; path: string }
  | { type: "report"; stats: ReportFileStats }
  | { type: "missing" }
  | { type: "done" }
  | { type: "error"; error: string };

export type BacklinksStreamEvent =
  | { type: "meta"; path: string }
  | { type: "edge"; edge: GraphEdge }
  | { type: "done" }
  | { type: "error"; error: string };

/// What a workspace-scope graph answer over the listing cap holds of the
/// tree. `folders`: every folder in scope, joined to its parent, but of the
/// files only those the graph holds otherwise (indexed, linked, or within
/// the request's depth). `depth`: the folders and files down to the
/// request's depth alone. An answer that holds the whole tree carries none.
export type GraphTreeCoverage = "folders" | "depth";

export type GraphStreamEvent =
  | {
      type: "meta";
      scope: "workspace" | "directory" | "file";
      path: string;
      depth: number;
      gated?: true;
      /// Never on the opening `meta`: a second one carries it, ahead of the
      /// first node, though a keep-alive's empty `nodes` can precede it.
      tree?: GraphTreeCoverage;
    }
  | { type: "nodes"; nodes: GraphViewNode[] }
  | { type: "edges"; edges: GraphViewEdge[] }
  | { type: "done" }
  | { type: "error"; error: string };

type ReportFileStreamOptions = {
  signal?: AbortSignal;
  onMeta?: (path: string) => void;
  onReport?: (stats: ReportFileStats) => void;
  onMissing?: () => void;
  onDone?: () => void;
};

type BacklinksStreamOptions = {
  signal?: AbortSignal;
  onMeta?: (path: string) => void;
  onEdge?: (edge: GraphEdge) => void;
  onDone?: () => void;
};

type GraphStreamOptions = {
  signal?: AbortSignal;
  onMeta?: (meta: Extract<GraphStreamEvent, { type: "meta" }>) => void;
  /// Every wire event, including metadata and completion; allocates no view.
  onProgress?: () => void;
  /// Immutable partial snapshots, at most once per animation frame.
  /// Omit when only the completed return value is needed.
  onView?: (view: GraphView) => void;
  onDone?: (view: GraphView) => void;
};

function recordValue(value: unknown): Record<string, unknown> {
  if (value && typeof value === "object") return value as Record<string, unknown>;
  throw new Error("invalid file stream event");
}

async function readNdjsonStream<TEvent>(
  path: string,
  opts: {
    signal?: AbortSignal;
    onEvent: (event: TEvent) => void;
  },
): Promise<void> {
  const res = await chanFetch(apiPath(path), {
    method: "GET",
    headers: directAuthHeaders(),
    signal: opts.signal,
  });
  if (!res.ok) {
    await responseTextError(res);
  }
  if (!res.body) {
    throw new Error("streaming response has no body");
  }

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffered = "";
  const processLine = (line: string): void => {
    const trimmed = line.trim();
    if (!trimmed) return;
    opts.onEvent(recordValue(JSON.parse(trimmed)) as TEvent);
  };

  for (;;) {
    const { done: streamDone, value } = await reader.read();
    if (streamDone) break;
    buffered += decoder.decode(value, { stream: true });
    for (;;) {
      const nl = buffered.indexOf("\n");
      if (nl < 0) break;
      processLine(buffered.slice(0, nl));
      buffered = buffered.slice(nl + 1);
    }
  }
  buffered += decoder.decode();
  if (buffered.trim()) processLine(buffered);
}

async function readFileStream(
  path: string,
  opts: FileReadStreamOptions = {},
): Promise<FileResponse> {
  const headers = directAuthHeaders();
  const res = await chanFetch(apiPath(fsRoute(path, new URLSearchParams({ stream: "1" }))), {
    method: "GET",
    headers,
    signal: opts.signal,
  });
  if (!res.ok) {
    await responseTextError(res);
  }
  if (!res.body) {
    throw new Error("streaming response has no body");
  }

  const reader = res.body.getReader();
  const decoder = new TextDecoder();
  let buffered = "";
  let content = "";
  // Set by the meta event alone: what a read says of the file, its writable
  // bit first, is the server's word and never a starting value.
  let meta = null as FileStreamMeta | null;
  let done = false;
  let loadedBytes = 0;
  // The UTF-8 bytes of the text that arrived, counted from the text itself
  // rather than from what each chunk says of its size.
  const utf8 = new TextEncoder();
  let receivedBytes = 0;

  const processLine = (line: string): void => {
    const trimmed = line.trim();
    if (!trimmed) return;
    const event = recordValue(JSON.parse(trimmed));
    const type = event.type;
    if (type === "meta") {
      if (typeof event.writable !== "boolean") {
        throw new Error("file stream meta has no writable bit");
      }
      const nextMeta: FileStreamMeta = {
        path: typeof event.path === "string" ? event.path : path,
        mtime: typeof event.mtime === "number" ? event.mtime : null,
        mtime_ns: typeof event.mtime_ns === "string" ? event.mtime_ns : null,
        authority_version:
          typeof event.authority_version === "number" ? event.authority_version : null,
        authority_epoch:
          typeof event.authority_epoch === "string" ? event.authority_epoch : null,
        disk_conflicted:
          typeof event.disk_conflicted === "boolean" ? event.disk_conflicted : false,
        // The disk side a session's conflict holds, as the JSON read names it.
        conflict_disk_mtime_ns:
          typeof event.conflict_disk_mtime_ns === "string" || event.conflict_disk_mtime_ns === null
            ? event.conflict_disk_mtime_ns
            : undefined,
        conflict_disk_side:
          typeof event.conflict_disk_side === "string" ? event.conflict_disk_side : undefined,
        path_class: event.path_class as FileResponse["path_class"],
        writable: event.writable,
        size: typeof event.size === "number" ? event.size : undefined,
      };
      meta = nextMeta;
      opts.onMeta?.(nextMeta);
      return;
    }
    if (type === "chunk") {
      const chunk = typeof event.content === "string" ? event.content : "";
      content += chunk;
      receivedBytes += utf8.encode(chunk).byteLength;
      loadedBytes +=
        typeof event.bytes === "number" ? event.bytes : chunk.length;
      opts.onChunk?.(chunk, {
        loadedBytes,
        totalBytes: meta?.size ?? null,
      });
      return;
    }
    if (type === "done") {
      done = true;
      return;
    }
    if (type === "error") {
      throw new ApiError(0, String(event.error ?? "file stream failed"));
    }
    throw new Error(`unknown file stream event: ${String(type)}`);
  };

  for (;;) {
    const { done: streamDone, value } = await reader.read();
    if (streamDone) break;
    buffered += decoder.decode(value, { stream: true });
    for (;;) {
      const nl = buffered.indexOf("\n");
      if (nl < 0) break;
      processLine(buffered.slice(0, nl));
      buffered = buffered.slice(nl + 1);
    }
  }
  buffered += decoder.decode();
  if (buffered.trim()) processLine(buffered);
  if (!done) throw new Error("file stream ended before done");
  if (!meta) throw new Error("file stream had no meta event");
  // The meta's size is the file's as the server opened it. Fewer bytes mean
  // another program cut the file short under the read, and the text that
  // arrived is not the file's, whatever the stream's `done` says. More are
  // taken as they arrived: a file appended to while it was read, or a
  // pseudo-file whose size reads 0, has no other text to give, and the
  // meta's time, which a save from that text names, is the file's as the
  // server opened it, so a file that moved on since meets that save as the
  // write conflict.
  if (meta.size !== undefined && receivedBytes < meta.size) {
    throw new Error(`the file changed while it was read (${receivedBytes} bytes arrived, ${meta.size} expected)`);
  }
  return {
    path: meta.path,
    content,
    mtime: meta.mtime ?? null,
    mtime_ns: meta.mtime_ns ?? null,
    authority_version: meta.authority_version ?? null,
    authority_epoch: meta.authority_epoch ?? null,
    disk_conflicted: meta.disk_conflicted ?? false,
    conflict_disk_mtime_ns: meta.conflict_disk_mtime_ns,
    conflict_disk_side: meta.conflict_disk_side,
    path_class: meta.path_class,
    writable: meta.writable,
  };
}

const calls = {
  workspace: () => req<WorkspaceInfo>("GET", "/api/workspace"),
  /// Read the global per-user config (registry of known workspaces,
  /// default-workspace path, preferences). Mounted by the Settings UI.
  config: () => req<GlobalConfig>("GET", "/api/config"),
  /// Apply one owner-specific partial preferences update.
  updateConfig: (body: ConfigPatchRequest) =>
    req<GlobalConfig>("PATCH", "/api/config", body),
  /** Upload an image attachment. Multipart POST that the editor's `![`
   *  picker, drag-and-drop, and clipboard paste all funnel through.
   *  Returns the client path of the saved file.
   *
   *  `dir` is the directory of the document being edited, as a client
   *  path: the image lands beside the document (`""` is the workspace
   *  root), or in the draft the document belongs to. With no document
   *  there is no place for it and no request is made. */
  uploadAttachment: async (file: File, dir: string | null): Promise<{ path: string }> => {
    if (dir === null) throw new Error(NO_DOCUMENT_MESSAGE);
    // Multipart upload skips the JSON-shaped request() helper because
    // FormData cannot be JSON-encoded; we hit fetch directly and
    // reuse the same auth token.
    const form = new FormData();
    form.append("file", file);
    const target = fileIdentityOf(dir);
    if (target.root === "draft") {
      // The server takes a draft by its name: an image lands at the top of
      // its draft, whichever of the draft's directories holds the document.
      form.append("root", "draft");
      form.append("dir", target.path.split("/")[0] ?? "");
      form.append("draft_id", target.draft_id ?? "");
    } else {
      form.append("dir", dir);
    }
    const headers = directAuthHeaders();
    const res = await chanFetch(apiPath(`/api/attachments${filesMutationSuffix(false)}`), {
      method: "POST",
      headers,
      body: form,
    });
    if (!res.ok) {
      await responseTextError(res);
    }
    return { path: clientPathOf((await res.json()) as FileIdentity) };
  },
  /** Import contacts from a CSV. Multipart POST mirroring
   *  uploadAttachment: server runs the parser, drops one
   *  `chan.kind: contact` markdown note per contact under
   *  `destDir`, and returns a per-row outcome breakdown. The
   *  wizard surfaces these counts to the user. */
  importContacts: async (
    file: File,
    destDir: string,
    opts: { provider?: string; overwrite?: boolean } = {},
  ): Promise<{
    wrote: string[];
    overwrote: string[];
    skipped: Array<{ path: string; reason: string }>;
    failed: Array<{ name: string; reason: string }>;
    /** Non-fatal issues the server detected while parsing the
     *  request (e.g., unknown multipart parts that were ignored).
     *  Always present; empty when nothing unexpected showed up. */
    warnings: string[];
  }> => {
    const form = new FormData();
    form.append("file", file);
    form.append("dest_dir", destDir);
    form.append("provider", opts.provider ?? "google");
    form.append("overwrite", opts.overwrite ? "true" : "false");
    const headers = directAuthHeaders();
    const res = await chanFetch(apiPath("/api/contacts/import"), {
      method: "POST",
      headers,
      body: form,
    });
    if (!res.ok) {
      await responseTextError(res);
    }
    const body = (await res.json()) as {
      wrote: string[];
      overwrote: string[];
      skipped: Array<{ path: string; reason: string }>;
      failed: Array<{ name: string; reason: string }>;
      warnings?: string[];
    };
    // An omitted optional `warnings` list reads as empty.
    return { ...body, warnings: body.warnings ?? [] };
  },
  metadataExport: async (): Promise<MetadataExportDownload> => {
    const res = await chanFetch(apiPath("/api/metadata/export"), {
      method: "POST",
      headers: directAuthHeaders(),
    });
    if (!res.ok) {
      await responseTextError(res);
    }
    return {
      blob: await res.blob(),
      filename:
        contentDispositionFilename(res.headers.get("content-disposition")) ??
        "chan-metadata.tar.zst",
      files: numericHeader(res, "x-chan-metadata-files"),
      bytes: numericHeader(res, "x-chan-metadata-bytes"),
    };
  },
  metadataImport: async (
    file: File,
    opts: { rescan?: boolean; forceScm?: boolean } = {},
  ): Promise<MetadataImportReport> => {
    const form = new FormData();
    form.append("file", file);
    form.append("rescan", opts.rescan === false ? "false" : "true");
    form.append("force_scm", opts.forceScm ? "true" : "false");
    const res = await chanFetch(apiPath("/api/metadata/import"), {
      method: "POST",
      headers: directAuthHeaders(),
      body: form,
    });
    if (!res.ok) {
      await responseTextError(res);
    }
    return (await res.json()) as MetadataImportReport;
  },
  /** List contact-kind notes for the editor `@` picker. Optional
   *  `q` is a case-insensitive substring filter against the
   *  contact's title, basename, AND any of its email addresses
   *  (so typing `alice` matches both "Alice Anderson" and a
   *  contact whose only `alice` is in `alice@example.com`); empty
   *  string returns the alphabetical head of the catalog. The
   *  returned `emails` is the contact's full address list, used
   *  by the picker to render a secondary line under the name. */
  contacts: (q = "", limit = 10) => {
    const qs = new URLSearchParams();
    if (q) qs.set("q", q);
    qs.set("limit", String(limit));
    return req<
      Array<{
        path: string;
        label: string;
        emails?: string[];
        /// `aliases:` array from the contact note's frontmatter
        /// (top-level, Obsidian convention). Empty when the contact
        /// has no alternate names. The mention `@@` trigger uses
        /// this to commit `@@<alias>` and the resolver maps any
        /// alias back to the contact file.
        aliases?: string[];
      }>
    >("GET", `/api/contacts?${qs.toString()}`);
  },
  /// Mention-corpus prefix lookup. Returns the
  /// distinct `@@<Name>` tokens observed across the indexed
  /// markdown corpus, NOT just the contact files. The bubble
  /// merges these with `api.contacts` results so a name that
  /// has many `@@<Name>` references in body text but no contact
  /// file still surfaces in the completion dropdown.
  ///
  /// Backed by the `GET /api/mentions?q=<prefix>&limit=<int>`
  /// route. Labels arrive WITH the `@@` sigil (the route composes it).
  /// Empty `q` returns the full corpus capped at `limit` (default 10).
  mentions: (q = "", limit = 10) => {
    const qs = new URLSearchParams();
    if (q) qs.set("q", q);
    qs.set("limit", String(limit));
    return req<Array<{ label: string }>>(
      "GET",
      `/api/mentions?${qs.toString()}`,
    );
  },
  list: (dir?: string | null) => {
    const qs = new URLSearchParams();
    if (dir !== undefined && dir !== null) qs.set("dir", dir);
    const suffix = qs.size > 0 ? `?${qs.toString()}` : "";
    return req<TreeEntry[]>("GET", `/api/fs${suffix}`);
  },
  read: (path: string) => req<FileResponse>("GET", fsRoute(path)),
  readStream: readFileStream,
  /// An overwrite writes the session's text over the disk, a change the
  /// document's session announces; a reload only reads the disk.
  ///
  /// `chosen` is what the person was shown when they chose: the session's
  /// version and the id of the object that counts it, each named where the
  /// page holds it, and for an overwrite the disk side by its time and its
  /// name. The server takes the side only while the session holds that
  /// version of that object, and an overwrite only while its conflict holds
  /// that disk side, and refuses it otherwise with 409 `stale_resolution`,
  /// taking nothing.
  resolveSessionConflict: (
    path: string,
    action: "reload" | "overwrite",
    chosen: ChosenOver,
  ) => {
    const body = {
      path,
      action,
      ...(chosen.version !== null ? { authority_version: chosen.version } : {}),
      ...(chosen.epoch !== null ? { authority_epoch: chosen.epoch } : {}),
      ...(action === "overwrite" && chosen.diskMtimeNs !== undefined ? { disk_mtime_ns: chosen.diskMtimeNs } : {}),
      ...(action === "overwrite" && chosen.diskSide !== undefined ? { disk_side: chosen.diskSide } : {}),
    };
    return action === "overwrite"
      ? mutate<FileResponse>("POST", "/api/session-conflicts/resolve", body)
      : req<FileResponse>("POST", "/api/session-conflicts/resolve", body);
  },
  /// Persist raw UTF-8 text progressively. A changed write under a
  /// live authority requires both its open-time mtime and authority
  /// version; stale values reject with structured retry metadata.
  /// `authorityEpoch` is the id of the session object the version was
  /// read from, where the reader got one: the server refuses a write that
  /// names another object than the one holding the path, whatever its
  /// version and mtime.
  ///
  /// `loadedText` is the text the write is based on. The standalone route
  /// takes its hash as `expected_sha256`; a workspace's files route takes
  /// the hash of that text with its line ends as LF as `base_sha256`, which
  /// decides alone where it is sent: equal to the current text's, the write
  /// is taken whatever its time; otherwise it is the write conflict, so a
  /// change to the file within one tick of its time is not replaced.
  /// `ifAbsent` asks for a create only: a file at the path refuses the
  /// write as the write conflict. A server that reads neither field judges
  /// the write by its time alone, as it did. Neither hash is sent where the
  /// page has no WebCrypto (a plain-HTTP origin).
  write: async (
    path: string,
    content: string,
    expectedMtimeNs?: string | null,
    expectedMtime?: number | null,
    authorityVersion?: number | null,
    loadedText?: string | null,
    authorityEpoch?: string | null,
    ifAbsent?: boolean,
  ): Promise<FileWriteResponse> => {
    const params = new URLSearchParams();
    if (expectedMtimeNs !== undefined && expectedMtimeNs !== null) {
      params.set("expected_mtime_ns", expectedMtimeNs);
    } else if (expectedMtime !== undefined && expectedMtime !== null) {
      params.set("expected_mtime", String(expectedMtime));
    }
    if (authorityVersion !== undefined && authorityVersion !== null) {
      params.set("authority_version", String(authorityVersion));
    }
    if (authorityEpoch !== undefined && authorityEpoch !== null) {
      params.set("authority_epoch", authorityEpoch);
    }
    const standalone = usesStandaloneFiles();
    // A draft's save names its window, as a standalone save does: the
    // server's draft event then says who wrote.
    if (standalone || isDraftClientPath(path)) params.set("w", sessionWindowId());
    if (loadedText != null && typeof crypto !== "undefined" && crypto.subtle) {
      if (standalone) params.set("expected_sha256", await sha256Text(loadedText));
      else params.set("base_sha256", await sha256Text(loadedText.replace(/\r\n?/g, "\n")));
    }
    if (ifAbsent) params.set("if_absent", "1");
    const headers = {
      ...directAuthHeaders(),
      "content-type": "text/plain; charset=utf-8",
    };
    const res = await chanFetch(apiPath(fsRoute(path, params)), {
      method: "PUT",
      headers,
      body: content,
    });
    if (!res.ok) await responseTextError(res);
    return (await res.json()) as FileWriteResponse;
  },
  create: (path: string, isDir: boolean, content?: string) =>
    mutate<void>("POST", `/api/fs${filesMutationSuffix(false)}`, {
      path,
      is_dir: isDir,
      content,
    }),
  uploadFile: (
    file: File,
    dir: string,
    opts: UploadProgressOptions = {},
  ): Promise<{ path: string; size: number }> => {
    const form = new FormData();
    form.append("dir", dir);
    form.append("file", file);
    return uploadMultipart(form, opts);
  },
  replaceFile: (
    file: File,
    path: string,
    opts: UploadProgressOptions = {},
  ): Promise<{ path: string; size: number }> => {
    const form = new FormData();
    form.append("path", path);
    form.append("file", file);
    return uploadMultipart(form, opts);
  },
  /// Create a new draft directory with a seeded draft.md via
  /// /api/drafts/new. Picks the next `untitled` / `untitled-N`
  /// name server-side. Returns the real in-workspace relpath
  /// `<draftsDir>/<name>/draft.md` which the SPA opens via
  /// the existing /api/fs/* GET path. An optional `kind` picks the
  /// seed content: no body seeds the plain markdown draft, `"slides"`
  /// seeds the canonical slides frontmatter; the route 400s any other
  /// kind.
  createDraft: async (kind?: "slides"): Promise<{ path: string; name: string }> => {
    const created = await mutate<DraftCreateAnswer>(
      "POST",
      // A draft mutation names its window on both file surfaces so a
      // watch frame can attribute the created entry to its writer.
      `/api/drafts/new${filesMutationSuffix(false)}`,
      kind ? { kind } : undefined,
    );
    return { path: draftAnswerPath(created), name: created.name };
  },
  /// Create a new diagram draft with a seeded `<name>.excalidraw` scene
  /// via /api/diagrams/new. Same response shape as createDraft; the SPA
  /// opens the returned path in canvas mode via isExcalidraw.
  createDiagram: async (): Promise<{ path: string; name: string }> => {
    const created = await mutate<DraftCreateAnswer>(
      "POST",
      `/api/diagrams/new${filesMutationSuffix(false)}`,
    );
    return { path: draftAnswerPath(created), name: created.name };
  },
  inspectDraft: async (path: string): Promise<DraftInspectResponse> => {
    const info = await req<DraftInspectResponse & { primary?: FileIdentity }>(
      "POST",
      "/api/drafts/inspect",
      draftSource(path),
    );
    return { ...info, path: draftAnswerPath(info) };
  },
  /// Discard a draft by its client path, or a damaged one by the source its
  /// warning carries (a bare name, with no lifetime id when its marker is
  /// gone).
  discardDraft: (target: string | FileIdentity) =>
    whileDraftBusy(() =>
      mutate<void>(
        "POST",
        `/api/drafts/discard${filesMutationSuffix(false)}`,
        typeof target === "string" ? draftSource(target) : { source: target },
      ),
    ),
  /// The workspace's drafts, each by the client path of its primary, with
  /// the warnings for a damaged draft or a draft store that refused to open.
  /// One answer draws the Drafts group and gives every current lifetime id.
  listDrafts: async (): Promise<DraftList> => {
    const answer = await req<{
      drafts: Array<{
        name: string;
        primary: FileIdentity;
        has_attachments: boolean;
        busy?: boolean;
      }>;
      warnings: DraftList["warnings"];
    }>("GET", "/api/drafts");
    return {
      // A row is a lifetime, named by the id in its primary. One whose
      // lifecycle is in flight stays listed as busy, and when the server
      // could not read its primary the path it sends is the bare draft
      // name: a lifetime that is there, with no file to open.
      drafts: answer.drafts.map((draft) => ({
        name: draft.name,
        draftId: draft.primary.draft_id ?? "",
        path: draft.primary.path.includes("/") ? clientPathOf(draft.primary) : null,
        hasAttachments: draft.has_attachments,
        busy: draft.busy === true,
      })),
      warnings: answer.warnings,
    };
  },
  /// The absolute paths of draft files on the server's machine, in request
  /// order, for delivery to a terminal there. The server validates each
  /// file and refuses the whole request if it refuses one.
  draftTerminalPaths: async (paths: string[]): Promise<string[]> => {
    const answer = await req<{ paths: Array<{ absolute_path: string }> }>(
      "POST",
      "/api/drafts/terminal-paths",
      { sources: paths.map(fileIdentityOf) },
    );
    return answer.paths.map((entry) => entry.absolute_path);
  },
  promoteDraft: (path: string, target: string) =>
    whileDraftBusy(() =>
      mutate<DraftPromoteResponse>(
        "POST",
        `/api/drafts/promote${filesMutationSuffix(false)}`,
        { ...draftSource(path), target },
      ),
    ),
  /// `ifEmpty` makes the delete conditional where the window's files route
  /// is a workspace's (`if_empty=1`): the route removes the file only while
  /// it is a regular file of size 0 that no live session holds text for, and
  /// otherwise keeps it and answers 409 `file_not_empty`. The standalone
  /// surface's delete names nothing.
  remove: (path: string, opts: { ifEmpty?: boolean } = {}) => {
    let suffix = filesMutationSuffix(false);
    if (opts.ifEmpty && !usesStandaloneFiles()) suffix += `${suffix === "" ? "?" : "&"}if_empty=1`;
    return mutate<void>("DELETE", `/api/fs/${encPath(path)}${suffix}`);
  },
  downloadUrl: (path: string, root?: TransferRoot) =>
    withTokenQuery(
      isDraftClientPath(path)
        ? fsRoute(path, new URLSearchParams({ download: "1" }))
        : `/api/fs/${encPath(path)}?download=1${root === "filesystem" ? "&root=filesystem" : ""}`,
    ),
  move: (from: string, to: string) =>
    mutate<MoveResponse>("POST", `/api/move${filesMutationSuffix(false)}`, { from, to }),
  /// Multi-entry move/copy for the File Browser clipboard + multi-drag.
  /// `op` move = cut/paste + drag (rename + link rewrite per source);
  /// copy = copy/paste (duplicate). Collisions resolve to a " copy"
  /// suffix server-side; a move into a source's own parent is skipped.
  fsTransfer: (op: TransferOp, sources: string[], destDir: string) =>
    mutate<TransferResponse>("POST", `/api/fs/transfer${filesMutationSuffix(false)}`, {
      op,
      sources,
      dest_dir: destDir,
    }),
  /// Exact-basename lookup for missing-file reopen recovery.
  search: (q: string, limit = 10) => {
    const params = new URLSearchParams({ q, limit: String(limit) });
    return req<SearchHit[]>("GET", `/api/search/files?${params}`);
  },
  /// Wiki-link target search. Unlike the recovery-only /api/search/files, this is
  /// backed by the graph and matches file basename, indexed title,
  /// and heading text. Wiki file mode consumes both row kinds:
  /// file rows insert paths; heading rows insert anchored links.
  linkTargets: (q: string, limit = 10) => {
    const params = new URLSearchParams({ q, limit: String(limit) });
    return req<LinkTarget[]>("GET", `/api/link-targets?${params}`);
  },
  /// Content search is BM25, or hybrid (BM25 + dense) when the workspace
  /// has `semantic_enabled` and its embedding model is on disk; the
  /// response's `mode` says which ran.
  searchContent: async (q: string, opts: { limit?: number } = {}) => {
    const params = new URLSearchParams({ q });
    if (opts.limit !== undefined) params.set("limit", String(opts.limit));
    return readContentSearch(
      await req<ContentSearchResponse>(
        "GET",
        `/api/search/content?${params.toString()}`,
      ),
    );
  },
  /// Headings of a single file. The wiki-link bubble fetches this
  /// when the user types `#` after a resolved file target so
  /// suggestions filter against the file's outline.
  headings: (path: string) =>
    req<HeadingRow[]>("GET", `/api/headings/${encPath(path)}`),
  /// Incoming link edges (other files that link to `path`). Used by
  /// the editor's bottom-right status bar to show a backlink count;
  /// `.length` is enough for the count, but the full edge list is
  /// available for future "linked from" panels.
  backlinks: (path: string) =>
    req<GraphEdge[]>("GET", `/api/backlinks/${encPath(path)}`),
  backlinksStream: async (
    path: string,
    opts: BacklinksStreamOptions = {},
  ): Promise<GraphEdge[]> => {
    const edges: GraphEdge[] = [];
    let done = false;
    await readNdjsonStream<BacklinksStreamEvent>(
      `/api/backlinks/${encPath(path)}?stream=1`,
      {
        signal: opts.signal,
        onEvent(event) {
          if (event.type === "meta") {
            opts.onMeta?.(event.path);
            return;
          }
          if (event.type === "edge") {
            edges.push(event.edge);
            opts.onEdge?.(event.edge);
            return;
          }
          if (event.type === "done") {
            done = true;
            opts.onDone?.();
            return;
          }
          if (event.type === "error") {
            throw new ApiError(0, event.error);
          }
          throw new Error(`unknown backlinks stream event: ${String((event as { type?: unknown }).type)}`);
        },
      },
    );
    if (!done) throw new Error("backlinks stream ended before done");
    return edges;
  },
  /// chan-report per-file stats: language, SLOC, comments, blanks,
  /// complexity. 404 when the path isn't in the index (binary file,
  /// gitignored, or unknown language); callers treat that as
  /// "no report for this file" rather than an error.
  reportFile: (path: string) =>
    req<ReportFileStats>(
      "GET",
      `/api/report/file?path=${encodeURIComponent(path)}`,
    ),
  reportFileStream: async (
    path: string,
    opts: ReportFileStreamOptions = {},
  ): Promise<ReportFileStats | null> => {
    let stats: ReportFileStats | null = null;
    let done = false;
    await readNdjsonStream<ReportFileStreamEvent>(
      `/api/report/file?path=${encodeURIComponent(path)}&stream=1`,
      {
        signal: opts.signal,
        onEvent(event) {
          if (event.type === "meta") {
            opts.onMeta?.(event.path);
            return;
          }
          if (event.type === "report") {
            stats = event.stats;
            opts.onReport?.(event.stats);
            return;
          }
          if (event.type === "missing") {
            stats = null;
            opts.onMissing?.();
            return;
          }
          if (event.type === "done") {
            done = true;
            opts.onDone?.();
            return;
          }
          if (event.type === "error") {
            throw new ApiError(0, event.error);
          }
          throw new Error(`unknown report stream event: ${String((event as { type?: unknown }).type)}`);
        },
      },
    );
    if (!done) throw new Error("report stream ended before done");
    return stats;
  },
  /// chan-report directory roll-up: totals, by-language, and COCOMO.
  /// Empty `path` returns the whole-workspace roll-up. The per-file
  /// array is dropped server-side; only the summary fields come
  /// back so big directories stay cheap to fetch.
  reportPrefix: (path: string) =>
    req<ReportPrefix>(
      "GET",
      `/api/report/prefix?path=${encodeURIComponent(path)}`,
    ),
  /// Per-directory roll-up via the O(1) maintained cache. Same
  /// response shape as `reportPrefix` but avoids a full file-map
  /// walk. Empty `path` returns the workspace root. 404 when the
  /// directory has no tracked files (caller treats null as "no
  /// report yet").
  reportDir: (path: string) =>
    req<ReportPrefix>(
      "GET",
      `/api/report/dir?path=${encodeURIComponent(path)}`,
    ),
  /// Resolve a wiki / markdown link target to the actual workspace file
  /// + node kind. `target` is the path portion of the link (no
  /// `#anchor`); pass through path-encoded segments verbatim. The
  /// server returns 404 when no file matches any of the
  /// `path.md` / `path.txt` / `path` probes, so the client treats a
  /// missing resolve as "broken link" rather than an error.
  /// `kind` distinguishes contact-kind notes from generic docs so
  /// the editor can stamp `data-refkind` and render a kind-aware
  /// pill without re-parsing the target's frontmatter.
  resolveLink: (target: string) =>
    req<{
      path: string;
      anchor?: string;
      kind: "file" | "contact";
      /// True when `path` is a directory: the caller opens the file
      /// browser at that folder instead of the text editor.
      is_dir?: boolean;
    }>("GET", `/api/resolve-link?target=${encodeURIComponent(target)}`),
  indexStatus: async () =>
    readIndexStatus(await req<IndexStatusWire>("GET", "/api/index/status")),
  /// `open` names the directories whose level the answer lists beside the
  /// root's; the Search slide passes the ones it draws opened.
  indexingState: (open: readonly string[] = []) => {
    const query = open.map((dir) => `open=${encodeURIComponent(dir)}`).join("&");
    return req<IndexingStateResponse>("GET", `/api/indexing/state${query ? `?${query}` : ""}`);
  },
  health: () => req<HealthResponse>("GET", "/api/health"),
  inspector: (path: string) =>
    req<InspectorPayload>(
      "GET",
      `/api/inspector?path=${encodeURIComponent(path)}`,
    ),
  /// Wipe and rebuild the search index from scratch. Returns when
  /// the rebuild has been kicked off; status moves through
  /// "building" via /api/index/status as files are reprocessed.
  indexRebuild: () => req<void>("POST", "/api/index/rebuild"),
  /// Compile-time identity (chan version + cargo features). Used by
  /// the Settings "About" footer.
  buildInfo: () => req<BuildInfo>("GET", "/api/build-info"),
  /// The serving process's identity alone, its host name among it.
  metricsIdentity: () => req<Pick<MetricsView, "identity">>("GET", "/api/metrics"),
  metrics: (since?: number, signal?: AbortSignal) => req<MetricsView>("GET", `/api/metrics?history=true${since === undefined ? "" : `&since=${since}`}`, undefined, signal),
  /// Ready local extensions for this process. The catalog is served to any
  /// authenticated client. Over the gateway tunnel the owner and a grantee
  /// use the proxy alike, and the gateway binds each frame's capability link
  /// to the signed-in user who opened it.
  extensions: () => req<ExtensionInfo[]>("GET", "/api/extensions"),
  /// Reset the workspace at one of three escalating levels. After a
  /// successful reset the caller should reload the window so cached
  /// workspace info, file tree, and tabs resync; the server has done
  /// the work but in-app state still references the pre-reset world.
  storageReset: (mode: ResetMode) =>
    req<ResetResponse>("POST", "/api/storage/reset", { mode }),
  /// Files-mode boot context: the filesystem root, the wire-relative
  /// canonical home the browser starts in, and the path grammar. Served
  /// only by tenants that construct the standalone Files state.
  fsContext: () => req<FsContext>("GET", "/api/fs/context"),
  /// Read the persisted session payload. Server keys by `?w=<id>`;
  /// chan-desktop windows pass their unique window label in the page URL,
  /// while normal browser tabs use `default`. Returns `null` when none exists yet
  /// (server returns 204 → req() yields undefined → coerced to
  /// null for the caller's convenience).
  getSession: async (): Promise<unknown | null> => {
    const v = await req<unknown | undefined>("GET", sessionPath());
    return v ?? null;
  },
  /// Persist the session payload. Body shape is opaque to the
  /// server, which stores it as it came; the app sends its session
  /// payload, the pane tree under `layout`, and reads no other shape.
  putSession: (body: unknown) =>
    req<void>("PUT", sessionPath(), body),
  /// Delete this window's persisted session blob. Called when the
  /// window has no real content (layout serializes to null) so it
  /// stops being reported as a `saved` window by `/api/windows` /
  /// `cs window list`, instead of leaving an empty blob behind.
  /// Idempotent on the server (missing key → 204).
  deleteSession: () => req<void>("DELETE", sessionPath()),
  links: () => req<WorkspaceLinkEdge[]>("GET", "/api/links"),
  /// Typed graph payload powering the graph view tab.
  graph: (opts: { scope?: "workspace" | "directory" | "file"; path?: string; depth?: number } = {}) => {
    const params = new URLSearchParams();
    if (opts.scope) params.set("scope", opts.scope);
    if (opts.path) params.set("path", opts.path);
    if (opts.depth !== undefined) params.set("depth", String(opts.depth));
    const suffix = params.size > 0 ? `?${params.toString()}` : "";
    return req<GraphView>("GET", `/api/graph${suffix}`);
  },
  graphStream: async (
    opts: { scope?: "workspace" | "directory" | "file"; path?: string; depth?: number } = {},
    streamOpts: GraphStreamOptions = {},
  ): Promise<GraphView> => {
    const params = new URLSearchParams();
    if (opts.scope) params.set("scope", opts.scope);
    if (opts.path) params.set("path", opts.path);
    if (opts.depth !== undefined) params.set("depth", String(opts.depth));
    params.set("stream", "1");
    const nodesById = new Map<string, GraphViewNode>();
    const edgesByKey = new Map<string, GraphViewEdge>();
    let done = false;
    const view = (): GraphView => ({
      nodes: [...nodesById.values()],
      edges: [...edgesByKey.values()],
    });
    const edgeKey = (e: GraphViewEdge): string =>
      `${e.source}\u0000${e.target}\u0000${e.kind}\u0000${e.rank ?? ""}`;
    let frame: number | null = null;
    const cancelView = () => {
      if (frame !== null) cancelAnimationFrame(frame);
      frame = null;
    };
    const scheduleView = () => {
      if (!streamOpts.onView || frame !== null || done) return;
      frame = requestAnimationFrame(() => {
        frame = null;
        streamOpts.onView?.(view());
      });
    };
    streamOpts.signal?.addEventListener("abort", cancelView, { once: true });
    try {
      await readNdjsonStream<GraphStreamEvent>(
        `/api/graph?${params.toString()}`,
        {
          signal: streamOpts.signal,
          onEvent(event) {
            streamOpts.signal?.throwIfAborted();
            streamOpts.onProgress?.();
            if (event.type === "meta") {
              streamOpts.onMeta?.(event);
              return;
            }
            if (event.type === "nodes") {
              for (const node of event.nodes) nodesById.set(node.id, node);
              scheduleView();
              return;
            }
            if (event.type === "edges") {
              for (const edge of event.edges) edgesByKey.set(edgeKey(edge), edge);
              scheduleView();
              return;
            }
            if (event.type === "done") {
              done = true;
              cancelView();
              return;
            }
            if (event.type === "error") {
              throw new ApiError(0, event.error);
            }
            throw new Error(`unknown graph stream event: ${String((event as { type?: unknown }).type)}`);
          },
        },
      );
      if (!done) throw new Error("graph stream ended before done");
      const completed = view();
      streamOpts.onDone?.(completed);
      return completed;
    } finally {
      cancelView();
      streamOpts.signal?.removeEventListener("abort", cancelView);
    }
  },
  /// Language graph payload: language nodes connected to directory nodes.
  languageGraph: (opts: { depth?: number; language?: string } = {}) => {
    const params = new URLSearchParams();
    if (opts.depth !== undefined) params.set("depth", String(opts.depth));
    if (opts.language) params.set("language", opts.language);
    const suffix = params.size > 0 ? `?${params.toString()}` : "";
    return req<LanguageGraphResponse>("GET", `/api/graph/languages${suffix}`);
  },
  /// Filesystem graph payload: directories, files, symlinks, hardlinks,
  /// and ghost nodes. Distinct from the semantic markdown graph.
  // `limit` / `cursor` opt into cursor-paged delivery: the server returns
  // a bounded batch plus a `cursor` to fetch the next, so a large scope
  // fills in gradually instead of arriving as one blocking payload. Both
  // absent = the whole-scope response (byte-identical to before).
  fsGraph: (opts: {
    scope: "file" | "directory";
    path: string;
    depth?: number;
    limit?: number;
    cursor?: string;
  }) =>
    req<FsGraphResponse>(
      "GET",
      `/api/fs-graph?scope=${encodeURIComponent(opts.scope)}&path=${encodeURIComponent(opts.path)}&depth=${encodeURIComponent(String(opts.depth ?? 1))}` +
        (opts.limit !== undefined ? `&limit=${encodeURIComponent(String(opts.limit))}` : "") +
        (opts.cursor !== undefined ? `&cursor=${encodeURIComponent(opts.cursor)}` : ""),
    ),
  // New-workspace pre-flight: poll the readiness snapshot and submit the
  // user's decision for a blocking step (e.g. download the embedding model
  // vs keyword-only search).
  preflight: () => req<PreflightSnapshot>("GET", "/api/preflight"),
  preflightDecision: (body: PreflightDecisionRequest) =>
    req<PreflightSnapshot>("POST", "/api/preflight/decision", body),
  /// Next per-tenant default terminal name (`Terminal-1`, `Terminal-2`, ...).
  /// Backed by an atomic counter on the per-tenant terminal registry, so
  /// numbering stays consistent across every window of the tenant: all
  /// standalone terminal windows (one shared tenant), or all windows of a
  /// workspace (that workspace's tenant). A per-window count would restart at
  /// 1 in each new window. The route returns a PLAIN-TEXT body, not JSON, so
  /// we hit fetch directly and read `.text()` rather than the JSON `req()`.
  /// The shells this server can spawn, for the profile picker. Served by both
  /// the full and the slim terminal-only router, so a terminal-only window can
  /// call it too.
  terminalShells: async (): Promise<TerminalShellsResponse> => {
    const res = await chanFetch(apiPath("/api/terminal/shells"), {
      method: "GET",
      headers: directAuthHeaders(),
    });
    if (!res.ok) {
      await responseTextError(res);
    }
    return (await res.json()) as TerminalShellsResponse;
  },

  terminalNextName: async (): Promise<string> => {
    const res = await chanFetch(apiPath("/api/terminal/next-name"), {
      method: "GET",
      headers: directAuthHeaders(),
    });
    if (!res.ok) {
      await responseTextError(res);
    }
    return (await res.text()).trim();
  },
  /// One-shot snapshot of the cross-window terminal roster, for seeding the
  /// SPA's roster on `/ws` (re)connect. Live updates then arrive as
  /// `terminal_roster` frames over `/ws`; this closes the reconnect gap where
  /// a window would miss the last push. Empty on the failure path so a missing
  /// route (older server) degrades to local-only broadcast targets.
  terminalRoster: async (): Promise<TerminalRosterEntry[]> => {
    const res = await req<{ sessions?: TerminalRosterEntry[] }>(
      "GET",
      "/api/terminals/roster",
    );
    return res.sessions ?? [];
  },
  spawnTerminal: (body: TerminalSpawnRequest) =>
    req<TerminalSpawnResponse>("POST", "/api/terminals", body),
  restartTerminal: (sessionId: string, body?: TerminalRestartRequest) =>
    req<void>("POST", `/api/terminals/${encodeURIComponent(sessionId)}/restart`, body),
  closeTerminal: (sessionId: string) =>
    req<void>("DELETE", `/api/terminals/${encodeURIComponent(sessionId)}`),
  /// A request of the tmux connection a session belongs to: a pane session's
  /// reaches the control session that holds its connection. Used where no
  /// terminal socket is at hand: Cmd+T in a tmux window, the close prompt's
  /// Detach, or a pane divider resize.
  tmuxRequest: (sessionId: string, request: TmuxRequest) =>
    req<void>("POST", `/api/terminals/${encodeURIComponent(sessionId)}/tmux-request`, request),
  /// Set a terminal's broadcast toggle from another window. The server routes
  /// a `terminal_broadcast` window-command to the session's owning window,
  /// which flips its tab (re-syncing the flag + lighting the sign). Backs the
  /// broadcast menu's group-wide Select All / per-row toggles for terminals
  /// the local window does not host.
  setTerminalSessionBroadcast: (sessionId: string, on: boolean) =>
    req<void>(
      "POST",
      `/api/terminals/${encodeURIComponent(sessionId)}/broadcast`,
      { on },
    ),
  setBubbleOverlayMode: (mode: BubbleOverlayMode): Promise<void> =>
    updateGlobalConfigSerial((p) =>
      p.bubble_overlay_mode === mode ? null : { bubble_overlay_mode: mode },
    ),
  setEmptyPaneCarouselCycling: (cycling: boolean): Promise<void> =>
    updateGlobalConfigSerial((p) =>
      p.empty_pane_carousel_cycling === cycling
        ? null
        : { empty_pane_carousel_cycling: cycling },
    ),
  /// Persist the per-library page-width cap ratio. The SPA applies the
  /// cap optimistically and debounces this write (the width slider
  /// fires on every drag tick); the value is stored verbatim and
  /// re-clamped on read. Serialized through the shared helper so a concurrent
  /// overlay / cs-dismiss flip can't clobber it.
  setPageWidthRatio: (ratio: number): Promise<void> =>
    updateGlobalConfigSerial((p) =>
      p.page_width_ratio === ratio ? null : { page_width_ratio: ratio },
    ),
  /// Persist the per-library overlay-maximize toggle.
  setOverlayMaximizedPref: (on: boolean): Promise<void> =>
    updateGlobalConfigSerial((p) =>
      p.overlay_maximized === on ? null : { overlay_maximized: on },
    ),
  /// Semantic-search endpoints. Open-read for state; settings-
  /// gated for mutations (download / enable / disable). The
  /// download POST blocks until the resolver has the bytes on
  /// disk. The Settings UI polls `/state` in parallel to detect
  /// the `model_present` transition without per-byte progress.
  semanticState: () => req<SemanticState>("GET", "/api/index/semantic/state"),
  semanticModels: () =>
    req<SemanticModelRegistry>("GET", "/api/index/semantic/models"),
  semanticModelPatch: (model: string) =>
    req<SemanticState>("PATCH", "/api/index/semantic/model", { model }),
  semanticDownload: () => req<SemanticState>("POST", "/api/index/semantic/download"),
  semanticEnable: () => req<SemanticState>("POST", "/api/index/semantic/enable"),
  semanticDisable: () => req<SemanticState>("POST", "/api/index/semantic/disable"),
  /// Per-workspace chan-reports toggle. Mirrors the
  /// semantic-toggle shape (state / enable / disable). Backed by
  /// `crates/chan-server/src/routes/reports_toggle.rs`. The
  /// `enable` call triggers an incremental indexing pass;
  /// `disable` is idempotent at the chan-workspace layer.
  reportsState: () =>
    req<{ enabled: boolean }>("GET", "/api/index/reports/state"),
  reportsEnable: () =>
    req<{ enabled: boolean }>("POST", "/api/index/reports/enable"),
  reportsDisable: () =>
    req<{ enabled: boolean }>("POST", "/api/index/reports/disable"),
  /// Per-workspace directory blocklist. The index +
  /// graph walk skips `effective = union(defaults, workspace)`; only the
  /// `workspace` additions are editable. PUT replaces the whole set
  /// (names only - case-insensitive basenames, no paths) and queues a
  /// re-walk. Backed by
  /// `crates/chan-server/src/routes/excluded_dirs.rs`.
  excludedDirs: () => req<ExcludedDirsView>("GET", "/api/index/excluded-dirs"),
  setExcludedDirs: (workspace: string[]) =>
    req<ExcludedDirsView>("PUT", "/api/index/excluded-dirs", { workspace }),
  /// Screensaver state and PIN endpoints
  /// (`crates/chan-server/src/routes/screensaver.rs`). The PIN
  /// hash never appears in the response body; the state shape
  /// carries `pin_set: bool` instead, and `verify` returns a
  /// single `verified: bool` from a server-side constant-time
  /// compare. PBKDF2 happens client-side via
  /// `state/screensaver.ts::hashPin`; payload field
  /// `{ hash: base64 }`.
  screensaverState: () =>
    req<{ enabled: boolean; timeout_secs: number; theme: "plain" | "matrix"; pin_set: boolean }>(
      "GET",
      "/api/screensaver/state",
    ),
  screensaverPatch: (body: {
    enabled?: boolean;
    timeout_secs?: number;
    theme?: "plain" | "matrix";
  }) =>
    req<{ enabled: boolean; timeout_secs: number; theme: "plain" | "matrix"; pin_set: boolean }>(
      "PATCH",
      "/api/screensaver/state",
      body,
    ),
  screensaverSetPin: (hash_b64: string) =>
    req<{ enabled: boolean; timeout_secs: number; theme: "plain" | "matrix"; pin_set: boolean }>(
      "POST",
      "/api/screensaver/pin",
      { hash: hash_b64 },
    ),
  screensaverClearPin: () =>
    req<{ enabled: boolean; timeout_secs: number; theme: "plain" | "matrix"; pin_set: boolean }>(
      "DELETE",
      "/api/screensaver/pin",
    ),
  screensaverVerify: (hash_b64: string) =>
    req<{ verified: boolean }>(
      "POST",
      "/api/screensaver/verify",
      { hash: hash_b64 },
    ),
  /// Dir-based team-config read/write backing the Team Work dialog's
  /// New/Load flow. The config lives INSIDE the workspace under a
  /// workspace-relative `{dir}/config.toml`, written through the
  /// Workspace sandbox (atomic, path-sandboxed, special-file refusal);
  /// the backend also generates `{dir}/bootstrap.md` and the team's
  /// tasks/journals/followups dirs on write
  /// (see crates/chan-server/src/routes/team_config.rs).
  /// `readTeamConfig` backs the Load auto-validate (400 on
  /// missing / invalid TOML); `writeTeamConfig` saves the config on Bootstrap
  /// unless an unchanged Load asks to preserve the existing file.
  readTeamConfig: (dir: string) =>
    req<TeamConfigWire>("POST", "/api/team-config/read", { dir }),
  /// `briefContent`, when set, is folded VERBATIM into the generated
  /// bootstrap.md server-side (its own section after the Roster). It is the
  /// brief TEXT, not a path (the server has no client filesystem); the dialog
  /// reads the file client-side, mirroring the CLI's `--brief`. It is not part
  /// of config.toml, so it travels as a sibling field. `keepBootstrap` leaves
  /// an existing bootstrap.md as it is (a Load's re-save); the server then
  /// generates one only where none exists. `keepConfig` does the same for
  /// config.toml when the loaded form is unchanged.
  writeTeamConfig: (
    dir: string,
    config: TeamConfigWire,
    briefContent?: string,
    keepBootstrap = false,
    keepConfig = false,
  ) =>
    mutate<void>("POST", "/api/team-config/write", {
      dir,
      config,
      brief_content: briefContent,
      ...(keepBootstrap ? { keep_bootstrap: true } : {}),
      ...(keepConfig ? { keep_config: true } : {}),
    }),

  /// Reply to a survey raised by `cs terminal survey`. The blocked CLI is
  /// awaiting on the server's survey bus keyed by `surveyId`; this POST
  /// completes that oneshot so the CLI prints the result and exits.
  surveyReply: (reply: SurveyReplyRequest) =>
    req<void>("POST", "/api/survey/reply", reply),

  /// Reply to a `cs session handover`: the leader accepts or rejects a parked
  /// request. Fires the handover-bus oneshot and unblocks the requesting CLI.
  /// 404 if it already resolved (timed out / taken over); 403 if this window is
  /// not the current leader.
  sessionHandoverReply: (reply: SessionHandoverReplyRequest) =>
    req<void>("POST", "/api/session/handover/reply", reply),

  /// Reply to a `cs pane` window query. The server pushed a `pane_query`
  /// window_command with a minted `requestId`; the SPA built the layout
  /// snapshot and POSTs it here, which completes the parked window-bus
  /// oneshot and unblocks the waiting CLI. 404 if the request already
  /// timed out / was answered (caller ignores it: a query has no UI). An
  /// export job's page count goes the same way and meets the same 404.
  windowReply: (reply: WindowReplyRequest) =>
    req<void>("POST", "/api/window/reply", reply),

  /// Command-launcher Open: apply `cs open` semantics to `target`. Local and
  /// graph opens queue a command in the submitting window; an outside path
  /// routes through the host. The acknowledgment names its destination in
  /// `window` only when routed. A refusal rejects with the server's error.
  open: (request: OpenPathRequest) =>
    req<{ message: string; window?: string }>("POST", "/api/open", request),

  /// Persist the pane-highlight colour for the library this window is served
  /// from. ROOT path (`requestRoot`, NOT prefixed): the local-color route is
  /// mounted ONLY on the root launcher router, but a workspace/terminal/devserver
  /// window loads under a tenant prefix -- `apiPath` would prepend it and the PUT
  /// would 404 before reaching the route. The window's `?t=`
  /// bearer still travels (Authorization header), so the surface authenticates as
  /// its tenant and `require_surface_bearer` accepts it. Reaches the window's
  /// own serving origin (the desktop for local windows, that devserver for
  /// devserver windows) -- i.e. the library that minted the window. The store
  /// returns 204; surfaces without a writable color store answer 403
  /// (read-only) or 404 (no store). Callers treat this as best-effort: the
  /// menu must not break when the route is absent, so they catch + swallow.
  setLocalColor: (color: string) =>
    requestRoot<void>("PUT", "/api/library/local-color", { color }),
};

/// The calls that take a draft's client path and turn it into the server's
/// identity. Every other call is a workspace call: it refuses a draft's
/// path anywhere in its arguments before a request is made, which is also
/// what the server answers to a draft tag on a verb that does not honor it.
/// A call added later is therefore closed to drafts until it is listed here.
const DRAFT_AWARE_CALLS: ReadonlySet<string> = new Set([
  "read",
  "readStream",
  "write",
  "downloadUrl",
  "uploadAttachment",
  "inspectDraft",
  "discardDraft",
  "promoteDraft",
  "draftTerminalPaths",
]);

/// The calls that answer at once and not with a promise. A refusal from one
/// of them is thrown; from any other it is a rejected promise.
type SyncCallName = {
  [K in keyof typeof calls]: (typeof calls)[K] extends (...args: never[]) => Promise<unknown>
    ? never
    : K;
}[keyof typeof calls];
const SYNC_CALLS: Record<SyncCallName, true> = { downloadUrl: true };

const DRAFT_REFUSAL = "Not available for a draft. Save the draft to the workspace first.";

function holdsDraftPath(value: unknown, depth = 0): boolean {
  if (typeof value === "string") return isDraftClientPath(value);
  if (depth >= 3 || value === null || typeof value !== "object") return false;
  if (Array.isArray(value)) return value.some((item) => holdsDraftPath(item, depth + 1));
  if (Object.getPrototypeOf(value) !== Object.prototype) return false;
  return Object.values(value).some((item) => holdsDraftPath(item, depth + 1));
}

function closedToDrafts<T extends object>(open: T): T {
  const guarded: Record<string, unknown> = {};
  for (const [name, call] of Object.entries(open)) {
    if (typeof call !== "function" || DRAFT_AWARE_CALLS.has(name)) {
      guarded[name] = call;
      continue;
    }
    guarded[name] = (...args: unknown[]) => {
      if (!holdsDraftPath(args)) return (call as (...a: unknown[]) => unknown).apply(open, args);
      const refusal = new ApiError(400, DRAFT_REFUSAL);
      if (name in SYNC_CALLS) throw refusal;
      return Promise.reject(refusal);
    };
  }
  return guarded as T;
}

export const api = closedToDrafts(calls);

/// Member shape in `chan_workspace::TeamConfig`, sent to
/// `/api/team-config/write`. snake_case matches the Rust serde fields;
/// the SPA translates its camelCase `TeamDialogConfig` on submit.
export interface TeamMemberWire {
  handle: string;
  command: string;
  env: Record<string, string>;
  is_lead: boolean;
  position?: { row: number; col: number };
  // The submit-encoding agent is not carried on the wire: the server derives
  // it from `command` (+ a CHAN_AGENT env override) via SubmitAgent::derive.
  // The SPA mirror is agentForMember (teamDialog.svelte.ts), used only to
  // pick the lead identity poke's chord at bootstrap.
}

export interface TeamConfigWire {
  team_name: string;
  host_name: string;
  host_handle: string;
  /// Terminal tab-group every team terminal joins ($CHAN_TAB_GROUP),
  /// persisted in the team's config.toml. Default derived from the
  /// team-dir basename; the orchestrator resolves a -N suffix at
  /// Bootstrap.
  tab_group: string;
  auto_prefix_at: boolean;
  /// When true, the team's terminals start with the chan MCP env vars
  /// (CHAN_MCP_*) exposed. Default false (off). Mirrors
  /// `chan_workspace::TeamConfig.mcp_env`.
  mcp_env: boolean;
  created_at: string;
  members: TeamMemberWire[];
}

/// A survey pushed from the server to the SPA in an `open_survey` window
/// command. Mirrors `chan_shell::wire::SurveySpec` (camelCase) byte-for-byte;
/// the Rust half is the source of truth. The SPA
/// renders the body as markdown, numbers the options [1]..[4], and echoes
/// `surveyId` back in the reply.
export interface SurveySpec {
  surveyId: string;
  title?: string | null;
  bodyMarkdown: string;
  options: string[];
}

/// The reply body the SPA POSTs to `/api/survey/reply`.
///
/// Every survey overlay offers options PLUS an [F] follow-up AND a
/// Dismiss, so the reply has three kinds. `dismissed` carries only the
/// `surveyId` (no option index), so the asking agent can tell a dismiss apart
/// from an answer. `followup` is dismiss-shaped: a bare "host will follow up
/// later" signal telling the asking agent an answer is coming in a separate
/// prompt.
export type SurveyReplyRequest =
  | {
      surveyId: string;
      kind: "option";
      optionIndex: number;
      optionLabel: string;
    }
  | { surveyId: string; kind: "followup" }
  | { surveyId: string; kind: "dismissed" };

/// Body of `POST /api/window/reply`. camelCase to match the server's
/// `WindowReplyRequest`, which reads both fields as optional. A reply
/// carries one of the two. `payload` answers the parked command and is
/// opaque to the server (the CLI formats it); for a `cs pane` query it is
/// the layout snapshot the SPA built from `layout`. `pageFinished` is the
/// number of pages an export job has finished, counted from 1: it answers
/// nothing, and a count that advances starts the job's quiet bound again.
export type WindowReplyRequest = {
  requestId: string;
  payload?: unknown;
  pageFinished?: number;
};

/// Body of `POST /api/open` (Contract C). snake_case to match the server's
/// `OpenRequest`. `window_id` is the submitting window (`sessionWindowId()`);
/// `target` is a workspace-relative or absolute path, or a serialized
/// `chan://graph?...` link, forwarded verbatim. `must_exist` refuses a missing
/// path with a 404 instead of creating it.
export type OpenPathRequest = {
  window_id: string;
  target: string;
  must_exist?: boolean;
};

/// Body of `POST /api/session/handover/reply` (the leader's answer to
/// `cs session handover`). camelCase to match the server. `windowId` is the
/// answering window's own id; the route checks it is the current leader holding
/// the request.
export interface SessionHandoverReplyRequest {
  requestId: string;
  windowId: string;
  accept: boolean;
  reason?: string | null;
}

/// Encode a path as a sequence of percent-encoded segments. We keep `/`
/// raw so axum's `*path` capture works.
function encPath(p: string): string {
  return p
    .split("/")
    .map((s) => encodeURIComponent(s))
    .join("/");
}

export type { WsStatus } from "./transport";
// Dedicated per-library focus-colour watch (App.svelte subscribes
// once per window). Self-contained in transport.ts; surfaced here so the SPA
// imports it from the api module like the rest of the client surface.
export { openLocalColorWatch } from "./transport";
export { openLocalThemeWatch } from "./transport";

/// Handle for the live watcher subscription. Callable as the disposer
/// and exposes the per-directory scope-subscription
/// path: `subscribeDir` / `unsubscribeDir` push `sub` / `unsub` frames
/// to the server's `ScopeRegistry`. `onReady` (passed to
/// `openWatchSocket`) fires on every (re)connect so the owner can
/// re-establish its active scopes, since the server's registry is
/// per-socket and a fresh socket starts empty.
export interface WatchSubscription {
  (): void;
  /// Subscribe this socket to a directory scope. `dir: ""` is the workspace
  /// root (idempotent server-side). Best-effort while the socket is
  /// connecting; the owner re-subscribes from `onReady`.
  subscribeDir(dir: WatchScopeDir): void;
  /// Unsubscribe this socket from a directory scope. Last unsubscribe
  /// across all sockets tears the server-side watcher down.
  unsubscribeDir(dir: WatchScopeDir): void;
  /// Report this window's in-flight transfer count to the server (the
  /// per-window active-transfer signal the desktop close guard queries).
  /// Best-effort while connecting; the owner re-announces from `onReady`.
  reportTransfers(active: number): void;
  /// Check whether this socket still answers after a wake or visibility return.
  /// A healthy socket keeps its subscription; a silent one redials.
  probe(): void;
  /// Close the socket and stop reconnecting.
  close(): void;
}

/// Open the watcher subscription. Auto-reconnects with capped
/// exponential backoff; the status callback workspaces the disconnect
/// overlay. `onReady` fires on each (re)connect so the caller can
/// re-establish per-directory scope subscriptions (the server registry
/// is per-socket). Returns a `WatchSubscription`: callable as the
/// disposer, plus typed `subscribeDir` / `unsubscribeDir` helpers.
/// `connectionProbe` is the probe the watcher reports its pings and pongs to, for a
/// caller that follows the connection through it.
/// `options.remote` selects the shorter focused read deadline for a remote
/// watcher; focused answered watchers ping fast on either kind of window.
export function openWatchSocket(
  onEvent: (e: unknown) => void,
  onStatus?: (s: import("./transport").WsStatus, attempt: number, drop?: import("./transport").WatchDrop) => void,
  onReady?: () => void,
  connectionProbe?: ConnectionProbe,
  options?: import("./transport").WatchOptions,
): WatchSubscription {
  // Pass this window's session id and its URL holder hint to the watcher.
  // The transport presents the client holder on every socket dial, including
  // a retained or minted holder for a directly navigated page.
  const holder = holderTagOf(window.location.href) ?? undefined;
  const socket: WatchSocket = openWatch(onEvent, onStatus, onReady, sessionWindowId(), holder, connectionProbe, {
    ...options,
    managedLibrary: managedWindowLibraryId,
  });
  const sub = (() => socket.close()) as WatchSubscription;
  sub.subscribeDir = (dir: WatchScopeDir) => socket.send({ type: "sub", dir });
  sub.unsubscribeDir = (dir: WatchScopeDir) => socket.send({ type: "unsub", dir });
  sub.reportTransfers = (active: number) => socket.send({ type: "transfers", active });
  sub.probe = () => socket.probe();
  sub.close = () => socket.close();
  return sub;
}
