// @vitest-environment jsdom
//
// Hybrid Nav's draft places tabs and copies none of a file tab. A file tab is
// one object whichever tree shows it: the layout holds it, the draft's panes
// hold the same object, and the commit puts that object where the draft
// placed it. So a tab's text and the base that text descends from are in one
// place for the whole mode, whatever writes them (an editor, a document
// session, a load's install, a resolution's answer, a save's answer), and
// nothing has to be carried from one copy to another when the mode ends. A
// close names the pane that draws its tab, the draft's during the mode, and
// closes the tab the layout holds, which the draft then lets go of too. So
// does what lets a tab go after its drag to another window. A reorder or a
// move that names a pane only the draft has does nothing. A layout that
// gained or lost a tab of any kind during the mode makes the draft stale. A
// closed tab is not reopened while the mode is up.

import { afterEach, describe, expect, test, vi } from "vitest";

import { api } from "../api/client";
import { fileTab, readTab, resetLayout, terminalTab } from "../__tests__/tabs";
import {
  activeLayout, cancelPaneMode, canReopenClosedTab, clearRecentlyClosedTabsForTest, closeFileTabAfterMove, closePane,
  closeTab, closeTabsInPane, commitPaneMode, enterPaneMode, layout, liveFileTabById, moveActiveTabToSide, moveTab,
  openTerminalInPane, paneMode, paneModeOpenTerminal, paneModeSplit, paneModeSwap, registerTerminalCloseSink,
  reopenClosedTab, reorderTab, shouldCloseTabAfterDragEnd, splitPane, type FileTab, type LeafNode, type Tab,
} from "./tabs.svelte";

afterEach(() => {
  cancelPaneMode();
  vi.restoreAllMocks();
});

/// The object the shown layout holds for `id`.
function shownObject(id: string): Tab | undefined {
  for (const node of Object.values(activeLayout().nodes)) {
    if (node.kind !== "leaf") continue;
    const found = [...node.tabs, ...(node.bTabs ?? [])].find((t) => t.id === id);
    if (found) return found;
  }
  return undefined;
}

function oneFile(): FileTab {
  resetLayout([fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" })]);
  return readTab("doc")!;
}

describe("the draft holds the layout's own file tab", () => {
  test("the tab the mode shows is the tab the layout holds", () => {
    const tab = oneFile();
    enterPaneMode();
    expect(paneMode.draft).not.toBe(layout);
    expect(shownObject("doc")).toBe(tab);
    expect(liveFileTabById("doc")).toBe(tab);
  });

  test("text and a base written through the tab the mode shows are the layout's at once, and the other way", () => {
    oneFile();
    enterPaneMode();
    const shown = shownObject("doc") as FileTab;
    shown.content = "hello and more";
    expect(readTab("doc")!.content).toBe("hello and more");
    const held = readTab("doc")!;
    held.saved = "hello!";
    held.savedMtimeNs = "2000000000";
    held.authorityVersion = 3;
    expect({ saved: shown.saved, mtime: shown.savedMtimeNs, version: shown.authorityVersion })
      .toEqual({ saved: "hello!", mtime: "2000000000", version: 3 });
  });

  test("a tab that is not a file tab is the draft's own copy, which Escape drops", () => {
    resetLayout([terminalTab({ id: "term", title: "one" })]);
    enterPaneMode();
    const held = (layout.nodes[layout.rootId] as LeafNode).tabs[0] as Tab & { title: string };
    const shown = shownObject("term") as Tab & { title: string };
    expect(shown).not.toBe(held);
    shown.title = "two";
    cancelPaneMode();
    expect(held.title).toBe("one");
  });
});

describe("either end of the mode leaves the tab the layout held", () => {
  test("Enter: the committed layout holds the same tab, with what was written during the mode", () => {
    const tab = oneFile();
    enterPaneMode();
    paneModeSplit("row");
    (shownObject("doc") as FileTab).content = "hello and more";
    tab.saved = "hello!";
    commitPaneMode();
    expect(Object.values(layout.nodes).filter((n) => n.kind === "leaf")).toHaveLength(2);
    expect(readTab("doc")).toBe(tab);
    expect({ content: tab.content, saved: tab.saved }).toEqual({ content: "hello and more", saved: "hello!" });
  });

  test("Escape: the layout holds the same tab, with what was written during the mode", () => {
    const tab = oneFile();
    enterPaneMode();
    paneModeSplit("row");
    (shownObject("doc") as FileTab).content = "hello and more";
    cancelPaneMode();
    expect(Object.values(layout.nodes).filter((n) => n.kind === "leaf")).toHaveLength(1);
    expect(readTab("doc")).toBe(tab);
    expect(tab.content).toBe("hello and more");
  });
});

describe("a move never leaves the draft with a file tab of its own", () => {
  test("a move in the layout during the mode puts another object there, and the draft holds that one", () => {
    resetLayout([fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }), fileTab({ id: "other", path: "notes/b.md" })]);
    const pane = layout.rootId;
    enterPaneMode();
    reorderTab(pane, "doc", 1);
    const moved = readTab("doc")!;
    expect(shownObject("doc")).toBe(moved);
  });

  test("a move to another pane of the layout during the mode: the draft holds the layout's object, and the commit keeps it", () => {
    resetLayout([fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }), fileTab({ id: "other", path: "notes/b.md" })]);
    const first = layout.rootId;
    const second = splitPane(first, "row")!;
    enterPaneMode();
    moveTab(first, "doc", second);
    const moved = readTab("doc")!;
    expect(shownObject("doc")).toBe(moved);
    moved.content = "hello and more";
    commitPaneMode();
    expect(readTab("doc")).toBe(moved);
    expect(readTab("doc")!.content).toBe("hello and more");
  });

  test("a move to the pane's other side in the draft moves the object", () => {
    const tab = oneFile();
    enterPaneMode();
    expect(moveActiveTabToSide("b")).toBe(true);
    expect(shownObject("doc")).toBe(tab);
    commitPaneMode();
    expect(readTab("doc") ?? shownObject("doc")).toBe(tab);
  });
});

