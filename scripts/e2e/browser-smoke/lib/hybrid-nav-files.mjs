// Helpers for the checks that drive file tabs through Hybrid Nav: windows of
// their own opened on files the check writes, the page's document-session and
// file-route traffic by path, what a file tab shows wherever the window draws
// it (the pane whose strip holds it, its editor's text, its unsaved dot, its
// find bar), and every console error, console warning, page error and failure
// card any of the check's pages showed.
//
// A file tab is found by its strip tab, whose title is the file's path, and
// its editor is the one editor in that tab's pane: the checks keep one file
// tab per pane, and `readFileTab` reports how many editors the pane holds so
// a pane with two cannot be misread. In Hybrid Nav the window draws the
// draft, so the strip and the editor read there are the ones the draft holds;
// the editor is kept mounted under the preview and its text is still read.

import { readFileSync } from "node:fs";
import { maskTokens } from "./token-mask.mjs";

export const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

export function check(condition, message) {
  if (!condition) throw new Error(message);
}

export function count(text, needle) {
  return typeof text === "string" ? text.split(needle).length - 1 : 0;
}

/// Poll `probe` until it answers a truthy value. On the deadline the error
/// names `label` and what `describe` reads then.
export async function until(label, timeoutMs, probe, describe = null) {
  const deadline = Date.now() + timeoutMs;
  let lastError = null;
  for (;;) {
    try {
      const value = await probe();
      if (value) return value;
      lastError = null;
    } catch (error) {
      lastError = error;
    }
    if (Date.now() > deadline) {
      let state = "";
      if (describe) {
        try {
          state = `; ${JSON.stringify(await describe())}`;
        } catch (error) {
          state = `; describe failed: ${error?.message ?? error}`;
        }
      }
      throw new Error(`timed out after ${timeoutMs}ms waiting for ${label}${lastError ? ` (${lastError.message})` : ""}${state}`);
    }
    await sleep(150);
  }
}

/// Every console error and warning, page error and failure card of the
/// check's pages. A production bundle drops Svelte's dev-only warnings
/// (`state_proxy_equality_mismatch`, the ownership ones), so a clean record
/// says nothing of them unless `svelteDevBundle` answered true.
///
/// One console error is answered here and not counted: the refusal a page's
/// boot gets from `POST /api/library/command-capabilities` (404 from `chan
/// serve`, which does not mount it, 403 from a devserver's workspace tenant),
/// which every page of the suite logs whatever it does. It is matched by the
/// resource the message names and kept in `allowed`; every 4xx and 5xx
/// answer the pages got is kept in `http`.
export function consoleRecord() {
  const entries = [];
  const allowed = [];
  const http = [];
  return {
    entries,
    allowed,
    http,
    watch(page, label) {
      page.on("response", (response) => {
        if (response.status() < 400 || http.length >= 200) return;
        let path = response.url();
        try { path = new URL(response.url()).pathname; } catch {}
        http.push({ page: label, status: response.status(), method: response.request().method(), path, at: new Date().toISOString() });
      });
      page.on("console", (message) => {
        const type = message.type();
        if (type !== "error" && type !== "warn" && type !== "warning" && type !== "assert") return;
        const text = maskTokens(message.text()).slice(0, 2_000);
        let resource = "";
        try { resource = new URL(message.location()?.url ?? "").pathname; } catch {}
        if (type === "error" && /status of 40[34]\b/.test(text) && resource.endsWith("/api/library/command-capabilities")) {
          allowed.push({ page: label, text, resource });
          return;
        }
        entries.push({ page: label, type, text, resource, at: new Date().toISOString() });
      });
      page.on("pageerror", (error) => {
        entries.push({ page: label, type: "pageerror", text: maskTokens(error?.stack ?? String(error)).slice(0, 4_000), at: new Date().toISOString() });
      });
    },
    async assertClean(pages, stage) {
      const cards = [];
      for (const [label, page] of pages) {
        if (page.isClosed()) continue;
        const failed = await page.evaluate(() => [...document.querySelectorAll(".pane-failed")].map((el) => el.textContent.replace(/\s+/g, " ").trim().slice(0, 500)));
        for (const text of failed) cards.push({ page: label, text });
      }
      if (entries.length || cards.length) {
        throw new Error(`${stage}: the pages logged ${entries.length} console error(s), warning(s) or page error(s) and show ${cards.length} failure card(s): ${JSON.stringify({ entries: entries.slice(0, 20), cards, http: http.slice(-20) })}`);
      }
    },
  };
}

