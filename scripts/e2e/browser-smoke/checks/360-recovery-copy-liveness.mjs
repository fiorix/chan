// A recovery copy one window holds for a file is not another window's to
// clear or to offer while the window that wrote it is open.
//
// Engine: headless Chrome through puppeteer-core; the result names the
// browser's version. It says nothing about WebKit.
//
// Two pages of one origin, in one browser context so they share localStorage
// and Web Locks, open the same document with the page's `chan.docsync` flag
// off, so each saves by autosave PUTs. The writer page types a marker and its
// autosave PUT is held in the browser (a devtools Fetch interception), so it
// stays unsaved and its recovery entry, stamped as written under its load
// lock, stays in storage. The reader page is clean. With the writer open, the
// reader opens the file, takes a write to the file from outside through its
// changed-on-disk Reload, and closes and reopens its tab: it must show no
// recovery offer, and the writer's entry must still be stored after each.
// The writer page is then closed through the browser (not waited out): the
// reader, without a reload, must offer the entry as left by an earlier page
// load, and Restore must put the writer's text in its editor.
//
// The looked-first leg opens both pages clean before anything is written, so
// the reader's decision finds no entry. The writer then types (its autosave
// held as above) and its page is closed: the reader, told of the entry only
// by the `storage` event, must offer it without a reload.
//
// The insecure leg launches a second Chrome that maps a hostname to the
// loopback address (`--host-resolver-rules`), so the same server is reached
// at an http origin that is not a secure context and has no Web Locks. The
// writer's entry there carries no stamp; the reader must offer it in the
// words that say this page cannot tell whether the writer is still open,
// keep it through a Reload, and still say so after the writer closes. A
// browser that cannot be launched a second time leaves the leg unread, and
// the check skips after the secure legs pass.
//
// A reader's own save is not a leg: the classic autosave waits 800 ms and
// the recovery write 500 ms, so a reader that typed has stored its own entry
// (the shared-entry rule) before its save, and no save command bypasses
// that. The unit suites cover a save inside the debounce.
//
// Mutation: with the offer test back to "another page load's text differs
// from the file" (no liveness), the reader shows the banner at its first
// open and the "no offer while the writer is open" assertion fails; with the
// clean transition back to an unconditional clear, the entry is gone after
// the reader's Reload.

import { writeFileSync } from "node:fs";
import { join } from "node:path";
import puppeteer from "puppeteer-core";
import { openFileTab, showFiles } from "../lib/files.mjs";
import { waitFor } from "../lib/drafts.mjs";

const RUN = Date.now().toString(36);
const EDITOR = ".editor-tab.active";
const DOCSYNC_FLAG = "chan.docsync";
const RESTORE = "Restore copy (may overwrite others' edits)";
const EARLIER_LOAD = "A recovery copy from an earlier page load";
const UNKNOWN = "this page cannot tell whether the window that wrote it is still open";
const INSECURE_HOST = "chan-recovery-insecure.test";

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function readEditor(page) {
  return page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    return view ? view.state.doc.toString() : null;
  }, EDITOR);
}

async function typeAtEndOfFirstLine(page, text) {
  await page.bringToFront();
  await page.evaluate((selector) => {
    const view = document.querySelector(`${selector} .cm-content`)?.cmTile?.root?.view;
    if (!view) throw new Error("editor view unavailable");
    view.dispatch({ selection: { anchor: view.state.doc.line(1).to } });
    view.focus();
  }, EDITOR);
  await sleep(150);
  await page.keyboard.type(text);
}

/// The recovery entry stored for `doc` in the page's origin, or null.
function readEntry(page, doc) {
  return page.evaluate((path) => {
    for (let i = 0; i < localStorage.length; i++) {
      const key = localStorage.key(i);
      if (!key?.startsWith("chan:editor-buffer:")) continue;
      try {
        const entry = JSON.parse(localStorage.getItem(key) ?? "null");
        if (entry?.path === path) return entry;
      } catch {
        // Not an entry this check reads.
      }
    }
    return null;
  }, doc);
}