describe("a layout that gained or lost a file tab during the mode makes the draft stale", () => {
  function twoFiles(): LeafNode {
    return resetLayout([fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }), fileTab({ id: "other", path: "notes/b.md" })]);
  }

  test("a tab that left the layout is not put back by Enter, which does nothing, and Escape ends the mode", () => {
    const pane = twoFiles();
    enterPaneMode();
    pane.tabs.splice(0, 1);
    commitPaneMode();
    expect({ active: paneMode.active, stale: paneMode.stale, held: readTab("doc") ?? null }).toEqual({ active: true, stale: true, held: null });
    cancelPaneMode();
    expect({ active: paneMode.active, held: readTab("doc") ?? null, other: readTab("other")?.id }).toEqual({ active: false, held: null, other: "other" });
  });

  test("a tab the layout gained is not dropped by Enter, which does nothing, and Escape ends the mode", () => {
    const pane = twoFiles();
    enterPaneMode();
    pane.tabs.push(fileTab({ id: "opened", path: "notes/c.md", content: "text of its own", saved: "" }));
    commitPaneMode();
    expect({ active: paneMode.active, stale: paneMode.stale, held: readTab("opened")?.content }).toEqual({ active: true, stale: true, held: "text of its own" });
    cancelPaneMode();
    expect({ active: paneMode.active, held: readTab("opened")?.content }).toEqual({ active: false, held: "text of its own" });
  });

  test("a layout that holds the tabs it held, however a move replaced their objects, is committed", () => {
    const pane = twoFiles();
    enterPaneMode();
    reorderTab(pane.id, "doc", 1);
    paneModeSplit("row");
    commitPaneMode();
    expect({ active: paneMode.active, panes: Object.values(layout.nodes).filter((n) => n.kind === "leaf").length })
      .toEqual({ active: false, panes: 2 });
  });
});

