// A file tab closed during Hybrid Nav from where the draft draws it, after
// the draft moved it: the close must take the tab out of the layout, which
// makes the draft stale, so Enter does nothing, Escape ends the mode and the
// tab is gone, with no console error. And Hybrid Nav entered at once after a
// tab opened must not go stale with no layout change.
//
// Four legs, each in a window of its own holding two documents, one in each
// of two panes, each attached to its live session. In the first three the
// check waits until the server holds the window's layout, A enters Hybrid
// Nav, moves the second document in the draft, and closes it:
//
// - `swap-close-button`: the panes swapped, the close button of the
//   document's strip tab in the pane the draft moved it to;
// - `swap-menu`: the panes swapped, Close tab in the strip tab's menu;
// - `split-close-button`: a pane split off in the draft and swapped with the
//   document's pane, so the document sits in a pane only the draft has, and
//   the close button there.
//
// Each then reads whether the document's session was released, presses
// Enter, ends the mode with Escape when Enter left it up, and reads what the
// window holds. A leg holds when the session was released, Enter left the
// mode up and stale, the window holds no strip tab for the document after
// the mode, the other document is shown unchanged, the file is unchanged and
// no page logged a console error or warning or a page error or shows a
// failure card.
//
// `enter-after-open`: A enters Hybrid Nav as soon as the second document is
// open, without waiting for the server to hold the layout, and does nothing
// for three seconds: the draft must not be stale.
//
// Every leg runs; the check fails with each leg's reading when any did not
// hold.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, endMode, enterMode, openWindow, press, readFileTab, readPanes, savedLayout, shellFor, sleep,
  svelteDevBundle, swapInto, tabMenuRow, twoPanes, until,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);
const STALE = "Layout changed. Esc to discard.";

async function withWindow(ctx, name, body) {
  const dir = `hn-one-tab-363-${name}-${RUN}`;
  const files = {
    left: `${dir}/left.md`,
    right: `${dir}/right.md`,
    leftText: `left ${name} ${RUN}\n\nleft body line\n`,
    rightText: `right ${name} ${RUN}\n\nright body line\n`,
  };
  const record = consoleRecord();
  const reading = { leg: name, ok: false, violations: [] };
  let a = null;
  mkdirSync(join(ctx.workspaceDir, dir));
  writeFileSync(join(ctx.workspaceDir, files.left), files.leftText);
  writeFileSync(join(ctx.workspaceDir, files.right), files.rightText);
  try {
    const aWin = `hn1tab-363-${name}-${RUN}`;
    a = await openWindow(ctx, record, { windowId: aWin, label: name });
    await body({ a, aWin, shell: shellFor(ctx, aWin), files, record, reading });
    reading.console = record.entries;
    if (record.entries.length) reading.violations.push(`console: ${JSON.stringify(record.entries)}`);
    const cards = await a.page.evaluate(() => document.querySelectorAll(".pane-failed").length);
    if (cards) reading.violations.push(`${cards} failure card(s)`);
    reading.ok = reading.violations.length === 0;
  } catch (error) {
    reading.error = error.message;
    reading.console = record.entries;
    if (a) reading.atFailure = { panes: await readPanes(a.page).catch((e) => String(e)), right: await readFileTab(a.page, files.right).catch((e) => String(e)) };
  } finally {
    if (a) await ctx.shot(`363-${name}`, a.page).catch(() => {});
    if (a && !a.page.isClosed()) await a.page.close().catch(() => {});
    await a?.traffic.detach();
    rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
  }
  return reading;
}

