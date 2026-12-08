// Hybrid Nav in a workspace window that shows a tmux pane beside a file tab
// its live document session holds. tmux owns such a window's layout, so
// Enter keeps the layout and sends tmux what the draft staged, and Escape
// sends nothing; either way the file tab is the one the layout holds, so an
// edit another page makes during the mode stays in it.
//
// tmux control mode is off by default, and a tmux window is minted into the
// library's window registry, which the suite's `chan serve` does not list,
// so the check runs its own `chan devserver` with `terminal.tmux.enabled`
// set and turns a workspace of its own on there. A terminal in that
// workspace's window T runs `tmux -CC`; the tmux window it mints for the
// workspace (window W, found in the library's window list) opens on its tmux
// pane, and the check opens a document in W beside it, attached to its live
// session; a peer window of the workspace holds the same document. W enters
// Hybrid Nav and stages a split, which the draft must show as a new tmux
// pane; the peer types a marker, which W's draft must show in the document's
// editor with no unsaved dot. Escape must leave tmux with one pane and the
// document with the marker once and no unsaved dot, the file holding exactly
// that text. W enters again, stages a split, the peer types a second marker,
// and Enter must have tmux split the window, W draw two panes, and the
// document keep both markers once with no unsaved dot. The tab must then be
// the live one: a marker the peer types after Enter shows in W and one W
// types reaches the peer and the file, each once. No page may log a console
// error or warning or a page error, or show a failure card.
//
// Skips when tmux is not installed.

