// @vitest-environment jsdom
//
// A split rebuilds the pane that holds a focused terminal. Svelte removes the
// old pane's DOM, the terminal's element still docked in it, while the
// layout's block is committing, and Chrome blurs the focused element as it
// leaves the document: the terminal's focusout runs inside that block. The
// terminal still hears the blur and tells a program that asked for focus
// reports (DECSET 1004), and nothing it writes there is a Svelte error.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, describe, expect, onTestFinished, test, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import Workspace from "./Workspace.svelte";
import {
  attach,
  installTerminalDom,
  output,
  receive,
  resetTerminals,
  seatTerminals,
  sentFrames,
  TERMINAL_PANE,
  terminalTab,
  TerminalSocket,
} from "../__tests__/terminalTab";
import { ghosttyTextarea, openedGhostty } from "../__tests__/ghosttyTab";
import { splitPane } from "../state/tabs.svelte";

installTerminalDom();

const mounted: Array<Record<string, unknown>> = [];

afterEach(() => {
  for (const component of mounted.splice(0)) unmount(component);
  resetTerminals();
  vi.restoreAllMocks();
});

/// Chrome dispatches blur and focusout, synchronously, on the focused element
/// when a removal takes it out of the document; jsdom drops the focus with no
/// event.
function blurOnRemoval(): void {
  const remove = Element.prototype.remove;
  vi.spyOn(Element.prototype, "remove").mockImplementation(function (this: Element) {
    const focused = document.activeElement;
    if (focused instanceof HTMLElement && focused !== document.body && this.contains(focused)) focused.blur();
    remove.call(this);
  });
}

/// Errors listeners raised, which the page reports rather than throws.
function pageErrors(): unknown[] {
  const errors: unknown[] = [];
  const onError = (event: ErrorEvent) => {
    errors.push(event.error);
    event.preventDefault();
  };
  window.addEventListener("error", onError);
  onTestFinished(() => window.removeEventListener("error", onError));
  return errors;
}

describe("a focused terminal whose pane is split", () => {
  test("reports the blur to its program and raises no Svelte error", async () => {
    seatTerminals([terminalTab({ id: "term" })]);
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(Workspace, { target }));
    const term = await openedGhostty(target);
    await vi.waitFor(() => expect(TerminalSocket.all).toHaveLength(1));
    const socket = TerminalSocket.all[0]!;
    await attach(socket);
    await receive(socket, { type: "ready", cols: 80, rows: 24 });
    await output(socket, "\x1b[?1004h");
    const reports = () =>
      sentFrames(socket)
        .filter((frame) => frame.type === "input")
        .map((frame) => frame.data);

    ghosttyTextarea(term).focus();
    expect(term.element?.contains(document.activeElement), "the terminal holds the keyboard").toBe(true);
    socket.sent.splice(0);

    const errors = pageErrors();
    blurOnRemoval();
    expect(splitPane(TERMINAL_PANE, "column", "after"), "the pane splits").not.toBeNull();
    flushSync();

    expect(errors.map((error) => String(error)), "no listener raised an error").toEqual([]);
    expect(term.element?.closest("[data-pane-id]")?.getAttribute("data-pane-id"), "the terminal is docked again").toBe(
      TERMINAL_PANE,
    );
    expect(document.activeElement, "the removal took the keyboard").toBe(document.body);
    expect(reports(), "the program hears the blur").toEqual(["\x1b[O"]);
  });
});
