import assert from "node:assert/strict";
import test from "node:test";
import { filePath, filesReady, openFile, openFileTab, rowWentAway } from "./files.mjs";

test("workspace paths retain literal names and normalize directory separators", () => {
  assert.equal(filePath(""), "");
  assert.equal(filePath("./notes//a [b] #%.md"), "notes/a [b] #%.md");
  assert.equal(filePath("notes/"), "notes");
  for (const invalid of ["/tmp/file", "../file", "notes/../file", "a\0b", null]) {
    assert.throws(() => filePath(invalid));
  }
});

test("an empty directory proves absence only with a visible, unfiltered, successful listing", () => {
  const empty = { visible: true, directory: "", rows: [], filter: "", status: ["No files Create new file Create new directory"] };
  assert.equal(filesReady(empty), true);
  assert.equal(filesReady({ ...empty, visible: false }), false);
  assert.equal(filesReady({ ...empty, directory: null }), false);
  assert.equal(filesReady({ ...empty, filter: "needle" }), false);
  assert.equal(filesReady({ ...empty, rows: [{ name: "cached.md" }], retry: true }), false);
  for (const status of ["Loading files...", "Workspace root unavailable missing", "File listing failed denied"]) {
    assert.equal(filesReady({ ...empty, status: [status] }), false);
  }
});

test("a row click that a re-rendered listing took the row from is retried, and other errors are not", () => {
  for (const message of [
    "Node is detached from document",
    'row "notes/a.md" went before it could be clicked',
    "Node is either not clickable or not an Element",
  ]) {
    assert.equal(rowWentAway(new Error(message)), true, message);
  }
  for (const message of ["the Files tab has no Details toggle", "Waiting failed: 10000ms exceeded"]) {
    assert.equal(rowWentAway(new Error(message)), false, message);
  }
});

const SCOPE = '[role="region"][data-pane-id="p1"]';
const ACTIVE_TAB = `${SCOPE} .tabs .tab.active`;
const NO_BOX = "Node is either not clickable or not an Element";
const NO_TAB = "no tab";
const BROWSER = "File Browser";

// A page whose Files tab shows a ready root listing with the row `a.md`, as
// `openFile` reads it. Each double click on the row takes the next of
// `outcomes`: an error it throws, null for a click that is delivered and
// opens the file's tab, or NO_TAB for one that is delivered and opens none.
// The pane's active tab is the File Browser tab, which `showFiles` activates
// before the row is clicked, until a click opens the file's; a delivered
// click selects the row, which that tab's title then names. A wait runs its
// predicate over that pane, as puppeteer runs it in the page, and records
// the arguments it was given: the loop reads any failed wait as no tab, so
// an assertion inside the wait would not reach the case.
function filesPage(outcomes) {
  const page = { clicks: 0, activeTitle: BROWSER, waits: [] };
  const tab = {
    evaluate: async () => ({ title: BROWSER, active: true, focused: true }),
    click: async () => {},
    dispose: async () => {},
  };
  const row = {
    click: async (options) => {
      assert.deepEqual(options, { count: 2 });
      const outcome = outcomes[page.clicks++];
      if (outcome === undefined) throw new Error(`the stub has no outcome for this click; waits ${JSON.stringify(page.waits)}`);
      if (outcome instanceof Error) throw outcome;
      page.activeTitle = outcome === NO_TAB ? `${BROWSER}: a.md` : "a.md";
    },
  };
  return Object.assign(page, {
    bringToFront: async () => {},
    $$: async () => [tab],
    $: async () => null,
    waitForSelector: async () => ({}),
    evaluate: async () => ({
      visible: true, directory: "", filter: "", retry: false, status: [],
      rows: [{ name: "a.md", path: "a.md", selected: false, directory: false }],
    }),
    evaluateHandle: async () => ({ asElement: () => row, dispose: async () => {} }),
    waitForFunction: async (predicate, options, ...args) => {
      page.waits.push(args);
      const document = {
        querySelector: (selector) => (selector === ACTIVE_TAB
          ? { getAttribute: (name) => (name === "title" ? page.activeTitle : null) }
          : null),
      };
      if (!new Function("document", `return (${predicate});`)(document)(...args)) {
        throw new Error("Waiting failed: 5000ms exceeded");
      }
    },
  });
}

test("a try whose row the listing left with no box is retried, and the open answers the try that opened", async () => {
  const page = filesPage([new Error(NO_BOX), null]);
  assert.equal(await openFileTab(page, "a.md", SCOPE), 2);
  assert.equal(page.clicks, 2);
  assert.deepEqual(page.waits, [[ACTIVE_TAB, "a.md"]]);
});

test("an error that is not a re-rendered row is rethrown at its first try", async () => {
  const page = filesPage([new Error("the Files tab has no Details toggle"), null]);
  await assert.rejects(openFileTab(page, "a.md", SCOPE), { message: "the Files tab has no Details toggle" });
  assert.equal(page.clicks, 1);
  assert.deepEqual(page.waits, []);
});

test("a row with no box in every try fails after the tries, naming the last reason", async () => {
  const page = filesPage([new Error(NO_BOX), new Error(NO_BOX), new Error(NO_BOX)]);
  await assert.rejects(openFileTab(page, "a.md", SCOPE, 3), {
    message: `a.md did not open from the Files tab in 3 tries; the last: ${NO_BOX}`,
  });
  assert.equal(page.clicks, 3);
  assert.deepEqual(page.waits, []);
});

test("a delivered click that opens no tab is retried, and the open answers the try that opened", async () => {
  const page = filesPage([NO_TAB, null]);
  assert.equal(await openFileTab(page, "a.md", SCOPE), 2);
  assert.equal(page.clicks, 2);
  assert.deepEqual(page.waits, [[ACTIVE_TAB, "a.md"], [ACTIVE_TAB, "a.md"]]);
});

