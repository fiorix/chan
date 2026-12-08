// @vitest-environment jsdom
//
// Cloning a tab keeps every field unless the code names it as a deliberate
// drop. A clone replaces the tab object on every reorder, cross-pane move and
// Hybrid Nav commit, and it builds the reopen record too, so a field a clone
// loses is gone from live state and from the persisted session together. The
// deliberate drops are `find`, `caretCommand` and `loadProgress`.

import { afterEach, describe, expect, test } from "vitest";

import { createTerminalKeyboardProtocolState } from "../terminal/keymap";
import { defaultTeamConfig } from "./teamDialog.svelte";
import {
  cancelPaneMode,
  closeTab,
  commitPaneMode,
  enterPaneMode,
  layout,
  makeFindState,
  reorderTab,
  reopenClosedTab,
  serializeLayout,
  type BrowserTab,
  type DashboardTab,
  type ExtensionTab,
  type FileTab,
  type GraphTab,
  type Tab,
  type LeafNode,
  type SerLeaf,
  type SerTab,
  type TerminalTab,
} from "./tabs.svelte";
import { resetLayout as harnessResetLayout } from "../__tests__/tabs";

const PANE_ID = "clone-tab-fields-pane";

afterEach(() => {
  cancelPaneMode();
});

/// A terminal carrying every optional field the type allows, each with a
/// distinguishable value.
function loadedTerminalTab(): TerminalTab {
  return {
    kind: "terminal",
    id: "term-loaded",
    title: "worker",
    createdAt: 7,
    broadcastEnabled: true,
    broadcastTargetIds: ["term-other"],
    terminalEnvTabName: "spawn-name",
    terminalEnvTabGroup: "spawn-group",
    terminalEnvNamePromptDismissed: true,
    terminalEnvPromptDismissedFor: "spawn-name",
    terminalMetadataDraft: { name: "draft", group: "draft-group" },
    terminalMetadataPending: { name: "pending", group: "pending-group" },
    terminalMetadataError: "rename rejected",
    terminalSessionId: "sess-1",
    cliCommandPending: true,
    cliReloadNotice: true,
    submitAgent: "claude",
    controlledTerminal: true,
    terminalActivity: true,
    terminalActivityPulsing: true,
    inspectorOpen: true,
    inspectorWidth: 310,
    queueDepth: 3,
    programStatus: {
      revision: 7,
      records: [
        { source: "program", id: null, state: "working", kind: null, progress: 0, app: "build", title: null, msg: null, seen: false, update_order: 1 },
        { source: "chan", id: "survey/1", state: "done", kind: null, progress: null, app: "cs", title: "Answered", msg: null, seen: true, update_order: 2 },
      ],
    },
    terminalProgram: { title: "build", command: "bash" },
    tmuxConsent: { revision: 2, question: { program: "ssh", command: "ssh host tmux -CC", timeout_secs: 60 } },
    tmuxPane: { connection: 1, pane: "%0" },
    tmuxHostGrid: { cols: 80, rows: 24 },
    secretMasking: true,
    secretMaskingFailed: true,
    pendingPrompt: { id: "prompt-1", phase: "queued", depth: 1 },
    cwd: "/work",
    seedInput: "echo hi",
    spawnCommand: "bash -l",
    spawnEnv: { CHAN_AGENT: "claude" },
    profile: "fish",
    pendingGlobalName: true,
    richPromptDraftPath: ".chan/drafts/worker/draft.md",
    richPromptCaret: { from: 2, to: 5 },
    richPromptHeight: 240,
    group: "ops",
    keyboardProtocol: createTerminalKeyboardProtocolState(),
    keyboardProtocolGeneration: 4,
    teamWorkPending: defaultTeamConfig(),
  } satisfies Required<TerminalTab>;
}