/// Whether a script the page loaded carries Svelte's dev-only warning text.
/// Only a dev bundle can print `state_proxy_equality_mismatch`.
export async function svelteDevBundle(page) {
  return page.evaluate(async () => {
    const urls = new Set(performance.getEntriesByType("resource")
      .filter((entry) => /\.m?js(\?|$)/.test(new URL(entry.name).pathname))
      .map((entry) => entry.name));
    for (const script of document.querySelectorAll("script[src]")) urls.add(script.src);
    for (const url of urls) {
      try {
        const text = await (await fetch(url)).text();
        if (text.includes("[svelte] state_proxy_equality_mismatch")) return true;
      } catch {
        // An asset the page could not fetch again says nothing either way.
      }
    }
    return false;
  });
}

/// Record the page's document sockets and their frames by path, its classic
/// writes (`PUT /api/fs/<path>`) and resolve requests, and every `open_file`
/// command any of its sockets received.
export async function recordTraffic(page) {
  const traffic = { sockets: [], frames: [], puts: [], resolves: [], opens: [] };
  const sockets = new Map();
  const cdp = await page.createCDPSession();
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    let parsed;
    try { parsed = new URL(url); } catch { return; }
    if (!parsed.pathname.endsWith("/api/doc/ws")) return;
    const row = { id: requestId, path: parsed.searchParams.get("path"), window: parsed.searchParams.get("w"), at: Date.now(), closedAt: null };
    sockets.set(requestId, row);
    traffic.sockets.push(row);
  });
  cdp.on("Network.webSocketClosed", ({ requestId }) => {
    const row = sockets.get(requestId);
    if (row) row.closedAt = Date.now();
  });
  const frame = (direction) => ({ requestId, response }) => {
    if (direction === "received" && traffic.opens.length < 50 && response.payloadData?.includes?.('"open_file"')) {
      traffic.opens.push({ at: Date.now(), payload: maskTokens(response.payloadData).slice(0, 500) });
    }
    const row = sockets.get(requestId);
    if (!row || traffic.frames.length >= 20_000) return;
    let type = null;
    try { type = JSON.parse(response.payloadData)?.type ?? null; } catch {}
    traffic.frames.push({ path: row.path, socket: requestId, direction, type, at: Date.now() });
  };
  cdp.on("Network.webSocketFrameSent", frame("sent"));
  cdp.on("Network.webSocketFrameReceived", frame("received"));
  await cdp.send("Network.enable");
  page.on("request", (request) => {
    let url;
    try { url = new URL(request.url()); } catch { return; }
    const at = url.pathname.indexOf("/api/fs/");
    if (request.method() === "PUT" && at >= 0) {
      traffic.puts.push({ path: decodeURIComponent(url.pathname.slice(at + "/api/fs/".length)), at: Date.now() });
    }
    if (request.method() === "POST" && url.pathname.endsWith("/api/session-conflicts/resolve")) {
      let body = null;
      try { body = JSON.parse(request.postData() ?? "null"); } catch {}
      traffic.resolves.push({ path: body?.path ?? null, action: body?.action ?? null, at: Date.now() });
    }
  });
  return {
    traffic,
    snapshotFor: (path, since = 0) => traffic.frames.some((f) => f.path === path && f.direction === "received" && f.type === "snapshot" && f.at >= since),
    putsFor: (path, since = 0) => traffic.puts.filter((p) => p.path === path && p.at >= since).length,
    socketsFor: (path, since = 0) => traffic.sockets.filter((s) => s.path === path && s.at >= since).length,
    summary(path) {
      const types = {};
      for (const f of traffic.frames) {
        if (f.path !== path) continue;
        const key = `${f.direction}:${f.type}`;
        types[key] = (types[key] ?? 0) + 1;
      }
      return { sockets: traffic.sockets.filter((s) => s.path === path).length, frames: types, puts: traffic.puts.filter((p) => p.path === path).length, resolves: traffic.resolves.filter((r) => r.path === path).length };
    },
    detach: () => cdp.detach().catch(() => {}),
  };
}

