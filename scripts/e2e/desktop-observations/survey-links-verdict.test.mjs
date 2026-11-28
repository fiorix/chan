import assert from "node:assert/strict";
import test from "node:test";
import { LEGS, NOTE, URL_TARGET, judgeLeg, legStatus, runVerdict } from "./survey-links-verdict.mjs";

// Offline verdict test for survey-links-native.mjs: made observations in
// the shapes the driver records, as each leg reads at a tip that holds the
// contract and as each reads at the base its red is named for, with the
// instrument's misses that must stay inconclusive. No desktop, no page.

const A = "pane-a";
const B = "pane-b";
const START = "http://127.0.0.1:41000/workspace-ws/";
const appeared = {
  targetPane: A, awayPane: B, focusedPane: B, keyboard: "away",
  surveyOpen: true, targetTabActive: true, awayTabActive: true, dropDowns: 0,
};
const onA = (over = {}) => ({ ...appeared, focusedPane: A, ...over });
const stay = { where: { at: START, probed: true }, ptyBytes: { target: [], away: [] } };
const nothing = { xdg: [], window: [] };
const once = { xdg: [URL_TARGET], window: [] };
const dropDown = (href, copy) => [{ rows: [["OPEN", href]], copy, underLink: true }];
// A click on a body link as the probe reads it on the document, past the
// app's listeners, and on the window, past the opener plugin's.
const click = (prevented, windowPrevented, ctrl = false) => [{ prevented, windowPrevented, ctrl, shift: false, meta: false, button: 0 }];
const cancelled = (ctrl = false) => click(true, true, ctrl);
const leftAlone = (ctrl = false) => click(false, false, ctrl);
// A Ctrl click the app left alone, which the opener plugin cancelled on
// the window and handed to the system opener.
const handedOn = () => click(false, true, true);
const up = { reply: null, surveyOpen: true };
const alpha = { code: 0, stdout: "Alpha", stderr: "" };
const beside = { x: 400, y: 80, hit: "DIV.survey-overlay per-terminal", onOverlay: true, inTerminal: true };
const clicked = (href = URL_TARGET, copy = true) => ({
  linkPoint: { ok: true, hit: "A." },
  clicks: cancelled(),
  afterClick: onA({ keyboard: `link:${href}`, dropDowns: 1 }),
  dropDowns: dropDown(href, copy),
  openedByClick: nothing,
});
const base = (over) => ({ startAt: START, startWhere: { at: START, probed: true }, appeared, ...over });

// The readings each leg makes where the contract holds.
const TIP = {
  press: base({ point: beside, afterPress: onA({ keyboard: "survey" }), reply: { code: 0, stdout: "Beta", stderr: "" }, ...stay }),
  click: base({ ...clicked(), afterWait: up, ...stay }),
  "row-url": base({ ...clicked(), rowPoint: { ok: true }, openedByRow: once, dropDownsAfter: 0, afterWait: up, ...stay }),
  "tab-enter": base({
    point: beside, onCard: onA({ keyboard: "survey" }), onLink: `link:${URL_TARGET}`,
    clicks: cancelled(), dropDowns: dropDown(URL_TARGET, true), openedByFirst: nothing,
    openedBySecond: once, dropDownsAfter: 0, afterWait: up, ...stay,
  }),
  "tab-mod-enter": base({
    point: beside, onCard: onA({ keyboard: "survey" }), onLink: `link:${URL_TARGET}`,
    clicks: cancelled(true), opened: once, dropDownsAfter: 0, afterWait: up, ...stay,
  }),
  footer: base({
    ...clicked(), beforePress: onA({ keyboard: `link:${URL_TARGET}`, dropDowns: 1 }), footerPoint: { ok: true },
    afterPress: onA({ keyboard: `link:${URL_TARGET}`, dropDowns: 1 }), dropDownsAfterPress: dropDown(URL_TARGET, true),
    reply: alpha, openedAfterPress: nothing, ...stay,
  }),
  "tab-answer": base({
    ...clicked(), tabStops: [`link:${NOTE}`, "answer:Alpha"], dropDownsOnAnswer: 0, reply: alpha, openedAfterTab: nothing, ...stay,
  }),
  "row-path": base({
    ...clicked(NOTE, false), rowPoint: { ok: true }, note: true,
    afterOpen: onA({ keyboard: "DIV.cm-content", targetTabActive: false, surveyOpen: false, dropDowns: 0 }),
    openedByRow: nothing, replyAfterOpen: null, ...stay,
  }),
};

