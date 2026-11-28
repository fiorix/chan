import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { WebKitPage, plantProbe, readLeg } from "./survey-links-native.mjs";
import { URL_TARGET, judgeLeg } from "./survey-links-verdict.mjs";

// Offline test of survey-links-native.mjs's own reading: the order a leg
// is read in, with the desktop's reads made up; the inspector session over
// a made-up socket; and the page's probe among the listeners the desktop's
// workspace page carries. No desktop, no page.

const START = "http://127.0.0.1:41000/workspace-ws/";
const appeared = {
  targetPane: "pane-a", awayPane: "pane-b", focusedPane: "pane-b", keyboard: "away",
  surveyOpen: true, targetTabActive: true, awayTabActive: true, dropDowns: 0,
};
const tabbedToLink = (obs) => Object.assign(obs, {
  point: { x: 400, y: 80, hit: "DIV.survey-overlay per-terminal", onOverlay: true, inTerminal: true },
  onCard: { ...appeared, focusedPane: "pane-a", keyboard: "survey" },
  onLink: `link:${URL_TARGET}`,
});
const home = { at: START, probed: true };
const reloaded = new Error("the page's probe is gone: the page was loaded again");
const failedNames = (judged) => judged.lines.filter((l) => l.pass === false).map((l) => l.name);

/// The desktop as a leg reads it: `places` are where the page is at each
/// read of its place, in order, an Error for a read that throws; `ask`
/// puts the leg's question. `calls` keeps the order the leg read in.
function desktop({ places, ask, state = appeared }) {
  const calls = [];
  const io = {
    where: async () => {
      calls.push("where");
      const place = places.shift();
      if (place instanceof Error) throw place;
      return place;
    },
    raise: async () => {
      calls.push("raise");
      return { target: 0, away: 0 };
    },
    state: async () => {
      calls.push("state");
      if (state instanceof Error) throw state;
      return state;
    },
    ask: async (obs) => {
      calls.push("ask");
      await ask(obs);
    },
    settle: async () => {
      calls.push("settle");
    },
    ptyBytes: () => ({ target: [], away: [] }),
    failed: async () => {
      calls.push("failed");
    },
    describe: (error) => error.message,
  };
  return { io, calls };
}

test("a leg whose action loads the page again or takes it away is read where the page then is, and fails", async () => {
  for (const after of [{ at: START, probed: false }, { at: "https://example.com/notes/survey-native", probed: false }]) {
    const obs = { startAt: START };
    const { io, calls } = desktop({ places: [home, after], ask: async (o) => { tabbedToLink(o); throw reloaded; } });
    await readLeg(obs, io);
    assert.deepEqual(calls, ["where", "raise", "state", "ask", "failed", "settle", "where"]);
    assert.equal(obs.error, reloaded.message);
    assert.deepEqual(obs.where, after);
    const judged = judgeLeg("tab-mod-enter", obs);
    assert.equal(judged.status, "fail");
    assert.deepEqual(failedNames(judged), ["the page stays on the app"]);
  }
});

test("a leg that starts where an earlier leg took the page raises no survey and is inconclusive", async () => {
  for (const start of [{ at: START, probed: false }, new Error("inspector evaluation timed out")]) {
    const obs = { startAt: START };
    const { io, calls } = desktop({ places: [start], ask: async () => assert.fail("the leg was asked") });
    await readLeg(obs, io);
    assert.deepEqual(calls.filter((c) => c !== "failed"), ["where"]);
    assert.equal(judgeLeg("click", obs).status, "inconclusive");
  }
});

test("a survey that was never read leaves the end unread, and an end that cannot be read stays unread", async () => {
  const early = { startAt: START };
  const never = desktop({ places: [home], state: new Error("inspector evaluation timed out"), ask: async () => assert.fail("asked") });
  await readLeg(early, never.io);
  assert.deepEqual(never.calls, ["where", "raise", "state", "failed"]);
  assert.equal(judgeLeg("click", early).status, "inconclusive");

  const blind = { startAt: START };
  const { io } = desktop({ places: [home, new Error("inspector socket closed")], ask: async (o) => { tabbedToLink(o); throw reloaded; } });
  await readLeg(blind, io);
  assert.equal(blind.where, undefined);
  assert.equal(blind.whereError, "inspector socket closed");
  assert.equal(judgeLeg("tab-mod-enter", blind).status, "inconclusive");
});