/// The active editor tab's recovery offer: its text, or null when there is
/// none. The changed-on-disk banner shares the banner's class; the offer is
/// the banner with the Restore copy button.
function readOffer(page) {
  return page.evaluate((selector, restore) => {
    const banner = [...document.querySelectorAll(`${selector} .recovery-banner`)].find((b) =>
      [...b.querySelectorAll("button")].some((button) => button.textContent?.trim() === restore),
    );
    return banner ? banner.querySelector(".recovery-banner-text")?.textContent?.replace(/\s+/g, " ").trim() ?? "" : null;
  }, EDITOR, RESTORE);
}

async function clickBannerButton(page, label) {
  const clicked = await page.evaluate((selector, text) => {
    const button = [...document.querySelectorAll(`${selector} .recovery-banner button`)].find(
      (b) => b.textContent?.trim() === text,
    );
    button?.click();
    return Boolean(button);
  }, EDITOR, label);
  if (!clicked) throw new Error(`no banner button ${label}`);
}

/// A page on its own window id with docsync off, its autosave PUTs to `doc`
/// held while `hold.on` is set.
async function openPage(newPage, serverUrl, windowId, doc) {
  const page = await newPage();
  await page.setViewport({ width: 1280, height: 800 });
  await page.evaluateOnNewDocument((key) => localStorage.setItem(key, "0"), DOCSYNC_FLAG);
  const hold = { on: false, held: [] };
  const cdp = await page.createCDPSession();
  cdp.on("Fetch.requestPaused", ({ requestId, request }) => {
    if (hold.on && request.method === "PUT") hold.held.push(requestId);
    else cdp.send("Fetch.continueRequest", { requestId }).catch(() => {});
  });
  await cdp.send("Fetch.enable", { patterns: [{ urlPattern: `*/api/fs/${doc}*`, requestStage: "Request" }] });
  const url = new URL(serverUrl);
  url.searchParams.set("w", windowId);
  await page.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
  await page.waitForSelector(".pane .editor-wrap", { timeout: 30_000 });
  await showFiles(page);
  await openFileTab(page, doc);
  return { page, hold, cdp };
}

/// The writer: type `marker` into the open document, hold its autosave, and
/// wait for its recovery entry.
async function makeWriterDirty(writer, doc, marker) {
  writer.hold.on = true;
  await typeAtEndOfFirstLine(writer.page, ` ${marker}`);
  await waitFor("the writer's autosave, held", 15_000, () => writer.hold.held.length > 0 || null);
  return waitFor("the writer's recovery entry", 15_000, async () => {
    const entry = await readEntry(writer.page, doc);
    return entry?.content?.includes(marker) ? entry : null;
  });
}

/// Write the file from outside and take it into the clean reader through its
/// changed-on-disk banner.
async function peerUpdate(ctx, reader, file, text) {
  writeFileSync(file, text);
  await waitFor("the reader's changed-on-disk banner", 15_000, () =>
    reader.page.evaluate((selector) => [...document.querySelectorAll(`${selector} .recovery-banner button`)]
      .some((b) => b.textContent?.trim() === "Reload"), EDITOR) || null,
  );
  await clickBannerButton(reader.page, "Reload");
  await waitFor("the reader holding the outside write", 15_000, async () => (await readEditor(reader.page)) === text || null);
}

/// Bounded "nothing offered": the positive path, the offer that the same
/// page shows once the writer goes, is read later in the same leg.
async function assertNoOffer(page, label) {
  await sleep(1_500);
  const offer = await readOffer(page);
  if (offer !== null) throw new Error(`${label}: the reader offers the live writer's text: ${JSON.stringify(offer)}`);
}

function assertKept(entry, writerEntry, label) {
  if (!entry || entry.sessionId !== writerEntry.sessionId || entry.content !== writerEntry.content) {
    throw new Error(`${label}: the writer's entry did not survive: ${JSON.stringify({ entry, writer: writerEntry })}`);
  }
}