const failedNames = (judged) => judged.lines.filter((l) => l.pass === false).map((l) => l.name);

test("every leg has a judge and holds on the tip's readings", () => {
  assert.deepEqual(Object.keys(TIP).sort(), [...LEGS].sort());
  for (const leg of LEGS) {
    const judged = judgeLeg(leg, TIP[leg]);
    assert.equal(judged.status, "pass", `${leg}: ${JSON.stringify(failedNames(judged))}`);
    assert.ok(judged.lines.every((l) => l.pass === true), leg);
  }
});

test("the press at its red base drops the keyboard to the page and the 2 answers nothing", () => {
  // Before the overlay cancelled the press, the card lost the keyboard to
  // <body> when the press finished, on WebKitGTK as in Chrome.
  const judged = judgeLeg("press", { ...TIP.press, afterPress: onA({ keyboard: "BODY." }), reply: null });
  assert.equal(judged.status, "fail");
  assert.deepEqual(failedNames(judged), ["the keyboard is on the card after the press", "the 2 answers the survey with Beta"]);
});

test("the link legs at the links range's base: the app leaves the click its default and shows nothing", () => {
  const noMenu = { clicks: leftAlone(), dropDowns: [], afterClick: onA({ keyboard: `link:${URL_TARGET}` }) };
  const click = judgeLeg("click", { ...TIP.click, ...noMenu });
  assert.equal(click.status, "fail");
  assert.deepEqual(failedNames(click), ["the app cancels the click", "one drop-down shows with the row OPEN and the href as written"]);
  // The driver stops where the row should have been; what it read before
  // decides.
  const { rowPoint: _r, openedByRow: _o, dropDownsAfter: _d, afterWait: _w, ...rowRead } = TIP["row-url"];
  const row = judgeLeg("row-url", { ...rowRead, ...noMenu });
  assert.equal(row.status, "fail");
  const { rowPoint: _p, note: _n, afterOpen: _a, openedByRow: _b, replyAfterOpen: _c, ...pathRead } = TIP["row-path"];
  const path = judgeLeg("row-path", { ...pathRead, clicks: leftAlone(), dropDowns: [] });
  assert.equal(path.status, "fail");
  assert.ok(failedNames(path).includes("one drop-down shows with the row OPEN and the href as written"));
  const enter = judgeLeg("tab-enter", { ...TIP["tab-enter"], clicks: leftAlone(), dropDowns: [], openedBySecond: nothing });
  assert.equal(enter.status, "fail");
  assert.deepEqual(failedNames(enter), [
    "Enter on the focused link makes one click, which the app cancels",
    "the first Enter shows the drop-down with the row OPEN and the URL",
    "the second Enter opens the URL once through the system opener",
  ]);
  // The opener plugin takes the Ctrl click the app left alone to the
  // system opener, which opens the URL once: the open is not the app's.
  const mod = judgeLeg("tab-mod-enter", { ...TIP["tab-mod-enter"], clicks: handedOn(), opened: once });
  assert.equal(mod.status, "fail");
  assert.deepEqual(failedNames(mod), [
    "Ctrl+Enter on the focused link makes one Ctrl click, which the app cancels",
    "no click the app left alone goes to the system opener",
  ]);
});

// The Ctrl+Enter leg's record at the links range's base from a probe that
// listened on the window only, behind the opener plugin's listener: the
// click came to the probe cancelled and the URL reached the system opener
// once, the record the tip made too. The record has no reading of where
// the leg started; its own end read the run's page with the probe in it,
// so the leg started there.
const LINKS_BASE_MOD_ENTER = {
  startAt: "http://127.0.0.1:37621/workspace-abc3c6d994dd4872/index.html",
  startWhere: { at: "http://127.0.0.1:37621/workspace-abc3c6d994dd4872/index.html", probed: true },
  appeared: {
    targetPane: "pane-1", awayPane: "pane-3", focusedPane: "pane-3", keyboard: "away",
    surveyOpen: true, targetTabActive: true, awayTabActive: true, dropDowns: 0,
  },
  point: { x: 297, y: 164, hit: "DIV.survey-overlay svelte-1cph9s6 per-terminal", onOverlay: true, inTerminal: true },
  onCard: {
    targetPane: "pane-1", awayPane: "pane-3", focusedPane: "pane-1", keyboard: "survey",
    surveyOpen: true, targetTabActive: true, awayTabActive: true, dropDowns: 0,
  },
  onLink: `link:${URL_TARGET}`,
  clicks: [{ prevented: true, ctrl: true, meta: false, button: 0 }],
  opened: { xdg: [URL_TARGET], window: [] },
  dropDownsAfter: 0,
  afterWait: { reply: null, surveyOpen: true },
  ptyBytes: { target: [], away: [] },
  where: { at: "http://127.0.0.1:37621/workspace-abc3c6d994dd4872/index.html", probed: true },
};