test("a read of the PTYs that throws is the leg's error, and the page's place is still read", async () => {
  const obs = { startAt: START };
  const { io } = desktop({ places: [home, home], ask: async (o) => tabbedToLink(o) });
  io.ptyBytes = () => {
    throw new Error("EACCES: a.bytes");
  };
  await readLeg(obs, io);
  assert.equal(obs.error, "EACCES: a.bytes");
  assert.deepEqual(obs.where, home);
  assert.equal(judgeLeg("tab-mod-enter", obs).status, "inconclusive");
});

test("a survey that did not appear as the legs need is not asked, and its end is still read", async () => {
  const obs = { startAt: START };
  const { io, calls } = desktop({
    places: [home, home], state: { ...appeared, focusedPane: "pane-a" }, ask: async () => assert.fail("asked"),
  });
  await readLeg(obs, io);
  assert.deepEqual(calls, ["where", "raise", "state", "settle", "where"]);
  assert.equal(judgeLeg("press", obs).status, "inconclusive");
});

/// An inspector socket the test speaks for: it keeps what the session
/// sends and delivers what the test says the inspector sent.
function fakeSocket() {
  const sent = [];
  const socket = { sent, send: (data) => sent.push(JSON.parse(data)), close() {} };
  socket.deliver = (message) => socket.onmessage({ data: JSON.stringify(message) });
  return socket;
}
const created = (targetId, extra = {}) => ({ method: "Target.targetCreated", params: { targetInfo: { targetId, type: "page", ...extra } } });
const committed = (oldTargetId, newTargetId) => ({ method: "Target.didCommitProvisionalTarget", params: { oldTargetId, newTargetId } });

test("the inspector session follows the page to the target a navigation commits", async () => {
  const socket = fakeSocket();
  const page = new WebKitPage(socket);
  const sentTo = () => {
    page.evaluate(() => 1).catch(() => {});
    return socket.sent.at(-1).params.targetId;
  };
  // A provisional target is not the page until it commits.
  socket.deliver(created("page-0", { isProvisional: true }));
  socket.deliver(created("page-1"));
  socket.deliver(created("page-2", { isProvisional: true }));
  assert.equal(sentTo(), "page-1");
  socket.deliver(committed("other", "page-3"));
  assert.equal(sentTo(), "page-1");
  socket.deliver(committed("page-1", "page-2"));
  const answer = page.evaluate(() => location.href);
  const call = socket.sent.at(-1);
  assert.equal(call.params.targetId, "page-2");
  const { id } = JSON.parse(call.params.message);
  socket.deliver({
    method: "Target.dispatchMessageFromTarget",
    params: { targetId: "page-2", message: JSON.stringify({ id, result: { result: { value: "https://example.com/" } } }) },
  });
  assert.equal(await answer, "https://example.com/");
  page.failPending(new Error("the test is done"));
});

// The desktop's workspace page as the probe meets it: the DOM's order of
// listeners for a click on a body link (capture from the window down,
// then bubble from the link up to the document and the window, each node's
// in the order they were added), tauri-plugin-opener's listener on the
// window added before the page's scripts run, and the app's listener on
// the survey body where the app handles the link.
class Node {
  constructor(name, parent = null, classes = []) {
    Object.assign(this, { name, parent, classes, listeners: [] });
  }

  addEventListener(type, fn, options) {
    this.listeners.push({ type, fn, capture: options === true || Boolean(options?.capture) });
  }
}
class Element extends Node {
  closest(selector) {
    assert.equal(selector, ".survey-body [href]");
    let link = null;
    for (let el = this; el instanceof Element; el = el.parent) {
      if (el.classes.includes("href")) link ??= el;
      if (link && el !== link && el.classes.includes("survey-body")) return link;
    }
    return null;
  }
}

