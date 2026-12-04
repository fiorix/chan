// @vitest-environment jsdom
import { mount, tick, unmount } from "svelte";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("../api/desktop", async (original) => ({
  ...(await original<typeof import("../api/desktop")>()),
  isManagedNativeCloseSurface: () => true,
  prepareNativeWindowClose: vi.fn(),
  answerNativeWindowClose: vi.fn(),
  hideWindowFromCloseConfirm: vi.fn(async (): Promise<string | null> => null),
}));
vi.mock("../state/store.svelte", async (original) => ({
  ...(await original<typeof import("../state/store.svelte")>()),
  discardWindowSession: vi.fn(),
  discardWindowSessionLocal: vi.fn(),
}));

import { answerNativeWindowClose, hideWindowFromCloseConfirm, prepareNativeWindowClose, type NativeCloseDecision } from "../api/desktop";
import { api } from "../api/client";
import { resetLayout, terminalTab } from "../__tests__/tabs";
import { activePane, clearTerminalSession, closeTab, consumeLastMovedOutSession, ensureTerminalKeyboardProtocol, isTerminalMoving, markTerminalMovingOut, openTerminalInActivePane, peekLastMovedOutSession, setTerminalKeyboardProtocolGeneration, setTerminalSession, type TerminalTab } from "../state/tabs.svelte";
import { closeConfirmState, requestNativeWindowClose, resolveCloseConfirm, uiCloseConfirm } from "../state/closeConfirm.svelte";
import { discardWindowSession, discardWindowSessionLocal, ui } from "../state/store.svelte";
import { resetConnectionHealthForTests, setConnectionWatchStatus } from "../state/connectionHealth.svelte";
import CloseConfirmOverlay from "./CloseConfirmOverlay.svelte";

let target: HTMLElement;
let view: Record<string, unknown>;
const decision: NativeCloseDecision = { id: "decision-1", last_shown: true, other_sessions: 3, terminal_exit: true };

beforeEach(async () => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision });
  vi.mocked(answerNativeWindowClose).mockResolvedValue("kept");
  resetConnectionHealthForTests();
  ui.disconnectBlocking = false;
  setConnectionWatchStatus("open");
  resetLayout([terminalTab({ terminalSessionId: "shell", keyboardProtocolGeneration: 7 })]);
  target = document.body.appendChild(document.createElement("div"));
  view = mount(CloseConfirmOverlay, { target });
  await tick();
});

afterEach(async () => {
  resolveCloseConfirm("cancel");
  consumeLastMovedOutSession();
  await unmount(view);
  document.body.replaceChildren();
  resetConnectionHealthForTests();
  vi.clearAllMocks();
});

async function shown(): Promise<void> {
  await vi.waitFor(() => expect(target.querySelector('[role="alertdialog"]')).not.toBeNull());
  await tick();
}
function button(label: string): HTMLButtonElement {
  return [...target.querySelectorAll<HTMLButtonElement>("button")].find((item) => item.textContent?.trim() === label)!;
}

test("natural exit asks before discard, keeps output on Escape and defaults to Keep Window", async () => {
  const pending = requestNativeWindowClose({ terminalExit: true });
  await shown();
  expect(target.textContent).toContain("3 other live terminal sessions");
  expect([...target.querySelectorAll("button")].map((item) => item.textContent?.trim())).toEqual(["Close and Quit", "Keep Window"]);
  await vi.waitFor(() => expect(document.activeElement).toBe(button("Keep Window")));
  expect(discardWindowSession).not.toHaveBeenCalled();
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
  button("Keep Window").dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
  await expect(pending).resolves.toBe(true);
  expect(answerNativeWindowClose).toHaveBeenCalledWith("decision-1", expect.any(String), false, null);
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
});

test("the title-bar question still asks at zero and Cancel leaves cleanup to nobody", async () => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, other_sessions: 0, terminal_exit: false });
  const pending = uiCloseConfirm();
  await shown();
  expect(target.textContent).toContain("0 other live terminal sessions");
  expect(button("Hide")).toBeDefined();
  button("Cancel").click();
  await expect(pending).resolves.toBe("cancel");
  expect(discardWindowSession).not.toHaveBeenCalled();
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
});

test.each(["Keep Window", "Close and Quit"])("%s accepts the exact shell exit cleared after the host prepared it", async (choice) => {
  const pending = requestNativeWindowClose({ terminalExit: true });
  await shown();
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  clearTerminalSession(activePane().tabs[0] as TerminalTab, true);
  clearTerminalSession(activePane().tabs[0] as TerminalTab, true);
  button(choice).click();
  await pending;
  expect(vi.mocked(answerNativeWindowClose).mock.calls[0]![1]).toBe(before);
});

test("last-shown title-bar Hide still uses the native guard and retains the prompt on refusal", async () => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, terminal_exit: false });
  vi.mocked(hideWindowFromCloseConfirm).mockResolvedValueOnce("Another terminal would end; show another window first.");
  const pending = uiCloseConfirm();
  await shown();
  button("Hide").click();
  await vi.waitFor(() => expect(target.querySelector('[role="alert"]')?.textContent).toContain("Another terminal would end"));
  expect(closeConfirmState.open).toBe(true);
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
  button("Hide").click();
  await expect(pending).resolves.toBe("hide");
  expect(hideWindowFromCloseConfirm).toHaveBeenCalledTimes(2);
});

