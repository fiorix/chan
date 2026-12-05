#!/usr/bin/env node
// What a real chan server answers about the id of its document session
// object (`epoch`), read on the wire by a raw WebSocket peer and plain HTTP.
//
// A document version counts the updates of one server session object, and a
// path gets another object whenever its session is built again. The server
// names the object on every versioned frame and on every HTTP answer that
// carries the version; a client that names the id it holds is answered
// incrementally only by the object that issued its version, and its push or
// write is refused by any other. The workspace app's tests run against a
// model of those answers; this script reads them from the server itself.
//
// It seeds a throwaway workspace with one Markdown file and starts its own
// `chan serve` over it on a loopback port with a throwaway CHAN_HOME and a
// private runtime dir. Then, in order:
//
//   one object      a first attach, a push that names the object, a resume
//                   that names no object (the previous release's answer), a
//                   resume that names the object (it opens with an `updates`
//                   frame, empty when current), a resume and a push that name
//                   another object, and the HTTP read and write.
//   another object  the server is stopped and started again over the same
//                   workspace and home, which builds a new session object for
//                   the path. A write that names the old object lands on the
//                   disk path while no object holds the path; once one does,
//                   a resume, a push and a write that name the old object are
//                   each answered as naming another object, at a version that
//                   is in range for the new one.
//
// It talks to no other server: the only address it uses is the one its own
// server printed. Every frame each socket received and every HTTP exchange go
// to <out>/doc-epoch-ws.json and the server's output to <out>/server.log,
// neither carrying the token.
//
// Usage: doc-epoch-ws.mjs --chan BIN [--out DIR]
// Exits 0 when every check holds, 1 when one fails, 2 when it cannot run.

import { spawn, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createInterface } from "node:readline";

const READY_MS = 90_000;
const FRAME_MS = 10_000;
const HTTP_MS = 15_000;
const STOP_MS = 15_000;
const QUIET_MS = 400;
const WORK_PREFIX = "chan-doc-epoch-e2e-";

const DOC = "notes/a.md";
const SEED = "hello\n";
// The id this script's sockets push under. A leading `$` is reserved.
const PUSH_CLIENT = "e2e-writer";
// An id of the right form that no session object has.
const NO_OBJECT = "0".repeat(32);

function usage(message) {
  console.error(`doc-epoch-ws: ${message}`);
  console.error("usage: doc-epoch-ws.mjs --chan BIN [--out DIR]");
  process.exit(2);
}

function parseArgs(argv) {
  const opts = {};
  for (let i = 0; i < argv.length; i += 2) {
    const [flag, value] = [argv[i], argv[i + 1]];
    if (value === undefined) usage(`missing value for ${flag}`);
    if (flag === "--chan") opts.chan = path.resolve(value);
    else if (flag === "--out") opts.out = path.resolve(value);
    else usage(`unknown flag ${flag}`);
  }
  if (!opts.chan) usage("missing --chan");
  return opts;
}

// The server below gets a runtime dir of its own. This check keeps the run
// where the other suites keep theirs: a shell whose runtime dir is unset or is
// the user's own session's is a run on the user's desktop.
function sharedRuntimeDirReason() {
  const dir = process.env.XDG_RUNTIME_DIR;
  if (!dir) return "XDG_RUNTIME_DIR is unset";
  let actual;
  try {
    actual = fs.realpathSync(dir);
  } catch {
    return `XDG_RUNTIME_DIR=${dir} is not a directory`;
  }
  const uid = process.getuid?.();
  if (uid !== undefined && actual === `/run/user/${uid}`) {
    return `XDG_RUNTIME_DIR=${dir} is this user's own runtime directory`;
  }
  return null;
}

