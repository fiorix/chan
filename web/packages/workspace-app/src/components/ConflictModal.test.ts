// @vitest-environment jsdom
//
// ConflictModal, mounted over an open conflictDialog: the path it names, the
// state action each button runs, and which clicks dismiss it.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../state/tabs.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../state/tabs.svelte")>();
  return {
    ...actual,
    reloadConflictedTab: vi.fn(async () => {}),
    overwriteConflictedTab: vi.fn(async () => {}),
  };
});

import { fileTab, resetLayout, readTab } from "../__tests__/tabs";
import ConflictModal from "./ConflictModal.svelte";
import {
  conflictDialog,
  dismissConflict,
  overwriteConflictedTab,
  reloadConflictedTab,
  type DocChoiceReason,
} from "../state/tabs.svelte";
import {
  clickBackdrop,
  dialogIn,
  dialogName,
  focusOrigin,
  mountDialog,
  press,
  recordDocumentKeys,
  settle,
  unmountDialogs,
} from "../__tests__/dialog";

function button(target: HTMLElement, label: string): HTMLButtonElement {
  const found = [...target.querySelectorAll("button")].find((b) => b.textContent === label);
  if (!found) throw new Error(`no button labelled ${label}`);
  return found;
}

async function open(target: HTMLElement): Promise<void> {
  conflictDialog.open = true;
  conflictDialog.tabId = "tab-1";
  conflictDialog.path = "notes/today.md";
  await settle();
  expect(dialogIn(target), "the conflict dialog is open").not.toBeNull();
}

beforeEach(() => {
  vi.mocked(reloadConflictedTab).mockClear();
  vi.mocked(overwriteConflictedTab).mockClear();
});

afterEach(() => {
  dismissConflict();
  unmountDialogs();
});

describe("ConflictModal", () => {
  test("renders nothing while no conflict is open", () => {
    const target = mountDialog(ConflictModal);
    expect(dialogIn(target)).toBeNull();
  });

  test("names the conflicted path", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    expect(dialogIn(target)!.querySelector("code")!.textContent).toBe("notes/today.md");
  });

  test("is a modal dialog named by its title", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    const dialog = dialogIn(target)!;
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect(dialogName(dialog)).toBe("The file changed before your save");
    expect(target.textContent).toContain("The server refused this save because the file changed. Reload replaces this tab with the file text the server returns. Overwrite retries this tab's text and replaces other people's changes if the file has not changed again. Decide later closes this dialog without changing either text.");
  });

  test("takes focus when it opens, away from the surface behind it", async () => {
    const target = mountDialog(ConflictModal);
    focusOrigin();
    await open(target);
    expect(dialogIn(target)!.contains(document.activeElement)).toBe(true);
  });

  test("Reload and Overwrite run their state actions and Cancel dismisses", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    button(target, "Reload file (discard this tab's edits)").click();
    expect(reloadConflictedTab).toHaveBeenCalledTimes(1);
    button(target, "Overwrite file (revert others' edits)").click();
    expect(overwriteConflictedTab).toHaveBeenCalledTimes(1);

    button(target, "Decide later").click();
    await settle();
    expect(conflictDialog.open).toBe(false);
    expect(dialogIn(target)).toBeNull();
  });

  test("Escape dismisses it and goes no further", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    const reached = recordDocumentKeys();
    press(document.activeElement!, "Escape");
    reached.stop();
    await settle();
    expect(conflictDialog.open).toBe(false);
    expect(reached.keys, "keys that reached the document").toEqual([]);
  });

  test("closing returns focus to where it was when the dialog opened", async () => {
    const target = mountDialog(ConflictModal);
    const origin = focusOrigin();
    await open(target);
    button(target, "Decide later").click();
    await settle();
    expect(document.activeElement).toBe(origin);
  });

  test("Tab and Shift+Tab wrap between its first and last buttons", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);
    const reload = button(target, "Reload file (discard this tab's edits)");
    reload.focus();
    press(reload, "Tab");
    expect(document.activeElement, "Tab past Reload").toBe(button(target, "Decide later"));
    press(document.activeElement!, "Tab", { shiftKey: true });
    expect(document.activeElement, "Shift+Tab before Cancel").toBe(reload);
  });

  test("a click on the backdrop dismisses and a click inside the panel does not", async () => {
    const target = mountDialog(ConflictModal);
    await open(target);

    dialogIn(target)!.querySelector("code")!.click();
    await settle();
    expect(conflictDialog.open, "a click inside the panel leaves the dialog open").toBe(true);

    clickBackdrop(target);
    await settle();
    expect(conflictDialog.open).toBe(false);
    expect(dialogIn(target)).toBeNull();
  });
});


