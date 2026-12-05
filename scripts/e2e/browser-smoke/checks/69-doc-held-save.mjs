// A live document's save that the server does not answer is held, never
// written over the files route, and the tab's own redial is what saves it.
//
// Engine: headless Chrome through puppeteer-core. It says nothing about
// WebKit.
//
// The page's origin is a relay that can hold what the server sends
// (`lib/hold-proxy.mjs`). Its `http` kind covers the document socket and the
// files route together, which is the outage this check wants: the page goes
// on sending, the server goes on working, and nothing comes back.
//
// With the server's direction held, a marker is typed into an attached
// document. The push reaches the server, which takes it and writes the file
// on its own; the page gets no answer. A close of the tab runs the save,
// which waits on a silent socket. The page must then:
//
// - close that socket itself and dial the document socket again (a socket is
//   created while the hold lasts);
// - send no PUT of the file;
// - ask before closing, naming on the question and on the save line that the
//   server did not answer, and show the tab unsaved.
//
// Keep editing answers the question. The hold ends, the redial is answered,
// and with no save asked for again the tab must read saved, with no save
// line, the marker once in the editor and once in the file. A second marker
// typed then must travel the live session too: each marker once in the editor
// and in the file, and still no PUT.
//
// A page that wrote the held text over the files route beside its open
// socket fails at the first PUT, and one that kept the silent socket fails at
// the missing redial.

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { waitFor } from "../lib/drafts.mjs";
import { startHoldProxy } from "../lib/hold-proxy.mjs";
import { maskTokens } from "../lib/token-mask.mjs";

const RUN = Date.now().toString(36);
const EDITOR = ".editor-tab.active";
const HOLD_LIMIT_MS = 15_000;
// Copy from DOC_SAVE_SENTENCES.timedOut in state/tabs.svelte.ts.
const NO_ANSWER = "Save unconfirmed: reconnecting after the server did not answer.";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function count(text, needle) {
  return text.split(needle).length - 1;
}

/// The active editor's text, its save line, and whether its tab reads unsaved.
function readTab(page) {
  return page.evaluate((selector) => {
    const tab = document.querySelector(selector);
    const view = tab?.querySelector(".cm-content")?.cmTile?.root?.view;
    return {
      doc: view ? view.state.doc.toString() : null,
      saveLine: tab?.querySelector(".editor-toolbar .error")?.textContent?.trim() ?? null,
      unsaved: !!document.querySelector(".tabs .tab.active .dirty.unsaved"),
      open: !!tab,
    };
  }, EDITOR);
}

/// The open question, or null.
function readQuestion(page) {
  return page.evaluate(() => {
    const title = document.querySelector("#confirm-title");
    if (!title) return null;
    const modal = title.closest(".modal") ?? title.parentElement;
    return {
      title: title.textContent?.trim() ?? "",
      message: modal?.querySelector(".message")?.textContent?.trim() ?? "",
      buttons: [...(modal?.querySelectorAll("button") ?? [])].map((b) => b.textContent?.trim() ?? ""),
    };
  });
}

/// Insert `text` at the end of the editor's first line as one edit, so it
/// travels as one push.
async function insertAtEndOfFirstLine(page, text) {
  await page.bringToFront();
  await page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    if (!view) throw new Error("editor view unavailable");
    view.dispatch({ selection: { anchor: view.state.doc.line(1).to } });
    view.focus();
  }, EDITOR);
  await sleep(150);
  const cdp = await page.createCDPSession();
  try {
    await cdp.send("Input.insertText", { text });
  } finally {
    await cdp.detach();
  }
}