const opts = parseArgs(process.argv.slice(2));
if (typeof WebSocket !== "function") usage("this check needs Node's global WebSocket (Node 22 or later)");
if (!fs.existsSync(opts.chan)) usage(`no chan binary at ${opts.chan}`);
const runtimeRefusal = sharedRuntimeDirReason();
if (runtimeRefusal) {
  usage(`refusing to run: ${runtimeRefusal}; run it in an isolated guest or with a private 0700 runtime dir`);
}
if (opts.out) fs.mkdirSync(opts.out, { recursive: true });

const started = Date.now();
const since = () => Date.now() - started;
const secrets = [];
const record = { chan: opts.chan, checks: [], sockets: {}, http: [], servers: [] };
const serverOutput = [];

function redact(text) {
  let out = String(text).replace(/([?&]t=)[^&\s"']+/g, "$1<redacted>");
  for (const secret of secrets) out = out.split(secret).join("<redacted>");
  return out;
}

function log(message) {
  console.log(`[${String(since()).padStart(6)}ms] ${redact(message)}`);
}

function check(name, ok, detail) {
  record.checks.push({ name, ok: Boolean(ok), detail });
  log(`${ok ? "PASS" : "FAIL"} ${name}${ok || detail === undefined ? "" : `: ${JSON.stringify(detail)}`}`);
  return Boolean(ok);
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function until(what, ms, probe) {
  const deadline = Date.now() + ms;
  for (;;) {
    const value = await probe();
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`timed out after ${ms}ms waiting for ${what}`);
    await sleep(20);
  }
}

// ---- the server under test ----------------------------------------------

const tmpRoot = os.tmpdir();
const work = fs.mkdtempSync(path.join(tmpRoot, WORK_PREFIX));
const workspaceDir = path.join(work, "ws");
const env = {
  PATH: process.env.PATH ?? "/usr/bin:/bin",
  HOME: path.join(work, "user"),
  XDG_CONFIG_HOME: path.join(work, "user", ".config"),
  XDG_DATA_HOME: path.join(work, "user", ".local", "share"),
  XDG_STATE_HOME: path.join(work, "user", ".local", "state"),
  XDG_RUNTIME_DIR: path.join(work, "run"),
  CHAN_HOME: path.join(work, "home"),
  CHAN_NO_DEVSERVER_HANDOFF: "1",
  TMPDIR: path.join(work, "tmp"),
  LANG: "C.UTF-8",
};

let server = null;
let serverExit = null;
let serverGone = null;
let base = null;
let wsBase = null;
let token = null;

function removeWork() {
  // Only the directory this run made: a real directory, not a link, directly
  // under the temp dir it was made in, carrying this suite's prefix.
  const stat = fs.lstatSync(work, { throwIfNoEntry: false });
  if (!stat) return;
  if (stat.isSymbolicLink() || !stat.isDirectory()) throw new Error(`${work} is no longer this run's directory`);
  if (path.dirname(work) !== tmpRoot || !path.basename(work).startsWith(WORK_PREFIX)) {
    throw new Error(`refusing to remove ${work}: not this run's work dir`);
  }
  fs.rmSync(work, { recursive: true, force: true });
}

process.on("exit", () => {
  if (server && !serverGone) {
    try {
      server.kill("SIGKILL");
    } catch {
      // Already gone.
    }
  }
});

// Start `chan serve` over the workspace and learn its address and token from
// the URL it prints. Each start is another process, and so another session
// object for every path.
async function startServer() {
  serverGone = null;
  // `--here` keeps the throwaway directory the workspace root even when the
  // temp dir sits inside a VCS working tree; port 0 takes an ephemeral port,
  // which the printed URL carries.
  server = spawn(
    opts.chan,
    ["serve", "--here", "--no-browser", "--host", "127.0.0.1", "--port", "0", workspaceDir],
    { env, stdio: ["ignore", "pipe", "pipe"] },
  );
  const child = server;
  serverExit = new Promise((resolve) =>
    child.once("exit", (code, signal) => resolve((serverGone = { code, signal }))),
  );
  child.once("error", (error) => {
    serverGone ??= { error: error.message };
  });
  let launch = null;
  const scan = (line) => {
    serverOutput.push(line);
    const match = line.match(/https?:\/\/\S+/);
    if (match && !launch && /[?&]t=/.test(match[0])) launch = match[0];
  };
  createInterface({ input: child.stdout, crlfDelay: Infinity }).on("line", scan);
  createInterface({ input: child.stderr, crlfDelay: Infinity }).on("line", scan);

  await until("chan serve to print its URL", READY_MS, () => {
    if (serverGone) throw new Error(`chan serve exited before printing its URL: ${JSON.stringify(serverGone)}`);
    return launch;
  });
  const url = new URL(launch);
  token = url.searchParams.get("t");
  if (!token) throw new Error("the printed URL carries no token");
  secrets.push(token);
  if (url.hostname !== "127.0.0.1") throw new Error(`the server bound ${url.hostname}, not loopback`);
  const prefix = url.pathname.replace(/\/index\.html$/, "").replace(/\/$/, "");
  base = `${url.origin}${prefix}`;
  wsBase = base.replace(/^http/, "ws");
  await until("the workspace to answer /api/workspace", READY_MS, async () => {
    if (serverGone) throw new Error(`chan serve exited before it was ready: ${JSON.stringify(serverGone)}`);
    try {
      const res = await fetch(`${base}/api/workspace`, {
        headers: { Authorization: `Bearer ${token}` },
        signal: AbortSignal.timeout(2_000),
      });
      await res.arrayBuffer();
      return res.ok;
    } catch {
      return false;
    }
  });
  record.servers.push({ pid: child.pid, startedAtMs: since() });
  log(`server pid ${child.pid} at ${base}`);
}

async function stopServer() {
  if (!server || serverGone) return serverGone;
  server.kill("SIGTERM");
  const stopped = await Promise.race([serverExit, sleep(STOP_MS).then(() => null)]);
  if (stopped) return stopped;
  server.kill("SIGKILL");
  return { ...(await serverExit), forced: true };
}

// ---- wire helpers -------------------------------------------------------

function canon(value) {
  if (Array.isArray(value)) return value.map(canon);
  if (value && typeof value === "object") {
    return Object.fromEntries(Object.keys(value).sort().map((key) => [key, canon(value[key])]));
  }
  return value;
}

const same = (a, b) => JSON.stringify(canon(a)) === JSON.stringify(canon(b));

// One `/api/doc/ws` attachment. Frames are read strictly in arrival order, so
// a check that reads the next frame also proves nothing arrived before it.
let socketCount = 0;
function dial(label, query = {}) {
  socketCount += 1;
  const name = `${String(socketCount).padStart(2, "0")}-${label}`;
  const params = new URLSearchParams({ path: DOC, w: `e2e-${name}`, ...query, t: token });
  const socket = new WebSocket(`${wsBase}/api/doc/ws?${params}`);
  const frames = [];
  record.sockets[name] = { query, frames };
  const s = { label: name, frames, read: 0, closed: null, socket };
  socket.addEventListener("message", (event) => {
    let frame;
    try {
      frame = JSON.parse(String(event.data));
    } catch {
      frame = { unparsed: String(event.data) };
    }
    frames.push({ atMs: since(), frame });
  });
  s.closedPromise = new Promise((resolve) =>
    socket.addEventListener("close", (event) => {
      s.closed = { code: event.code, reason: event.reason };
      record.sockets[name].closed = s.closed;
      resolve(s.closed);
    }),
  );
  socket.addEventListener("error", () => {});
  return s;
}

async function next(s, what) {
  await until(`${s.label}: ${what}`, FRAME_MS, () => s.frames.length > s.read || s.closed);
  if (s.frames.length > s.read) return s.frames[s.read++].frame;
  throw new Error(`${s.label} closed ${JSON.stringify(s.closed)} before ${what}`);
}

// The frames of an answer: `count` of them, then nothing for a quiet while.
async function answer(s, count, what) {
  const frames = [];
  for (let i = 0; i < count; i++) frames.push(await next(s, `${what}, frame ${i + 1} of ${count}`));
  await sleep(QUIET_MS);
  const extra = s.frames.slice(s.read).map((f) => f.frame);
  return { frames, extra };
}

function send(s, frame) {
  s.socket.send(JSON.stringify(frame));
}

async function hangUp(s) {
  s.socket.close();
  await Promise.race([s.closedPromise, sleep(5_000)]);
}

async function http(method, route, body) {
  const res = await fetch(`${base}${route}`, {
    method,
    headers: { Authorization: `Bearer ${token}`, "content-type": "text/plain; charset=utf-8" },
    body,
    signal: AbortSignal.timeout(HTTP_MS),
  });
  const text = await res.text();
  let data = null;
  try {
    // An NDJSON stream is read by its first line, the meta event.
    data = JSON.parse(text.split("\n")[0]);
  } catch {
    // Kept as text.
  }
  record.http.push({ atMs: since(), method, route, body, status: res.status, data, text: data ? undefined : text });
  return { status: res.status, data };
}

const fsRoute = (query = {}) => {
  const params = new URLSearchParams(query).toString();
  return `/api/fs/${DOC}${params ? `?${params}` : ""}`;
};

const HELLO = { type: "hello" };
const QUIET_CONFLICT = { type: "conflict", active: false };
const isEpoch = (value) => typeof value === "string" && /^[0-9a-f]{32}$/.test(value);
const appendChange = (at, insert, after = 1) => [at, [0, insert], after];

// ---- the scenario -------------------------------------------------------

async function sameObject() {
  log("phase: one session object");
  const writer = dial("first-attach");
  const first = await answer(writer, 2, "the first attach");
  const snapshot = first.frames[1];
  check("a first attach answers hello, then a snapshot alone", same(first.frames[0], HELLO) && snapshot?.type === "snapshot" && first.extra.length === 0, first);
  check("the snapshot is the file at version 0", snapshot.version === 0 && snapshot.doc === SEED && snapshot.dirty === false, snapshot);
  check("the snapshot names its session object by 128 bits of hex", isEpoch(snapshot.epoch), snapshot.epoch);
  const epoch = snapshot.epoch;
  let diskToken = snapshot.mtime_ns;

  // A push that names the object.
  const typed = [{ clientID: PUSH_CLIENT, changes: appendChange(5, "x") }];
  send(writer, { type: "push", version: 0, epoch, updates: typed });
  const pushed = await answer(writer, 2, "the push's echo and acknowledgement");
  check("the push's echo names the object", same(pushed.frames[0], { type: "updates", version: 0, epoch, updates: typed }), pushed.frames[0]);
  check("the push's acknowledgement names the object", same(pushed.frames[1], { type: "push-ok", version: 1, epoch }), pushed.frames[1]);
  const flushed = await next(writer, "the flush of the pushed edit");
  check("the edit is flushed to disk", flushed.type === "flush" && flushed.dirty === false && fs.readFileSync(path.join(workspaceDir, DOC), "utf8") === "hellox\n", flushed);
  diskToken = flushed.mtime_ns;
  const cleanFlush = { type: "flush", dirty: false, mtime_ns: diskToken, size: 7 };

  // A stale push is answered, not refused, and names the object too.
  send(writer, { type: "push", version: 0, epoch, updates: typed });
  check("a stale push's answer names the object", same(await next(writer, "push-stale"), { type: "push-stale", version: 1, epoch }));

  // A resume that names no object: the previous release's answers.
  const unnamedCurrent = dial("resume-unnamed-current", { version: "1" });
  const unnamed = await answer(unnamedCurrent, 3, "a current resume that names no object");
  check(
    "a current resume that names no object gets hello, conflict, flush and no updates frame",
    same(unnamed.frames, [HELLO, QUIET_CONFLICT, cleanFlush]) && unnamed.extra.length === 0,
    unnamed,
  );
  await hangUp(unnamedCurrent);
  const unnamedBehind = dial("resume-unnamed-behind", { version: "0" });
  const behind = await answer(unnamedBehind, 4, "a resume one behind that names no object");
  check(
    "a resume one behind that names no object gets the missed update",
    same(behind.frames, [HELLO, { type: "updates", version: 0, epoch, updates: typed }, QUIET_CONFLICT, cleanFlush]) && behind.extra.length === 0,
    behind,
  );
  await hangUp(unnamedBehind);

  // A resume that names the object: it opens with an updates frame.
  const namedCurrent = dial("resume-named-current", { version: "1", epoch });
  const named = await answer(namedCurrent, 4, "a current resume that names the object");
  check(
    "a current resume that names the object opens with an empty updates frame",
    same(named.frames, [HELLO, { type: "updates", version: 1, epoch, updates: [] }, QUIET_CONFLICT, cleanFlush]) && named.extra.length === 0,
    named,
  );
  await hangUp(namedCurrent);
  const namedBehind = dial("resume-named-behind", { version: "0", epoch });
  const caughtUp = await answer(namedBehind, 4, "a resume one behind that names the object");
  check(
    "a resume one behind that names the object opens with the missed update",
    same(caughtUp.frames, [HELLO, { type: "updates", version: 0, epoch, updates: typed }, QUIET_CONFLICT, cleanFlush]) && caughtUp.extra.length === 0,
    caughtUp,
  );
  await hangUp(namedBehind);

  // A resume that names another object, at a version inside this one's log.
  const stranger = dial("resume-another-object", { version: "1", epoch: NO_OBJECT });
  const refusedResume = await answer(stranger, 2, "a resume that names another object");
  check(
    "a resume that names another object gets a snapshot of this one",
    same(refusedResume.frames[0], HELLO) && refusedResume.frames[1]?.type === "snapshot" && refusedResume.frames[1].epoch === epoch &&
      refusedResume.frames[1].version === 1 && refusedResume.frames[1].doc === "hellox\n" && refusedResume.extra.length === 0,
    refusedResume,
  );

  // A push that names another object, at this object's current version.
  send(stranger, { type: "push", version: 1, epoch: NO_OBJECT, updates: [{ clientID: PUSH_CLIENT, changes: appendChange(6, "?") }] });
  const refusal = await next(stranger, "the refusal of a push that names another object");
  await Promise.race([stranger.closedPromise, sleep(FRAME_MS)]);
  check("a push that names another object is refused with its own reason", refusal.type === "error" && refusal.reason === "wrong-epoch", refusal);
  check("the refusing socket is closed for policy", stranger.closed?.code === 1008 && stranger.closed?.reason === "wrong-epoch", stranger.closed);

  // The HTTP read carries the id beside the version, both ways it is read.
  const read = await http("GET", fsRoute());
  check("the read names the object beside the version", read.status === 200 && read.data?.authority_version === 1 && read.data?.authority_epoch === epoch && read.data?.content === "hellox\n", read);
  const stream = await http("GET", fsRoute({ stream: "1" }));
  check("the streamed read's meta names the object beside the version", stream.status === 200 && stream.data?.type === "meta" && stream.data?.authority_version === 1 && stream.data?.authority_epoch === epoch, stream);

  // The HTTP write: another object's id is the write conflict whatever the
  // version and the token say, and nothing is applied.
  const current = { expected_mtime_ns: diskToken, authority_version: "1" };
  const refusedWrite = await http("PUT", fsRoute({ ...current, authority_epoch: NO_OBJECT }), "refused\n");
  check(
    "a write that names another object is the write conflict and names this one",
    refusedWrite.status === 409 && refusedWrite.data?.code === "write_conflict" && refusedWrite.data?.current_authority_epoch === epoch &&
      refusedWrite.data?.current_authority_version === 1 && refusedWrite.data?.current_mtime_ns === diskToken,
    refusedWrite,
  );
  await sleep(QUIET_MS);
  check("the refused push and the refused write reached no attachment", writer.frames.length === writer.read, writer.frames.slice(writer.read));
  const equalWrite = await http("PUT", fsRoute({ ...current, authority_epoch: NO_OBJECT }), "hellox\n");
  check("equal text passes whatever object it names", equalWrite.status === 200 && equalWrite.data?.authority_epoch === epoch, equalWrite);
  const written = await http("PUT", fsRoute({ ...current, authority_epoch: epoch }), "hellox!\n");
  check("a write that names this object is accepted and answers with it", written.status === 200 && written.data?.authority_version === 2 && written.data?.authority_epoch === epoch, written);
  const fanned = await next(writer, "the accepted write's update");
  check(
    "the accepted write reaches the attachment as one update of this object",
    fanned.type === "updates" && fanned.version === 1 && fanned.epoch === epoch && fanned.updates?.length === 1 && fanned.updates[0].clientID === "$http",
    fanned,
  );
  check("the file holds the accepted write", fs.readFileSync(path.join(workspaceDir, DOC), "utf8") === "hellox!\n");
  await hangUp(writer);
  return { epoch, version: 2 };
}

async function anotherObject(old) {
  log("phase: another session object");
  record.firstStop = await stopServer();
  await startServer();

  // No object holds the path yet: the id is compared with nothing and the
  // disk token decides, against a write and for one.
  const diskToken = String(fs.statSync(path.join(workspaceDir, DOC), { bigint: true }).mtimeNs);
  const staleToken = await http("PUT", fsRoute({ expected_mtime_ns: "1", authority_version: String(old.version), authority_epoch: old.epoch }), "nope\n");
  check("with no session a write is refused by its disk token, and the refusal names no object", staleToken.status === 409 && staleToken.data?.current_authority_epoch === undefined, staleToken);
  const diskWrite = await http("PUT", fsRoute({ expected_mtime_ns: diskToken, authority_version: String(old.version), authority_epoch: old.epoch }), "base\n");
  check("with no session a write that names the old object is judged by its disk token", diskWrite.status === 200 && diskWrite.data?.authority_epoch === undefined, diskWrite);

  const fresh = dial("after-restart");
  const first = await answer(fresh, 2, "the first attach after the restart");
  const snapshot = first.frames[1];
  check("the path's new session starts from the file at version 0", snapshot?.type === "snapshot" && snapshot.version === 0 && snapshot.doc === "base\n", first);
  check("the new session object has an id of its own", isEpoch(snapshot.epoch) && snapshot.epoch !== old.epoch, { old: old.epoch, now: snapshot.epoch });
  const epoch = snapshot.epoch;
  const cleanFlush = { type: "flush", dirty: false, mtime_ns: snapshot.mtime_ns, size: 5 };

  // Version 0 is inside the new object's log, so a resume that names no
  // object is answered incrementally, as the previous release answers it.
  const unnamed = dial("resume-unnamed-after-restart", { version: "0" });
  const incremental = await answer(unnamed, 3, "a resume that names no object");
  check("a resume that names no object is answered by number alone", same(incremental.frames, [HELLO, QUIET_CONFLICT, cleanFlush]) && incremental.extra.length === 0, incremental);
  await hangUp(unnamed);

  // The same resume naming the object its version was read from.
  const stale = dial("resume-old-object", { version: "0", epoch: old.epoch });
  const answered = await answer(stale, 2, "a resume that names the old object");
  check(
    "a resume that names the old object gets a snapshot of the new one at the same number",
    same(answered.frames[0], HELLO) && answered.frames[1]?.type === "snapshot" && answered.frames[1].epoch === epoch &&
      answered.frames[1].version === 0 && answered.frames[1].doc === "base\n" && answered.extra.length === 0,
    answered,
  );

  // A push at the held version, naming the object it was read from.
  send(stale, { type: "push", version: 0, epoch: old.epoch, updates: [{ clientID: PUSH_CLIENT, changes: appendChange(4, "Z") }] });
  const refusal = await next(stale, "the refusal of a push that names the old object");
  await Promise.race([stale.closedPromise, sleep(FRAME_MS)]);
  check("a push that names the old object is refused", refusal.type === "error" && refusal.reason === "wrong-epoch" && stale.closed?.code === 1008, { refusal, closed: stale.closed });

  // A write with the new object's version and token, naming the old object.
  const refusedWrite = await http("PUT", fsRoute({ expected_mtime_ns: snapshot.mtime_ns, authority_version: "0", authority_epoch: old.epoch }), "stale\n");
  check(
    "a write that names the old object is the write conflict and names the new one",
    refusedWrite.status === 409 && refusedWrite.data?.code === "write_conflict" && refusedWrite.data?.current_authority_epoch === epoch && refusedWrite.data?.current_authority_version === 0,
    refusedWrite,
  );
  await sleep(QUIET_MS);
  check("neither refusal reached the attachment", fresh.frames.length === fresh.read, fresh.frames.slice(fresh.read));
  const read = await http("GET", fsRoute());
  check("the new object's text and version are untouched", read.status === 200 && read.data?.content === "base\n" && read.data?.authority_version === 0 && read.data?.authority_epoch === epoch, read);
  check("the file is untouched", fs.readFileSync(path.join(workspaceDir, DOC), "utf8") === "base\n");

  // The retry the refusal's body allows: its version and its object.
  const retried = await http("PUT", fsRoute({ expected_mtime_ns: refusedWrite.data?.current_mtime_ns ?? "", authority_version: "0", authority_epoch: epoch }), "retried\n");
  check("a retry that names the new object is accepted", retried.status === 200 && retried.data?.authority_version === 1 && retried.data?.authority_epoch === epoch, retried);
  await hangUp(fresh);
}

let exitCode = 2;
try {
  for (const dir of [env.HOME, env.XDG_RUNTIME_DIR, env.CHAN_HOME, env.TMPDIR, path.dirname(path.join(workspaceDir, DOC))]) {
    fs.mkdirSync(dir, { recursive: true, mode: 0o700 });
  }
  fs.chmodSync(env.XDG_RUNTIME_DIR, 0o700);
  fs.writeFileSync(path.join(workspaceDir, DOC), SEED);
  const version = spawnSync(opts.chan, ["--version"], { env, encoding: "utf8", timeout: 10_000 });
  if (version.status !== 0) throw new Error(`chan --version exited ${version.status}: ${version.stderr}`);
  record.version = version.stdout.trim();
  log(`chan ${record.version}; work dir ${work}`);
  await startServer();
  try {
    const old = await sameObject();
    await anotherObject(old);
  } catch (error) {
    check("the scenario ran to its end", false, error.message);
  }
  exitCode = record.checks.every((c) => c.ok) ? 0 : 1;
} catch (error) {
  console.error(`doc-epoch-ws: ${redact(error.message)}`);
  exitCode = 2;
} finally {
  try {
    record.lastStop = await stopServer();
  } catch (error) {
    record.lastStop = { error: error.message };
  }
  record.elapsedMs = since();
  if (opts.out) {
    fs.writeFileSync(path.join(opts.out, "server.log"), `${redact(serverOutput.join("\n"))}\n`);
    fs.writeFileSync(path.join(opts.out, "doc-epoch-ws.json"), `${redact(JSON.stringify(record, null, 2))}\n`);
  }
  const failed = record.checks.filter((c) => !c.ok).map((c) => c.name);
  log(`${record.checks.length - failed.length}/${record.checks.length} checks passed${failed.length ? `; failed: ${failed.join("; ")}` : ""}`);
  try {
    if (exitCode === 0) removeWork();
    else log(`work dir kept at ${work}`);
  } catch (error) {
    console.error(`doc-epoch-ws: cleanup: ${error.message}`);
  }
}
process.exit(exitCode);