function workspacePage({ app }) {
  const window = new Node("window");
  const document = new Node("document", window);
  const body = new Element("survey-body", new Element("BODY", document), ["survey-body"]);
  const link = new Element("A", body, ["href"]);
  link.href = URL_TARGET;
  const handedOn = [];
  // The plugin's rule: a left click with no Meta or Alt on a link, to a
  // new tab or with Ctrl or Shift, that nothing cancelled.
  window.addEventListener("click", (e) => {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.altKey) return;
    if (!(e.ctrlKey || e.shiftKey)) return;
    e.preventDefault();
    handedOn.push(link.href);
  });
  if (app) body.addEventListener("click", (e) => e.preventDefault());
  const click = (mods = {}) => {
    const path = [];
    for (let node = link; node; node = node.parent) path.push(node);
    const event = {
      type: "click", target: link, button: 0, isTrusted: true, defaultPrevented: false,
      ctrlKey: Boolean(mods.ctrl), shiftKey: Boolean(mods.shift), metaKey: false, altKey: false,
      preventDefault() { this.defaultPrevented = true; },
    };
    const run = (node, capture) => {
      for (const l of [...node.listeners]) if (l.type === event.type && l.capture === capture) l.fn(event);
    };
    for (const node of [...path].reverse()) run(node, true);
    for (const node of path) run(node, false);
    return event;
  };
  return { window, document, click, handedOn };
}

/// Plant the probe on `page` as the inspector plants it, the page's
/// globals in place for as long as the test clicks.
function plantOn(t, page) {
  const saved = Object.fromEntries(["window", "document", "Element", "addEventListener"].map((k) => [k, globalThis[k]]));
  t.after(() => {
    for (const [k, v] of Object.entries(saved)) {
      if (v === undefined) delete globalThis[k];
      else globalThis[k] = v;
    }
  });
  Object.assign(globalThis, {
    window: page.window, document: page.document, Element,
    addEventListener: page.window.addEventListener.bind(page.window),
  });
  assert.equal(plantProbe(), "planted");
  return page.window.__surveyNative;
}

test("the probe reads the app's decision before the opener plugin and the plugin's after it", (t) => {
  const bare = workspacePage({ app: false });
  const probe = plantOn(t, bare);
  // No listener of the app's: the plugin takes the Ctrl click to the
  // system opener, and the probe reads that it did.
  assert.equal(bare.click({ ctrl: true }).defaultPrevented, true);
  assert.deepEqual(bare.handedOn, [URL_TARGET]);
  // A plain click the plugin leaves alone the probe cancels, so the page
  // stays.
  assert.equal(bare.click().defaultPrevented, true);
  assert.deepEqual(probe.clicks, [
    { prevented: false, windowPrevented: true, ctrl: true, shift: false, meta: false, button: 0 },
    { prevented: false, windowPrevented: false, ctrl: false, shift: false, meta: false, button: 0 },
  ]);

  const handled = workspacePage({ app: true });
  const appProbe = plantOn(t, handled);
  handled.click({ ctrl: true });
  handled.click({ shift: true });
  assert.deepEqual(handled.handedOn, []);
  assert.deepEqual(appProbe.clicks, [
    { prevented: true, windowPrevented: true, ctrl: true, shift: false, meta: false, button: 0 },
    { prevented: true, windowPrevented: true, ctrl: false, shift: true, meta: false, button: 0 },
  ]);
});

test("the driver refuses without its window's control socket before it writes anything", (t) => {
  const dir = mkdtempSync(join(tmpdir(), "survey-links-native-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const workspace = join(dir, "ws");
  const output = join(dir, "out");
  mkdirSync(workspace);
  mkdirSync(output);
  const env = { PATH: process.env.PATH, SURVEY_LINKS_OPENED: join(dir, "opened.log"), CHAN_BIN: "/nonexistent/chan", CHAN_WINDOW_ID: "w1" };
  const run = spawnSync(process.execPath, [join(dirname(fileURLToPath(import.meta.url)), "survey-links-native.mjs"),
    "--inspector", "127.0.0.1:9", "--xid", "1", "--workspace", workspace, "--output", output], { env, encoding: "utf8", timeout: 30_000 });
  assert.equal(run.status, 2, `${run.stdout}${run.stderr}`);
  assert.match(run.stderr, /CHAN_CONTROL_SOCKET must be set/);
  assert.deepEqual(readdirSync(workspace), []);
  assert.deepEqual(readdirSync(output), []);
  assert.deepEqual(readdirSync(dir).sort(), ["out", "ws"]);
});