/// A file tab carrying every optional field its type allows.
function loadedFileTab(): FileTab {
  return {
    kind: "file",
    fileKind: "document",
    id: "file-loaded",
    path: "notes/loaded.md",
    content: "body",
    saved: "body",
    savedMtime: 1,
    savedMtimeNs: "1000000000",
    authorityVersion: 4,
    authorityEpoch: "object-1",
    diskConflicted: false,
    diskConflictMtimeNs: null,
    diskConflictSide: "0123456789abcdef",
    mode: "wysiwyg",
    loading: false,
    error: null,
    saveError: "the drawing does not parse (Unexpected token)",
    refusedUnwritten: true,
    createOnly: true,
    unresolvedLivePush: true,
    lastLivePushText: "body",
    pushesLeftBehind: [{ path: "notes/earlier.md", epoch: "object-0", version: 2, sent: "body" }],
    unresolvedLiveSave: true,
    fileMissing: { path: "notes/loaded.md", fragment: null, suggestedPath: null },
    inspectorOpen: true,
    outlineOpen: true,
    readMode: false,
    fsWritable: true,
    styleToolbarOpen: true,
    syntaxHighlight: true,
    highlightTrailingWhitespace: true,
    codeBlocksCollapsed: true,
    caret: { from: 1, to: 1 },
    externalChange: true,
    doc: { state: "attached", peers: 2 },
    openedEmpty: true,
    inspectorWidth: 321,
    outlineWidth: 123,
    slidePreview: { open: true, index: 2, mode: "preview" },
    find: makeFindState(),
    caretCommand: { from: 3, to: 9 },
    loadProgress: { loadedBytes: 10, totalBytes: 100 },
  } satisfies Required<FileTab>;
}

/// A graph tab carrying every optional field its kind allows.
function loadedGraphTab(): GraphTab {
  return {
    kind: "graph",
    id: "graph-loaded",
    title: "workspace",
    depth: 2,
    expanded: { "": true, src: true },
    filters: {
      link: true,
      tag: false,
      mention: true,
      language: false,
      img: true,
      folder: false,
      markdown: true,
      source: false,
    },
    inspectorOpen: true,
    pendingSelectId: "node-9",
    selectedNodeId: "node-3",
    selectedNodeLabel: "src/main.rs",
    inspectorWidth: 287,
  } satisfies Required<GraphTab>;
}

/// A File Browser tab carrying every optional field its kind allows.
function loadedBrowserTab(): BrowserTab {
  return {
    kind: "browser",
    id: "browser-loaded",
    title: "files",
    inspectorOpen: true,
    selected: "src/main.rs",
    selectedPaths: ["src/main.rs", "src/lib.rs"],
    showWorkspace: true,
    expanded: ["src", "src/state"],
    scroll: 412,
    inspectorWidth: 265,
    directory: "src",
    browserSort: "modified",
    browserDescending: true,
  } satisfies Required<BrowserTab>;
}

/// A dashboard tab carrying every optional field its kind allows. All of
/// them are optional and a clone that emits them conditionally loses them,
/// so the fixture sets each to a value that is not the field's default.
function loadedDashboardTab(): DashboardTab {
  return {
    kind: "dashboard",
    id: "dashboard-loaded",
    title: "dashboard",
    carouselSlide: 2,
    disabledSlots: [1],
    autoRotate: false,
    indexingSelectedId: "directory:notes",
    indexingExpanded: ["notes"],
    inspectorWidth: 320,
  } satisfies Required<DashboardTab>;
}

function loadedExtensionTab(): ExtensionTab {
  return {
    kind: "extension",
    id: "extension-loaded",
    title: "notes",
    extensionId: "ext-1",
  } satisfies Required<ExtensionTab>;
}

/// One fixture per tab kind, so a move is exercised on every branch of the
/// per-kind copy block and not only on the two kinds a pane usually holds.
const EVERY_KIND: Array<{ kind: string; make: () => Tab }> = [
  { kind: "terminal", make: loadedTerminalTab },
  { kind: "file", make: loadedFileTab },
  { kind: "graph", make: loadedGraphTab },
  { kind: "browser", make: loadedBrowserTab },
  { kind: "dashboard", make: loadedDashboardTab },
  { kind: "extension", make: loadedExtensionTab },
];

