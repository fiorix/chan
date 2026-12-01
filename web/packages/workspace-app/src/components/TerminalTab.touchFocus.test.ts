// @vitest-environment jsdom
//
// The real widget exposes both its host and its hidden input as focus targets.
// Mobile activation needs the input; mounting alone keeps the host target.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, onTestFinished, test, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import TerminalTab from "./TerminalTab.svelte";
import Terminals from "./Terminals.svelte";
import { ghosttyTextarea, holdGhosttyLoads, openedGhostty } from "../__tests__/ghosttyTab";
import {
  attach, installTerminalDom, output, receive, resetTerminals, seatTerminals,
  sentFrames, TerminalSocket, terminalTab,
} from "../__tests__/terminalTab";
import { terminalStatusProps } from "../__tests__/terminalStatusProps.svelte";
import { bumpTabFocusPulse, type TerminalTab as TerminalTabState } from "../state/tabs.svelte";
import { resetSurveysForTest, showSurvey } from "../state/survey.svelte";
import { terminalLayer, terminalRelocations } from "../state/terminalDock.svelte";

installTerminalDom();

const mounted: Array<Record<string, unknown>> = [];

beforeEach(() => {
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (Linux; Android 14)");
});

afterEach(async () => {
  for (const component of mounted.splice(0)) await unmount(component);
  resetTerminals();
  resetSurveysForTest();
  vi.restoreAllMocks();
});