function closeLeg(ctx, name, move, close) {
  return withWindow(ctx, name, async ({ a, shell, files, reading }) => {
    const { left, right, leftText, rightText } = files;
    const { first, second } = await twoPanes(a, shell, left, leftText, right, rightText);
    reading.panes = { first, second };
    reading.entered = await enterMode(a.page);
    reading.moved = await move(a.page, { right, first, second });
    reading.beforeClose = { panes: await readPanes(a.page), right: await readFileTab(a.page, right) };
    check(!reading.beforeClose.panes.stale, `the draft was stale before the close: ${JSON.stringify(reading.beforeClose)}`);
    const closeAt = Date.now();
    await close(a.page, right, reading.beforeClose.right.paneId);
    reading.released = await until("the session released", 10_000, () => {
      const sockets = a.traffic.traffic.sockets.filter((s) => s.path === right);
      return sockets.length > 0 && sockets.every((s) => s.closedAt !== null);
    }).then(() => true, () => false);
    reading.afterClose = { panes: await readPanes(a.page), right: await readFileTab(a.page, right) };
    await press(a.page, "Enter");
    await sleep(500);
    reading.afterEnter = await readPanes(a.page);
    if (reading.afterEnter.mode) await endMode(a.page, "Escape");
    await sleep(500);
    reading.end = { panes: await readPanes(a.page), right: await readFileTab(a.page, right), left: await readFileTab(a.page, left) };
    const file = readFileSync(join(ctx.workspaceDir, right), "utf8");
    if (!reading.released) reading.violations.push("the close released no session: the document stayed open");
    if (!(reading.afterEnter.mode && reading.afterEnter.stale === STALE)) {
      reading.violations.push(`Enter after the close ${reading.afterEnter.mode ? "left the mode up but not stale" : "committed the draft"}`);
    }
    if (reading.end.right.strips !== 0) reading.violations.push("the document is open after the mode");
    if (!(reading.end.left.doc === leftText && !reading.end.left.dirty && reading.end.left.shown)) reading.violations.push(`the other document after the mode: ${JSON.stringify(reading.end.left)}`);
    if (file !== rightText) reading.violations.push(`the document's file changed: ${JSON.stringify(file)}`);
    if (a.traffic.putsFor(right, closeAt) !== 0) reading.violations.push("the document was written by the file route");
  });
}

const swapped = async (page, { right, first, second }) => swapInto(page, right, first, second);

const clickClose = async (page, path, paneId) => {
  const button = await page.$(`.pane[data-pane-id="${paneId}"] .tab[title="${path}"] .close`);
  check(button, `no close button for ${path} in ${paneId}`);
  await button.click();
};

const menuClose = async (page, path) => {
  await tabMenuRow(page, path, "Close tab");
};

/// Split the pane holding the second document in the draft and swap the new
/// pane with it, so the document sits in the pane only the draft has.
async function splitOff(page, { right, second }) {
  if ((await readPanes(page)).focused !== second) await press(page, "ArrowRight");
  const focused = await readPanes(page);
  check(focused.focused === second, `the draft's focus did not reach the second document's pane: ${JSON.stringify(focused)}`);
  const known = new Set(focused.panes.map((p) => p.id));
  await press(page, "/");
  const split = await until("the staged split", 5_000, async () => {
    const read = await readPanes(page);
    return read.panes.length === 3 ? read : null;
  }, () => readPanes(page));
  const fresh = split.panes.find((p) => !known.has(p.id))?.id;
  check(fresh, `the split drew no new pane: ${JSON.stringify(split)}`);
  await swapInto(page, right, fresh, second);
  return { fresh, split };
}

function enterAfterOpen(ctx) {
  return withWindow(ctx, "enter-after-open", async ({ a, aWin, shell, files, reading }) => {
    const { left, right, leftText, rightText } = files;
    await twoPanes(a, shell, left, leftText, right, rightText, { settle: false });
    reading.savedAtEntry = (await savedLayout(a.page, aWin)).panes;
    reading.entered = await enterMode(a.page);
    const enteredAt = Date.now();
    let staleAt = null;
    while (Date.now() - enteredAt < 3_000) {
      if ((await readPanes(a.page)).stale && staleAt === null) staleAt = Date.now() - enteredAt;
      await sleep(100);
    }
    reading.after = await readPanes(a.page);
    reading.staleAfterMs = staleAt;
    if (staleAt !== null) reading.violations.push(`the draft went stale ${staleAt} ms after the mode began, with no layout change; the server held ${reading.savedAtEntry} pane(s) when it began`);
    await endMode(a.page, "Escape");
  });
}

export default {
  name: "hybrid-nav-close-after-move",
  async run(ctx) {
    const probe = await ctx.browser.newPage();
    let devBundle = null;
    try {
      const url = new URL(ctx.serverUrl);
      url.searchParams.set("w", `hn1tab-363-probe-${RUN}`);
      await probe.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
      await probe.waitForSelector(".pane", { timeout: 30_000 });
      devBundle = await svelteDevBundle(probe);
    } finally {
      await probe.close().catch(() => {});
    }
    const legs = [
      await closeLeg(ctx, "swap-close-button", swapped, clickClose),
      await closeLeg(ctx, "swap-menu", swapped, menuClose),
      await closeLeg(ctx, "split-close-button", splitOff, clickClose),
      await enterAfterOpen(ctx),
    ];
    const failed = legs.filter((l) => !l.ok);
    if (failed.length) {
      const error = new Error(`${failed.length} of ${legs.length} legs did not hold: ${failed.map((l) => `${l.leg}: ${l.error ?? l.violations.join("; ")}`).join(" | ")}`);
      error.smokeDetails = { svelteDevBundle: devBundle, legs };
      throw error;
    }
    return { svelteDevBundle: devBundle, legs };
  },
};