/// A second tab so a reorder has somewhere to go. Its kind does not matter to
/// what these tests assert, and a dashboard is the cheapest to build.
function neighbour(id: string): Tab {
  return { kind: "dashboard", id, title: "neighbour" };
}

function resetLayout(tabs: Tab[]): void {
  harnessResetLayout(tabs, { id: PANE_ID });
}

function paneTabs(): Tab[] {
  return (layout.nodes[PANE_ID] as LeafNode).tabs as Tab[];
}

/// Everything the clone is allowed to drop, by the item's own contract.
const DELIBERATE_DROPS = ["find", "caretCommand", "loadProgress"];

function withoutDeliberateDrops<T extends Record<string, unknown>>(tab: T): T {
  const out = { ...tab };
  for (const key of DELIBERATE_DROPS) delete out[key];
  return out;
}

describe("a reorder keeps every field it was not told to drop", () => {
  for (const { kind, make } of EVERY_KIND) {
    test(kind, () => {
      const source = make();
      resetLayout([source, neighbour("neighbour-tab")]);

      reorderTab(PANE_ID, source.id, 1);

      const moved = paneTabs().find((t) => t.id === source.id);
      expect(moved).toBeDefined();
      expect(withoutDeliberateDrops(moved as unknown as Record<string, unknown>)).toEqual(
        withoutDeliberateDrops(source as unknown as Record<string, unknown>),
      );
    });
  }

  test("the drops the table names are the drops that happen", () => {
    // withoutDeliberateDrops strips these from both sides everywhere else, so
    // this is the only place the drop decision itself is under test: flipping
    // one of the three to "carry" has to fail here and nowhere else.
    const source: FileTab = {
      ...loadedFileTab(),
      find: makeFindState(),
      caretCommand: { from: 3, to: 9 },
      loadProgress: { loadedBytes: 10, totalBytes: 100 },
    };
    resetLayout([source, neighbour("neighbour-tab")]);

    reorderTab(PANE_ID, source.id, 1);

    const moved = paneTabs().find((t) => t.id === source.id) as FileTab;
    expect(moved.find).toBeUndefined();
    expect(moved.caretCommand).toBeUndefined();
    expect(moved.loadProgress).toBeUndefined();
    // Dropping three fields is not licence to drop a fourth.
    expect(withoutDeliberateDrops(moved as unknown as Record<string, unknown>)).toEqual(
      withoutDeliberateDrops(source as unknown as Record<string, unknown>),
    );
  });

  test("the keyboard protocol travels by reference", () => {
    // The terminal's protocol observer captures this object when the
    // terminal opens and writes the running program's negotiation into it,
    // while the meta-key path and the Rich Prompt read `tab.keyboardProtocol`
    // from the tab the layout holds. A by-value copy would put the writer and
    // the readers on different objects, so both references here are read
    // from the layout.
    const source = loadedTerminalTab();
    resetLayout([source, { ...loadedFileTab(), id: "file-neighbour" }]);
    const before = (paneTabs().find((t) => t.id === source.id) as TerminalTab)
      .keyboardProtocol!;

    reorderTab(PANE_ID, source.id, 1);

    const moved = paneTabs().find((t) => t.id === source.id) as TerminalTab;
    expect(moved.keyboardProtocol).toBe(before);
    // What the identity is for: a negotiation written through the reference
    // the handlers hold has to be visible on the tab after the move.
    before.xtermModifyOtherKeys = 2;
    expect(moved.keyboardProtocol?.xtermModifyOtherKeys).toBe(2);
  });
});

/// The one container the clone shares on purpose: the terminal's key
/// handlers hold this object and the running program writes its negotiation
/// into it, so a copy would split the writer from the readers.
const SHARED_BY_DESIGN = new Set(["keyboardProtocol"]);