import { execFileSync } from "node:child_process";
import { lstatSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { fetchWindows, killChild, spawnDevserver } from "../lib/launcher-devserver.mjs";
import {
  check, consoleRecord, count, endMode, enterMode, openInPane, openWindow, press, readFileTab, readPanes, shellFor,
  svelteDevBundle, typeAtLineEnd, until, waitFile, waitLayoutSaved, waitTabText,
} from "../lib/hybrid-nav-files.mjs";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { openAttachedTerminal, TERMINAL_SURFACE } from "../lib/terminal-attach.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const SOCKET = `chan-smoke-366-${RUN}`;
const SESSION = "smoke366";

function tmux(...args) {
  return execFileSync("tmux", ["-L", SOCKET, ...args], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
}

function tmuxInstalled() {
  try {
    execFileSync("tmux", ["-V"], { stdio: "ignore" });
    return true;
  } catch {
    return false;
  }
}

const tmuxPaneCount = () => tmux("list-panes", "-t", `${SESSION}:0`, "-F", "#{pane_id}").split("\n").filter(Boolean).length;

/// The control socket of the devserver's workspace tenant. A devserver
/// tenant binds a socket of a stable name (`chan-control-s<hash>.sock`) in
/// the runtime directory, not the pid-scoped one `chan serve` binds, so the
/// check asks each control socket made since the devserver started whether
/// it addresses `windowId`.
async function tenantSocket(ctx, windowId, cwd, since) {
  const uid = process.getuid?.();
  const dirs = [process.env.XDG_RUNTIME_DIR, uid === undefined ? null : `/tmp/chan-control-${uid}`].filter(Boolean);
  const candidates = () => dirs.flatMap((dir) => {
    try {
      return readdirSync(dir)
        .filter((name) => name.startsWith("chan-control-") && name.endsWith(".sock"))
        .map((name) => join(dir, name))
        .filter((path) => {
          try {
            const meta = lstatSync(path);
            return meta.isSocket() && meta.mtimeMs >= since - 2_000;
          } catch {
            return false;
          }
        });
    } catch {
      return [];
    }
  });
  return until("the workspace tenant's control socket", 30_000, async () => {
    for (const path of candidates()) {
      try {
        await ctx.exec(ctx.chanBin, ["shell", "pane", "list", "--window", windowId, "--json"], {
          cwd,
          env: { ...process.env, CHAN_CONTROL_SOCKET: path, CHAN_WINDOW_ID: windowId, CHAN_WORKSPACE_PATH: cwd },
          timeout: 10_000,
        });
        return path;
      } catch {
        // Not this tenant's, or the window is not addressable yet.
      }
    }
    return null;
  }, () => ({ dirs, candidates: candidates().map((path) => basename(path)) }));
}

/// Wait until the devserver can address `windowId`.
async function waitLive(shell, windowId) {
  await until(`window ${windowId} addressable`, 30_000, async () => {
    await shell(["pane", "list", "--window", windowId, "--json"]);
    return true;
  });
}

async function devserverApi(origin, token, method, path, body) {
  const response = await fetch(`${origin}${path}`, {
    method,
    headers: { Authorization: `Bearer ${token}`, ...(body ? { "content-type": "application/json" } : {}) },
    body: body ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(120_000),
  });
  if (!response.ok) throw new Error(`${method} ${path} answered ${response.status}: ${(await response.text()).slice(0, 300)}`);
  return response.status === 204 ? null : response.json();
}

/// The URL of a window of a tenant whose row names `prefix` and `token`.
function windowUrl(origin, prefix, token, windowId) {
  const url = new URL(`/${String(prefix).replace(/^\/+|\/+$/g, "")}/`, origin);
  url.searchParams.set("t", token);
  url.searchParams.set("w", windowId);
  return url.href;
}

export default {
  name: "hybrid-nav-one-tab-tmux",
  async run(ctx) {
    if (!tmuxInstalled()) ctx.skip("tmux is not installed");
    const chanHome = mkdtempSync(join(tmpdir(), "chan-hn366-home-"));
    const workspace = mkdtempSync(join(tmpdir(), "chan-hn366-ws-"));
    const left = "left.md";
    const leftFile = join(workspace, left);
    const head = `left ${RUN}`;
    const tail = "\n\nleft body line\n";
    writeFileSync(leftFile, `${head}${tail}`);
    execFileSync(ctx.chanBin, ["config", "set", "terminal.tmux.enabled", "true"], { env: { ...process.env, CHAN_HOME: chanHome }, stdio: "ignore" });
    const startedAt = Date.now();
    const devserver = spawnDevserver(ctx.chanBin, chanHome);
    const record = consoleRecord();
    const pages = [];
    const steps = [];
    const result = { steps, readings: {} };
    let w = null;
    let peer = null;
    let t = null;
    const step = (label) => {
      steps.push(label);
      ctx.mark(`366:${label}`);
    };
    try {
      step("a devserver with tmux on and the workspace on");
      const launchUrl = await devserver.url;
      const origin = new URL(launchUrl).origin;
      const token = new URL(launchUrl).searchParams.get("t");
      check(token, "the devserver's launch URL carries no token");
      await devserverApi(origin, token, "POST", "/api/devserver/workspaces", { path: workspace });
      const rowOf = (rows) => (Array.isArray(rows) ? rows : []).find((r) => r.path === workspace || r.label === basename(workspace)) ?? null;
      const tenant = await until("the workspace running on the devserver", 120_000, async () => {
        const row = rowOf(await devserverApi(origin, token, "GET", "/api/devserver/workspaces"));
        return row?.status === "running" && row.prefix && row.token ? row : null;
      }, async () => maskTokens(JSON.stringify(await devserverApi(origin, token, "GET", "/api/devserver/workspaces").catch((e) => e.message))));
      try { tmux("kill-server"); } catch {}

      step("tmux -CC in window T");
      const tWin = `hn1tab-366-t-${RUN}`;
      t = await openWindow({ ...ctx, waitWindowLive: async () => {} }, record, { serverUrl: windowUrl(origin, tenant.prefix, tenant.token, tWin), windowId: tWin, label: "T", live: false });
      pages.push(["T", t.page]);
      const controlSocket = await tenantSocket(ctx, tWin, workspace, startedAt);
      result.readings.controlSocket = basename(controlSocket);
      const own = { ...ctx, workspaceDir: workspace, controlSocket, waitWindowLive: async () => {} };
      const tShell = shellFor(own, tWin);
      const name = `hn366-${RUN}`;
      await openAttachedTerminal(own, t.page, (args) => tShell(["terminal", ...args]), tWin, name);
      await tShell(["terminal", "write", "--tab-name", name, `tmux -L ${SOCKET} -f /dev/null -CC new-session -s ${SESSION}\n`]);
      const row = await until("the tmux window's row", 60_000, async () => {
        const rows = await fetchWindows(origin, token);
        return rows.find((r) => r.tmux && !r.tmux.control) ?? null;
      }, async () => maskTokens(JSON.stringify((await fetchWindows(origin, token).catch((e) => [{ error: e.message }])).map((r) => ({ id: r.window_id, kind: r.kind, label: r.label, prefix: r.prefix, tmux: r.tmux ?? null, error: r.error })))));
      const wWin = row.window_id;
      result.readings.tmuxRow = { id: wWin, kind: row.kind, label: row.label, prefix: row.prefix, workspacePrefix: tenant.prefix };

      step("open the tmux window and a document in it");
      w = await openWindow(own, record, { serverUrl: windowUrl(origin, row.prefix || tenant.prefix, row.token || tenant.token, wWin), windowId: wWin, label: "W", live: false });
      pages.push(["W", w.page]);
      const wShell = shellFor(own, wWin);
      await until("W's attached tmux pane", 60_000, () => w.page.evaluate((surface) => {
        const box = document.querySelector(`.terminal-tab.active ${surface}`)?.getBoundingClientRect();
        return !!box && box.width > 0 && box.height > 0;
      }, TERMINAL_SURFACE), () => readPanes(w.page));
      await waitLive(wShell, wWin);
      check(tmuxPaneCount() === 1, `tmux starts with ${tmuxPaneCount()} panes`);
      const wPanes = await readPanes(w.page);
      result.readings.beforeOpen = wPanes;
      check(wPanes.panes.length === 1, `W does not draw one pane for its tmux pane: ${JSON.stringify(wPanes)}`);
      // `cs open` into a tmux window is queued and has shown nothing; the
      // reading keeps what it did, and the document is then opened as a person
      // would, from the Files browser.
      const openedBy = await openInPane(w.page, w.traffic, wShell, wWin, wPanes.panes[0].id, left, `${head}${tail}`).then(() => "cs open", async (error) => {
        result.readings.csOpen = { error: error.message.slice(0, 1_500), frames: w.traffic.traffic.opens };
        const since = Date.now();
        await showFiles(w.page);
        await openFileTab(w.page, left);
        await waitTabText(w.page, left, `${head}${tail}`, "the document opened from the Files browser");
        await until("the document's session snapshot", 20_000, () => w.traffic.snapshotFor(left, since), () => w.traffic.summary(left));
        return "files browser";
      });
      result.readings.openedBy = openedBy;
      result.readings.opened = await readPanes(w.page);
      // A tmux window's layout is tmux's; where the server keeps none for it,
      // the reading says so and the mode begins anyway.
      result.readings.layoutSaved = await waitLayoutSaved(w.page, wWin, [left], 1).then(() => true, (e) => e.message);
      result.svelteDevBundle = await svelteDevBundle(w.page);
      result.readings.opened = await readPanes(w.page);
      const peerWin = `hn1tab-366-peer-${RUN}`;
      peer = await openWindow(own, record, { serverUrl: windowUrl(origin, tenant.prefix, tenant.token, peerWin), windowId: peerWin, label: "peer", live: false });
      pages.push(["peer", peer.page]);
      const peerShell = shellFor(own, peerWin);
      await waitLive(peerShell, peerWin);
      await openInPane(peer.page, peer.traffic, peerShell, peerWin, null, left, `${head}${tail}`);
      await record.assertClean(pages, "after opening");

      const markers = [];
      const text = () => `${head}${markers.map((m) => ` ${m}`).join("")}${tail}`;
      const peerTypes = async (marker) => {
        await typeAtLineEnd(peer.page, left, 1, ` ${marker}`);
        markers.push(marker);
        await waitTabText(peer.page, left, text(), `the peer's own ${marker}`, { timeoutMs: 10_000 });
      };
      const assertOnce = (reading, where) => {
        for (const marker of markers) {
          check(count(reading.doc, marker) === 1 && count(reading.drawn, marker) === 1, `${where}: ${marker} is not drawn once: ${JSON.stringify(reading)}`);
        }
      };
      const stageSplit = async () => {
        await press(w.page, "/");
        return until("the draft's staged tmux pane", 5_000, async () => {
          const read = await readPanes(w.page);
          return read.panes.length === 2 && read.panes.some((p) => p.preview === "New tmux pane") ? read : null;
        }, () => readPanes(w.page));
      };

      step("Escape");
      await enterMode(w.page);
      result.readings.stagedEscape = await stageSplit();
      await peerTypes(`M1x${RUN}`);
      const inDraft1 = await waitTabText(w.page, left, text(), "the peer's first marker in W's draft");
      check(inDraft1.mode && !inDraft1.stale, `the first marker came in outside a fresh mode: ${JSON.stringify(inDraft1)}`);
      assertOnce(inDraft1, "W's draft");
      await endMode(w.page, "Escape");
      const escaped = await waitTabText(w.page, left, text(), "the first marker after Escape");
      check(escaped.shown && escaped.visible, `the document after Escape: ${JSON.stringify(escaped)}`);
      assertOnce(escaped, "after Escape");
      check(tmuxPaneCount() === 1, `Escape split tmux: ${tmuxPaneCount()} panes`);
      await waitFile(leftFile, text(), "the first marker in the file");
      await ctx.shot("366-after-escape", w.page);
      await record.assertClean(pages, "after Escape");

      step("Enter");
      await enterMode(w.page);
      result.readings.stagedEnter = await stageSplit();
      await peerTypes(`M2x${RUN}`);
      const inDraft2 = await waitTabText(w.page, left, text(), "the peer's second marker in W's draft");
      assertOnce(inDraft2, "W's draft");
      await endMode(w.page, "Enter");
      await until("tmux and W with two panes", 30_000, async () => tmuxPaneCount() === 2 && (await readPanes(w.page)).panes.length === 2, async () => ({ tmux: tmuxPaneCount(), page: await readPanes(w.page) }));
      result.readings.committed = await readPanes(w.page);
      const entered = await until("the document after Enter", 20_000, async () => {
        const read = await readFileTab(w.page, left);
        return read.strips === 1 && read.doc === text() && !read.dirty ? read : null;
      }, () => readFileTab(w.page, left));
      assertOnce(entered, "after Enter");
      result.readings.entered = entered;
      await waitFile(leftFile, text(), "both markers in the file");
      await ctx.shot("366-after-enter", w.page);
      await record.assertClean(pages, "after Enter");

      step("the committed tab is the live one");
      await peerTypes(`M3x${RUN}`);
      assertOnce(await waitTabText(w.page, left, text(), "the peer's third marker in W after Enter"), "W after Enter");
      await typeAtLineEnd(w.page, left, 1, ` M4x${RUN}`);
      markers.push(`M4x${RUN}`);
      assertOnce(await waitTabText(peer.page, left, text(), "W's own marker at the peer"), "the peer");
      await waitFile(leftFile, text(), "W's own marker in the file");
      check(w.traffic.putsFor(left) === 0, `W wrote by the file route: ${JSON.stringify(w.traffic.traffic.puts)}`);
      await record.assertClean(pages, "at the end");
      result.markers = markers;
      result.allowedConsole = record.allowed.length;
      result.traffic = { W: w.traffic.summary(left), peer: peer.traffic.summary(left) };
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`366-failure-${label}`, page).catch(() => {});
      }
      let panes = null;
      try { panes = tmux("list-panes", "-a", "-F", "#{session_name}:#{window_index} #{pane_id} #{pane_width}x#{pane_height}"); } catch (e) { panes = String(e?.message ?? e); }
      error.smokeDetails = {
        ...result,
        console: record.entries,
        http: record.http,
        tmuxPanes: panes,
        page: w ? await readPanes(w.page).catch((e) => String(e)) : null,
        left: w ? await readFileTab(w.page, left).catch((e) => String(e)) : null,
        file: (() => { try { return readFileSync(leftFile, "utf8"); } catch (e) { return String(e); } })(),
        devserverLog: devserver.lines().slice(-80),
      };
      throw error;
    } finally {
      for (const [, page] of pages) {
        if (!page.isClosed()) await page.close().catch(() => {});
      }
      for (const window of [w, peer, t]) await window?.traffic.detach();
      try { tmux("kill-server"); } catch {}
      await killChild(devserver.child);
      rmSync(chanHome, { recursive: true, force: true });
      rmSync(workspace, { recursive: true, force: true });
    }
  },
};
