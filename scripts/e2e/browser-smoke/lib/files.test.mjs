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

// A Details inspector and its close, which the steps name by `id` and by
// `${id}-close`.
function detailsAside(id) {
  return element("aside", {
    attrs: { "aria-label": "Details" }, classes: ["inspector", "right", "floating"], id,
    children: [element("button", { attrs: { "aria-label": "Close Details" }, classes: ["close"], id: `${id}-close` })],
  });
}

// A pane's Files surface, its tab active, listing the directory with its
// Details open or closed.
function filesSurface(details) {
  return element("div", {
    attrs: { role: "presentation" }, classes: ["browser"],
    children: [
      element("ul", { attrs: { role: "listbox", "aria-label": "Directory contents" }, classes: ["tree", "directory-list"] }),
      ...(details ? [details] : []),
    ],
  });
}

function pane(id, focused, children) {
  return element("div", {
    attrs: { role: "region", "aria-label": "editor pane", "data-pane-id": id },
    classes: focused ? ["pane", "focused"] : ["pane"], children,
  });
}

// The left dock's Files surface as App renders it ahead of the panes: a
// dock draws no Details.
function leftDock() {
  return element("aside", {
    attrs: { "aria-label": "left file browser" }, classes: ["browser-side-pane", "left"],
    children: [element("div", {
      classes: ["surface"],
      children: [element("div", {
        attrs: { role: "presentation" }, classes: ["browser", "dock"],
        children: [element("ul", { attrs: { role: "tree", "aria-label": "Files" }, classes: ["tree"] })],
      })],
    })],
  });
}

// A window as App and Pane render it, in document order, whose focused
// pane p1 has its Files tab active, listing the row `a.md`: the Files
// surface, with its Details open or closed, then a file tab kept mounted
// and hidden whose Details is open. With `siblingPane`, the left dock and
// a pane p0 whose Files tab shows its Details come first.
//
// `steps` logs, in order, what `openFile` does to the page: the index pill
// wait's reading of a control (`wait:`), a press (`press:`), a wait for a
// selector to match nothing (`hidden:`, with the ids of every node it
// names, present or closed) and the row's double click (`open`).
// `selectorWaits` keeps every `waitForSelector` call's selector and options.
function detailsPage({ filesDetails, siblingPane = false }) {
  const panes = [pane("p1", true, [
    filesSurface(filesDetails && detailsAside("files")),
    element("div", { classes: ["editor-tab"], children: [detailsAside("editor")] }),
  ])];
  if (siblingPane) panes.unshift(pane("p0", false, [filesSurface(detailsAside("other-pane"))]));
  const root = element("body", {
    children: [...(siblingPane ? [leftDock()] : []), element("main", { children: panes })],
  });
  const rendered = [...inOrder(root)];
  const first = (selector) => [...inOrder(root)].find((node) => matches(node, selector));
  const named = (selector) => rendered.filter((node) => node.id && matches(node, selector)).map((node) => node.id);
  const page = { steps: [], selectorWaits: [], named };
  const tab = {
    evaluate: async () => ({ title: "File Browser", active: true, focused: true }),
    click: async () => {},
    dispose: async () => {},
  };
  const row = { click: async (options) => { assert.deepEqual(options, { count: 2 }); page.steps.push("open"); } };
  return Object.assign(page, {
    bringToFront: async () => {},
    $$: async () => [tab],
    $: async (selector) => {
      const node = first(selector);
      return node ? {
        click: async () => {
          page.steps.push(`press:${node.id}`);
          // A Details close takes its inspector out of the page.
          if (node.attrs["aria-label"] === "Close Details") {
            const siblings = node.parent.parent.children;
            siblings.splice(siblings.indexOf(node.parent), 1);
          }
        },
        dispose: async () => {},
      } : null;
    },
    // Presence stands for visibility, since the stub lays nothing out; a
    // wait that cannot be met fails as a timed-out one does.
    waitForSelector: async (selector, options = {}) => {
      page.selectorWaits.push({ selector, options });
      if (options.hidden) page.steps.push(`hidden:${named(selector).join(",")}`);
      const node = first(selector);
      if (Boolean(node) === Boolean(options.hidden)) {
        throw new Error(`Waiting for selector \`${selector}\` failed: Waiting failed: ${options.timeout}ms exceeded`);
      }
      return node ? {} : null;
    },
    evaluate: async (_fn, arg) => {
      if (arg?.pillSelector) {
        page.steps.push(`wait:${first(arg.selector)?.id ?? "none"}`);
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
  assert.deepEqual(page.steps, ["open"]);
});

test("with the Files Details open, its own close is waited on, pressed and gone before the row opens", async () => {
  const page = detailsPage({ filesDetails: true });
  await openFile(page, "a.md", PANE, { waitIndexPill: true });
  assert.deepEqual(page.steps, ["wait:files-close", "press:files-close", "hidden:files", "open"]);
});

test("the close waits for the Files surface's own Details to go, not the hidden editor's", async () => {
  const page = detailsPage({ filesDetails: true });
  await openFile(page, "a.md", PANE);
  const hidden = page.selectorWaits.filter(({ options }) => options.hidden);
  assert.deepEqual(hidden.map(({ selector }) => page.named(selector)), [["files"]]);
});

test("beside a dock and a pane whose Files Details is open, only the target pane's Files close is pressed", async () => {
  const page = detailsPage({ filesDetails: true, siblingPane: true });
  await openFile(page, "a.md", PANE);
  assert.deepEqual(page.steps, ["press:files-close", "hidden:files", "open"]);
});