describe("document conflict wording", () => {
  test.each([
    ["first_attach", "This tab and the server contain different edits."],
    ["unconfirmed", "It is not known whether your last sent edits reached the server. Your text is still in this tab."],
    ["combine", "Automatic syncing could not combine these edits. Your text is still in this tab."],
    ["commit", "The editor could not prepare your text for syncing. Your text is still in this tab. Try again before overwriting the server text."],
  ] as const)("the %s hold explains its own reason", async (reason, body) => {
    resetLayout([fileTab({ id: "tab-1", content: "local", saved: "base", doc: { state: "attached", peers: 0, firstAttachChoice: true, choiceReason: reason as DocChoiceReason } })]);
    const target = mountDialog(ConflictModal);
    conflictDialog.kind = "first_attach";
    await open(target);
    expect(dialogName(dialogIn(target)!)).toBe("Choose which text to keep");
    expect(target.textContent).toContain(body);
    expect(target.textContent).toContain("Use server text replaces this tab with the last server text received. Overwrite server text sends this tab's text and reverts other people's edits that are missing from it. Decide later changes neither text and leaves saving paused.");
    expect(target.textContent).not.toContain("changed on disk since");
    expect(target.textContent).toContain("No recovery copy is available. Copy this tab's text somewhere safe before reloading the page or choosing Use server text.");
    button(target, "Use server text (discard this tab's edits)").click();
    button(target, "Overwrite server text (revert others' edits)").click();
    expect(reloadConflictedTab).toHaveBeenCalledOnce();
    expect(overwriteConflictedTab).toHaveBeenCalledOnce();
    readTab("tab-1")!.doc!.choiceReason = reason === "first_attach" ? "unconfirmed" : "first_attach";
    await settle();
    expect(target.textContent).not.toContain(body);
  });

  test.each([
    ["in read mode", { readMode: true }],
    ["of a file the disk refuses writes to", { fsWritable: false }],
  ] as const)("Overwrite server text is disabled for a tab %s and says why, and Use server text is not", async (_how, how) => {
    resetLayout([fileTab({ id: "tab-1", content: "local", saved: "base", ...how,
      doc: { state: "attached", peers: 0, firstAttachChoice: true, choiceReason: "first_attach" } })]);
    const target = mountDialog(ConflictModal);
    conflictDialog.kind = "first_attach";
    await open(target);
    const overwrite = button(target, "Overwrite server text (revert others' edits)");
    const readOnly = { overwrite: overwrite.disabled, title: overwrite.title, reload: button(target, "Use server text (discard this tab's edits)").disabled };
    overwrite.click();
    Object.assign(readTab("tab-1")!, { readMode: false, fsWritable: true });
    await settle();

    expect({ readOnly, clicked: vi.mocked(overwriteConflictedTab).mock.calls.length,
      writable: { overwrite: overwrite.disabled, title: overwrite.title } }).toEqual({
      readOnly: { overwrite: true, title: "This tab is read-only: its text cannot be sent over the server's.", reload: false },
      clicked: 0, writable: { overwrite: false, title: "" },
    });
  });

  test("a retained disk conflict names the shared live text and the disk file", async () => {
    const target = mountDialog(ConflictModal);
    conflictDialog.diskConflicted = true;
    await open(target);
    expect(dialogName(dialogIn(target)!)).toBe("Choose the live document or the disk file");
    expect(target.textContent).toContain("Use disk text replaces the shared live document, including other people's live edits, with the file on disk. Overwrite disk writes the server's live document over the external disk changes. Text in this tab that has not reached the server is not included in that write.");
    button(target, "Use disk text (replace everyone's live edits)").click();
    button(target, "Overwrite disk (revert external edits)").click();
    expect(reloadConflictedTab).toHaveBeenCalledOnce();
    expect(overwriteConflictedTab).toHaveBeenCalledOnce();
  });
});
