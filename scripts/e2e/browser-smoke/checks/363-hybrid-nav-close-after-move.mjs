// A file tab closed during Hybrid Nav from where the draft draws it, after
// the draft moved it: the close must take the tab out of the layout, which
// makes the draft stale, so Enter does nothing, Escape ends the mode and the
// tab is gone, with no console error.
//
// Three legs, each in a window of its own holding two documents, one in each
// of two panes, each attached to its live session. In each, A enters Hybrid
// Nav and moves the second document in the draft, then closes it:
//
// - `swap-close-button`: the panes swapped, the close button of the
//   document's strip tab in the pane the draft moved it to;
// - `swap-menu`: the panes swapped, Close tab in the strip tab's menu;
// - `split-close-button`: a pane split off in the draft and swapped with the
//   document's pane, so the document sits in a pane only the draft has, and
//   the close button there.
//
// Each leg then asserts that the document's session was released, Enter
// leaves the mode up and stale, Escape ends it with no strip tab for the
// document, the file holds its text, and no page logged a console error or
// warning or a page error or shows a failure card. Every leg runs; the check
// fails with each leg's reading when any leg did not hold.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, endMode, enterMode, openWindow, press, readFileTab, readPanes, shellFor, sleep, svelteDevBundle,
  swapInto, tabMenuRow, twoPanes, until,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);
const STALE = "Layout changed. Esc to discard.";

async function leg(ctx, name, move, close) {
  const dir = `hn-one-tab-363-${name}-${RUN}`;
  const left = `${dir}/left.md`;
  const right = `${dir}/right.md`;
  const rightFile = join(ctx.workspaceDir, right);
  const leftText = `left ${name} ${RUN}\n\nleft body line\n`;
  const rightText = `right ${name} ${RUN}\n\nright body line\n`;
  const record = consoleRecord();
  const reading = { leg: name, ok: false, steps: [] };
  let a = null;
  mkdirSync(join(ctx.workspaceDir, dir));
  writeFileSync(join(ctx.workspaceDir, left), leftText);
  writeFileSync(rightFile, rightText);
  try {
    const aWin = `hn1tab-363-${name}-${RUN}`;
    a = await openWindow(ctx, record, { windowId: aWin, label: name });
    const { first, second } = await twoPanes(a, shellFor(ctx, aWin), left, leftText, right, rightText);
    reading.panes = { first, second };
    await record.assertClean([[name, a.page]], `${name}: after opening`);
    reading.entered = await enterMode(a.page);
    reading.steps.push("entered");
    reading.moved = await move(a.page, { left, right, first, second });
    reading.steps.push("moved");
    reading.beforeClose = { panes: await readPanes(a.page), right: await readFileTab(a.page, right) };
    const closeAt = Date.now();
    await close(a.page, right, reading.beforeClose.right.paneId);
    reading.steps.push("closed");
    await until(`${name}: the closed document's session released`, 10_000, () => {
      const sockets = a.traffic.traffic.sockets.filter((s) => s.path === right);
      return sockets.length > 0 && sockets.every((s) => s.closedAt !== null);
    }, async () => ({ sockets: a.traffic.traffic.sockets.filter((s) => s.path === right), panes: await readPanes(a.page), console: record.entries }));
    await press(a.page, "Enter");
    await sleep(500);
    reading.afterEnter = await readPanes(a.page);
    check(reading.afterEnter.mode && reading.afterEnter.stale === STALE, `${name}: Enter after the close did not leave the mode up and stale: ${JSON.stringify(reading.afterEnter)}`);
    await ctx.shot(`363-${name}-stale`, a.page);
    await endMode(a.page, "Escape");
    await sleep(500);
    reading.escaped = { panes: await readPanes(a.page), right: await readFileTab(a.page, right), left: await readFileTab(a.page, left) };
    check(reading.escaped.right.strips === 0, `${name}: the closed document is back after Escape: ${JSON.stringify(reading.escaped)}`);
    check(reading.escaped.left.doc === leftText && !reading.escaped.left.dirty && reading.escaped.left.shown, `${name}: the other document after Escape: ${JSON.stringify(reading.escaped.left)}`);
    check(readFileSync(rightFile, "utf8") === rightText, `${name}: the closed document's file changed: ${JSON.stringify(readFileSync(rightFile, "utf8"))}`);
    check(a.traffic.putsFor(right, closeAt) === 0, `${name}: A wrote the closed document by the file route`);
    await record.assertClean([[name, a.page]], `${name}: at the end`);
    reading.ok = true;
  } catch (error) {
    reading.error = error.message;
    reading.console = record.entries;
    if (a) {
      reading.atFailure = { panes: await readPanes(a.page).catch((e) => String(e)), right: await readFileTab(a.page, right).catch((e) => String(e)) };
      reading.traffic = a.traffic.summary(right);
      await ctx.shot(`363-${name}-failure`, a.page).catch(() => {});
    }
  } finally {
    if (a && !a.page.isClosed()) await a.page.close().catch(() => {});
    await a?.traffic.detach();
    rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
  }
  return reading;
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

/// Split the draft's focused pane and swap the new pane with the second
/// document's, so the document sits in the pane only the draft has.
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
  const holder = (await readFileTab(page, right)).paneId;
  await swapInto(page, right, fresh, holder);
  return { fresh, holder, split };
}

export default {
  name: "hybrid-nav-close-after-move",
  async run(ctx) {
    const legs = [];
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
    legs.push(await leg(ctx, "swap-close-button", swapped, clickClose));
    legs.push(await leg(ctx, "swap-menu", swapped, menuClose));
    legs.push(await leg(ctx, "split-close-button", splitOff, clickClose));
    const failed = legs.filter((l) => !l.ok);
    if (failed.length) {
      const error = new Error(`${failed.length} of ${legs.length} legs did not hold: ${failed.map((l) => `${l.leg}: ${l.error}`).join(" | ")}`);
      error.smokeDetails = { svelteDevBundle: devBundle, legs };
      throw error;
    }
    return { svelteDevBundle: devBundle, legs };
  },
};