async function secureLegs(ctx, result) {
  const doc = `recovery-live-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `recovery live ${RUN}\n\nsecond line\n`;
  writeFileSync(file, seed);
  const newPage = () => ctx.browser.newPage();
  const writer = await openPage(newPage, ctx.serverUrl, `recovery-writer-${RUN}`, doc);
  const reader = { page: null };
  try {
    await waitFor("the writer's document", 30_000, async () => (await readEditor(writer.page)) === seed || null);
    result.secure = await writer.page.evaluate(() => ({ isSecureContext, locks: "locks" in navigator }));
    if (!result.secure.locks) throw new Error(`the loopback origin has no Web Locks: ${JSON.stringify(result.secure)}`);
    const marker = `W${RUN}`;
    const writerEntry = await makeWriterDirty(writer, doc, marker);
    result.writerEntry = { liveness: writerEntry.liveness ?? null, chars: writerEntry.content.length };
    if (writerEntry.liveness !== "lock") throw new Error(`the writer's entry carries no liveness stamp: ${JSON.stringify(writerEntry)}`);

    Object.assign(reader, await openPage(newPage, ctx.serverUrl, `recovery-reader-${RUN}`, doc));
    await waitFor("the reader's document", 30_000, async () => (await readEditor(reader.page)) === seed || null);
    await assertNoOffer(reader.page, "open");
    assertKept(await readEntry(reader.page, doc), writerEntry, "open");

    const peerText = `recovery peer ${RUN}\n\nsecond line\n`;
    await peerUpdate(ctx, reader, file, peerText);
    await assertNoOffer(reader.page, "peer update");
    assertKept(await readEntry(reader.page, doc), writerEntry, "peer update");

    await reader.page.evaluate(() => window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.tab.close" } })));
    await waitFor("the reader's tab closed", 15_000, async () => (await readEditor(reader.page)) === null || null);
    assertKept(await readEntry(reader.page, doc), writerEntry, "tab close");
    await openFileTab(reader.page, doc);
    await waitFor("the reader's reopened document", 30_000, async () => (await readEditor(reader.page)) === peerText || null);
    await assertNoOffer(reader.page, "reopen");
    assertKept(await readEntry(reader.page, doc), writerEntry, "reopen");
    await ctx.shot("360-reader-while-writer-open", reader.page);

    await writer.cdp.detach().catch(() => {});
    await writer.page.close({ runBeforeUnload: false });
    const offer = await waitFor("the reader's offer once the writer closed", 15_000, () => readOffer(reader.page));
    await ctx.shot("360-reader-after-writer-closed", reader.page);
    if (!offer.includes(EARLIER_LOAD)) throw new Error(`the offer does not name an earlier page load: ${JSON.stringify(offer)}`);
    await clickBannerButton(reader.page, RESTORE);
    const restored = await waitFor("the restored text", 15_000, async () => {
      const text = await readEditor(reader.page);
      return text?.includes(marker) ? text : null;
    });
    result.secureLegs = { offer, restoredChars: restored.length };
  } finally {
    await writer.page.close({ runBeforeUnload: false }).catch(() => {});
    await reader.page?.close({ runBeforeUnload: false }).catch(() => {});
  }
}

async function lookedFirstLeg(ctx, result) {
  const doc = `recovery-first-${RUN}.md`;
  const file = join(ctx.workspaceDir, doc);
  const seed = `recovery looked first ${RUN}\n\nsecond line\n`;
  writeFileSync(file, seed);
  const newPage = () => ctx.browser.newPage();
  const writer = await openPage(newPage, ctx.serverUrl, `recovery-first-writer-${RUN}`, doc);
  let reader = null;
  try {
    await waitFor("the looked-first writer's document", 30_000, async () => (await readEditor(writer.page)) === seed || null);
    reader = await openPage(newPage, ctx.serverUrl, `recovery-first-reader-${RUN}`, doc);
    await waitFor("the looked-first reader's document", 30_000, async () => (await readEditor(reader.page)) === seed || null);
    const before = await readEntry(reader.page, doc);
    if (before !== null) throw new Error(`an entry existed before the writer typed: ${JSON.stringify(before)}`);
    const marker = `F${RUN}`;
    const writerEntry = await makeWriterDirty(writer, doc, marker);
    if (writerEntry.liveness !== "lock") throw new Error(`the writer's entry carries no liveness stamp: ${JSON.stringify(writerEntry)}`);
    await assertNoOffer(reader.page, "looked first, writer open");
    await writer.cdp.detach().catch(() => {});
    await writer.page.close({ runBeforeUnload: false });
    const offer = await waitFor("the looked-first reader's offer once the writer closed", 15_000, () => readOffer(reader.page));
    await ctx.shot("360-looked-first-after-writer-closed", reader.page);
    if (!offer.includes(EARLIER_LOAD)) throw new Error(`the looked-first offer does not name an earlier page load: ${JSON.stringify(offer)}`);
    await clickBannerButton(reader.page, RESTORE);
    await waitFor("the looked-first restored text", 15_000, async () => (await readEditor(reader.page))?.includes(marker) || null);
    result.lookedFirst = { offer };
  } finally {
    await writer.page.close({ runBeforeUnload: false }).catch(() => {});
    await reader?.page.close({ runBeforeUnload: false }).catch(() => {});
  }
}