test("the links range's base Ctrl+Enter record fails once its click is read before the opener plugin", () => {
  // The survey body has no click listener at that base, so the click
  // reaches the document as the engine made it, and the plugin is what
  // cancels it on the window, where the old probe read it.
  const [made] = LINKS_BASE_MOD_ENTER.clicks;
  const reread = (prevented) => ({ ...LINKS_BASE_MOD_ENTER, clicks: [{ ...made, prevented, windowPrevented: made.prevented, shift: false }] });
  const base = judgeLeg("tab-mod-enter", reread(false));
  assert.equal(base.status, "fail");
  assert.deepEqual(failedNames(base), [
    "Ctrl+Enter on the focused link makes one Ctrl click, which the app cancels",
    "no click the app left alone goes to the system opener",
  ]);
  // The tip's record differs only there: the app cancels the click first.
  assert.equal(judgeLeg("tab-mod-enter", reread(true)).status, "pass");
});

test("a plain click handed on to the system opener is a fault in every leg that clicks a link", () => {
  const plain = click(false, true);
  for (const leg of ["click", "row-url", "tab-enter", "footer", "tab-answer", "row-path"]) {
    const judged = judgeLeg(leg, { ...TIP[leg], clicks: plain });
    assert.equal(judged.status, "fail", leg);
    assert.ok(failedNames(judged).includes("no click the app left alone goes to the system opener"), leg);
  }
});

test("an engine that makes no click from Enter on a focused link is a fault, not a pass", () => {
  const judged = judgeLeg("tab-mod-enter", { ...TIP["tab-mod-enter"], clicks: [], opened: nothing });
  assert.equal(judged.status, "fail");
  assert.deepEqual(failedNames(judged).slice(0, 1), ["Ctrl+Enter on the focused link makes one Ctrl click, which the app cancels"]);
});

test("the footer at its red base drops the keyboard and 1 answers nothing", () => {
  const judged = judgeLeg("footer", { ...TIP.footer, afterPress: onA({ keyboard: "BODY.", dropDowns: 1 }), reply: null });
  assert.equal(judged.status, "fail");
  assert.deepEqual(failedNames(judged), ["the press on the footer leaves the keyboard where it was", "1 then answers the survey with Alpha"]);
});

test("Tab to an answer at its red base keeps the drop-down, and Enter opens the link", () => {
  const judged = judgeLeg("tab-answer", { ...TIP["tab-answer"], dropDownsOnAnswer: 1, reply: null, openedAfterTab: once });
  assert.equal(judged.status, "fail");
  assert.deepEqual(failedNames(judged), [
    "the drop-down closes once the keyboard is on the answer",
    "Enter answers the survey with Alpha",
    "Tab and Enter open nothing",
  ]);
});

test("a press on the row that also answers the survey, or a stray open, is a fault", () => {
  assert.equal(judgeLeg("row-url", { ...TIP["row-url"], afterWait: { reply: alpha, surveyOpen: false } }).status, "fail");
  assert.equal(judgeLeg("row-url", { ...TIP["row-url"], openedByRow: { xdg: [URL_TARGET, URL_TARGET], window: [] } }).status, "fail");
  assert.equal(judgeLeg("click", { ...TIP.click, openedByClick: { xdg: [], window: [[URL_TARGET, "_blank", ""]] } }).status, "fail");
  assert.equal(judgeLeg("click", { ...TIP.click, where: { at: "https://example.com/notes/survey-native", probed: false } }).status, "fail");
  assert.equal(judgeLeg("press", { ...TIP.press, ptyBytes: { target: [], away: ["32"] } }).status, "fail");
});