describe("a clone copies the containers a tab holds", () => {
  // `toEqual` cannot see sharing, so without this every copy line in the
  // per-kind block could be deleted with all the other tests still green.
  // Both sides are read from the layout: a shared container comes back as
  // the same proxy, a copied one as a different object.
  for (const { kind, make } of EVERY_KIND) {
    test(kind, () => {
      const source = make();
      resetLayout([source, neighbour("neighbour-tab")]);
      const before = paneTabs().find((t) => t.id === source.id) as unknown as Record<
        string,
        unknown
      >;
      const held = new Map<string, unknown>();
      for (const [key, value] of Object.entries(before)) {
        if (value === null || typeof value !== "object") continue;
        if (SHARED_BY_DESIGN.has(key)) continue;
        held.set(key, value);
      }
      if (kind === "extension") {
        // It declares no container field at all, so there is nothing here
        // to copy. That is the kind, not a gap in the fixture.
        expect(held.size).toBe(0);
      } else {
        expect(held.size).toBeGreaterThan(0);
      }

      reorderTab(PANE_ID, source.id, 1);

      const moved = paneTabs().find((t) => t.id === source.id) as unknown as Record<
        string,
        unknown
      >;
      const shared = [...held.entries()]
        .filter(([key, value]) => moved[key] === value)
        .map(([key]) => key);
      expect(shared).toEqual([]);
    });
  }

  test("the keyboard protocol is the exception, and stays shared", () => {
    const source = loadedTerminalTab();
    resetLayout([source, neighbour("neighbour-tab")]);
    const before = (paneTabs().find((t) => t.id === source.id) as TerminalTab)
      .keyboardProtocol;

    reorderTab(PANE_ID, source.id, 1);

    const moved = paneTabs().find((t) => t.id === source.id) as TerminalTab;
    expect(moved.keyboardProtocol).toBe(before);
  });
});

describe("a Hybrid Nav commit keeps every field it was not told to drop", () => {
  for (const { kind, make } of EVERY_KIND) {
    test(kind, () => {
      const source = make();
      resetLayout([source]);

      enterPaneMode();
      commitPaneMode();

      const moved = paneTabs().find((t) => t.id === source.id);
      expect(moved).toBeDefined();
      expect(withoutDeliberateDrops(moved as unknown as Record<string, unknown>)).toEqual(
        withoutDeliberateDrops(source as unknown as Record<string, unknown>),
      );
    });
  }
});

// ---- the persisted session --------------------------------------------------
//
// Live state is only half of a dropped field. `serializeTab` reads the same
// tab objects, so a field the clone drops is also gone from the per-window
// session blob and does not come back on reload.
//
// Only the fields the serializer is meant to keep are asserted here.
// `submitAgent`, `queueDepth`, `programStatus`, `terminalProgram`, `terminalActivity`,
// `terminalActivityPulsing`, `externalChange`, `doc`, `openedEmpty` and `createOnly` have no `SerTab` key at all: the
// type's own comments call them transient, re-synced from the attach prelude,
// or ephemeral. A clone carries them and a reload does not, so asserting they
// persist would pin the wrong contract.

/// The per-window session payload for the pane. `terminalSessions` is what the
/// session blob passes and the shareable URL hash does not.
function serializedPaneTabs(): SerTab[] {
  const tree = serializeLayout({ terminalSessions: true });
  expect(tree).not.toBeNull();
  return (tree as SerLeaf).t;
}

/// The active flag rides the pane's active tab, which a reorder moves by
/// design, so it is not part of what a clone must carry.
function withoutActiveFlag(tab: SerTab): SerTab {
  const out = { ...tab };
  delete out.a;
  return out;
}

function serializedTerminal(): SerTab {
  const found = serializedPaneTabs().find((t) => t.k === "t");
  expect(found).toBeDefined();
  return withoutActiveFlag(found!);
}