/// `chan shell` against the check's server, addressed to `windowId`.
export function shellFor(ctx, windowId, { controlSocket = ctx.controlSocket, cwd = ctx.workspaceDir } = {}) {
  return (args) => ctx.exec(ctx.chanBin, ["shell", ...args], {
    cwd,
    env: { ...process.env, CHAN_CONTROL_SOCKET: controlSocket, CHAN_WINDOW_ID: windowId, CHAN_WORKSPACE_PATH: cwd },
    timeout: 60_000,
  });
}

/// A page on a window of its own, its console recorded. `classic` turns the
/// page's document sessions off (`chan.docsync`), so its file tabs save by
/// the file route.
export async function openWindow(ctx, record, { serverUrl = ctx.serverUrl, windowId, label, classic = false, live = true }) {
  const page = await ctx.browser.newPage();
  record.watch(page, label);
  await page.setViewport({ width: 1400, height: 900 });
  if (classic) await page.evaluateOnNewDocument(() => localStorage.setItem("chan.docsync", "0"));
  const traffic = await recordTraffic(page);
  const url = new URL(serverUrl);
  url.searchParams.set("w", windowId);
  await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane", { timeout: 30_000 });
  if (live) await ctx.waitWindowLive(windowId);
  return { page, traffic, windowId, label };
}

/// What the window shows of the file tab at `path`: the pane whose strip
/// holds it, its unsaved dot, its editor's text, banners and find bar, and
/// whether Hybrid Nav is up and stale.
export function readFileTab(page, path) {
  return page.evaluate((wanted) => {
    const strips = [...document.querySelectorAll(".pane .tab")].filter((el) => el.getAttribute("title") === wanted);
    const out = {
      mode: !!document.querySelector(".app.pane-mode"),
      stale: !!document.querySelector(".pane-mode-stale-warning"),
      strips: strips.length,
    };
    const tab = strips[0];
    if (!tab) return out;
    const pane = tab.closest(".pane");
    out.paneId = pane?.getAttribute("data-pane-id") ?? null;
    out.selected = tab.classList.contains("active");
    out.dirty = !!tab.querySelector(".dirty.unsaved");
    const editors = [...(pane?.querySelectorAll(".editor-wrap .editor-tab") ?? [])];
    out.editors = editors.length;
    const editor = editors[0];
    if (!editor) return out;
    const content = editor.querySelector(".cm-content");
    const view = content?.cmTile?.root?.view;
    out.shown = editor.classList.contains("active");
    out.visible = getComputedStyle(editor).visibility === "visible";
    out.doc = view ? view.state.doc.toString() : null;
    out.drawn = content?.textContent ?? null;
    out.readOnly = view ? view.state.readOnly : null;
    out.focused = !!content && content.contains(document.activeElement);
    out.banners = [...editor.querySelectorAll(".recovery-banner-text")].map((el) => el.textContent.replace(/\s+/g, " ").trim());
    const bar = editor.querySelector(".find-bar");
    out.find = bar
      ? {
          query: bar.querySelector(".find-input")?.value ?? null,
          counter: bar.querySelector(".find-counter")?.textContent?.trim() ?? null,
          state: bar.querySelector(".find-state")?.textContent?.trim() ?? null,
        }
      : null;
    return out;
  }, path);
}