test("a leg that cannot put its question is inconclusive, whatever it reads after", () => {
  assert.equal(judgeLeg("press", { ...TIP.press, appeared: onA({ keyboard: "survey" }) }).status, "inconclusive");
  assert.equal(judgeLeg("press", { ...TIP.press, point: { ...beside, onOverlay: false, hit: "CANVAS." } }).status, "inconclusive");
  // WebKit for macOS keeps links out of the Tab order by default; such an
  // engine cannot read the focused-link legs.
  const noLink = judgeLeg("tab-enter", { ...TIP["tab-enter"], onLink: "answer:Alpha", clicks: [], dropDowns: [] });
  assert.equal(noLink.status, "inconclusive");
  // A failed precondition outranks a property read after it.
  assert.equal(judgeLeg("footer", { ...TIP.footer, footerPoint: { ok: false }, afterPress: onA({ keyboard: "BODY." }) }).status, "inconclusive");
  assert.equal(judgeLeg("tab-answer", { ...TIP["tab-answer"], tabStops: [`link:${NOTE}`, "BUTTON.survey-followup"] }).status, "inconclusive");
});

test("a leg that starts where an earlier leg took the page is inconclusive, whatever it reads after", () => {
  for (const startWhere of [{ at: START, probed: false }, { at: "https://example.com/notes/survey-native", probed: false }, undefined]) {
    for (const leg of LEGS) {
      const judged = judgeLeg(leg, { ...TIP[leg], startWhere, where: startWhere ?? { at: START, probed: false } });
      assert.equal(judged.status, "inconclusive", `${leg} ${JSON.stringify(startWhere)}`);
    }
  }
});

test("a property that failed before a later precondition failed stays a fault", () => {
  const judged = judgeLeg("footer", { ...TIP.footer, clicks: leftAlone(), footerPoint: { ok: false } });
  assert.equal(judged.status, "fail");
});

test("an unread line or an instrument error never passes", () => {
  const { reply: _reply, ...noReply } = TIP.press;
  const unread = judgeLeg("press", noReply);
  assert.equal(unread.status, "inconclusive");
  assert.ok(unread.lines.some((l) => l.pass === null && l.actual === "unread"));
  assert.equal(judgeLeg("click", { ...TIP.click, error: "inspector evaluation timed out" }).status, "inconclusive");
  assert.equal(judgeLeg("click", { ...TIP.click, clicks: leftAlone(), error: "inspector socket closed" }).status, "fail");
  assert.equal(judgeLeg("click", { startAt: START }).status, "inconclusive");
  assert.equal(legStatus([], "the driver failed"), "inconclusive");
});

test("an unread precondition stops the reading, so a property read after it is no fault", () => {
  // The driver threw before it read how the survey appeared, and a later
  // field was read anyway: the leg never put its question.
  assert.equal(judgeLeg("press", { startAt: START, reply: null }).status, "inconclusive");
  assert.equal(judgeLeg("click", { startAt: START, clicks: [] }).status, "inconclusive");
  const { linkPoint: _point, ...noPoint } = TIP.click;
  assert.equal(judgeLeg("click", { ...noPoint, clicks: leftAlone() }).status, "inconclusive");
  const { onLink: _link, ...noLink } = TIP["tab-enter"];
  assert.equal(judgeLeg("tab-enter", { ...noLink, clicks: leftAlone(), dropDowns: [] }).status, "inconclusive");
});

test("a pane check never holds on two missing panes", () => {
  const nowhere = { ...appeared, targetPane: null, awayPane: null, focusedPane: null };
  const lost = (over) => onA({ targetPane: null, focusedPane: null, ...over });
  assert.equal(judgeLeg("press", { ...TIP.press, appeared: nowhere, afterPress: lost({ keyboard: "survey" }) }).status, "inconclusive");
  for (const leg of LEGS) assert.equal(judgeLeg(leg, { ...TIP[leg], appeared: nowhere }).status, "inconclusive", leg);
  assert.deepEqual(failedNames(judgeLeg("press", { ...TIP.press, afterPress: lost({ keyboard: "survey" }) })),
    ["the press makes pane A the focused one"]);
  assert.deepEqual(failedNames(judgeLeg("click", { ...TIP.click, afterClick: lost({ keyboard: `link:${URL_TARGET}`, dropDowns: 1 }) })),
    ["the click makes pane A the focused one"]);
  assert.equal(judgeLeg("tab-enter", { ...TIP["tab-enter"], onCard: lost({ keyboard: "survey" }) }).status, "inconclusive");
});