test("last-shown tmux title-bar Detach preserves the tmux connection's session", async () => {
  resetLayout([terminalTab({ terminalSessionId: "tmux-shell", tmuxPane: { connection: 3, pane: "%1" } })]);
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, terminal_exit: false });
  const detach = vi.spyOn(api, "tmuxRequest").mockResolvedValue();
  try {
    const pending = uiCloseConfirm();
    await shown();
    expect(button("Hide")).toBeDefined();
    button("Detach").click();
    await expect(pending).resolves.toBe("cancel");
    expect(detach).toHaveBeenCalledWith("tmux-shell", { request: "detach" });
    expect(answerNativeWindowClose).not.toHaveBeenCalled();
    expect(discardWindowSessionLocal).not.toHaveBeenCalled();
  } finally {
    detach.mockRestore();
  }
});

test("an exit during native prepare still admits ordinary close with a second shown window", async () => {
  let finish!: () => void;
  vi.mocked(prepareNativeWindowClose).mockImplementation(() => new Promise((resolve) => {
    finish = () => resolve({ ...decision, last_shown: false });
  }));
  const pending = requestNativeWindowClose({ terminalExit: true });
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  clearTerminalSession(activePane().tabs[0] as TerminalTab, true);
  finish();
  await pending;
  expect(vi.mocked(answerNativeWindowClose).mock.calls[0]![1]).toBe(before);
});

test.each(["clear", "fresh", "new-session", "new-generation", "new-object"])("a %s cannot borrow the old exited slot", async (change) => {
  const pending = requestNativeWindowClose({ terminalExit: true });
  await shown();
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  const tab = activePane().tabs[0] as TerminalTab;
  clearTerminalSession(tab, true);
  if (change === "clear") clearTerminalSession(tab);
  if (change === "fresh") ensureTerminalKeyboardProtocol(tab, true);
  if (change === "new-session") {
    setTerminalSession(tab, "replacement");
    setTerminalKeyboardProtocolGeneration(tab, 7);
    clearTerminalSession(tab, true);
  }
  if (change === "new-generation") {
    setTerminalSession(tab, "shell");
    setTerminalKeyboardProtocolGeneration(tab, 8);
    clearTerminalSession(tab, true);
  }
  if (change === "new-object") resetLayout([terminalTab()]);
  button("Keep Window").click();
  await pending;
  expect(vi.mocked(answerNativeWindowClose).mock.calls[0]![1]).not.toBe(before);
});

test("a restored slot's absent generation does not match a later known generation", async () => {
  const pane = resetLayout([terminalTab({ terminalSessionId: "restored" })]);
  const tab = pane.tabs[0] as TerminalTab;
  const pending = requestNativeWindowClose({ terminalExit: true });
  await shown();
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  clearTerminalSession(tab, true);
  setTerminalSession(tab, "restored");
  setTerminalKeyboardProtocolGeneration(tab, 7);
  clearTerminalSession(tab, true);
  button("Keep Window").click();
  await pending;
  expect(vi.mocked(answerNativeWindowClose).mock.calls[0]![1]).not.toBe(before);
});

test("an empty close keeps two choices while an empty title-bar request still offers Hide", async () => {
  resetLayout([]);
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, terminal_exit: false });
  const empty = requestNativeWindowClose();
  await shown();
  expect(button("Hide")).toBeUndefined();
  button("Cancel").click();
  await empty;
  const titlebar = uiCloseConfirm();
  await shown();
  expect(button("Hide")).toBeDefined();
  button("Cancel").click();
  await titlebar;
});

test("Close and Quit only stops page persistence after the native owner accepts", async () => {
  let finish!: (answer: "closed") => void;
  vi.mocked(answerNativeWindowClose).mockImplementation(() => new Promise((resolve) => { finish = resolve; }));
  const pending = requestNativeWindowClose();
  await shown();
  button("Close and Quit").click();
  await vi.waitFor(() => expect(answerNativeWindowClose).toHaveBeenCalled());
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
  finish("closed");
  await expect(pending).resolves.toBe(true);
  expect(discardWindowSessionLocal).toHaveBeenCalledOnce();
  expect(discardWindowSession).not.toHaveBeenCalled();
});

test.each(["Keep Window", "Close and Quit"])("%s rechecks replacement shell identity", async (choice) => {
  vi.mocked(answerNativeWindowClose).mockResolvedValue("stale");
  const pending = requestNativeWindowClose({ terminalExit: true });
  await shown();
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  resetLayout([terminalTab({ terminalSessionId: "shell", keyboardProtocolGeneration: 8 })]);
  button(choice).click();
  await expect(pending).resolves.toBe(true);
  expect(vi.mocked(answerNativeWindowClose).mock.calls[0]![1]).not.toBe(before);
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
  expect(closeConfirmState.open).toBe(false);
});

