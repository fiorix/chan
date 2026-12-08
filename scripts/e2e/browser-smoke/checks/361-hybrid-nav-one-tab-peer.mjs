// Hybrid Nav's draft places the layout's own file tab, so an edit another
// page makes through the document's live session during the mode is in the
// tab whichever tree draws it, and stays there whether the mode ends by
// Escape or by Enter after a layout change.
//
// Window A holds two documents, one in each of two panes, each attached to
// its live session; a peer window holds the first. With A's keyboard in the
// first document's editor, A enters Hybrid Nav and swaps the two panes, and
// the peer types a marker: A's draft must show it in the tab's editor (kept
// mounted under the preview, now in the other pane) with no unsaved dot.
// Escape must leave the tab where the layout had it with the marker once, no
// unsaved dot, and the file holding exactly that text. A enters again, swaps,
// splits, the peer types a second marker, and Enter commits three panes with
// the document in the pane the draft put it in, both markers once. The tab
// must then be the live one: a third marker the peer types after Enter shows
// in A, and a fourth A types reaches the peer and the file, each once, with
// no file-route write from A at any time. The keys pressed in the mode
// (`a`, `d`, `/`, Escape, Enter) must reach no editor: the file and the
// editors hold exactly the typed markers. No page may log a console error or
// warning or a page error, or show a failure card.

import { mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import {
  check, consoleRecord, count, endMode, enterMode, focusEditor, openInPane, openWindow, press, readFileTab, readPanes,
  shellFor, svelteDevBundle, swapInto, twoPanes, typeAtLineEnd, until, waitFile, waitTabText,
} from "../lib/hybrid-nav-files.mjs";

const RUN = Date.now().toString(36);

export default {
  name: "hybrid-nav-one-tab-peer",
  async run(ctx) {
    const dir = `hn-one-tab-361-${RUN}`;
    const left = `${dir}/left.md`;
    const right = `${dir}/right.md`;
    const leftFile = join(ctx.workspaceDir, left);
    const rightFile = join(ctx.workspaceDir, right);
    const head = `left ${RUN}`;
    const tail = "\n\nleft body line\n";
    const rightText = `right ${RUN}\n\nright body line\n`;
    const record = consoleRecord();
    const pages = [];
    const steps = [];
    const result = { steps, readings: {} };
    let a = null;
    let peer = null;
    mkdirSync(join(ctx.workspaceDir, dir));
    writeFileSync(leftFile, `${head}${tail}`);
    writeFileSync(rightFile, rightText);
    const step = (label) => {
      steps.push(label);
      ctx.mark(`361:${label}`);
    };
    try {
      step("open A and the peer");
      const aWin = `hn1tab-361-a-${RUN}`;
      a = await openWindow(ctx, record, { windowId: aWin, label: "A" });
      pages.push(["A", a.page]);
      const aShell = shellFor(ctx, aWin);
      const { first, second } = await twoPanes(a, aShell, left, `${head}${tail}`, right, rightText);
      result.panes = { first, second };
      result.svelteDevBundle = await svelteDevBundle(a.page);
      const peerWin = `hn1tab-361-peer-${RUN}`;
      peer = await openWindow(ctx, record, { windowId: peerWin, label: "peer" });
      pages.push(["peer", peer.page]);
      await openInPane(peer.page, peer.traffic, shellFor(ctx, peerWin), peerWin, null, left, `${head}${tail}`);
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

      step("Escape after a swap and a peer edit");
      await focusEditor(a.page, left);
      const entered1 = await enterMode(a.page);
      result.readings.enterEscape = entered1;
      await swapInto(a.page, left, second, first);
      await until("the moved editor settling in the draft", 10_000, async () => {
        const read = await readFileTab(a.page, left);
        return read.paneId === second && read.editors === 1 && read.doc === text() ? read : null;
      }, () => readFileTab(a.page, left));
      await peerTypes(`M1x${RUN}`);
      const inDraft1 = await waitTabText(a.page, left, text(), "the peer's first marker in A's draft");
      check(inDraft1.mode && !inDraft1.stale && inDraft1.paneId === second, `the first marker came in, but not in the fresh draft's moved pane: ${JSON.stringify(inDraft1)}`);
      assertOnce(inDraft1, "A's draft");
      result.readings.inDraft1 = inDraft1;
      await ctx.shot("361-draft-peer-edit", a.page);
      await endMode(a.page, "Escape");
      const escaped = await waitTabText(a.page, left, text(), "the first marker after Escape");
      check(escaped.paneId === first && escaped.shown && escaped.visible, `Escape did not put the tab back where the layout had it, shown: ${JSON.stringify(escaped)}`);
      assertOnce(escaped, "after Escape");
      const rightAfterEscape = await readFileTab(a.page, right);
      check(rightAfterEscape.paneId === second && rightAfterEscape.doc === rightText && !rightAfterEscape.dirty, `the other document after Escape: ${JSON.stringify(rightAfterEscape)}`);
      result.readings.escaped = escaped;
      await waitFile(leftFile, text(), "the first marker in the file");
      await ctx.shot("361-after-escape", a.page);
      await record.assertClean(pages, "after Escape");

      step("Enter after a swap, a split and a peer edit");
      await focusEditor(a.page, left);
      const entered2 = await enterMode(a.page);
      result.readings.enterCommit = entered2;
      await swapInto(a.page, left, second, first);
      await press(a.page, "/");
      const staged = await until("the staged split", 5_000, async () => {
        const read = await readPanes(a.page);
        return read.panes.length === 3 ? read : null;
      }, () => readPanes(a.page));
      result.readings.staged = staged;
      await until("the moved editor settling in the draft", 10_000, async () => {
        const read = await readFileTab(a.page, left);
        return read.paneId === second && read.editors === 1 && read.doc === text() ? read : null;
      }, () => readFileTab(a.page, left));
      await peerTypes(`M2x${RUN}`);
      const inDraft2 = await waitTabText(a.page, left, text(), "the peer's second marker in A's draft");
      check(inDraft2.mode && !inDraft2.stale && inDraft2.paneId === second, `the second marker came in, but not in the fresh draft's moved pane: ${JSON.stringify(inDraft2)}`);
      assertOnce(inDraft2, "A's draft");
      await endMode(a.page, "Enter");
      const committed = await readPanes(a.page);
      result.readings.committed = committed;
      check(committed.panes.length === 3, `Enter did not commit the draft's three panes: ${JSON.stringify(committed)}`);
      const entered = await waitTabText(a.page, left, text(), "both markers after Enter");
      check(entered.paneId === second && entered.shown && entered.visible, `Enter did not put the tab where the draft placed it, shown: ${JSON.stringify(entered)}`);
      assertOnce(entered, "after Enter");
      const rightAfterEnter = await readFileTab(a.page, right);
      check(rightAfterEnter.paneId === first && rightAfterEnter.doc === rightText && !rightAfterEnter.dirty, `the other document after Enter: ${JSON.stringify(rightAfterEnter)}`);
      await waitFile(leftFile, text(), "both markers in the file");
      await ctx.shot("361-after-enter", a.page);
      await record.assertClean(pages, "after Enter");

      step("the committed tab is the live one");
      await peerTypes(`M3x${RUN}`);
      assertOnce(await waitTabText(a.page, left, text(), "the peer's third marker in A after Enter"), "A after Enter");
      await typeAtLineEnd(a.page, left, 1, ` M4x${RUN}`);
      markers.push(`M4x${RUN}`);
      assertOnce(await waitTabText(peer.page, left, text(), "A's own marker at the peer"), "the peer");
      await waitFile(leftFile, text(), "A's own marker in the file");
      assertOnce(await waitTabText(a.page, left, text(), "A's tab saved after its own marker"), "A after its own marker");
      check(readFileSync(rightFile, "utf8") === rightText, `the other document's file changed: ${JSON.stringify(readFileSync(rightFile, "utf8"))}`);
      check(a.traffic.putsFor(left) === 0 && a.traffic.putsFor(right) === 0, `A wrote by the file route: ${JSON.stringify(a.traffic.traffic.puts)}`);
      await ctx.shot("361-live-after-enter", a.page);
      await record.assertClean(pages, "at the end");
      result.markers = markers;
      result.traffic = { A: a.traffic.summary(left), peer: peer.traffic.summary(left) };
      return result;
    } catch (error) {
      for (const [label, page] of pages) {
        if (!page.isClosed()) await ctx.shot(`361-failure-${label}`, page).catch(() => {});
      }
      error.smokeDetails = {
        ...result,
        console: record.entries,
        panes: a ? await readPanes(a.page).catch((e) => String(e)) : null,
        left: a ? await readFileTab(a.page, left).catch((e) => String(e)) : null,
        file: (() => { try { return readFileSync(leftFile, "utf8"); } catch (e) { return String(e); } })(),
        traffic: a ? { A: a.traffic.summary(left), peer: peer?.traffic.summary(left) ?? null } : null,
      };
      throw error;
    } finally {
      for (const [, page] of pages) {
        if (!page.isClosed()) await page.close().catch(() => {});
      }
      await a?.traffic.detach();
      await peer?.traffic.detach();
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