/// The panes the window draws, in document order, with each one's strip.
export function readPanes(page) {
  return page.evaluate(() => ({
    mode: !!document.querySelector(".app.pane-mode"),
    stale: document.querySelector(".pane-mode-stale-warning")?.textContent?.trim() ?? null,
    activeInEditor: !!document.activeElement?.closest?.(".cm-content"),
    focused: document.querySelector(".pane.focused")?.getAttribute("data-pane-id") ?? null,
    status: document.querySelector(".status-msg")?.textContent?.trim() ?? null,
    panes: [...document.querySelectorAll(".pane")].map((pane) => ({
      id: pane.getAttribute("data-pane-id"),
      tabs: [...pane.querySelectorAll(".tab")].map((tab) => tab.getAttribute("title") ?? tab.getAttribute("aria-label") ?? tab.textContent.trim()),
      preview: pane.querySelector(".pane-mode-title")?.textContent?.trim() ?? null,
    })),
    failed: document.querySelectorAll(".pane-failed").length,
  }));
}

/// Put the caret at the end of `line` in the editor of the file tab at
/// `path`, focus that editor, and type `text` with the page's keyboard.
export async function typeAtLineEnd(page, path, line, text) {
  await page.bringToFront();
  const placed = await page.evaluate((wanted, at) => {
    const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const view = tab?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content")?.cmTile?.root?.view;
    if (!view) return false;
    view.dispatch({ selection: { anchor: view.state.doc.line(at).to } });
    view.focus();
    return true;
  }, path, line);
  check(placed, `no editor holds ${path} to type into`);
  await sleep(150);
  await page.keyboard.type(text);
}

/// Focus the editor of the file tab at `path` without typing.
export async function focusEditor(page, path) {
  await page.bringToFront();
  const focused = await page.evaluate((wanted) => {
    const tab = [...document.querySelectorAll(".pane .tab")].find((el) => el.getAttribute("title") === wanted);
    const content = tab?.closest(".pane")?.querySelector(".editor-wrap .editor-tab .cm-content");
    const view = content?.cmTile?.root?.view;
    if (!view) return false;
    view.focus();
    // `view.hasFocus` also asks `document.hasFocus()`, which a headless
    // page need not answer true; the keyboard follows the active element.
    return content.contains(document.activeElement);
  }, path);
  check(focused, `the editor of ${path} did not take the keyboard`);
}

export function dispatchCommand(page, name) {
  return page.evaluate((command) => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: command } })), name);
}

/// Enter Hybrid Nav and answer whether the keyboard was in an editor then.
export async function enterMode(page) {
  await page.bringToFront();
  const activeInEditor = await page.evaluate(() => !!document.activeElement?.closest?.(".cm-content"));
  await dispatchCommand(page, "app.pane.mode");
  await page.waitForSelector(".app.pane-mode", { timeout: 10_000 });
  return { activeInEditor };
}

export async function press(page, key) {
  await page.bringToFront();
  await page.keyboard.press(key);
  await sleep(150);
}

/// Press Escape or Enter and wait for Hybrid Nav to end.
export async function endMode(page, key) {
  await press(page, key);
  await page.waitForSelector(".app.pane-mode", { hidden: true, timeout: 10_000 }).catch(async (error) => {
    throw new Error(`${key} did not end Hybrid Nav: ${JSON.stringify(await readPanes(page))}`, { cause: error });
  });
}

/// Open the strip tab's menu of the file tab at `path` with a right click
/// and click the row whose label is `row`. Answers the rows the menu showed.
export async function tabMenuRow(page, path, row) {
  await page.bringToFront();
  const tab = await page.$(`.pane .tab[title="${path}"] .tab-label`);
  check(tab, `no strip tab for ${path}`);
  await tab.click({ button: "right" });
  const menu = await page.waitForSelector('[aria-label="tab menu"]', { visible: true, timeout: 5_000 });
  const rows = await menu.$$eval(".mbtn .mbtn-label", (labels) => labels.map((el) => el.textContent.trim()));
  const buttons = await menu.$$(".mbtn");
  for (const button of buttons) {
    const label = await button.$eval(".mbtn-label", (el) => el.textContent.trim()).catch(() => null);
    if (label === row) {
      await button.click();
      return rows;
    }
  }
  throw new Error(`the tab menu of ${path} has no ${JSON.stringify(row)} row: ${JSON.stringify(rows)}`);
}

