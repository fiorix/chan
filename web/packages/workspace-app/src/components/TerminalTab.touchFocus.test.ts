// @vitest-environment jsdom
//
// The real widget exposes both its host and its hidden input as focus targets.
// Mobile activation needs the input; mounting alone keeps the host target.

import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import TerminalTab from "./TerminalTab.svelte";
import { ghosttyTextarea, holdGhosttyLoads, openedGhostty } from "../__tests__/ghosttyTab";
import { installTerminalDom, resetTerminals, seatTerminals, terminalTab } from "../__tests__/terminalTab";
import { terminalStatusProps } from "../__tests__/terminalStatusProps.svelte";
import { bumpTabFocusPulse, type TerminalTab as TerminalTabState } from "../state/tabs.svelte";
import { resetSurveysForTest, showSurvey } from "../state/survey.svelte";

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

  test.each(["tab", "pane", "pulse"] as const)("touch %s selection while loading focuses the input when ready", async (selection) => {
    const release = holdGhosttyLoads();
    const [tab] = seatTerminals([terminalTab()]);
    const live = mountTab(tab!, { active: selection !== "tab", focused: selection === "pulse" });
    await settle();
    expect(live.host.querySelector("textarea"), "the widget is still loading").toBeNull();
    if (selection === "pulse") bumpTabFocusPulse();
    else Object.assign(live.props, { active: true, focused: true });
    await settle();
    release();
    const term = await openedGhostty(live.target);
    await settle();
    expect(document.activeElement).toBe(ghosttyTextarea(term));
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
