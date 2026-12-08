// A classic save and a Reload pressed during Hybrid Nav act on the file tab
// as they do outside it, since the draft places the layout's own tab: the
// save writes the file and the tab reads saved while the mode is up, the
// Reload takes the file's text, and Enter after a layout change keeps both.
//
// Window C has the page's `chan.docsync` flag off, so its file tabs hold no
// document session and save by the file route (`PUT /api/fs/<path>`); the
// check asserts C opened no document socket. C holds two documents, one in
// each of two panes.
//
// Save: a marker typed into the first document, and Hybrid Nav entered at
// once, before the 800 ms autosave. The autosave's PUT must start after the
// mode began (a PUT before it is an environment error, not a pass), the file
// must hold exactly the typed text while the mode is still up, and the tab's
// unsaved dot must clear in the draft. A swap, a split and Enter then commit
// three panes with the tab where the draft put it, its text exactly the typed
// text (the keys pressed in the mode, with the keyboard in that editor when
// the mode began, reach no editor), and no unsaved dot.
//
// Reload: in the mode, another program rewrites the first document. The
// tab's changed-on-disk notice must appear in its editor; Reload from disk in
// the strip tab's menu, with no question, must give the tab the file's text
// with no unsaved dot and no notice while the mode is up. A swap and Enter
// then commit it, and the tab must keep the file's text, with no file-route
// write after the Reload and the file unchanged two seconds later. No page
// may log a console error or warning or a page error, or show a failure card.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, endMode, enterMode, openWindow, press, readFileTab, readPanes, shellFor, sleep,
  svelteDevBundle, swapInto, swapWithNeighbour, tabMenuRow, twoPanes, typeAtLineEnd, until, waitFile, waitTabText,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);
const CHANGED = "This file changed. Your text is still in this tab.";