describe("a close that names the pane the draft shows a tab in closes the layout's tab", () => {
  /// Two panes side by side, `other` in the first and `doc` in the second,
  /// which is the focused one.
  function twoPanes(): { first: string; second: string } {
    resetLayout([fileTab({ id: "other", path: "notes/b.md" })]);
    const first = layout.rootId;
    const second = splitPane(first, "row")!;
    const pane = layout.nodes[second] as LeafNode;
    pane.tabs.push(fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }));
    pane.activeTabId = "doc";
    return { first, second };
  }

  /// The pane of the shown layout whose strip holds `id`.
  function shownIn(id: string): string | undefined {
    return Object.values(activeLayout().nodes).find((n) => n.kind === "leaf" && n.tabs.some((t) => t.id === id))?.id;
  }

  /// The ids the layout's pane holds.
  function held(paneId: string): string[] {
    return (layout.nodes[paneId] as LeafNode).tabs.map((t) => t.id);
  }

  /// What Enter and then Escape leave.
  function endOfMode(): unknown {
    commitPaneMode();
    const afterEnter = { active: paneMode.active, stale: paneMode.stale };
    cancelPaneMode();
    return { afterEnter, active: paneMode.active, doc: readTab("doc") ?? null, other: readTab("other")?.id };
  }

  /// The tab is gone, so Enter does nothing and Escape ends the mode.
  const CLOSED = { afterEnter: { active: true, stale: true }, active: false, doc: null, other: "other" };

  test("a tab the draft moved to another pane by a swap", async () => {
    const { first, second } = twoPanes();
    enterPaneMode();
    paneModeSwap("left");
    expect({ shown: shownIn("doc"), held: held(second) }).toEqual({ shown: first, held: ["doc"] });

    await closeTab(first, "doc");

    expect(readTab("doc") ?? null).toBeNull();
    expect(endOfMode()).toEqual(CLOSED);
  });

  test("a tab in a pane only the draft has", async () => {
    const { second } = twoPanes();
    enterPaneMode();
    paneModeSplit("row");
    const fresh = paneMode.draft!.activePaneId;
    paneModeSwap("left");
    expect({ shown: shownIn("doc"), inLayout: fresh in layout.nodes, held: held(second) })
      .toEqual({ shown: fresh, inLayout: false, held: ["doc"] });

    await closeTab(fresh, "doc");

    expect(readTab("doc") ?? null).toBeNull();
    expect(endOfMode()).toEqual(CLOSED);
  });

  test("a pane of the draft that does not show the tab closes nothing, whether or not the layout has the pane", async () => {
    const { first, second } = twoPanes();
    enterPaneMode();
    paneModeSplit("row");
    const fresh = paneMode.draft!.activePaneId;
    expect({ shown: shownIn("doc"), inLayout: fresh in layout.nodes }).toEqual({ shown: second, inLayout: false });

    await closeTab(fresh, "doc");
    await closeTab(first, "doc");

    expect(held(second)).toEqual(["doc"]);
  });

  test("the layout's pane names its tab during the mode, wherever the draft shows it", async () => {
    const { second } = twoPanes();
    enterPaneMode();
    paneModeSwap("left");
    expect(shownIn("doc")).not.toBe(second);

    await closeTab(second, "doc");

    expect(readTab("doc") ?? null).toBeNull();
  });

  test("a tab only the draft holds is not the layout's to close: its terminal is not asked to end", async () => {
    const { second } = twoPanes();
    enterPaneMode();
    paneModeOpenTerminal();
    const staged = (paneMode.draft!.nodes[second] as LeafNode).tabs.find((t) => t.kind === "terminal")!;
    let asked = 0;
    const unregister = registerTerminalCloseSink(staged.id, () => void (asked += 1));

    await closeTab(second, staged.id).finally(unregister);

    expect({ asked, shown: shownIn(staged.id) }).toEqual({ asked: 0, shown: second });
  });
});

