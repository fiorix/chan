// A file tab's find state and a Reload pressed during Hybrid Nav, on a tab
// its live document session holds. The draft places the layout's own tab, so
// the find bar's query and current match are the tab's whichever tree draws
// it and survive Enter after a layout change and Escape; and a Reload in the
// mode reads the disk through the session's resolve route and leaves the tab
// with the file's text.
//
// Window L holds two documents, one in each of two panes, each attached to
// its live session; the first holds "needle" three times. A click in its
// editor, Find, the query typed into the find bar and Enter there put the bar
// at match 2 of 3, with the keyboard in the find input. L enters Hybrid Nav,
// swaps the document's pane with its neighbour, splits, and presses Enter:
// the bar must be open in the pane the draft put the tab in, with the same
// query and match. The bar's next button must then step it to 3 of 3, so it
// answers the live tab. L enters again with the keyboard in the find input,
// swaps, and presses Escape: the bar must still read the same query and
// match. Enter and Escape pressed in the mode must reach no find input (it
// steps on Enter and closes on Escape).
//
// Reload: another program rewrites the document, its live session brings
// that text to the tab, and Reload from disk in the strip tab's menu reads
// the disk through the resolve route; a question it asks is answered with
// the disk's text. That runs once outside the mode as the control, then in
// the mode with a text holding "needle" twice: the text must reach the tab's
// editor in the draft with no unsaved dot, the Reload must ask exactly what
// it asked outside the mode and go through the resolve route, and the tab
// must hold the file's text with the find bar counting two matches. After Escape the tab shows the
// file's text, and the file is unchanged two seconds later with no
// file-route write. No page may log a console error or warning or a page
// error, or show a failure card.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  answerDialog, check, consoleRecord, dialogText, dispatchCommand, endMode, enterMode, openWindow, press, readFileTab, readPanes,
  shellFor, sleep, svelteDevBundle, swapWithNeighbour, tabMenuRow, twoPanes, until, waitTabText,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);
const USE_DISK = "Use disk text (replace everyone's live edits)";

/// The find bar of the file tab at `path` reading `query` at `counter`.
async function waitFind(page, path, query, counter, label) {
  await page.bringToFront();
  return until(label, 10_000, async () => {
    const read = await readFileTab(page, path);
    return read.find?.query === query && read.find?.counter === counter ? read : null;
  }, () => readFileTab(page, path));
}

/// Where the page's keyboard is: the find input of some editor, an editor's
/// content, or elsewhere.
function keyboardAt(page) {
  return page.evaluate(() => {
    const el = document.activeElement;
    if (el?.classList?.contains("find-input")) return "find-input";
    if (el?.closest?.(".cm-content")) return "editor";
    return el ? `${el.tagName.toLowerCase()}${el.className ? `.${String(el.className).split(" ").join(".")}` : ""}` : null;
  });
}