test("program status is copied by value but stays out of a saved layout and a reopened session", async () => {
  const source = loadedTerminalTab();
  source.terminalSessionId = undefined;
  resetLayout([source, neighbour("status-neighbour")]);
  const before = paneTabs().find((tab) => tab.id === source.id) as TerminalTab;
  expect(JSON.stringify(serializeLayout({ terminalSessions: true }))).not.toContain("programStatus");
  expect(JSON.stringify(serializeLayout({ terminalSessions: true }))).not.toContain("tmuxConsent");
  reorderTab(PANE_ID, source.id, 1);
  const moved = paneTabs().find((tab) => tab.id === source.id) as TerminalTab;
  expect(moved.programStatus).toEqual(before.programStatus);
  expect(moved.programStatus).not.toBe(before.programStatus);
  expect(moved.programStatus?.records[0]).not.toBe(before.programStatus?.records[0]);
  expect(moved.tmuxConsent).toEqual(before.tmuxConsent);
  expect(moved.tmuxPane).toEqual(before.tmuxPane);
  expect(moved.tmuxPane).not.toBe(before.tmuxPane);
  await closeTab(PANE_ID, source.id, { force: true });
  expect(reopenClosedTab()).toBe(true);
  const reopened = paneTabs().find((tab) => tab.id === source.id) as TerminalTab;
  expect(reopened.programStatus).toBeUndefined();
  expect(reopened.tmuxConsent).toBeUndefined();
  expect(reopened.tmuxPane).toBeUndefined();
  expect(reopened.tmuxHostGrid).toBeUndefined();
});

test("the program reading is copied by value but stays out of a saved layout and a reopened session", async () => {
  const source = loadedTerminalTab();
  source.terminalSessionId = undefined;
  resetLayout([source, neighbour("program-neighbour")]);
  const before = paneTabs().find((tab) => tab.id === source.id) as TerminalTab;
  const saved = JSON.stringify(serializeLayout({ terminalSessions: true }));
  expect(saved).not.toContain("terminalProgram");
  expect(saved).not.toContain('"build"');
  reorderTab(PANE_ID, source.id, 1);
  const moved = paneTabs().find((tab) => tab.id === source.id) as TerminalTab;
  expect(moved.terminalProgram).toEqual({ title: "build", command: "bash" });
  expect(moved.terminalProgram).not.toBe(before.terminalProgram);
  await closeTab(PANE_ID, source.id, { force: true });
  expect(reopenClosedTab()).toBe(true);
  const reopened = paneTabs().find((tab) => tab.id === source.id) as TerminalTab;
  expect(reopened.terminalProgram).toBeUndefined();
});

function serializedFile(): SerTab {
  // A file tab is the default kind, so the serializer omits `k` for it.
  const found = serializedPaneTabs().find((t) => t.k === undefined);
  expect(found).toBeDefined();
  return withoutActiveFlag(found!);
}

describe("the persisted session survives a reorder", () => {
  test("terminal", () => {
    const source = loadedTerminalTab();
    // A negotiated protocol: the serializer emits `kp` only for non-default
    // state, so an untouched state would make the field's loss invisible.
    source.keyboardProtocol!.xtermModifyOtherKeys = 2;
    resetLayout([source, { ...loadedFileTab(), id: "file-neighbour" }]);

    const before = serializedTerminal();
    // Everything this test is about has to be in the payload to begin with.
    expect(Object.keys(before)).toEqual(
      expect.arrayContaining([
        "tp",
        "kp",
        "rpd",
        "rpc",
        "rph",
        "pp",
        "twk",
      ]),
    );

    reorderTab(PANE_ID, source.id, 1);

    expect(serializedTerminal()).toEqual(before);
  });

  test("file", () => {
    const source = loadedFileTab();
    resetLayout([source, { ...loadedTerminalTab(), id: "term-neighbour" }]);

    const before = serializedFile();
    expect(Object.keys(before)).toEqual(expect.arrayContaining(["iw", "ow"]));

    reorderTab(PANE_ID, source.id, 1);

    expect(serializedFile()).toEqual(before);
  });
});
