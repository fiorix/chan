// A real library discards two disconnected pages: one learns on attach
// without a pending save, the other through a held PUT released after discard.
// Only transport delivery is interrupted; membership and blob writes use the
// fixture's real host and persistent workspace store.

import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fetchWindows, goto, killChild, poll, spawnDevserver, wait } from "../lib/launcher-devserver.mjs";

const COVER = '[data-cover="session-ended"]';
const layout = { layout: { k: "l", f: 1, t: [{ p: "first.md", m: "wysiwyg", a: 1 }, { p: "second.md", m: "wysiwyg" }] } };

async function request(origin, path, token, method = "GET", body) {
  return fetch(new URL(path, origin), {
    method, headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
    ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    signal: AbortSignal.timeout(30_000),
  });
}

function observeSockets() {
  const Native = window.WebSocket;
  const probe = window.__discard358 = { blocked: false, sockets: [], notices: 0 };
  window.WebSocket = new Proxy(Native, {
    construct(target, args) {
      const url = new URL(String(args[0]), location.href);
      if (!url.pathname.endsWith("/ws") || url.pathname.includes("/api/")) return Reflect.construct(target, args);
      const managed = url.searchParams.get("managed");
      if (probe.blocked) url.pathname = "/__discard358_unavailable_watch__";
      const socket = Reflect.construct(target, [url.href, ...args.slice(1)]);
      probe.sockets.push({ socket, managed, blocked: probe.blocked });
      socket.addEventListener("message", (event) => {
        try { if (JSON.parse(event.data).command === "window_discarded") probe.notices += 1; } catch { /* Other frames. */ }
      });
      return socket;
    },
  });
}

async function selectSecond(page) {
  const tab = await poll("second file tab", async () => {
    for (const candidate of await page.$$(".tab")) {
      if (await candidate.evaluate((node) => node.textContent.includes("second.md"))) return candidate;
    }
    return null;
  });
  await tab.click();
}

