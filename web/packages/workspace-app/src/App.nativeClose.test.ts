// @vitest-environment jsdom
import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("./terminal/backend", async (original) =>
  (await import("./__tests__/ghosttyTab")).ghosttyBackendModule(original));
vi.mock("./api/desktop", async (original) => ({
  ...(await original<typeof import("./api/desktop")>()),
  isTauriDesktop: () => true,
  isManagedNativeCloseSurface: () => true,
  supportsNativeWindowClose: vi.fn(async () => true),
  prepareNativeWindowClose: vi.fn(),
  answerNativeWindowClose: vi.fn(async () => "kept" as const),
  requestCloseWindow: vi.fn(async () => ({ ok: true as const })),
}));
vi.mock("./state/store.svelte", async (original) => ({
  ...(await original<typeof import("./state/store.svelte")>()),
  discardWindowSession: vi.fn(),
  discardWindowSessionLocal: vi.fn(),
}));

import { answerNativeWindowClose, prepareNativeWindowClose, requestCloseWindow, supportsNativeWindowClose } from "./api/desktop";
import { api, sessionWindowId } from "./api/client";
import { hostCommand, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, resetLayout, terminalTab } from "./__tests__/tabs";
import { draftPath } from "./__tests__/drafts";
import { seatedGhostty } from "./__tests__/ghosttyTab";
import { resolveConfirm } from "./state/confirm.svelte";
import { resolveCloseConfirm } from "./state/closeConfirm.svelte";
import { __testResetNativeCloseManaged, __testResetSessionDiscarded, discardWindowSession, discardWindowSessionLocal, ui } from "./state/store.svelte";
import { activePane, hasAnyTab, layout } from "./state/tabs.svelte";

stubAppEnvironment();
const decision = { id: "native-question", last_shown: true, other_sessions: 0, terminal_exit: false };

beforeEach(async () => {
  __testResetNativeCloseManaged();
  __testResetSessionDiscarded();
  vi.mocked(supportsNativeWindowClose).mockResolvedValue(true);
  vi.mocked(prepareNativeWindowClose).mockImplementation(async (_occupancy, exit) => exit ? null : decision);
  vi.mocked(answerNativeWindowClose).mockResolvedValue("kept");
  await mountApp();
  resetLayout([fileTab({ path: "README.md", content: "hello", saved: "hello" })]);
  await settle();
  vi.clearAllMocks();
  vi.spyOn(api, "deleteSession");
});

afterEach(async () => {
  resolveConfirm(false);
  resolveCloseConfirm("cancel");
  await unmountApp();
  vi.restoreAllMocks();
});

test.each([true, false])("pane close preserves the draft's individual Save/Discard flow (last shown: %s)", async (lastShown) => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, last_shown: lastShown });
  resetLayout([fileTab({ path: draftPath("native-close"), content: "unsaved draft", saved: "" })]);
  await settle();
  hostCommand("app.pane.kill");
  await vi.waitFor(() => expect(ui.status).toBe("Close Drafts individually to save or discard them"));
  expect(hasAnyTab()).toBe(true);
  expect(prepareNativeWindowClose).not.toHaveBeenCalled();
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  intact();
});

test.each([true, false])("pane close confirms a live terminal before native admission (last shown: %s)", async (lastShown) => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, last_shown: lastShown });
  resetLayout([terminalTab({ id: "live-term", terminalSessionId: "live-shell" })]);
  await settle();
  await seatedGhostty();
  hostCommand("app.pane.kill");
  await vi.waitFor(() => expect(document.querySelector(".modal .title")?.textContent).toContain("Close"));
  expect(prepareNativeWindowClose).not.toHaveBeenCalled();
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  expect(hasAnyTab()).toBe(true);
  document.querySelector<HTMLButtonElement>(".modal .actions button.cancel")!.click();
  await settle();
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  expect(hasAnyTab()).toBe(true);
  intact();
});

test.each([true, false])("accepted terminal confirmation leaves its pane intact until native admission (last shown: %s)", async (lastShown) => {
  vi.mocked(prepareNativeWindowClose).mockResolvedValue({ ...decision, last_shown: lastShown });
  resetLayout([terminalTab({ id: "live-term", terminalSessionId: "live-shell" })]);
  await settle();
  await seatedGhostty();
  const endSession = vi.spyOn(api, "closeTerminal");
  hostCommand("app.pane.kill");
  await vi.waitFor(() => expect(document.querySelector(".modal .title")?.textContent).toContain("Close"));
  document.querySelector<HTMLButtonElement>(".modal .actions button:not(.cancel)")!.click();
  await vi.waitFor(() => expect(prepareNativeWindowClose).toHaveBeenCalledOnce());
  expect(hasAnyTab()).toBe(true);
  expect(endSession).not.toHaveBeenCalled();
  if (lastShown) {
    await question();
    action("Cancel").click();
  } else {
    await vi.waitFor(() => expect(answerNativeWindowClose).toHaveBeenCalledWith("native-question", expect.any(String), true, null));
  }
  await settle();
  expect(hasAnyTab()).toBe(true);
  intact();
});