export default {
  name: "hybrid-nav-one-tab-classic",
  async run(ctx) {
    const dir = `hn-one-tab-364-${RUN}`;
    const left = `${dir}/left.md`;
    const right = `${dir}/right.md`;
    const leftFile = join(ctx.workspaceDir, left);
    const rightFile = join(ctx.workspaceDir, right);
    const head = `left ${RUN}`;
    const tail = "\n\nleft body line\n";
    const rightText = `right ${RUN}\n\nright body line\n`;
    const marker = `S1x${RUN}`;
    const saved = `${head} ${marker}${tail}`;
    const reloaded = `left rewritten by another program ${RUN}\n\nother body line\n`;
    const record = consoleRecord();
    const pages = [];
    const steps = [];
    const result = { steps, readings: {} };
    let c = null;
    mkdirSync(join(ctx.workspaceDir, dir));
    writeFileSync(leftFile, `${head}${tail}`);
    writeFileSync(rightFile, rightText);
    const step = (label) => {
      steps.push(label);
      ctx.mark(`364:${label}`);
    };
    try {
      step("open C");
      const cWin = `hn1tab-364-c-${RUN}`;
      c = await openWindow(ctx, record, { windowId: cWin, label: "C", classic: true });
      pages.push(["C", c.page]);
      const { first, second } = await twoPanes(c, shellFor(ctx, cWin), left, `${head}${tail}`, right, rightText, { live: false });
      result.panes = { first, second };
      result.svelteDevBundle = await svelteDevBundle(c.page);
      await sleep(1_000);
      check(c.traffic.traffic.sockets.length === 0, `the classic window opened document sockets: ${JSON.stringify(c.traffic.traffic.sockets)}`);
      await record.assertClean(pages, "after opening");

      step("a classic save in the mode");
      await typeAtLineEnd(c.page, left, 1, ` ${marker}`);
      const beforeMode = Date.now();
      const entered = await enterMode(c.page);
      result.readings.entered = entered;
      const put = await until("the autosave's PUT", 10_000, () => c.traffic.traffic.puts.find((p) => p.path === left) ?? null, () => c.traffic.traffic.puts);
      if (put.at < beforeMode) {
        const error = new Error(`the autosave's PUT started ${beforeMode - put.at} ms before Hybrid Nav began; the save in the mode was not exercised`);
        error.smokeEnvironment = true;
        throw error;
      }
      await waitFile(leftFile, saved, "the typed text in the file");
      const savedInDraft = await waitTabText(c.page, left, saved, "the tab saved in the draft");
      check(savedInDraft.mode && !savedInDraft.stale, `the save did not land while the mode was up: ${JSON.stringify(savedInDraft)}`);
      result.readings.savedInDraft = savedInDraft;
      await ctx.shot("364-saved-in-draft", c.page);
      await swapInto(c.page, left, second, first);
      await press(c.page, "/");
      await until("the staged split", 5_000, async () => (await readPanes(c.page)).panes.length === 3, () => readPanes(c.page));
      await endMode(c.page, "Enter");
      const committed = await readPanes(c.page);
      result.readings.committedSave = committed;
      check(committed.panes.length === 3, `Enter did not commit three panes: ${JSON.stringify(committed)}`);
      const afterSave = await waitTabText(c.page, left, saved, "the saved tab after Enter");
      check(afterSave.paneId === second && afterSave.shown && afterSave.visible, `the saved tab after Enter: ${JSON.stringify(afterSave)}`);
      await sleep(1_500);
      check(readFileSync(leftFile, "utf8") === saved, `the file after Enter: ${JSON.stringify(readFileSync(leftFile, "utf8"))}`);
      result.readings.savePuts = c.traffic.putsFor(left);
      await record.assertClean(pages, "after the save");

      step("a Reload in the mode");
      await enterMode(c.page);
      writeFileSync(leftFile, reloaded);
      const notice = await until("the changed-on-disk notice in the draft", 15_000, async () => {
        const read = await readFileTab(c.page, left);
        return read.banners?.includes(CHANGED) ? read : null;
      }, () => readFileTab(c.page, left));
      check(notice.mode && notice.doc === saved, `the notice came, but not over the tab's own text in the mode: ${JSON.stringify(notice)}`);
      const reloadAt = Date.now();
      result.readings.menuRows = await tabMenuRow(c.page, left, "Reload from disk");
      await sleep(300);
      const asked = await c.page.evaluate(() => document.querySelector('[role="dialog"][aria-modal="true"], [role="alertdialog"]')?.textContent?.replace(/\s+/g, " ").trim() ?? null);
      check(asked === null, `Reload from disk asked over a saved tab: ${asked}`);
      const reloadedInDraft = await waitTabText(c.page, left, reloaded, "the file's text in the draft");
      check(reloadedInDraft.mode && !reloadedInDraft.stale && !reloadedInDraft.banners.includes(CHANGED), `the Reload in the mode: ${JSON.stringify(reloadedInDraft)}`);
      result.readings.reloadedInDraft = reloadedInDraft;
      await ctx.shot("364-reloaded-in-draft", c.page);
      const movedTo = await swapWithNeighbour(c.page, left);
      await endMode(c.page, "Enter");
      const afterReload = await waitTabText(c.page, left, reloaded, "the reloaded tab after Enter");
      check(afterReload.paneId === movedTo && afterReload.shown && afterReload.visible, `the reloaded tab after Enter: ${JSON.stringify(afterReload)}`);
      await sleep(2_000);
      check(readFileSync(leftFile, "utf8") === reloaded, `the file after the Reload and Enter: ${JSON.stringify(readFileSync(leftFile, "utf8"))}`);
      check(c.traffic.putsFor(left, reloadAt) === 0, `the tab wrote the file after the Reload: ${JSON.stringify(c.traffic.traffic.puts)}`);
      check(readFileSync(rightFile, "utf8") === rightText && c.traffic.putsFor(right) === 0, `the other document was written: ${JSON.stringify(c.traffic.traffic.puts)}`);
      check(c.traffic.traffic.sockets.length === 0, `the classic window opened document sockets: ${JSON.stringify(c.traffic.traffic.sockets)}`);
      await ctx.shot("364-after-reload-enter", c.page);
      await record.assertClean(pages, "at the end");
      result.puts = c.traffic.traffic.puts;
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`364-failure-${label}`, page).catch(() => {});
      }
      error.smokeDetails = {
        ...result,
        console: record.entries,
        panes: c ? await readPanes(c.page).catch((e) => String(e)) : null,
        left: c ? await readFileTab(c.page, left).catch((e) => String(e)) : null,
        file: (() => { try { return readFileSync(leftFile, "utf8"); } catch (e) { return String(e); } })(),
        puts: c?.traffic.traffic.puts ?? null,
      };
      throw error;
    } finally {
      for (const [, page] of pages) {
        if (page.isClosed()) continue;
        await page.evaluate(() => localStorage.removeItem("chan.docsync")).catch(() => {});
        await page.close().catch(() => {});
      }
      await c?.traffic.detach();
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