describe("a layout that gained or lost a tab of another kind during the mode makes the draft stale", () => {
  /// A terminal and the doc in one pane. Answers the pane and a count of the
  /// times the terminal was asked to end.
  function terminalAndDoc(): { pane: LeafNode; ended: () => number; forget: () => void } {
    const pane = resetLayout([terminalTab({ id: "term" }), fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" })]);
    let ended = 0;
    const forget = registerTerminalCloseSink("term", () => void (ended += 1));
    return { pane, ended: () => ended, forget };
  }

  /// What Enter leaves, and then Escape.
  function endOfMode(pane: LeafNode): unknown {
    commitPaneMode();
    const afterEnter = { active: paneMode.active, stale: paneMode.stale, held: pane.tabs.map((t) => t.id) };
    cancelPaneMode();
    return { afterEnter, active: paneMode.active, held: (layout.nodes[layout.rootId] as LeafNode).tabs.map((t) => t.id) };
  }

  test("a terminal closed during the mode is not put back by Enter, which does nothing, and Escape ends the mode", async () => {
    const { pane, ended, forget } = terminalAndDoc();
    enterPaneMode();

    await closeTab(pane.id, "term", { force: true }).finally(forget);

    expect({ ended: ended(), ...(endOfMode(pane) as object) }).toEqual({
      ended: 1,
      afterEnter: { active: true, stale: true, held: ["doc"] },
      active: false,
      held: ["doc"],
    });
  });

  test("a terminal the layout gained from outside the mode is not dropped by Enter, which does nothing, and Escape ends the mode", () => {
    const { pane, forget } = terminalAndDoc();
    enterPaneMode();

    const opened = openTerminalInPane(pane.id)!;
    forget();

    expect(endOfMode(pane)).toEqual({
      afterEnter: { active: true, stale: true, held: ["term", "doc", opened.id] },
      active: false,
      held: ["term", "doc", opened.id],
    });
  });

  test("a terminal closed and another opened, the count as it was: Enter does nothing", async () => {
    const { pane, forget } = terminalAndDoc();
    enterPaneMode();

    await closeTab(pane.id, "term", { force: true }).finally(forget);
    const opened = openTerminalInPane(pane.id)!;

    expect(endOfMode(pane)).toEqual({
      afterEnter: { active: true, stale: true, held: ["doc", opened.id] },
      active: false,
      held: ["doc", opened.id],
    });
  });

  test("a terminal the draft staged is not the layout's gain: Enter commits it", () => {
    const { pane, forget } = terminalAndDoc();
    enterPaneMode();
    paneModeOpenTerminal();
    forget();

    commitPaneMode();

    expect({ active: paneMode.active, kinds: (layout.nodes[pane.id] as LeafNode).tabs.map((t) => t.kind) })
      .toEqual({ active: false, kinds: ["terminal", "file", "terminal"] });
  });
});

describe("a closed tab is not reopened while the mode is up", () => {
  test("a tab closed during the mode: the reopen is refused there, and reopens the tab with its text after the mode", async () => {
    clearRecentlyClosedTabsForTest();
    const pane = resetLayout([fileTab({ id: "other", path: "notes/b.md" }), fileTab({ id: "doc", mode: "source", content: "hello and more", saved: "hello" })]);
    enterPaneMode();
    await closeTab(pane.id, "doc", { force: true });

    const during = { offered: canReopenClosedTab(), reopened: reopenClosedTab(), held: readTab("doc") ?? null, shown: shownObject("doc") ?? null };
    cancelPaneMode();
    const after = { offered: canReopenClosedTab(), reopened: reopenClosedTab(), text: readTab("doc")?.content };

    expect({ during, after }).toEqual({
      during: { offered: false, reopened: false, held: null, shown: null },
      after: { offered: true, reopened: true, text: "hello and more" },
    });
  });

  test("a tab closed with its pane before the mode: the reopen does not go into the draft, to be lost with it at Escape", async () => {
    clearRecentlyClosedTabsForTest();
    resetLayout([fileTab({ id: "other", path: "notes/b.md" })]);
    const second = splitPane(layout.rootId, "row")!;
    (layout.nodes[second] as LeafNode).tabs.push(fileTab({ id: "doc", mode: "source", content: "hello and more", saved: "hello" }));
    expect(await closePane(second, { force: true })).toBe(true);
    enterPaneMode();

    const reopened = reopenClosedTab();
    const during = { reopened, held: readTab("doc") ?? null, shown: shownObject("doc") ?? null };
    cancelPaneMode();
    reopenClosedTab();

    expect({ during, text: readTab("doc")?.content }).toEqual({
      during: { reopened: false, held: null, shown: null },
      text: "hello and more",
    });
  });
});

describe("a file tab the layout closes during the mode leaves the draft too", () => {
  /// One pane holding `other`, then `doc` focused, then a terminal.
  function threeTabs(): LeafNode {
    return resetLayout(
      [fileTab({ id: "other", path: "notes/b.md" }), fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }), terminalTab({ id: "term" })],
      { activeTabId: "doc" },
    );
  }

  /// What the draft's pane `id` shows: its tabs and the one in front.
  function drawn(id: string): { tabs: string[]; front: string | null } {
    const pane = paneMode.draft!.nodes[id] as LeafNode;
    return { tabs: pane.tabs.map((t) => t.id), front: pane.activeTabId };
  }

  test("a tab's close: the pane that drew it draws the tabs left, the one before it in front", async () => {
    const pane = threeTabs();
    enterPaneMode();

    await closeTab(pane.id, "doc");

    expect(drawn(pane.id)).toEqual({ tabs: ["other", "term"], front: "other" });
  });

  test("a close from the pane a swap put the tab in: that pane of the draft is left empty", async () => {
    resetLayout([fileTab({ id: "other", path: "notes/b.md" })]);
    const first = layout.rootId;
    const second = splitPane(first, "row")!;
    (layout.nodes[second] as LeafNode).tabs.push(fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }));
    (layout.nodes[second] as LeafNode).activeTabId = "doc";
    enterPaneMode();
    paneModeSwap("left");

    await closeTab(first, "doc");

    expect({ first: drawn(first), second: drawn(second) }).toEqual({
      first: { tabs: [], front: null },
      second: { tabs: ["other"], front: "other" },
    });
  });

  test("a close of every tab in a pane: the draft's pane draws none of them", async () => {
    const pane = resetLayout([fileTab({ id: "other", path: "notes/b.md" }), fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" })]);
    enterPaneMode();

    expect(await closeTabsInPane(pane.id)).toBe(true);

    expect({ held: pane.tabs.map((t) => t.id), drawn: drawn(pane.id) }).toEqual({ held: [], drawn: { tabs: [], front: null } });
  });
});

