// @vitest-environment jsdom
//
// Hybrid Nav's draft places tabs and copies none of a file tab. A file tab is
// one object whichever tree shows it: the layout holds it, the draft's panes
// hold the same object, and the commit puts that object where the draft
// placed it. So a tab's text and the base that text descends from are in one
// place for the whole mode, whatever writes them (an editor, a document
// session, a load's install, a resolution's answer, a save's answer), and
// nothing has to be carried from one copy to another when the mode ends.

import { afterEach, describe, expect, test } from "vitest";

import { fileTab, readTab, resetLayout, terminalTab } from "../__tests__/tabs";
import {
  activeLayout, cancelPaneMode, commitPaneMode, enterPaneMode, layout, liveFileTabById, moveActiveTabToSide, moveTab,
  paneMode, paneModeSplit, reorderTab, splitPane, type FileTab, type LeafNode, type Tab,
} from "./tabs.svelte";

afterEach(() => {
  cancelPaneMode();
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