/// The page's document sockets and their frames by type, and its PUTs of
/// files, each with when it happened.
async function recordTraffic(page) {
  const traffic = { docSockets: [], sent: [], received: [], puts: [] };
  const cdp = await page.createCDPSession();
  await cdp.send("Network.enable");
  const sockets = new Set();
  const typeOf = (payload) => {
    try {
      const type = JSON.parse(payload)?.type;
      return typeof type === "string" ? type : null;
    } catch {
      return null;
    }
  };
  cdp.on("Network.webSocketCreated", ({ requestId, url }) => {
    if (new URL(url).pathname.endsWith("/api/doc/ws")) {
      sockets.add(requestId);
      traffic.docSockets.push({ id: requestId, at: Date.now() });
    }
  });
  cdp.on("Network.webSocketFrameSent", ({ requestId, response }) => {
    if (sockets.has(requestId)) traffic.sent.push({ id: requestId, type: typeOf(response.payloadData), at: Date.now() });
  });
  cdp.on("Network.webSocketFrameReceived", ({ requestId, response }) => {
    if (sockets.has(requestId)) traffic.received.push({ id: requestId, type: typeOf(response.payloadData), at: Date.now() });
  });
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (request.method() === "PUT" && url.pathname.includes("/api/fs")) {
      traffic.puts.push({ path: url.pathname, at: Date.now() });
    }
  });
  return traffic;
}

const typed = (frames, type) => frames.filter((frame) => frame.type === type);