describe("a tab dragged to another window is let go from the pane the draft showed it in", () => {
  /// `other` in the first pane and `doc` in the second, then the mode and a
  /// swap: the draft shows `doc` in the first pane, and the layout holds it
  /// in the second.
  function swapped(doc: Partial<FileTab> = {}): { first: string; second: string } {
    resetLayout([fileTab({ id: "other", path: "notes/b.md" })]);
    const first = layout.rootId;
    const second = splitPane(first, "row")!;
    const pane = layout.nodes[second] as LeafNode;
    pane.tabs.push(fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello", ...doc }));
    pane.activeTabId = "doc";
    enterPaneMode();
    paneModeSwap("left");
    expect({ shown: (paneMode.draft!.nodes[first] as LeafNode).tabs.map((t) => t.id), held: pane.tabs.map((t) => t.id) })
      .toEqual({ shown: ["doc"], held: ["doc"] });
    return { first, second };
  }

  /// The text of each write of a file the page made.
  function written(write: { mock: { calls: unknown[][] } }): unknown[] {
    return write.mock.calls.map((call) => call[1]);
  }

  test("text the tab has not saved is written before the tab goes", async () => {
    const { first } = swapped({ content: "hello and more" });
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });

    await closeFileTabAfterMove(first, "doc");

    expect({ written: written(write), held: readTab("doc") ?? null }).toEqual({ written: ["hello and more"], held: null });
  });

  test("a save that fails keeps the tab and its text in this window", async () => {
    const { first } = swapped({ content: "hello and more" });
    vi.spyOn(api, "write").mockRejectedValue(new Error("disk full"));

    await closeFileTabAfterMove(first, "doc");

    expect({ text: readTab("doc")?.content, line: readTab("doc")?.saveError })
      .toEqual({ text: "hello and more", line: "the save request failed (disk full)" });
  });

  test("a tab whose load reads over text it has not saved stays in this window", async () => {
    const { first } = swapped({ content: "hello and more", loading: true });
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });

    await closeFileTabAfterMove(first, "doc");

    expect({ written: written(write), text: readTab("doc")?.content }).toEqual({ written: [], text: "hello and more" });
  });

  test("the drag's end finds the tab still in the pane the draft showed it in", () => {
    const { first } = swapped();

    expect(shouldCloseTabAfterDragEnd(first, "doc", "move", "a")).toBe(true);
  });

  test("the drag's end finds the tab still in a pane only the draft has", () => {
    resetLayout([fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" })]);
    enterPaneMode();
    paneModeSplit("row");
    const fresh = paneMode.draft!.activePaneId;
    paneModeSwap("left");
    expect({ shown: (paneMode.draft!.nodes[fresh] as LeafNode).tabs.map((t) => t.id), inLayout: fresh in layout.nodes })
      .toEqual({ shown: ["doc"], inLayout: false });

    expect(shouldCloseTabAfterDragEnd(fresh, "doc", "move")).toBe(true);
  });

  test("a pane that does not show the tab, its other side, and an id that is no pane let nothing go", async () => {
    const { second } = swapped({ content: "hello and more" });
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
    paneModeSwap("right");
    paneModeSplit("row");
    const fresh = paneMode.draft!.activePaneId;

    const asked = [
      shouldCloseTabAfterDragEnd(fresh, "doc", "move"),
      shouldCloseTabAfterDragEnd(second, "doc", "move", "b"),
      shouldCloseTabAfterDragEnd("no-such-pane", "doc", "move"),
    ];
    await closeFileTabAfterMove(fresh, "doc");
    await closeFileTabAfterMove("no-such-pane", "doc");

    expect({ asked, written: written(write), text: readTab("doc")?.content })
      .toEqual({ asked: [false, false, false], written: [], text: "hello and more" });
  });
});