test("a drop-down already showing when the survey shows leaves every leg inconclusive", () => {
  for (const leg of LEGS) {
    const judged = judgeLeg(leg, { ...TIP[leg], appeared: { ...appeared, dropDowns: 1 } });
    assert.equal(judged.status, "inconclusive", leg);
    assert.deepEqual(failedNames(judged), ["no drop-down shows when the survey shows"], leg);
  }
});

test("the drop-down's copy button and its place under the link each decide a click", () => {
  const url = judgeLeg("click", { ...TIP.click, dropDowns: [{ rows: [["OPEN", URL_TARGET]], copy: false, underLink: true }] });
  assert.deepEqual(failedNames(url), ["the drop-down carries a copy button"]);
  const path = judgeLeg("row-path", { ...TIP["row-path"], dropDowns: dropDown(NOTE, true) });
  assert.deepEqual(failedNames(path), ["the drop-down carries no copy button"]);
  const above = judgeLeg("click", { ...TIP.click, dropDowns: [{ rows: [["OPEN", URL_TARGET]], copy: true, underLink: false }] });
  assert.deepEqual(failedNames(above), ["the drop-down sits under the link"]);
});

test("each reading the press on the note's row makes decides that leg", () => {
  const after = TIP["row-path"].afterOpen;
  const cases = [
    ["the press on the row opens the note as pane A's active tab", { note: false }],
    ["pane A no longer shows the survey's terminal tab", { afterOpen: { ...after, targetTabActive: true } }],
    ["pane B keeps its terminal", { afterOpen: { ...after, awayTabActive: false } }],
    ["the survey is hidden with its tab", { afterOpen: { ...after, surveyOpen: true } }],
    ["the drop-down closes", { afterOpen: { ...after, dropDowns: 1 } }],
    ["the press on the row opens nothing outside the app", { openedByRow: { xdg: [`${START}${NOTE}`], window: [] } }],
    ["opening the note answers nothing", { replyAfterOpen: alpha }],
  ];
  for (const [line, over] of cases) {
    const judged = judgeLeg("row-path", { ...TIP["row-path"], ...over });
    assert.equal(judged.status, "fail", line);
    assert.deepEqual(failedNames(judged), [line]);
  }
});

test("the run's status: a fault wins, then an inconclusive leg, and a silent recorder blocks every pass", () => {
  const pass = { name: "press", status: "pass" };
  const fail = { name: "click", status: "fail" };
  const unsure = { name: "footer", status: "inconclusive" };
  assert.equal(runVerdict([pass], true, ["press"]).code, 0);
  assert.equal(runVerdict([pass, fail], true, ["press", "click"]).code, 10);
  assert.deepEqual(runVerdict([pass, fail, unsure], true, ["press", "click", "footer"]),
    { code: 10, faults: ["click"], inconclusive: ["footer"] });
  assert.equal(runVerdict([pass, unsure], true, ["press", "footer"]).code, 3);
  assert.equal(runVerdict([pass], false, ["press"]).code, 3);
  assert.equal(runVerdict([fail], false, ["click"]).code, 10);
  assert.equal(runVerdict([], true, []).code, 3);
});

test("the run's status refuses a leg list or a leg status that no run of the selection gives", () => {
  const ran = (...names) => names.map((name) => ({ name, status: "pass" }));
  assert.equal(runVerdict(ran("press", "click"), true, ["press", "click"]).code, 0);
  for (const status of [undefined, null, "held", "PASS"]) {
    const run = runVerdict([{ name: "press", status }, { name: "click", status: "fail" }], true, ["press", "click"]);
    assert.equal(run.code, 3, String(status));
    assert.match(run.reason, /status/);
  }
  for (const [legs, selected] of [
    [ran("press", "press"), ["press"]],
    [ran("press"), ["press", "click"]],
    [ran("press", "click"), ["press"]],
    [ran("click", "press"), ["press", "click"]],
    [ran("press"), []],
  ]) {
    const run = runVerdict(legs, true, selected);
    assert.equal(run.code, 3, JSON.stringify({ legs, selected }));
    assert.match(run.reason, /legs/);
  }
  // A list that is not the selection is refused even beside a fault: the
  // record does not describe the run that was asked for.
  assert.equal(runVerdict([{ name: "click", status: "fail" }, { name: "click", status: "fail" }], true, ["click"]).code, 3);
});
