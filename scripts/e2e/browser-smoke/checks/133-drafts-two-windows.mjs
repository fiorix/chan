// Two windows on one workspace follow each other's drafts. Window A makes,
// discards and promotes; window B, which made none of them, shows what the
// server says:
//
//   - a draft made in A appears in B's Drafts group;
//   - B has that draft open in a tab; A discards it, and B's tab says the
//     draft no longer exists, shows the text it still holds and offers to
//     save it as a new draft or to close; the close asks before it drops
//     that text, the only copy left, and closes the tab once answered;
//   - B has a second draft open; A saves it to the workspace, and B's tab
//     follows it to the file it became.
//
// B is driven only to open what A made and to read what it shows.

import { existsSync, mkdirSync, readFileSync, rmSync } from "node:fs";
import { join } from "node:path";

import {
  assertNothingMarkedShown,
  closeDraft,
  draftsStore,
  groupNames,
  newDraft,
  openDraftsGroup,
  saveDraftToWorkspace,
  waitActiveTab,
  waitFor,
  waitGroup,
} from "../lib/drafts.mjs";

async function typeAtEnd(page, text) {
  await page.bringToFront();
  await page.click(".editor-tab.active .cm-content");
  await page.keyboard.down("Control");
  await page.keyboard.press("End");
  await page.keyboard.up("Control");
  await page.keyboard.type(text);
}

/// The close of a tab whose draft is gone, over text that is not a new
/// draft's seed, asks before it drops that text: the tab holds its only
/// copy. Read the question `page` shows, answer Close without saving, and
/// wait until the question and the tab titled `title` are gone.
async function closeWithoutSaving(page, title) {
  const question = await page
    .waitForFunction(
      () => {
        const heading = document.querySelector("#confirm-title");
        if (!heading) return null;
        const modal = heading.closest(".modal") ?? heading.parentElement;
        return {
          title: heading.textContent?.trim() ?? "",
          message: modal?.querySelector(".message")?.textContent?.trim() ?? "",
          buttons: [...(modal?.querySelectorAll("button") ?? [])].map((b) => b.textContent?.trim() ?? ""),
        };
      },
      { timeout: 15_000 },
    )
    .then((handle) => handle.jsonValue())
    .catch(() => {
      throw new Error("the close of a gone draft's tab that holds its text asked nothing");
    });
  if (
    question.title !== "Close without saving?" ||
    !question.message.includes("holds the only copy of its text") ||
    JSON.stringify(question.buttons) !== JSON.stringify(["Keep editing", "Close without saving"])
  ) {
    throw new Error(`the close of a gone draft's tab asks: ${JSON.stringify(question)}`);
  }
  await page.click(".modal button.ok");
  await page
    .waitForFunction(
      (wanted) =>
        !document.querySelector("#confirm-title") &&
        ![...document.querySelectorAll(".tabs .tab")].some((t) => t.getAttribute("title") === wanted),
      { timeout: 15_000 },
      title,
    )
    .catch(async () => {
      const tabs = await page.evaluate(() => [...document.querySelectorAll(".tabs .tab")].map((t) => t.getAttribute("title")));
      throw new Error(`Close without saving left the question or the tab ${title} open; tabs: ${tabs.join(" | ")}`);
    });
}

/// Open the draft `name` in `page` from its row in the Drafts group.
async function openFromGroup(page, name, text) {
  await page.bringToFront();
  await openDraftsGroup(page);
  await waitFor(`${name} in the other window's Drafts group`, 20_000, async () => (await groupNames(page)).includes(name));
  await page.evaluate((wanted) => {
    const row = [...document.querySelectorAll('aside[aria-label="File locations"] section[aria-label="Drafts"] button[title]')].find(
      (el) => el.getAttribute("title") === `Open draft ${wanted}`,
    );
    row?.click();
  }, name);
  await page
    .waitForFunction(
      (body) => (document.querySelector(".editor-tab.active .cm-content")?.textContent ?? "").includes(body),
      { timeout: 20_000 },
      text,
    )
    .catch(async () => {
      const shown = await page.evaluate(() => ({
        tab: document.querySelector(".tabs .tab.active")?.getAttribute("title") ?? null,
        text: (document.querySelector(".editor-tab.active .cm-content")?.textContent ?? "").slice(0, 120),
      }));
      throw new Error(`the other window did not show ${name}'s text after opening it: ${JSON.stringify(shown)}`);
    });
}

/// Wait until what was typed in a draft has been saved to the store: the
/// other window reads the draft from the server when it opens it.
async function savedInStore(ctx, draft, text) {
  const file = join(draftsStore(ctx, draft.name), draft.path);
  await waitFor(`${draft.name}'s text in the store`, 20_000, () => readFileSync(file, "utf8").includes(text));
}