describe("a reorder or a move that names a pane only the draft has", () => {
  /// `doc` and `other` in the layout's one pane; the mode, a split, and a
  /// swap that puts both tabs in the pane only the draft has. Answers that
  /// pane and the layout's.
  function bothInADraftOnlyPane(): { fresh: string; root: string } {
    resetLayout([fileTab({ id: "doc", mode: "source", content: "hello", saved: "hello" }), fileTab({ id: "other", path: "notes/b.md" })]);
    const root = layout.rootId;
    enterPaneMode();
    paneModeSplit("row");
    const fresh = paneMode.draft!.activePaneId;
    paneModeSwap("left");
    expect({ inLayout: fresh in layout.nodes, shown: (paneMode.draft!.nodes[fresh] as LeafNode).tabs.map((t) => t.id) })
      .toEqual({ inLayout: false, shown: ["doc", "other"] });
    return { fresh, root };
  }

  /// The tab ids each tree holds, pane by pane.
  function placed(): unknown {
    const ids = (state: typeof layout) =>
      Object.fromEntries(Object.values(state.nodes).flatMap((n) => (n.kind === "leaf" ? [[n.id, n.tabs.map((t) => t.id)]] : [])));
    return { layout: ids(layout), draft: ids(paneMode.draft!) };
  }

  test("does nothing", () => {
    const { fresh, root } = bothInADraftOnlyPane();
    const before = placed();

    reorderTab(fresh, "doc", 1);
    moveTab(fresh, "doc", root);
    moveTab(root, "doc", fresh);

    expect(placed()).toEqual(before);
  });

  test("an id that is no pane of either tree still throws", () => {
    bothInADraftOnlyPane();

    expect(() => reorderTab("no-such-pane", "doc", 1)).toThrow("not a pane: no-such-pane");
    expect(() => moveTab("no-such-pane", "doc", layout.rootId)).toThrow("not a pane: no-such-pane");
    expect(() => moveTab(layout.rootId, "doc", "no-such-pane")).toThrow("not a pane: no-such-pane");
  });
});

describe("the layout's tab wins over a copy the draft was left with", () => {
  /// A draft that holds a copy of the tab, as a path that replaced the
  /// layout's object without telling the draft would leave it.
  function draftLeftWithACopy(): { tab: FileTab; copy: FileTab } {
    const tab = oneFile();
    enterPaneMode();
    const leaf = Object.values(paneMode.draft!.nodes).find((n) => n.kind === "leaf") as LeafNode;
    leaf.tabs[0] = { ...tab, content: "an older text" };
    expect(shownObject("doc")).not.toBe(tab);
    return { tab, copy: leaf.tabs[0] as FileTab };
  }

  test("the commit puts the layout's tab where the draft placed the copy", () => {
    const { tab } = draftLeftWithACopy();
    tab.content = "the text the layout's tab holds";
    commitPaneMode();
    expect(readTab("doc")).toBe(tab);
    expect(readTab("doc")!.content).toBe("the text the layout's tab holds");
  });
});