/// Open `path` in pane `paneId` of the shell's window and wait until the
/// pane's strip holds it and its editor holds `text`. A live page waits for
/// the document session's snapshot too.
export async function openInPane(page, traffic, shell, windowId, paneId, path, text, { live = true } = {}) {
  const since = Date.now();
  const args = ["open", path, "--window", windowId, "--focus"];
  if (paneId) args.push("--pane", paneId);
  const said = await shell(args);
  const opened = await until(`${path} open in ${paneId ?? "the active pane"}`, 30_000, async () => {
    const read = await readFileTab(page, path);
    return read.strips === 1 && (!paneId || read.paneId === paneId) && read.doc === text ? read : null;
  }, async () => ({ tab: await readFileTab(page, path), panes: await readPanes(page), shell: { stdout: String(said.stdout).slice(0, 500), stderr: String(said.stderr).slice(0, 500) } }));
  if (live) await until(`${path}'s document session snapshot`, 20_000, () => traffic.snapshotFor(path, since), () => traffic.summary(path));
  return opened;
}

/// The layout the server holds for the page's window (`GET api/session`),
/// as its pane count and its text.
export function savedLayout(page, windowId) {
  return page.evaluate(async (w) => {
    const token = sessionStorage.getItem("chan.token") ?? new URLSearchParams(location.search).get("t") ?? "";
    const url = new URL("api/session", `${location.origin}${location.pathname}`);
    url.searchParams.set("w", w);
    const response = await fetch(url, { headers: token ? { authorization: `Bearer ${token}` } : {} });
    if (response.status === 204) return { status: 204, panes: 0, text: "" };
    if (!response.ok) return { status: response.status, panes: null, text: "" };
    const blob = await response.json();
    const leaves = (node) => (!node ? 0 : node.k === "l" ? 1 : node.k === "s" ? leaves(node.a) + leaves(node.b) : 0);
    return { status: response.status, panes: leaves(blob.layout), text: JSON.stringify(blob.layout ?? null) };
  }, windowId);
}

/// Wait until the server holds the window's layout with `panes` panes and
/// every one of `paths`, the same two readings a second apart. Hybrid Nav
/// screens a layout the server sends during the mode against the one it
/// began from, and a save of the window's own still on its way when the
/// mode begins arrives as such a layout; the checks begin the mode once the
/// server holds what the window shows.
export async function waitLayoutSaved(page, windowId, paths, panes) {
  const matches = async () => {
    const saved = await savedLayout(page, windowId);
    return saved.panes === panes && paths.every((path) => saved.text.includes(JSON.stringify(path).slice(1, -1))) ? saved.text : null;
  };
  return until(`the server holding ${windowId}'s layout`, 20_000, async () => {
    const first = await matches();
    if (!first) return null;
    await sleep(1_000);
    return (await matches()) === first;
  }, () => savedLayout(page, windowId));
}

/// The text of the modal dialog the page shows, or null.
export function dialogText(page) {
  return page.evaluate(() => document.querySelector('[role="dialog"][aria-modal="true"], [role="alertdialog"]')?.textContent?.replace(/\s+/g, " ").trim() ?? null);
}

/// Click the button labelled `label` in the page's modal dialog.
export async function answerDialog(page, label) {
  const dialog = await page.$('[role="dialog"][aria-modal="true"], [role="alertdialog"]');
  check(dialog, `no dialog to answer ${JSON.stringify(label)}`);
  for (const button of await dialog.$$("button")) {
    const text = await button.evaluate((el) => el.textContent.replace(/\s+/g, " ").trim());
    if (text === label) {
      await button.click();
      return;
    }
  }
  throw new Error(`the dialog has no ${JSON.stringify(label)} button: ${await dialogText(page)}`);
}

