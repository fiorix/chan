// @vitest-environment jsdom
//
// A picker the user closed stays closed while the caret stays in the trigger
// that opened it: the next keystroke there changes the query, and without a
// memory of the dismissal it would open the picker again at once. A press
// outside a picker closes it as Escape does, and its keys go back to the
// editor with it.

import { afterEach, describe, expect, test, vi } from "vitest";

vi.mock("../api/client", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../api/client")>();
  return {
    ...actual,
    api: {
      ...actual.api,
      linkTargets: vi.fn(async () => []),
      list: vi.fn(async () => []),
      graph: vi.fn(async () => ({ nodes: [] })),
      contacts: vi.fn(async () => []),
      mentions: vi.fn(async () => []),
    },
  };
});

import { installEditorDom, mountWysiwyg, press, settle, unmountWysiwygs } from "../__tests__/wysiwyg";

installEditorDom();

afterEach(() => {
  unmountWysiwygs();
  document.body.innerHTML = "";
  vi.restoreAllMocks();
});

function picker(): Element | null {
  return document.body.querySelector(".md-wiki-bubble");
}

async function openPicker(doc: string) {
  const mounted = await mountWysiwyg({ value: doc, currentPath: "notes/a.md" });
  mounted.view.dispatch({ selection: { anchor: doc.length } });
  await settle();
  expect(picker(), "the trigger opens the picker").not.toBeNull();
  return mounted;
}

describe("a picker closed with Escape", () => {
  test("stays closed when the next keystroke lands in the same trigger", async () => {
    const { view, content } = await openPicker("see [[ab");
    press(content, "Escape");
    await settle();
    expect(picker()).toBeNull();

    const end = view.state.doc.length;
    view.dispatch({ changes: { from: end, insert: "c" }, selection: { anchor: end + 1 } });
    await settle();
    expect(picker()).toBeNull();
  });

  test("opens again for a new trigger", async () => {
    const { view, content } = await openPicker("see [[ab");
    press(content, "Escape");
    await settle();

    const end = view.state.doc.length;
    view.dispatch({ changes: { from: end, insert: "]] and [[x" }, selection: { anchor: end + 10 } });
    await settle();
    expect(picker()).not.toBeNull();
  });
});

/// A press outside the open picker and its trigger, one that leaves the
/// caret where it is: on the page beside the editor, or on a control that
/// cancels its press.
function pressOutside(): void {
  document.body.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true, button: 0 }));
}

describe("a picker closed by a press outside it", () => {
  test.each([
    ["a link", "see [[ab", ".md-wiki-bubble"],
    ["a tag", "see #ab", ".md-tag-bubble"],
    ["a contact", "see @ab", ".md-contact-bubble"],
    ["an image", "see ![ab", ".md-image-bubble"],
  ])("%s picker leaves Escape to the editor and stays closed in the same trigger", async (_kind, doc, selector) => {
    const { view, content } = await mountWysiwyg({ value: doc, currentPath: "notes/a.md" });
    view.dispatch({ selection: { anchor: doc.length } });
    await settle();
    expect(document.body.querySelector(selector), "the trigger opens the picker").not.toBeNull();

    pressOutside();
    await settle();
    expect(document.body.querySelector(".md-bubble"), "the press closes the picker").toBeNull();
    expect(press(content, "Escape").defaultPrevented, "no closed picker takes the Escape").toBe(false);

    const end = view.state.doc.length;
    view.dispatch({ changes: { from: end, insert: "c" }, selection: { anchor: end + 1 } });
    await settle();
    expect(document.body.querySelector(".md-bubble"), "the next keystroke in the trigger").toBeNull();
  });

  test("a link's picker leaves Enter to the editor, which opens nothing", async () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const doc = "see [the notes](https://chan.app)";
    const { view, content } = await mountWysiwyg({ value: doc, currentPath: "notes/a.md" });
    view.dispatch({ selection: { anchor: doc.indexOf("chan.app") } });
    await settle();
    expect(document.body.querySelector(".md-wiki-bubble"), "the caret in the URL opens the picker").not.toBeNull();

    pressOutside();
    await settle();
    expect(document.body.querySelector(".md-bubble"), "the press closes the picker").toBeNull();
    press(content, "Enter");
    await settle();
    expect(open, "Enter opens nothing").not.toHaveBeenCalled();
    expect(view.state.doc.toString(), "the editor takes the Enter").not.toBe(doc);
  });
});