test("content arriving during terminal confirmation requires a fresh close gesture", async () => {
  resetLayout([terminalTab({ id: "live-term", terminalSessionId: "live-shell" })]);
  await settle();
  await seatedGhostty();
  hostCommand("app.pane.kill");
  await vi.waitFor(() => expect(document.querySelector(".modal .title")?.textContent).toContain("Close"));
  activePane().tabs.push(fileTab({ id: "arrived", path: "README.md" }));
  document.querySelector<HTMLButtonElement>(".modal .actions button:not(.cancel)")!.click();
  await vi.waitFor(() => expect(ui.status).toBe("Window changed; close it again to confirm."));
  expect(prepareNativeWindowClose).not.toHaveBeenCalled();
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  expect(activePane().tabs).toHaveLength(2);
  intact();
});

function action(label: string): HTMLButtonElement {
  return [...document.querySelectorAll<HTMLButtonElement>(".actions button")].find((button) => button.textContent?.trim() === label)!;
}
async function question(): Promise<void> {
  await vi.waitFor(() => expect(action("Close and Quit")).toBeDefined());
}
function intact(): void {
  expect(discardWindowSession).not.toHaveBeenCalled();
  expect(discardWindowSessionLocal).not.toHaveBeenCalled();
  expect(api.deleteSession).not.toHaveBeenCalled();
  expect(requestCloseWindow).not.toHaveBeenCalled();
}

test("title-bar Close and Cancel wait for native admission before any discard", async () => {
  hostCommand("app.window.confirmClose");
  await question();
  intact();
  action("Cancel").click();
  await settle();
  intact();
  expect(hasAnyTab()).toBe(true);
  expect(answerNativeWindowClose).toHaveBeenCalledWith("native-question", expect.any(String), false, null);
});

test("the final workspace tab becoming empty asks and Cancel retains an empty window", async () => {
  resetLayout([]);
  await question();
  intact();
  action("Cancel").click();
  await settle();
  intact();
  expect(hasAnyTab()).toBe(false);
});

test("closing the sole workspace tab via app.tab.close after a cold boot asks and Cancel retains empty", async () => {
  await unmountApp();
  __testResetNativeCloseManaged();
  let resolveSupport: ((value: boolean) => void) | undefined;
  vi.mocked(supportsNativeWindowClose).mockImplementationOnce(
    () => new Promise((resolve) => { resolveSupport = resolve; }),
  );
  const booting = mountApp();
  await vi.waitFor(() => expect(resolveSupport).toBeDefined());
  resolveSupport!(true);
  await booting;
  resetLayout([fileTab({ path: "README.md", content: "hello", saved: "hello" })]);
  await settle();
  vi.clearAllMocks();
  expect(action("Close and Quit")).toBeUndefined();
  hostCommand("app.tab.close");
  await question();
  expect(prepareNativeWindowClose).toHaveBeenCalledOnce();
  intact();
  action("Cancel").click();
  await settle();
  expect(answerNativeWindowClose).toHaveBeenCalledWith("native-question", expect.any(String), false, null);
  intact();
  expect(hasAnyTab()).toBe(false);
});

test("splitting a Cancel-retained empty workspace pane does not re-ask or auto-close", async () => {
  resetLayout([]);
  await question();
  action("Cancel").click();
  await settle();
  expect(hasAnyTab()).toBe(false);
  vi.clearAllMocks();
  hostCommand("app.pane.splitRight");
  await settle();
  await new Promise((resolve) => setTimeout(resolve, 50));
  expect(Object.values(layout.nodes).filter((node) => node.kind === "leaf")).toHaveLength(2);
  expect(prepareNativeWindowClose).not.toHaveBeenCalled();
  expect(answerNativeWindowClose).not.toHaveBeenCalled();
  expect(action("Close and Quit")).toBeUndefined();
  intact();
});

test("explicit last-pane close asks before removing its content", async () => {
  hostCommand("app.pane.kill");
  await question();
  intact();
  expect(hasAnyTab()).toBe(true);
  action("Cancel").click();
  await settle();
  expect(hasAnyTab()).toBe(true);
  intact();
});

test("ordinary close with a second shown window still waits for the native owner", async () => {
  vi.mocked(prepareNativeWindowClose).mockImplementation(async (_occupancy, exit) => exit ? null : { ...decision, last_shown: false });
  let finish!: () => void;
  vi.mocked(answerNativeWindowClose).mockImplementation(() => new Promise((resolve) => { finish = () => resolve("closed"); }));
  hostCommand("app.window.close");
  await vi.waitFor(() => expect(answerNativeWindowClose).toHaveBeenCalledOnce());
  intact();
  const snapshot = `chan.layout.reload:${sessionWindowId()}`;
  sessionStorage.setItem(snapshot, "pending-close");
  finish();
  await vi.waitFor(() => expect(sessionStorage.getItem(snapshot)).toBeNull());
  expect(discardWindowSession).not.toHaveBeenCalled();
});
