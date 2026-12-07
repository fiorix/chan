// @vitest-environment jsdom
//
// Escape drops Hybrid Nav's draft, and the pane hands each file tab's editor
// the layout's copy of its tab, keyed by tab id, so the editor stays and its
// value sync applies that copy's text. A document whose live session holds
// its saves keeps the text the editor shows: the layout's copy takes the
// draft's text first, so the value sync has nothing to apply and nothing goes
// back to the server over another writer's edit.

import { afterEach, beforeEach, describe, expect, test } from "vitest";
import { ChangeSet } from "@codemirror/state";
import { EditorView } from "@codemirror/view";

import { setSocketFactory } from "./api/transport";
import { demoSocketFactory } from "./demo/socket";
import { demoData, mountApp, press, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, readTab, resetLayout } from "./__tests__/tabs";
import { resetDocSyncForTests } from "./state/docSync.svelte";
import { cancelPaneMode, paneMode } from "./state/tabs.svelte";

stubAppEnvironment();

/// The document socket, as the server drives it: frames go in through
/// `frame`, and what the page sent stays in `sent`.
class DocSocket {
  readyState = 0;
  sent: Record<string, unknown>[] = [];
  onopen: (() => void) | null = null;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    docSockets.push(this);
  }
  send(data: string): void {
    this.sent.push(JSON.parse(data) as Record<string, unknown>);
  }
  close(): void {
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }
  frame(frame: Record<string, unknown>): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }
  pushes(): Record<string, unknown>[] {
    return this.sent.filter((frame) => frame.type === "push");
  }
}

const docSockets: DocSocket[] = [];

/// Turns enough for an effect, a microtask push and the frames it answers.
async function turns(): Promise<void> {
  for (let i = 0; i < 4; i += 1) {
    await settle();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

function editor(): EditorView {
  const content = document.querySelector<HTMLElement>(".editor-tab .cm-content");
  if (!content) throw new Error("no editor mounted");
  const view = EditorView.findFromDOM(content);
  if (!view) throw new Error("no EditorView found");
  return view;
}

beforeEach(async () => {
  docSockets.length = 0;
  localStorage.setItem("chan.docsync", "1");
  await mountApp(demoData([{ path: "notes/a.md", kind: "document", size: 5, mtime: 100, content: "hello" }]));
  setSocketFactory((url) =>
    url.includes("/api/doc/ws") ? (new DocSocket(url) as unknown as WebSocket) : demoSocketFactory(url),
  );
});

afterEach(async () => {
  cancelPaneMode();
  resetDocSyncForTests();
  await unmountApp();
  localStorage.clear();
});

describe("Escape over a document a live session holds", () => {
  test("another writer's edit heard while Hybrid Nav is up stays in the tab and its editor, and nothing is pushed back", async () => {
    resetLayout([fileTab({ id: "doc", path: "notes/a.md", mode: "source", content: "hello", saved: "hello" })]);
    await turns();
    expect(docSockets).toHaveLength(1);
    const socket = docSockets[0]!;
    socket.open();
    socket.frame({ type: "hello" });
    socket.frame({ type: "snapshot", path: "notes/a.md", version: 0, doc: "hello", dirty: false, mtime_ns: "1000000000",
      size: 5, conflicted: false, cursors: [] });
    await turns();
    expect(readTab("doc")!.doc?.state).toBe("attached");

    press({ key: ".", code: "Period", ctrlKey: true });
    await turns();
    expect(paneMode.active).toBe(true);
    socket.frame({ type: "updates", version: 0,
      updates: [{ clientID: "peer", changes: ChangeSet.of({ from: 5, insert: "!" }, 5).toJSON() }] });
    await turns();
    const heard = { editor: editor().state.doc.toString(), layout: readTab("doc")!.content };

    press({ key: "Escape", code: "Escape" });
    await turns();
    expect({ heard, active: paneMode.active, editor: editor().state.doc.toString(), tab: readTab("doc")!.content,
      pushes: socket.pushes() }).toEqual({
      heard: { editor: "hello!", layout: "hello" },
      active: false, editor: "hello!", tab: "hello!", pushes: [],
    });
  });
});