/// Wait until the active tab in `page` shows no unsaved marker and no write
/// of `draft` is on the wire in any window, so Save draft is pressed
/// on a tab whose save has ended. The wait's span is logged and marked on
/// the check's timeline.
async function settledBeforePress(ctx, page, draft) {
  const started = Date.now();
  let state = null;
  const settled = async () => {
    const unsaved = await page.evaluate(() => !!document.querySelector(".tabs .tab.active .dirty.unsaved"));
    const writes = ctx
      .pendingEvidence()
      .flatMap(({ page: label, requests }) => requests.map((request) => ({ page: label, ...request })))
      .filter(({ method, url }) => method === "PUT" && new URL(url).searchParams.get("draft_id") === draft.id)
      .map(({ page: label, url, ageMs }) => ({ page: label, url, ageMs }));
    state = { unsaved, writes };
    return !unsaved && writes.length === 0;
  };
  try {
    await waitFor(`${draft.name}'s tab saved with no write on the wire`, 20_000, settled);
  } catch (e) {
    throw new Error(`${e.message}; last seen ${JSON.stringify(state)}`);
  }
  const spanMs = Date.now() - started;
  ctx.mark("drafts133:settled-before-press", { draft: draft.name, spanMs });
  console.log(`[drafts133] ${draft.name} settled before the press in ${spanMs} ms`);
}

export default {
  name: "drafts-two-windows",
  async run(ctx) {
    const A = ctx.page;
    const stamp = Date.now().toString(36);
    const dir = `smoke-drafts-${stamp}`;
    const target = `${dir}/shared.md`;
    const bId = `drafts-peer-${stamp}`;
    let B;
    try {
      const url = new URL(ctx.serverUrl);
      url.searchParams.set("w", bId);
      B = await ctx.browser.newPage();
      await B.goto(url.href, { waitUntil: "domcontentloaded", timeout: 60_000 });
      await B.waitForSelector(".pane", { timeout: 30_000 });
      await ctx.waitWindowLive(bId);

      // A makes a draft; B's group shows it and B opens it.
      const gone = await newDraft(ctx, A);
      await typeAtEnd(A, `\n\nto discard ${stamp}\n`);
      await savedInStore(ctx, gone, `to discard ${stamp}`);
      await openDraftsGroup(B);
      await openFromGroup(B, gone.name, `to discard ${stamp}`);

      // A discards it; B's tab says so.
      await closeDraft(A, "discard");
      await B.bringToFront();
      await B.waitForFunction(
        () => document.querySelector(".editor-tab.active .missing-title")?.textContent?.trim() === "This draft no longer exists",
        { timeout: 20_000 },
      ).catch(() => {
        throw new Error("the other window's tab did not say the discarded draft no longer exists");
      });
      const state = await B.evaluate(() => ({
        offered: [...document.querySelectorAll(".editor-tab.active .missing-actions button")].map((b) => b.textContent.trim()),
        text: document.querySelector(".editor-tab.active .missing-file-state textarea")?.value ?? null,
      }));
      if (JSON.stringify(state.offered) !== JSON.stringify(["Save as new draft", "Close"])) {
        throw new Error(`a gone draft's tab offers: ${state.offered.join(", ")}`);
      }
      if (!state.text?.includes(`to discard ${stamp}`)) {
        throw new Error(`a gone draft's tab does not show the text it holds: ${JSON.stringify(state.text)}`);
      }
      await assertNothingMarkedShown(B, [gone.id], "B, on the gone draft");
      await ctx.shot("b-gone", B);
      const close = (
        await B.evaluateHandle(
          () =>
            [...document.querySelectorAll(".editor-tab.active .missing-actions button")].find(
              (b) => b.textContent.trim() === "Close",
            ) ?? null,
        )
      ).asElement();
      if (!close) throw new Error("a gone draft's tab has no Close button");
      await waitActiveTab(B, `Drafts/${gone.path}`, "B on the gone draft's tab");
      await close.click();
      await closeWithoutSaving(B, `Drafts/${gone.path}`);
      await waitGroup(B, gone.name, false);

      // A makes a second draft; B opens it; A saves it to the workspace.
      const kept = await newDraft(ctx, A);
      await typeAtEnd(A, `\n\nto keep ${stamp}\n`);
      await savedInStore(ctx, kept, `to keep ${stamp}`);
      await openFromGroup(B, kept.name, `to keep ${stamp}`);
      mkdirSync(join(ctx.workspaceDir, dir));
      await settledBeforePress(ctx, A, kept);
      await saveDraftToWorkspace(A, target);
      await waitFor("the promoted file in the workspace", 20_000, () => existsSync(join(ctx.workspaceDir, target)));
      await B.bringToFront();
      await waitActiveTab(B, target, "B's tab following the promoted file");
      await B.waitForFunction(
        (text) =>
          (document.querySelector(".editor-tab.active .cm-content")?.textContent ?? "").includes(text) &&
          !document.querySelector(".editor-tab.active .missing-title"),
        { timeout: 20_000 },
        `to keep ${stamp}`,
      );
      await waitGroup(B, kept.name, false);
      await assertNothingMarkedShown(B, [gone.id, kept.id], "B, after the promotion");
      await ctx.shot("b-followed", B);

      return { gone, kept, target };
    } finally {
      await A.bringToFront().catch(() => {});
      await A
        .evaluate((promoted) => {
          if (document.querySelector(".tabs .tab.active")?.getAttribute("title") === promoted) {
            window.dispatchEvent(new CustomEvent("chan:command", { detail: { name: "app.tab.close" } }));
          }
        }, target)
        .catch(() => {});
      await B?.close().catch(() => {});
      rmSync(join(ctx.workspaceDir, dir), { recursive: true, force: true });
    }
  },
};
