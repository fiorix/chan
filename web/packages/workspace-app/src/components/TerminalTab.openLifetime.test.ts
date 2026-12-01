// @vitest-environment jsdom

import { afterEach, test, expect, vi } from "vitest";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import TerminalTab from "./TerminalTab.svelte";
import * as mobileKeyboard from "../terminal/mobileKeyboard";
import { WS_RECONNECT_BACKOFF_MIN_MS } from "../api/transport";
import { mountGhosttyTerminal, pressInGhostty } from "../__tests__/ghosttyTab";
import { attach, installTerminalDom, receive, resetTerminals, seatTerminals, sentFrames, terminalTab, TerminalSocket } from "../__tests__/terminalTab";

installTerminalDom();

afterEach(() => {
  resetTerminals();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

test("redials keep one mobile latch capture and the opened host's focus listeners", async () => {
  vi.useFakeTimers();
  vi.spyOn(navigator, "userAgent", "get").mockReturnValue("Mozilla/5.0 (Linux; Android 14)");
  const install = vi.spyOn(mobileKeyboard, "installMobileLatchCapture");
  const added = vi.spyOn(HTMLElement.prototype, "addEventListener");
  const removed = vi.spyOn(HTMLElement.prototype, "removeEventListener");
  const [tab] = seatTerminals([terminalTab({ terminalSessionId: "sess-lifetime" })]);
  const { term, target } = await mountGhosttyTerminal(TerminalTab, tab!);
  const host = term.element!;
  const focusAdds = () => added.mock.calls.filter((call, i) =>
    added.mock.contexts[i] === host && (call[0] === "focusin" || call[0] === "focusout"));
  const focusRemoves = () => removed.mock.calls.filter((call, i) =>
    removed.mock.contexts[i] === host && (call[0] === "focusin" || call[0] === "focusout"));
  const initialFocusAdds = focusAdds().length;
  expect(install).toHaveBeenCalledTimes(1);
  expect(initialFocusAdds).toBeGreaterThanOrEqual(2);
  let socket = TerminalSocket.all.at(-1)!;
  for (let dial = 0; dial < 3; dial += 1) {
    await attach(socket, { id: "sess-lifetime" });
    await receive(socket, { type: "ready", cols: 80, rows: 24 });
    if (dial === 2) break;
    socket.close();
    await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MIN_MS);
    socket = TerminalSocket.all.at(-1)!;
  }
  expect(install).toHaveBeenCalledTimes(1);
  expect(focusAdds()).toHaveLength(initialFocusAdds);
  expect(focusRemoves()).toHaveLength(0);
  host.focus();
  await vi.advanceTimersByTimeAsync(0);
  const ctrl = Array.from(target.querySelectorAll("button")).find((button) => button.textContent?.trim() === "Ctrl");
  expect(ctrl, "the focused touch terminal's mobile bar").toBeDefined();
  ctrl!.click();
  socket.sent.splice(0);
  pressInGhostty(term, { key: "a", code: "KeyA", keyCode: 65 });
  expect(sentFrames(socket).filter((frame) => frame.type === "input").map((frame) => frame.data)).toEqual(["\x01"]);
  resetTerminals();
  expect(focusRemoves()).toHaveLength(initialFocusAdds);
});