export default {
  name: "hybrid-nav-one-tab-find-reload",
  async run(ctx) {
    const dir = `hn-one-tab-365-${RUN}`;
    const left = `${dir}/left.md`;
    const right = `${dir}/right.md`;
    const leftFile = join(ctx.workspaceDir, left);
    const rightFile = join(ctx.workspaceDir, right);
    const leftText = `left ${RUN} needle\n\nneedle body line needle\n`;
    const rightText = `right ${RUN}\n\nright body line\n`;
    const control = `left rewritten outside the mode ${RUN} needle\n\ncontrol body line\n`;
    const reloaded = `left rewritten by another program ${RUN} needle\n\nother body needle\n`;
    const record = consoleRecord();
    const pages = [];
    const steps = [];
    const result = { steps, readings: {} };
    let l = null;
    mkdirSync(join(ctx.workspaceDir, dir));
    writeFileSync(leftFile, leftText);
    writeFileSync(rightFile, rightText);
    const step = (label) => {
      steps.push(label);
      ctx.mark(`365:${label}`);
    };
    try {
      step("open L");
      const lWin = `hn1tab-365-l-${RUN}`;
      l = await openWindow(ctx, record, { windowId: lWin, label: "L" });
      pages.push(["L", l.page]);
      const { first, second } = await twoPanes(l, shellFor(ctx, lWin), left, leftText, right, rightText);
      result.panes = { first, second };
      result.svelteDevBundle = await svelteDevBundle(l.page);
      await record.assertClean(pages, "after opening");

      step("find at match 2 of 3");
      await l.page.bringToFront();
      await l.page.click(`.pane[data-pane-id="${first}"] .editor-tab.active .cm-content`);
      await dispatchCommand(l.page, "app.find.open");
      await l.page.waitForSelector(`.pane[data-pane-id="${first}"] .find-bar .find-input`, { visible: true, timeout: 10_000 });
      await until("the find input holding the keyboard", 5_000, async () => (await keyboardAt(l.page)) === "find-input", () => keyboardAt(l.page));
      await l.page.keyboard.type("needle");
      await waitFind(l.page, left, "needle", "1 of 3", "the query's first match");
      await l.page.keyboard.press("Enter");
      result.readings.found = await waitFind(l.page, left, "needle", "2 of 3", "the second match");

      step("Enter after a swap and a split");
      result.readings.keyboardAtEnter = await keyboardAt(l.page);
      await enterMode(l.page);
      const movedTo = await swapWithNeighbour(l.page, left);
      await press(l.page, "/");
      await until("the staged split", 5_000, async () => (await readPanes(l.page)).panes.length === 3, () => readPanes(l.page));
      await endMode(l.page, "Enter");
      const committed = await waitFind(l.page, left, "needle", "2 of 3", "the find bar after Enter");
      check(committed.paneId === movedTo && committed.shown && committed.visible && committed.doc === leftText && !committed.dirty, `the tab after Enter: ${JSON.stringify(committed)}`);
      result.readings.committed = committed;
      await ctx.shot("365-find-after-enter", l.page);
      const next = await l.page.$(`.pane[data-pane-id="${movedTo}"] .find-bar [aria-label="next match"]`);
      check(next, `no next-match button in the find bar after Enter`);
      await next.click();
      await waitFind(l.page, left, "needle", "3 of 3", "the next button after Enter");
      await record.assertClean(pages, "after Enter");

      step("Escape after a swap");
      await l.page.click(`.pane[data-pane-id="${movedTo}"] .find-bar .find-input`);
      result.readings.keyboardAtEscape = await keyboardAt(l.page);
      await enterMode(l.page);
      await swapWithNeighbour(l.page, left);
      await endMode(l.page, "Escape");
      const escaped = await waitFind(l.page, left, "needle", "3 of 3", "the find bar after Escape");
      check(escaped.paneId === movedTo && escaped.shown && escaped.visible && escaped.doc === leftText && !escaped.dirty, `the tab after Escape: ${JSON.stringify(escaped)}`);
      result.readings.escaped = escaped;
      await record.assertClean(pages, "after Escape");

      // The same Reload outside the mode first: what it asks there is what it
      // must ask in the mode.
      const reloadOver = async (text, label) => {
        writeFileSync(leftFile, text);
        const merged = await waitTabText(l.page, left, text, `${label}: the other program's text through the session`, { timeoutMs: 20_000 });
        await sleep(2_000);
        const reloadAt = Date.now();
        const rows = await tabMenuRow(l.page, left, "Reload from disk");
        await sleep(500);
        const asked = await dialogText(l.page);
        if (asked !== null) await answerDialog(l.page, USE_DISK);
        await until(`${label}: the Reload's resolve request`, 10_000, () => l.traffic.traffic.resolves.some((r) => r.path === left && r.action === "reload" && r.at >= reloadAt), () => l.traffic.traffic.resolves);
        await sleep(1_000);
        return { merged, rows, asked };
      };

      step("a Reload outside the mode");
      const outside = await reloadOver(control, "outside the mode");
      result.readings.reloadOutside = outside;
      await waitTabText(l.page, left, control, "the file's text after the Reload outside the mode");

      step("a Reload in the mode");
      await enterMode(l.page);
      const inside = await reloadOver(reloaded, "in the mode");
      result.readings.reloadInside = inside;
      check(inside.merged.mode && !inside.merged.stale, `the session's text arrived outside a fresh mode: ${JSON.stringify(inside.merged)}`);
      check(inside.asked === outside.asked, `the Reload asked ${JSON.stringify(inside.asked)} in the mode and ${JSON.stringify(outside.asked)} outside it`);
      await waitTabText(l.page, left, reloaded, "the file's text in the draft after the Reload");
      const reloadedInDraft = await until("the find bar counting the file's two matches", 10_000, async () => {
        const read = await readFileTab(l.page, left);
        return read.doc === reloaded && !read.dirty && / of 2$/.test(read.find?.counter ?? "") ? read : null;
      }, () => readFileTab(l.page, left));
      check(reloadedInDraft.mode && !reloadedInDraft.stale, `the Reload in the mode: ${JSON.stringify(reloadedInDraft)}`);
      result.readings.reloadedInDraft = reloadedInDraft;
      await endMode(l.page, "Escape");
      const afterReload = await waitTabText(l.page, left, reloaded, "the reloaded tab after Escape");
      check(afterReload.shown && afterReload.visible, `the reloaded tab after Escape: ${JSON.stringify(afterReload)}`);
      await sleep(2_000);
      check(readFileSync(leftFile, "utf8") === reloaded, `the file after the Reload: ${JSON.stringify(readFileSync(leftFile, "utf8"))}`);
      check(readFileSync(rightFile, "utf8") === rightText, `the other document's file changed`);
      check(l.traffic.putsFor(left) === 0 && l.traffic.putsFor(right) === 0, `L wrote by the file route: ${JSON.stringify(l.traffic.traffic.puts)}`);
      await ctx.shot("365-after-reload", l.page);
      await record.assertClean(pages, "at the end");
      result.traffic = l.traffic.summary(left);
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`365-failure-${label}`, page).catch(() => {});
      }
      error.smokeDetails = {
        ...result,
        console: record.entries,
        panes: l ? await readPanes(l.page).catch((e) => String(e)) : null,
        left: l ? await readFileTab(l.page, left).catch((e) => String(e)) : null,
        file: (() => { try { return readFileSync(leftFile, "utf8"); } catch (e) { return String(e); } })(),
        traffic: l ? { summary: l.traffic.summary(left), resolves: l.traffic.traffic.resolves, puts: l.traffic.traffic.puts } : null,
      };
      throw error;
    } finally {
      for (const [, page] of pages) {
        if (!page.isClosed()) await page.close().catch(() => {});
      }
      await l?.traffic.detach();
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