/// Open a window on `left` and `right`, one in each of two panes side by
/// side, and answer the panes' ids, `first` holding `left`. Unless `settle`
/// is false, wait until the server holds that layout.
export async function twoPanes(window, shell, left, leftText, right, rightText, { live = true, settle = true } = {}) {
  const first = (await paneList(shell, window.windowId)).panes[0]?.id;
  check(first, `${window.label} lists no pane`);
  await openInPane(window.page, window.traffic, shell, window.windowId, first, left, leftText, { live });
  const { stdout } = await shell(["pane", "split", "right", "--window", window.windowId, "--pane", first, "--focus"]);
  const second = String(stdout).trim();
  check(second && second !== first, `the split answered no new pane: ${JSON.stringify(String(stdout))}`);
  await openInPane(window.page, window.traffic, shell, window.windowId, second, right, rightText, { live });
  if (settle) await waitLayoutSaved(window.page, window.windowId, [left, right], 2);
  return { first, second };
}

/// In Hybrid Nav, swap the contents of two panes side by side so `path`
/// lands in `target`, whichever of the two holds the draft's focus, and wait
/// for the draft to show it. Answers the key pressed.
export async function swapInto(page, path, target, other) {
  const layout = await page.evaluate((ids) => {
    const x = (id) => document.querySelector(`.pane[data-pane-id="${id}"]`)?.getBoundingClientRect().left ?? null;
    return { focused: document.querySelector(".pane.focused")?.getAttribute("data-pane-id") ?? null, x: ids.map(x) };
  }, [target, other]);
  check(layout.focused === target || layout.focused === other, `the draft's focus is on neither pane: ${JSON.stringify(await readPanes(page))}`);
  check(layout.x.every((x) => x !== null), `the draft does not draw both panes: ${JSON.stringify(layout)}`);
  const focusedX = layout.focused === target ? layout.x[0] : layout.x[1];
  const otherX = layout.focused === target ? layout.x[1] : layout.x[0];
  // `a` swaps the focused pane with its left neighbour, `d` with its right.
  const key = focusedX < otherX ? "d" : "a";
  await press(page, key);
  await until(`the draft's swap putting ${path} in ${target}`, 5_000, async () => (await readFileTab(page, path)).paneId === target, () => readPanes(page));
  return key;
}

/// In Hybrid Nav, swap the pane holding `path` with a neighbour in its row:
/// the focused pane where it is the neighbour, otherwise the one beside it.
/// Answers the pane the tab moved to.
export async function swapWithNeighbour(page, path) {
  const holder = (await readFileTab(page, path)).paneId;
  const row = await page.evaluate(() => ({
    focused: document.querySelector(".pane.focused")?.getAttribute("data-pane-id") ?? null,
    panes: [...document.querySelectorAll(".pane")]
      .map((pane) => ({ id: pane.getAttribute("data-pane-id"), x: pane.getBoundingClientRect().left }))
      .sort((p, q) => p.x - q.x)
      .map((pane) => pane.id),
  }));
  const at = row.panes.indexOf(holder);
  check(at >= 0, `${path} is in no pane the draft draws: ${JSON.stringify(row)}`);
  const beside = [row.panes[at + 1], row.panes[at - 1]].filter(Boolean);
  const target = beside.includes(row.focused) ? row.focused : row.focused === holder ? beside[0] : null;
  check(target, `the draft's focus is neither on ${path}'s pane nor beside it: ${JSON.stringify({ holder, ...row })}`);
  await swapInto(page, path, target, holder);
  return target;
}

export async function paneList(shell, windowId) {
  const { stdout } = await shell(["pane", "list", "--window", windowId, "--json"]);
  return JSON.parse(String(stdout));
}

export async function waitFile(file, want, label, timeoutMs = 20_000) {
  return until(label, timeoutMs, () => readFileSync(file, "utf8") === want, () => ({ file: readFileSync(file, "utf8"), want }));
}

/// The tab reads `want` in its editor and in its drawn text, with no unsaved
/// dot; answers the reading.
export async function waitTabText(page, path, want, label, { dirty = false, timeoutMs = 20_000 } = {}) {
  await page.bringToFront();
  return until(label, timeoutMs, async () => {
    const read = await readFileTab(page, path);
    return read.doc === want && read.dirty === dirty ? read : null;
  }, () => readFileTab(page, path));
}
