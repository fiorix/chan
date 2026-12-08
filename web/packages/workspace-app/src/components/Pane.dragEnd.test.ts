// @vitest-environment jsdom
//
// A tab dropped on an edge of the window's only pane splits that pane, and the
// split takes the layout root from it, so the root Workspace renders the pane
// anew and destroys the Pane the drag started in. The source's dragend still
// arrives, on the tab element that Pane rendered, after it is gone; it settles
// the drag by the pane and side recorded at dragstart and leaves nothing
// behind. A drag that left for another window lets its tab go from the pane
// it began in, which Hybrid Nav's draft can go on drawing after the layout
// has put the tab elsewhere.

import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import { api } from "../api/client";
import { demoData, mountApp, press, settle, stubAppEnvironment, unmountApp } from "../__tests__/app";
import { seatedGhostty } from "../__tests__/ghosttyTab";
import { fileTab, resetLayout, terminalTab } from "../__tests__/tabs";
import {
  cancelPaneMode, clearRecentlyClosedTabsForTest, layout, localTabDropKeysForTest, moveTab, paneMode, splitPane,
  type LeafNode,
} from "../state/tabs.svelte";

stubAppEnvironment();

beforeEach(async () => {
  await mountApp(demoData([]));
});

afterEach(async () => {
  cancelPaneMode();
  clearRecentlyClosedTabsForTest();
  localStorage.removeItem("chan.docsync");
  await settle();
  await unmountApp();
  vi.restoreAllMocks();
});

/// A drag's data as the page reads it: a dragover sees the types and not the
/// values, as a browser shows them.
class DragData {
  store = new Map<string, string>();
  protected = false;
  effectAllowed = "";
  dropEffect = "";
  setData(type: string, value: string): void {
    this.store.set(type, value);
  }
  getData(type: string): string {
    return this.protected ? "" : (this.store.get(type) ?? "");
  }
  get types(): string[] {
    return [...this.store.keys()];
  }
  setDragImage(): void {}
}

function fire(el: Element, type: string, data: DragData, clientX = 0, clientY = 0): Event {
  const event = new Event(type, { bubbles: true, cancelable: true });
  Object.defineProperty(event, "dataTransfer", { value: data });
  Object.defineProperties(event, { clientX: { value: clientX }, clientY: { value: clientY } });
  data.protected = type === "dragover" || type === "dragenter";
  try {
    el.dispatchEvent(event);
  } finally {
    data.protected = false;
  }
  return event;
}

function leaves(): LeafNode[] {
  return Object.values(layout.nodes).filter((node): node is LeafNode => node.kind === "leaf");
}

test("a pressed terminal tab dropped on the right edge of the only pane splits it, and its late dragend settles cleanly", async () => {
  resetLayout([terminalTab({ id: "first", terminalSessionId: "sess-first" }), terminalTab({ id: "second", terminalSessionId: "sess-second" })]);
  await settle();
  const tab = document.querySelectorAll<HTMLElement>('.tab[draggable="true"]')[1]!;
  const body = document.querySelector<HTMLElement>(".editor-wrap")!;
  body.getBoundingClientRect = () => new DOMRect(0, 0, 800, 600);

  const data = new DragData();
  tab.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0 }));
  fire(tab, "dragstart", data);
  expect(fire(body, "dragover", data, 799, 300).defaultPrevented).toBe(true);
  expect(fire(body, "drop", data, 799, 300).defaultPrevented).toBe(true);
  await settle();
  expect(tab.isConnected, "the split destroyed the Pane that rendered the tab").toBe(false);

  const errors: unknown[] = [];
  const onError = (event: ErrorEvent) => {
    event.preventDefault();
    errors.push(event.error ?? event.message);
  };
  window.addEventListener("error", onError);
  const warn = vi.spyOn(console, "warn");
  const error = vi.spyOn(console, "error");
  try {
    fire(tab, "dragend", data);
    await settle();
  } finally {
    window.removeEventListener("error", onError);
  }

  expect.soft(errors).toEqual([]);
  expect.soft([...warn.mock.calls, ...error.mock.calls]).toEqual([]);
  expect.soft(leaves().map((pane) => pane.tabs.map((t) => t.id))).toEqual([["first"], ["second"]]);
  expect.soft(localTabDropKeysForTest()).toEqual([]);
  await seatedGhostty();
});

test("a file tab's drag that left for another window, ended in Hybrid Nav after the layout moved the tab: its text is saved and the tab goes", async () => {
  // No live session takes the document, so its save is a write of the file.
  localStorage.setItem("chan.docsync", "0");
  await api.write("README.md", "hello");
  await api.write("notes/a.md", "hello");
  resetLayout([fileTab({ id: "readme", path: "README.md", content: "hello", saved: "hello" })]);
  const other = splitPane("pane-test", "row")!;
  (layout.nodes[other] as LeafNode).tabs.push(fileTab({ id: "doc", path: "notes/a.md", mode: "source", content: "hello and more", saved: "hello" }));
  (layout.nodes[other] as LeafNode).activeTabId = "doc";
  await settle();
  const tab = document.querySelector<HTMLElement>('.tab[title="notes/a.md"]')!;
  const data = new DragData();
  fire(tab, "dragstart", data);
  // Hybrid Nav begins with the drag out, and the layout moves the tab to
  // the first pane and closes the emptied one: the draft goes on drawing the
  // tab in the pane the drag began in.
  press({ key: ".", code: "Period", ctrlKey: true });
  await settle();
  moveTab(other, "doc", "pane-test");
  await settle();
  expect({ mode: paneMode.active, held: leaves().map((pane) => pane.tabs.map((t) => t.id)), drawn: (paneMode.draft!.nodes[other] as LeafNode).tabs.map((t) => t.id) })
    .toEqual({ mode: true, held: [["readme", "doc"]], drawn: ["doc"] });
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });

  // The other window took the drop.
  data.dropEffect = "move";
  fire(tab, "dragend", data);
  await settle();
  await settle();

  expect({ written: write.mock.calls.map((call) => call[1]), held: leaves().map((pane) => pane.tabs.map((t) => t.id)) })
    .toEqual({ written: ["hello and more"], held: [["readme"]] });
});
