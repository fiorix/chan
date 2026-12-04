// @vitest-environment jsdom
import { afterEach, beforeEach, expect, test, vi } from "vitest";

vi.mock("../terminal/backend", async (original) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(original));
vi.mock("../api/desktop", async (original) => ({
  ...(await original<typeof import("../api/desktop")>()),
  isManagedNativeCloseSurface: () => true,
  prepareNativeWindowClose: vi.fn(async () => ({ id: "exit", last_shown: true, other_sessions: 0, terminal_exit: true })),
  answerNativeWindowClose: vi.fn(async (_id: string, _occupancy: string, close: boolean) => close ? "closed" : "kept"),
}));

import { answerNativeWindowClose, prepareNativeWindowClose } from "../api/desktop";
import { api } from "../api/client";
import { attach, installTerminalDom, mountTerminal, receive, resetTerminals, seatTerminals, terminalTab, TerminalSocket } from "../__tests__/terminalTab";
import { answerCloseConfirm, closeConfirmState, requestNativeWindowClose, resolveCloseConfirm } from "../state/closeConfirm.svelte";
import { __testResetSessionDiscarded } from "../state/store.svelte";
import TerminalTab from "./TerminalTab.svelte";

installTerminalDom();

beforeEach(() => {
  __testResetSessionDiscarded();
  vi.useFakeTimers();
  vi.spyOn(api, "putSession").mockResolvedValue();
  vi.spyOn(api, "deleteSession").mockResolvedValue();
});

afterEach(() => {
  resolveCloseConfirm("cancel");
  vi.useRealTimers();
  resetTerminals();
  vi.restoreAllMocks();
  vi.clearAllMocks();
});

test.each([
  { hostFirst: true, close: false },
  { hostFirst: true, close: true },
  { hostFirst: false, close: false },
  { hostFirst: false, close: true },
])("the actual Exit frame keeps admission current (host first: $hostFirst, close: $close)", async ({ hostFirst, close }) => {
  const [tab] = seatTerminals([terminalTab()]);
  await mountTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  await attach(socket, { id: "ended-shell", generation: 7 });
  if (!hostFirst) await receive(socket, { type: "exit", code: 0 });
  const pending = requestNativeWindowClose({ terminalExit: true });
  await vi.waitFor(() => expect(closeConfirmState.open).toBe(true));
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  if (hostFirst) await receive(socket, { type: "exit", code: 0 });
  socket.finishClose();
  expect(tab!.terminalSessionId).toBeUndefined();
  expect(tab!.keyboardProtocolGeneration).toBeUndefined();
  await answerCloseConfirm(close);
  await pending;
  expect(answerNativeWindowClose).toHaveBeenCalledWith("exit", before, close, null);
  expect(TerminalSocket.all).toHaveLength(1);
});

test.each([false, true])("a restored session that exits before its Session prelude stays current (close: %s)", async (close) => {
  const [tab] = seatTerminals([terminalTab({ terminalSessionId: "ended-before-attach" })]);
  await mountTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  socket.onopen?.();
  expect(tab!.keyboardProtocolGeneration).toBeUndefined();
  const pending = requestNativeWindowClose({ terminalExit: true });
  await vi.waitFor(() => expect(closeConfirmState.open).toBe(true));
  const before = vi.mocked(prepareNativeWindowClose).mock.calls[0]![0];
  await receive(socket, { type: "exit" });
  socket.finishClose();
  expect(tab!.terminalSessionId).toBeUndefined();
  await answerCloseConfirm(close);
  await pending;
  expect(answerNativeWindowClose).toHaveBeenCalledWith("exit", before, close, null);
});