export default {
  name: "managed-window-discard",
  async run(ctx) {
    const fixture = mkdtempSync(join(tmpdir(), "chan-discard358-"));
    const chanHome = join(fixture, "home");
    const workspace = join(fixture, "workspace");
    mkdirSync(chanHome);
    mkdirSync(workspace);
    for (const name of ["first.md", "second.md"]) writeFileSync(join(workspace, name), `# ${name}\n`);
    const devserver = spawnDevserver(ctx.chanBin, chanHome, ["--no-tunnel"]);
    const pages = [];
    const receipts = [];
    try {
      const address = new URL(await devserver.url);
      const origin = address.origin;
      const token = address.searchParams.get("t");
      assert.ok(token);
      assert.equal((await request(origin, "/api/library/workspaces", token, "POST", { path: workspace })).status, 200);
      for (const arm of ["attach", "PUT"]) {
        const minted = await request(origin, "/api/library/windows", token, "POST", { kind: "workspace", workspace_path: workspace, origin: "browser" });
        assert.equal(minted.status, 200);
        const record = await minted.json();
        const session = `${record.prefix}/api/session?w=${encodeURIComponent(record.window_id)}`;
        const managed = `${session}&managed=${encodeURIComponent(record.library_id)}`;
        assert.equal((await request(origin, managed, record.token, "PUT", layout)).status, 204);
        const blobs = readdirSync(join(chanHome, "workspaces")).map((key) => join(chanHome, "workspaces", key, "sessions", record.window_id)).filter(existsSync);
        assert.equal(blobs.length, 1, "fixture established one real persistent layout blob");
        assert.deepEqual(JSON.parse(readFileSync(blobs[0], "utf8")), layout);

        const page = await ctx.browser.newPage();
        pages.push(page);
        await page.evaluateOnNewDocument(observeSockets);
        const puts = [];
        let hold = false;
        let held = null;
        await page.setRequestInterception(true);
        page.on("request", (req) => {
          if (req.isInterceptResolutionHandled()) return;
          const url = new URL(req.url());
          if (req.method() === "PUT" && url.pathname.endsWith("/api/session")) {
            puts.push({ managed: url.searchParams.get("managed"), status: null, request: req });
            if (hold) { held = req; return; }
          }
          void req.continue().catch(() => {});
        });
        page.on("response", (response) => {
          const put = puts.find((entry) => entry.request === response.request());
          if (put) put.status = response.status();
        });
        const url = new URL(`${record.prefix}/`, origin);
        for (const [key, value] of Object.entries({ w: record.window_id, lib: record.library_id, t: record.token })) url.searchParams.set(key, value);
        await goto(page, url.href);
        await page.waitForSelector(".pane", { timeout: 30_000 });
        await poll("managed row connected", async () => (await fetchWindows(origin, token)).find((row) => row.window_id === record.window_id && row.connected));
        await wait(1_750); // Two save debounces plus margin; establish the no-pending-save arm.
        await poll("startup saves settled", () => puts.every((put) => put.status !== null));
        assert.ok(puts.every((put) => put.status === 204), "startup saves have all settled");
        assert.equal(await page.evaluate(() => window.__discard358.sockets[0].managed), record.library_id);
        const before = puts.length;
        if (arm === "PUT") {
          hold = true;
          await selectSecond(page);
          await poll("layout PUT held before server admission", () => held);
        }
        await page.evaluate(() => {
          window.__discard358.blocked = true;
          for (const { socket } of window.__discard358.sockets) socket.close();
        });
        await poll("disconnected managed row", async () => (await fetchWindows(origin, token)).find((row) => row.window_id === record.window_id && !row.connected));
        assert.equal((await request(origin, `/api/library/windows/${record.window_id}`, token, "DELETE")).status, 204);
        assert.ok(!existsSync(blobs[0]), "library discard removed the saved blob");
        assert.equal(await page.evaluate(() => window.__discard358.notices), 0, "no discard broadcast reached the absent socket");
        if (arm === "PUT") {
          hold = false;
          await held.continue();
          held = null;
          await poll("held PUT refused by the real host", () => puts.at(-1)?.status === 410);
        } else {
          await page.evaluate(() => {
            window.__discard358.blocked = false;
            window.dispatchEvent(new Event("online"));
          });
        }
        await page.waitForSelector(COVER, { timeout: 30_000 });
        assert.equal(await page.$eval(COVER, (node) => node.getAttribute("aria-label")), "closed by the session leader");
        const notices = await page.evaluate(() => window.__discard358.notices);
        assert.equal(notices, arm === "attach" ? 1 : 0, "the selected attach or PUT path established discard");
        const count = await page.evaluate(() => window.__discard358.sockets.length);
        await page.evaluate(() => {
          window.__discard358.blocked = false;
          window.dispatchEvent(new Event("online"));
          const restored = new Event("pageshow");
          Object.defineProperty(restored, "persisted", { value: true });
          window.dispatchEvent(restored);
        });
        await wait(2_000); // Past the first retry and two layout-save debounces.
        assert.equal(await page.evaluate(() => window.__discard358.sockets.length), count, "wake did not redial the retired window");
        assert.equal(puts.length, before + (arm === "PUT" ? 1 : 0), "no queued or later save followed discard");
        assert.ok(puts.every((put) => put.managed === record.library_id));
        assert.equal((await request(origin, session, record.token)).status, 204);
        assert.ok(!existsSync(blobs[0]), "neither attach nor refused PUT resurrected the persistent blob");
        await ctx.shot(`discard-${arm.toLowerCase()}`, page);
        receipts.push({ arm, notices, refusedPuts: puts.filter((put) => put.status === 410).length, blobAbsent: true });
        await page.close();
      }
      return { receipts, store: "real workspace session files", guarantee: "membership before write, not atomic discard versus write" };
    } finally {
      for (const page of pages) await page.close().catch(() => {});
      await killChild(devserver.child);
      rmSync(fixture, { recursive: true, force: true });
    }
  },
};