test("an outage abandons the question without acknowledging Keep and can be offered again", async () => {
  const pending = requestNativeWindowClose({ terminalExit: true });
  await shown();
  setConnectionWatchStatus("reconnecting");
  await expect(pending).resolves.toBe(true);
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  const again = requestNativeWindowClose({ terminalExit: true });
  await shown();
  button("Keep Window").click();
  await expect(again).resolves.toBe(true);
  expect(answerNativeWindowClose).toHaveBeenCalledOnce();
});

test("a second shown window admits ordinary close without a quit question", async () => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, last_shown: false });
  vi.mocked(answerNativeWindowClose).mockResolvedValue("closed");
  await expect(requestNativeWindowClose({ terminalExit: true })).resolves.toBe(true);
  expect(target.querySelector('[role="alertdialog"]')).toBeNull();
  expect(answerNativeWindowClose).toHaveBeenCalledWith("decision-1", expect.any(String), true, null);
  expect(discardWindowSessionLocal).toHaveBeenCalledOnce();
});

test("a native host without the advertised decision still executes its legacy Close", async () => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue(null);
  const pending = uiCloseConfirm();
  await shown();
  button("Close").click();
  await expect(pending).resolves.toBe("close");
  expect(discardWindowSession).toHaveBeenCalledWith({ reap: true });
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
});

test("Cancel preserves a moved terminal's identity for a later title-bar Close", async () => {
  const pane = resetLayout([terminalTab({ id: "moving", terminalSessionId: "moved-shell" })]);
  markTerminalMovingOut("moving");
  await closeTab(pane.id, "moving", { force: true });
  isTerminalMoving("moving");
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, terminal_exit: false });
  const first = requestNativeWindowClose();
  await shown();
  button("Cancel").click();
  await first;
  expect(peekLastMovedOutSession()).toEqual({ session: "moved-shell" });
  const second = uiCloseConfirm();
  await shown();
  vi.mocked(answerNativeWindowClose).mockResolvedValue("closed");
  button("Close and Quit").click();
  await expect(second).resolves.toBe("close");
  expect(answerNativeWindowClose).toHaveBeenLastCalledWith("decision-1", expect.any(String), true, { session: "moved-shell" });
  expect(peekLastMovedOutSession()).toBeNull();
});

test.each(["title-bar", "explicit", "explicit-move"].flatMap((entry) =>
  ["surviving", "new"].flatMap((content) =>
    [undefined, "moved-shell"].map((session) => ({ entry, content, session })))))(
  "$entry close with $content content protects only a named move ($session)", async ({ entry, content, session }) => {
    const pane = resetLayout([
      terminalTab({ id: "moving", terminalSessionId: session }),
      ...(content === "surviving" ? [terminalTab({ id: "live", terminalSessionId: "live-shell" })] : []),
    ]);
    markTerminalMovingOut("moving");
    await closeTab(pane.id, "moving", { force: true });
    isTerminalMoving("moving");
    const moved = peekLastMovedOutSession();
    expect(moved).toEqual({ session: session ?? null });
    vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, terminal_exit: false });
    if (content === "new") {
      const empty = requestNativeWindowClose();
      await shown();
      button("Cancel").click();
      await empty;
      expect(openTerminalInActivePane({ sessionId: "new-live-shell" })).not.toBeNull();
    }
    const pending = entry === "title-bar" ? uiCloseConfirm()
      : requestNativeWindowClose(entry === "explicit-move" ? { moved } : {});
    await shown();
    vi.mocked(answerNativeWindowClose).mockResolvedValue("closed");
    button("Close and Quit").click();
    await pending;
    expect(answerNativeWindowClose).toHaveBeenLastCalledWith(
      "decision-1", expect.any(String), true, session ? { session } : null,
    );
  },
);

test.each([undefined, "moved-shell"])("new terminal invalidates only an unnamed move marker (%s)", async (session) => {
  const pane = resetLayout([terminalTab({ id: "moving", terminalSessionId: session })]);
  markTerminalMovingOut("moving");
  await closeTab(pane.id, "moving", { force: true });
  isTerminalMoving("moving");
  expect(openTerminalInActivePane({ sessionId: "new-live-shell" })).not.toBeNull();
  expect(peekLastMovedOutSession()).toEqual(session ? { session } : null);
});

test.each(["title-bar", "explicit"])("an empty %s close retains unnamed move protection", async (entry) => {
  const pane = resetLayout([terminalTab({ id: "moving" })]);
  markTerminalMovingOut("moving");
  await closeTab(pane.id, "moving", { force: true });
  isTerminalMoving("moving");
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, terminal_exit: false });
  const pending = entry === "title-bar" ? uiCloseConfirm() : requestNativeWindowClose();
  await shown();
  vi.mocked(answerNativeWindowClose).mockResolvedValue("closed");
  button("Close and Quit").click();
  await pending;
  expect(answerNativeWindowClose).toHaveBeenLastCalledWith("decision-1", expect.any(String), true, { session: null });
});