async function settle(): Promise<void> {
  for (let i = 0; i < 6; i += 1) {
    await tick();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

function mountTab(tab: TerminalTabState, place = { active: true, focused: true }) {
  const props = terminalStatusProps(tab);
  Object.assign(props, place);
  const target = document.createElement("div");
  document.body.append(target);
  mounted.push(mount(TerminalTab, { target, props }));
  const host = target.querySelector<HTMLElement>(".terminal-host")!;
  expect(host).not.toBeNull();
  return { target, host, props };
}

function outsideField(): HTMLInputElement {
  const field = document.createElement("input");
  document.body.append(field);
  field.focus();
  return field;
}

describe("terminal activation focus", () => {
  test("a touch cold mount keeps focus on the host", async () => {
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!);
    await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(live.host);
  });

  test.each([true, false])("switching back to a loaded terminal uses its input only on touch: %s", async (touch) => {
    if (!touch) vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (X11; Linux x86_64)");
    const tabs = seatTerminals([terminalTab({ id: "tab-0" }), terminalTab({ id: "tab-1" })]);
    const first = mountTab(tabs[0]!, { active: false, focused: false });
    const second = mountTab(tabs[1]!);
    const firstTerm = await openedGhostty(first.target);
    const secondTerm = await openedGhostty(second.target);
    const textarea = ghosttyTextarea(secondTerm);
    const focusInput = vi.spyOn(textarea, "focus");
    await settle();
    expect(document.activeElement, "tab 1 cold mount").toBe(second.host);

    Object.assign(second.props, { active: false, focused: false });
    Object.assign(first.props, { active: true, focused: true });
    await settle();
    expect.soft(document.activeElement, "tab 0 selection").toBe(touch ? ghosttyTextarea(firstTerm) : first.host);

    Object.assign(first.props, { active: false, focused: false });
    Object.assign(second.props, { active: true, focused: true });
    await settle();
    expect(document.activeElement, "tab 1 selection").toBe(touch ? textarea : second.host);
    if (touch) expect(focusInput).toHaveBeenCalledWith({ preventScroll: true });
    else expect(focusInput).not.toHaveBeenCalled();
  });

  test.each(["tab", "pane"] as const)("touch %s selection while loading focuses the input when ready", async (selection) => {
    const release = holdGhosttyLoads();
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: selection !== "tab", focused: false });
    await settle();
    expect(live.host.querySelector("textarea"), "the widget is still loading").toBeNull();
    Object.assign(live.props, { active: true, focused: true });
    await settle();
    release();
    const term = await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(ghosttyTextarea(term));
  });

  test("a touch cover pulse while loading keeps the cold mount on the host", async () => {
    const release = holdGhosttyLoads();
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!);
    await settle();
    bumpTabFocusPulse();
    await settle();
    release();
    await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(live.host);
  });

  test("a second non-activation ask while loading keeps the input preference", async () => {
    const release = holdGhosttyLoads();
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: false, focused: false });
    await settle();
    Object.assign(live.props, { active: true, focused: true });
    await settle();
    // A layout update clones the tab without activating it again.
    live.props.tab = { ...live.props.tab };
    await settle();
    expect(live.host.querySelector("textarea")).toBeNull();
    release();
    const term = await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(ghosttyTextarea(term));
  });

  test.each([true, false])("host resume preserves the input only on touch: %s", async (touch) => {
    if (!touch) vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (X11; Linux x86_64)");
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!);
    const term = await openedGhostty(live.target);
    await settle();
    const input = ghosttyTextarea(term);
    input.focus();
    const blurred = vi.fn();
    input.addEventListener("blur", blurred);
    window.dispatchEvent(new Event("focus"));
    await settle();
    expect(blurred).toHaveBeenCalledOnce();
    expect(document.activeElement).toBe(touch ? input : live.host);
  });

  test("a seeded prompt's after-wait keeps the touch input", async () => {
    const [tab] = seatTerminals([terminalTab({ seedInput: "notes.md" })]);
    const live = mountTab(tab!);
    const term = await openedGhostty(live.target);
    await vi.waitFor(() => expect(TerminalSocket.all).toHaveLength(1));
    const socket = TerminalSocket.all[0]!;
    await attach(socket);
    await receive(socket, { type: "ready", cols: 80, rows: 24 });
    await settle();
    const input = ghosttyTextarea(term);
    input.focus();
    await output(socket, "$ ");
    await vi.waitFor(() => expect(sentFrames(socket)).toContainEqual({ type: "input", data: " notes.md\x01" }));
    await settle();
    expect(document.activeElement).toBe(input);
  });

  test("a pane relocation returns the keyboard to the touch input", async () => {
    const firstLayer = document.createElement("div");
    const nextLayer = document.createElement("div");
    document.body.append(firstLayer, nextLayer);
    const releaseFirst = terminalLayer("terminal-test-pane")(firstLayer);
    if (releaseFirst) onTestFinished(releaseFirst);
    const [tab] = seatTerminals([terminalTab()]);
    const target = document.createElement("div");
    document.body.append(target);
    mounted.push(mount(Terminals, { target }));
    const term = await openedGhostty(firstLayer);
    await settle();
    const input = ghosttyTextarea(term);
    input.focus();
    const before = terminalRelocations(tab!.id);
    // Browsers drop focus on reparenting; jsdom needs the blur explicitly.
    input.blur();
    const releaseNext = terminalLayer("terminal-test-pane")(nextLayer);
    if (releaseNext) onTestFinished(releaseNext);
    await settle();
    expect(nextLayer.contains(term.element!)).toBe(true);
    expect(terminalRelocations(tab!.id)).toBe(before + 1);
    expect(document.activeElement).toBe(input);
  });

  test("an in-window tab clone keeps the touch input", async () => {
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!);
    const term = await openedGhostty(live.target);
    await settle();
    const input = ghosttyTextarea(term);
    input.focus();
    live.props.tab = { ...live.props.tab };
    await settle();
    expect(document.activeElement).toBe(input);
  });

  test.each(["cold", "hidden", "input", "host"] as const)("a touch cover pulse restores the last target: %s", async (last) => {
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!);
    const term = await openedGhostty(live.target);
    await settle();
    const input = ghosttyTextarea(term);
    expect(document.activeElement).toBe(live.host);
    if (last !== "cold") {
      input.focus();
      await settle();
      if (last === "hidden") {
        live.target.querySelector<HTMLButtonElement>('[aria-label="Hide keyboard"]')!.click();
        await settle();
        expect(document.activeElement).toBe(document.body);
      } else if (last === "host") live.host.focus();
    }
    const cover = document.createElement("button");
    document.body.append(cover);
    cover.focus();
    await settle();
    cover.remove();
    bumpTabFocusPulse();
    await settle();
    expect(document.activeElement).toBe(last === "input" ? input : live.host);
  });

  test("a mobile bar key outside the host refocuses the input", async () => {
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!);
    const term = await openedGhostty(live.target);
    await settle();
    const input = ghosttyTextarea(term);
    input.focus();
    await settle();
    const ctrl = live.target.querySelector<HTMLButtonElement>('[data-mobile-key="ctrl"]')!;
    ctrl.focus();
    await settle();
    expect(document.activeElement).toBe(ctrl);
    expect(live.host.contains(document.activeElement)).toBe(false);
    ctrl.click();
    await settle();
    expect(document.activeElement).toBe(input);
  });

  test("a touch terminal left in the background never takes focus", async () => {
    const [tab] = seatTerminals([terminalTab()]);
    const field = outsideField();
    const live = mountTab(tab!, { active: false, focused: false });
    const takes = vi.fn();
    live.host.addEventListener("focusin", takes);
    await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(field);
    expect(takes).not.toHaveBeenCalled();
  });

  test("touch activation falls back to the host when no input exists", async () => {
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: false, focused: false });
    const term = await openedGhostty(live.target);
    ghosttyTextarea(term).remove();
    Object.assign(live.props, { active: true, focused: true });
    await settle();
    expect(document.activeElement).toBe(live.host);
  });

  test("a field entered after touch activation while loading keeps the keyboard", async () => {
    const release = holdGhosttyLoads();
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: false, focused: false });
    await settle();
    Object.assign(live.props, { active: true, focused: true });
    await settle();
    const field = outsideField();
    release();
    await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(field);
  });

  test("a touch activation abandoned before load completion takes no focus", async () => {
    const release = holdGhosttyLoads();
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: false, focused: false });
    await settle();
    Object.assign(live.props, { active: true, focused: true });
    await settle();
    Object.assign(live.props, { active: false, focused: false });
    const field = outsideField();
    await settle();
    release();
    await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(field);
  });

  test("a survey retains keyboard ownership through touch activation", async () => {
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: false, focused: false });
    await openedGhostty(live.target);
    showSurvey({ surveyId: "touch-focus", title: "Choose", bodyMarkdown: "Pick one", options: ["A", "B"] }, tab!.id);
    Object.assign(live.props, { active: true, focused: true });
    await settle();
    expect(document.activeElement).toBe(live.target.querySelector(".survey-card"));
    expect(live.host.contains(document.activeElement)).toBe(false);
  });
});
