// A file tab closed during Hybrid Nav leaves the layout, and the draft, which
// places exactly the file tabs the layout held when the mode began, is stale:
// Enter does nothing until Escape ends the mode, so the commit never puts the
// closed tab back.
//
// Window A holds two documents, one in each of two panes, each attached to
// its live session. A enters Hybrid Nav, stages a split, and closes the second
// document with its strip tab's close button in the pane where the layout
// holds it. The close must release the document's session (its socket
// closes). Another program then rewrites the closed document's file. Enter
// must leave the mode up and stale ("Layout changed. Esc to discard.") with
// the staged split uncommitted, and a split key pressed then changes nothing.
// Escape ends the mode with the layout as the close left it: no strip tab for
// the closed document, the staged split gone, the first document shown with
// its text and no unsaved dot. The closed document's file must keep the other
// program's text, with no file-route write and no push of it from A, and a
// reopen must show that text. No page may log a console error or warning or
// a page error, or show a failure card.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, endMode, enterMode, openInPane, openWindow, press, readFileTab, readPanes, shellFor, sleep,
  svelteDevBundle, twoPanes, until, waitTabText,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);
const STALE = "Layout changed. Esc to discard.";

export default {
  name: "hybrid-nav-one-tab-close",
  async run(ctx) {
    const dir = `hn-one-tab-362-${RUN}`;
    const left = `${dir}/left.md`;
    const right = `${dir}/right.md`;
    const leftFile = join(ctx.workspaceDir, left);
    const rightFile = join(ctx.workspaceDir, right);
    const leftText = `left ${RUN}\n\nleft body line\n`;
    const rightText = `right ${RUN}\n\nright body line\n`;
    const otherText = `right rewritten by another program ${RUN}\n`;
    const record = consoleRecord();
    const pages = [];
    const steps = [];
    const result = { steps, readings: {} };
    let a = null;
    mkdirSync(join(ctx.workspaceDir, dir));
    writeFileSync(leftFile, leftText);
    writeFileSync(rightFile, rightText);
    const step = (label) => {
      steps.push(label);
      ctx.mark(`362:${label}`);
    };
    try {
      step("open A");
      const aWin = `hn1tab-362-a-${RUN}`;
      a = await openWindow(ctx, record, { windowId: aWin, label: "A" });
      pages.push(["A", a.page]);
      const aShell = shellFor(ctx, aWin);
      const { first, second } = await twoPanes(a, aShell, left, leftText, right, rightText);
      result.panes = { first, second };
      result.svelteDevBundle = await svelteDevBundle(a.page);
      await record.assertClean(pages, "after opening");

      step("close in the mode");
      result.readings.entered = await enterMode(a.page);
      await press(a.page, "/");
      const staged = await until("the staged split", 5_000, async () => {
        const read = await readPanes(a.page);
        return read.panes.length === 3 ? read : null;
      }, () => readPanes(a.page));
      result.readings.staged = staged;
      const closeAt = Date.now();
      const close = await a.page.$(`.pane[data-pane-id="${second}"] .tab[title="${right}"] .close`);
      check(close, `the draft draws no close button for ${right} in ${second}: ${JSON.stringify(staged)}`);
      await close.click();
      await until("the closed document's session released", 10_000, () => {
        const sockets = a.traffic.traffic.sockets.filter((s) => s.path === right);
        return sockets.length > 0 && sockets.every((s) => s.closedAt !== null);
      }, async () => ({ sockets: a.traffic.traffic.sockets.filter((s) => s.path === right), dialog: await a.page.evaluate(() => document.querySelector('[role="dialog"], [role="alertdialog"]')?.textContent?.replace(/\s+/g, " ").trim() ?? null), panes: await readPanes(a.page) }));
      writeFileSync(rightFile, otherText);
      await sleep(1_000);
      const afterClose = await readPanes(a.page);
      result.readings.afterClose = { ...afterClose, right: await readFileTab(a.page, right) };
      check(afterClose.mode, `the close ended Hybrid Nav: ${JSON.stringify(afterClose)}`);

      step("Enter does nothing");
      await press(a.page, "Enter");
      await sleep(500);
      const afterEnter = await readPanes(a.page);
      result.readings.afterEnter = afterEnter;
      check(afterEnter.mode && afterEnter.stale === STALE, `Enter after the close did not leave the mode up and stale: ${JSON.stringify(afterEnter)}`);
      check(afterEnter.panes.length === 3, `Enter after the close changed the draft: ${JSON.stringify(afterEnter)}`);
      await ctx.shot("362-stale-after-close", a.page);
      await press(a.page, "/");
      await sleep(300);
      const afterSplitKey = await readPanes(a.page);
      check(afterSplitKey.mode && afterSplitKey.panes.length === 3, `a split key in the stale draft changed it: ${JSON.stringify(afterSplitKey)}`);

      step("Escape keeps the close");
      await endMode(a.page, "Escape");
      await sleep(500);
      const escaped = await readPanes(a.page);
      result.readings.escaped = escaped;
      check(escaped.panes.length <= 2, `Escape committed the staged split: ${JSON.stringify(escaped)}`);
      const rightAfter = await readFileTab(a.page, right);
      check(rightAfter.strips === 0, `the closed document is back after Escape: ${JSON.stringify({ rightAfter, escaped })}`);
      const leftAfter = await waitTabText(a.page, left, leftText, "the first document after Escape");
      check(leftAfter.paneId === first && leftAfter.shown && leftAfter.visible, `the first document after Escape: ${JSON.stringify(leftAfter)}`);
      await sleep(3_000);
      check(readFileSync(rightFile, "utf8") === otherText, `the closed document's file lost the other program's text: ${JSON.stringify(readFileSync(rightFile, "utf8"))}`);
      check(readFileSync(leftFile, "utf8") === leftText, `the first document's file changed: ${JSON.stringify(readFileSync(leftFile, "utf8"))}`);
      const pushes = a.traffic.traffic.frames.filter((f) => f.path === right && f.direction === "sent" && f.type === "push" && f.at >= closeAt);
      check(a.traffic.putsFor(right) === 0 && pushes.length === 0, `A wrote the closed document after its close: ${JSON.stringify({ puts: a.traffic.traffic.puts, pushes })}`);
      result.socketsAfterClose = a.traffic.socketsFor(right, closeAt + 1);
      await ctx.shot("362-after-escape", a.page);

      step("a reopen reads the file");
      await openInPane(a.page, a.traffic, aShell, aWin, null, right, otherText);
      await waitTabText(a.page, right, otherText, "the reopened document");
      await record.assertClean(pages, "at the end");
      result.traffic = { left: a.traffic.summary(left), right: a.traffic.summary(right) };
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`362-failure-${label}`, page).catch(() => {});
      }
      error.smokeDetails = {
        ...result,
        console: record.entries,
        panes: a ? await readPanes(a.page).catch((e) => String(e)) : null,
        right: a ? await readFileTab(a.page, right).catch((e) => String(e)) : null,
        rightFile: (() => { try { return readFileSync(rightFile, "utf8"); } catch (e) { return String(e); } })(),
        traffic: a ? { left: a.traffic.summary(left), right: a.traffic.summary(right), sockets: a.traffic.traffic.sockets } : null,
      };
      throw error;
    } finally {
      for (const [, page] of pages) {
        if (!page.isClosed()) await page.close().catch(() => {});
      }
      await a?.traffic.detach();
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