async function insecureLeg(ctx, result) {
  const executablePath = ctx.browser.browser().process()?.spawnfile ?? process.env.CHROME_BIN;
  if (!executablePath) return "no Chrome executable to launch a second browser";
  const port = new URL(ctx.serverUrl).port;
  if (!port) return "the server URL names no port to map";
  let browser;
  try {
    browser = await puppeteer.launch({
      executablePath,
      headless: true,
      args: ["--no-sandbox", "--disable-dev-shm-usage", `--host-resolver-rules=MAP ${INSECURE_HOST} 127.0.0.1`],
    });
  } catch (error) {
    return `a second Chrome would not start: ${error.message}`;
  }
  try {
    const insecureUrl = new URL(ctx.serverUrl);
    insecureUrl.hostname = INSECURE_HOST;
    const doc = `recovery-insecure-${RUN}.md`;
    const file = join(ctx.workspaceDir, doc);
    const seed = `recovery insecure ${RUN}\n\nsecond line\n`;
    writeFileSync(file, seed);
    const context = browser.defaultBrowserContext();
    const newPage = () => context.newPage();
    const writer = await openPage(newPage, insecureUrl.href, `recovery-insecure-writer-${RUN}`, doc);
    await waitFor("the insecure writer's document", 30_000, async () => (await readEditor(writer.page)) === seed || null);
    result.insecure = await writer.page.evaluate(() => ({ origin: location.origin, isSecureContext, locks: "locks" in navigator }));
    if (result.insecure.isSecureContext || result.insecure.locks) {
      throw new Error(`the mapped origin is a secure context or has Web Locks: ${JSON.stringify(result.insecure)}`);
    }
    const marker = `I${RUN}`;
    const writerEntry = await makeWriterDirty(writer, doc, marker);
    if (writerEntry.liveness !== undefined) throw new Error(`an entry written without Web Locks carries a stamp: ${JSON.stringify(writerEntry)}`);

    const reader = await openPage(newPage, insecureUrl.href, `recovery-insecure-reader-${RUN}`, doc);
    await waitFor("the insecure reader's document", 30_000, async () => (await readEditor(reader.page)) === seed || null);
    const offer = await waitFor("the insecure reader's offer", 15_000, () => readOffer(reader.page));
    if (!offer.includes(UNKNOWN) || offer.includes(EARLIER_LOAD)) {
      throw new Error(`the insecure offer does not say liveness is unknown: ${JSON.stringify(offer)}`);
    }
    const peerText = `recovery insecure peer ${RUN}\n\nsecond line\n`;
    await peerUpdate(ctx, reader, file, peerText);
    assertKept(await readEntry(reader.page, doc), writerEntry, "insecure peer update");
    await writer.cdp.detach().catch(() => {});
    await writer.page.close({ runBeforeUnload: false });
    await sleep(1_500);
    const afterClose = await readOffer(reader.page);
    await ctx.shot("360-insecure-reader-after-writer-closed", reader.page);
    if (!afterClose?.includes(UNKNOWN)) throw new Error(`after the writer closed the insecure offer reads ${JSON.stringify(afterClose)}`);
    await clickBannerButton(reader.page, RESTORE);
    await waitFor("the insecure restored text", 15_000, async () => (await readEditor(reader.page))?.includes(marker) || null);
    result.insecureLeg = { offer, afterClose };
    return null;
  } finally {
    await browser.close().catch(() => {});
  }
}

export default {
  name: "recovery-copy-liveness",
  async run(ctx) {
    const result = { browser: await ctx.browser.browser().version() };
    try {
      await secureLegs(ctx, result);
      await lookedFirstLeg(ctx, result);
      const unavailable = await insecureLeg(ctx, result);
      if (unavailable) {
        result.insecureLeg = { unavailable };
        console.log(`[smoke]   insecure leg unread: ${unavailable}`);
        ctx.skip(`secure legs passed; the insecure-origin leg is unread: ${unavailable}`);
      }
      return result;
    } catch (error) {
      error.smokeDetails ??= result;
      throw error;
    }
  },
};