test("delivered clicks that open no tab in every try fail after the tries, naming no tab as the last reason", async () => {
  const page = filesPage([NO_TAB, NO_TAB, NO_TAB]);
  await assert.rejects(openFileTab(page, "a.md", SCOPE, 3), {
    message: "a.md did not open from the Files tab in 3 tries; the last: no tab opened",
  });
  assert.equal(page.clicks, 3);
  assert.deepEqual(page.waits, [[ACTIVE_TAB, "a.md"], [ACTIVE_TAB, "a.md"], [ACTIVE_TAB, "a.md"]]);
});

// A page that answers `$` with the first element, in document order, that a
// descendant selector of tags, classes, attributes and `:not(.class)` names.
function element(tag, { attrs = {}, classes = [], children = [], id = "" } = {}) {
  const node = { tag, attrs, classes, children, id };
  for (const child of children) child.parent = node;
  return node;
}

function compounds(selector) {
  const parts = [];
  let current = "";
  let depth = 0;
  let quoted = false;
  for (const ch of selector) {
    if (ch === '"') quoted = !quoted;
    else if (!quoted && "[(".includes(ch)) depth++;
    else if (!quoted && "])".includes(ch)) depth--;
    if (ch === " " && !quoted && depth === 0) {
      if (current) parts.push(current);
      current = "";
    } else current += ch;
  }
  if (current) parts.push(current);
  return parts;
}

function matchesCompound(node, compound) {
  const part = /([a-z]+)|\.([\w-]+)|\[([\w-]+)(?:="([^"]*)")?\]|:not\(\.([\w-]+)\)/y;
  let match;
  while (part.lastIndex < compound.length) {
    if (!(match = part.exec(compound))) throw new Error(`the stub cannot read ${compound}`);
    const [, tag, cls, attr, value, notCls] = match;
    if (tag && node.tag !== tag) return false;
    if (cls && !node.classes.includes(cls)) return false;
    if (attr && (!(attr in node.attrs) || (value !== undefined && node.attrs[attr] !== value))) return false;
    if (notCls && node.classes.includes(notCls)) return false;
  }
  return true;
}

function matches(node, selector) {
  const parts = compounds(selector);
  if (!matchesCompound(node, parts.at(-1))) return false;
  let next = parts.length - 2;
  for (let up = node.parent; up && next >= 0; up = up.parent) {
    if (matchesCompound(up, parts[next])) next--;
  }
  return next < 0;
}

function* inOrder(node) {
  yield node;
  for (const child of node.children) yield* inOrder(child);
}

const PANE = '.pane[data-pane-id="p1"]';

function detailsAside(id) {
  return element("aside", {
    attrs: { "aria-label": "Details" }, classes: ["inspector", "right", "floating"],
    children: [element("button", { attrs: { "aria-label": "Close Details" }, classes: ["close"], id })],
  });
}

// A pane as Pane renders it with its Files tab active, listing the row
// `a.md`: the Files surface, with its Details open or closed, then a file
// tab kept mounted and hidden whose Details is open.
function detailsPage({ filesDetails }) {
  const root = element("body", {
    children: [element("div", {
      attrs: { role: "region", "aria-label": "editor pane", "data-pane-id": "p1" }, classes: ["pane", "focused"],
      children: [
        element("div", {
          attrs: { role: "presentation" }, classes: ["browser"],
          children: filesDetails ? [detailsAside("files")] : [],
        }),
        element("div", { classes: ["editor-tab"], children: [detailsAside("editor")] }),
      ],
    })],
  });
  const first = (selector) => [...inOrder(root)].find((node) => matches(node, selector));
  // The controls the index pill wait measured and the controls pressed, by id.
  const page = { waits: [], pressed: [], opened: 0 };
  const tab = {
    evaluate: async () => ({ title: "File Browser", active: true, focused: true }),
    click: async () => {},
    dispose: async () => {},
  };
  const row = { click: async (options) => { assert.deepEqual(options, { count: 2 }); page.opened++; } };
  return Object.assign(page, {
    bringToFront: async () => {},
    $$: async () => [tab],
    $: async (selector) => {
      const node = first(selector);
      return node && { click: async () => page.pressed.push(node.id), dispose: async () => {} };
    },
    waitForSelector: async () => ({}),
    evaluate: async (_fn, arg) => {
      if (arg?.pillSelector) {
        page.waits.push(first(arg.selector)?.id ?? null);
        return { control: { left: 0, top: 0, right: 24, bottom: 24 }, pill: null };
      }
      return {
        visible: true, directory: "", filter: "", retry: false, status: [],
        rows: [{ name: "a.md", path: "a.md", selected: false, directory: false }],
      };
    },
    evaluateHandle: async () => ({ asElement: () => row, dispose: async () => {} }),
  });
}

test("with the Files Details closed, a hidden editor's open Details is neither waited on nor pressed", async () => {
  const page = detailsPage({ filesDetails: false });
  await openFile(page, "a.md", PANE, { waitIndexPill: true });
  assert.deepEqual(page.waits, []);
  assert.deepEqual(page.pressed, []);
  assert.equal(page.opened, 1);
});

test("with the Files Details open, its own close is waited on and pressed before the row opens", async () => {
  const page = detailsPage({ filesDetails: true });
  await openFile(page, "a.md", PANE, { waitIndexPill: true });
  assert.deepEqual(page.waits, ["files"]);
  assert.deepEqual(page.pressed, ["files"]);
  assert.equal(page.opened, 1);
});