export default {
  name: "doc-held-save",
  async run(ctx) {
    const target = new URL(ctx.serverUrl);
    const proxy = await startHoldProxy({ targetPort: Number(target.port) });
    const dir = `smoke-held-${RUN}`;
    const doc = `${dir}/held-${RUN}.md`;
    const file = join(ctx.workspaceDir, doc);
    const head = `held doc ${RUN}`;
    const tail = `tail line ${RUN}`;
    const first = ` Y${RUN}y`;
    const second = ` Z${RUN}z`;
    const seed = `${head}\n\n${tail}\n`;
    const withFirst = `${head}${first}\n\n${tail}\n`;
    const withBoth = `${head}${first}${second}\n\n${tail}\n`;
    const record = { doc };
    const page = await ctx.browser.newPage();
    let holding = false;
    try {
      await page.setViewport({ width: 1280, height: 800 });
      await page.bringToFront();
      const traffic = await recordTraffic(page);
      mkdirSync(join(ctx.workspaceDir, dir));
      writeFileSync(file, seed);
      const url = new URL(ctx.serverUrl);
      url.port = String(proxy.port);
      url.searchParams.set("w", `held-save-69-${RUN}`);
      await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
      await page.waitForSelector(".pane .editor-wrap", { timeout: 30_000 });
      await showFiles(page);
      record.opens = await openFileTab(page, doc);
      await waitFor("the document in the editor", 30_000, async () => (await readTab(page)).doc === seed || null);
      await waitFor("the document's live session snapshot", 15_000, () => typed(traffic.received, "snapshot").length || null);
      await sleep(300);
      const attached = traffic.docSockets.length;
      if (attached !== 1) throw new Error(`the document attached over ${attached} sockets`);

      // Nothing the server sends reaches the page from here.
      const heldAt = Date.now();
      proxy.hold("http");
      holding = true;
      await insertAtEndOfFirstLine(page, first);
      await waitFor("the marker in the editor", 10_000, async () => (await readTab(page)).doc === withFirst || null);
      await waitFor("the marker's push on the wire", 10_000, () => typed(traffic.sent, "push").length || null);
      // The server takes the push and writes the file on its own, unheard.
      await waitFor("the server writing the marker", 10_000, () => readFileSync(file, "utf8") === withFirst || null);
      const answered = traffic.received.filter((frame) => frame.at >= heldAt);
      if (answered.length > 0) {
        const error = new Error(`frames reached the page through the hold: ${JSON.stringify(answered)}`);
        error.smokeEnvironment = true;
        throw error;
      }

      // The close runs the save, which waits on the silent socket.
      await page.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.tab.close" } })));
      const question = await waitFor("the close's question", 12_000, () => readQuestion(page));
      const during = await readTab(page);
      // The page dials again after its reconnect backoff, half a second at
      // first, so the new socket is waited for and not read at once.
      const redialed = await waitFor("the page dialing the document socket again", 5_000,
        () => traffic.docSockets.length > attached || null).catch(() => false);
      record.held = {
        question,
        tab: during,
        askedAfterMs: Date.now() - heldAt,
        redials: traffic.docSockets.length - attached,
        puts: traffic.puts.length,
        queued: proxy.queued("http"),
      };
      await ctx.shot("69-held-question", page);
      const failures = [];
      if (traffic.puts.length > 0) failures.push(`the page sent ${traffic.puts.length} PUT of the file while its save was held`);
      if (!redialed) failures.push("the page kept the silent document socket: no socket was dialed while the hold lasted");
      if (question.title !== "Close without saving?") failures.push(`the question is titled ${JSON.stringify(question.title)}`);
      if (!question.message.includes(NO_ANSWER)) failures.push(`the question does not name the reason: ${JSON.stringify(question.message)}`);
      if (during.saveLine !== NO_ANSWER) failures.push(`the save line reads ${JSON.stringify(during.saveLine)}`);
      if (!during.unsaved) failures.push("the tab does not read unsaved");
      if (during.doc !== withFirst) failures.push(`the editor holds ${JSON.stringify(during.doc)}`);
      if (failures.length) throw new Error(`with the server unheard: ${failures.join("; ")}`);

      // Keep editing.
      await page.click(".modal button.cancel");
      await waitFor("the question gone", 5_000, async () => (await readQuestion(page)) === null || null);
      if (!(await readTab(page)).open) throw new Error("Keep editing closed the tab");

      // The server is heard again. No save is asked for.
      record.heldMs = Date.now() - heldAt;
      if (record.heldMs > HOLD_LIMIT_MS) throw new Error(`the hold lasted ${record.heldMs} ms`);
      proxy.release("http");
      holding = false;
      const healed = await waitFor("the tab saved by its redial", 40_000, async () => {
        const tab = await readTab(page);
        return tab.doc === withFirst && !tab.unsaved && tab.saveLine === null ? tab : null;
      }).catch(async (error) => {
        throw new Error(`${error.message}; the tab reads ${JSON.stringify(await readTab(page))}`);
      });
      record.healed = { tab: healed, sockets: traffic.docSockets.length, puts: traffic.puts.length };
      if (readFileSync(file, "utf8") !== withFirst) {
        throw new Error(`after the redial the file reads ${JSON.stringify(readFileSync(file, "utf8"))}`);
      }

      // A second marker rides the live session too.
      const pushesBefore = typed(traffic.sent, "push").length;
      await insertAtEndOfFirstLine(page, second);
      await waitFor("the second marker in the file", 20_000, () => readFileSync(file, "utf8") === withBoth || null)
        .catch((error) => { throw new Error(`${error.message}; the file reads ${JSON.stringify(readFileSync(file, "utf8"))}`); });
      const end = await waitFor("the tab saved after the second marker", 20_000, async () => {
        const tab = await readTab(page);
        return tab.doc === withBoth && !tab.unsaved && tab.saveLine === null ? tab : null;
      }).catch(async (error) => {
        throw new Error(`${error.message}; the tab reads ${JSON.stringify(await readTab(page))}`);
      });
      // Past the classic autosave's debounce: a page that left the session
      // for the files route would have written by now.
      await sleep(1_500);
      const disk = readFileSync(file, "utf8");
      record.end = {
        tab: end,
        pushes: typed(traffic.sent, "push").length - pushesBefore,
        puts: traffic.puts.length,
        sockets: traffic.docSockets.length,
        once: {
          editor: [count(end.doc, first.trim()), count(end.doc, second.trim())],
          file: [count(disk, first.trim()), count(disk, second.trim())],
        },
      };
      const late = [];
      if (traffic.puts.length > 0) late.push(`the page sent ${traffic.puts.length} PUT of the file`);
      if (record.end.pushes < 1) late.push("the second marker was not pushed on the session");
      if (record.end.once.editor.join() !== "1,1") late.push(`the editor holds the markers ${record.end.once.editor.join()} times`);
      if (record.end.once.file.join() !== "1,1") late.push(`the file holds the markers ${record.end.once.file.join()} times`);
      if (late.length) throw new Error(`after the hold: ${late.join("; ")}`);
      await ctx.shot("69-held-save-end", page);
      return JSON.parse(maskTokens(JSON.stringify(record)));
    } catch (error) {
      error.smokeDetails = JSON.parse(maskTokens(JSON.stringify(record)));
      if (!page.isClosed()) {
        error.smokeDetails.tab = await readTab(page).catch(() => null);
        await ctx.shot("69-failure", page).catch(() => {});
      }
      throw error;
    } finally {
      if (holding) proxy.release("http");
      if (!page.isClosed()) await page.close().catch(() => {});
      await proxy.close().catch(() => {});
    }
  },
};
