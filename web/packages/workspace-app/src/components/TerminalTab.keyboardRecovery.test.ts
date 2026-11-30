// @vitest-environment jsdom
// These compact socket sequences use the attach/recovery shapes emitted by
// the route. The widget, keyboard observer and vendored VT core are real.
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { tick } from "svelte";

vi.mock("../terminal/backend", async (importOriginal) =>
  (await import("../__tests__/ghosttyTab")).ghosttyBackendModule(importOriginal));

import TerminalTab from "./TerminalTab.svelte";
import { WS_RECONNECT_BACKOFF_MIN_MS } from "../api/transport";
import { ghosttyAlternateScreen, mountGhosttyTerminal, pressInGhostty } from "../__tests__/ghosttyTab";
import {
  installTerminalDom, output, receive, resetTerminals, seatTerminals, sentFrames,
  TerminalSocket, terminalTab,
} from "../__tests__/terminalTab";
import { restoreKeyboardProtocolState, serializeKeyboardProtocolState } from "../terminal/keymap";

installTerminalDom();

const SESSION = "keyboard-recovery";
const GENERATION = 4;
const NORMAL_SUFFIX =
  "\x18\x1b7\x1b[?1049;1047;47l\x1b[?1l\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l" +
  "\x1b[?1004l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?2004l";
const ALTERNATE_SUFFIX = NORMAL_SUFFIX.replace("\x1b7\x1b[?1049;1047;47l", "\x1b[?1047h");
type View = Awaited<ReturnType<typeof openView>>;

beforeEach(() => {
  installTerminalDom();
  vi.useFakeTimers();
});

afterEach(async () => {
  resetTerminals();
  await tick();
  vi.useRealTimers();
});

function session(seq: number, replay: number, missed = 0, generation = GENERATION, screen?: "normal" | "alternate") {
  return {
    type: "session", id: SESSION, seq, generation, missed_bytes: missed,
    replay_bytes: replay, ack_window: 4096, bytes_since_focus: 0,
    ...(screen ? { replay_screen: screen } : {}),
  };
}
const ready = (socket: TerminalSocket) => receive(socket, { type: "ready", cols: 80, rows: 24 });

function dial(socket: TerminalSocket) {
  const query = new URL(socket.url, "http://localhost").searchParams;
  return { since: query.get("since"), generation: query.get("generation") };
}

async function openView() {
  const [tab] = seatTerminals([terminalTab({ terminalSessionId: SESSION })]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  socket.onopen?.();
  await receive(socket, session(0, 0));
  await ready(socket);
  return { tab: tab!, term, socket };
}

async function redial(socket: TerminalSocket, cursor: number, generation = GENERATION) {
  const count = TerminalSocket.all.length;
  socket.close();
  await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MIN_MS);
  expect(TerminalSocket.all).toHaveLength(count + 1);
  const next = TerminalSocket.all.at(-1)!;
  expect(dial(next)).toEqual({ since: String(cursor), generation: String(generation) });
  next.onopen?.();
  return next;
}

function rows(term: View["term"]) {
  return Array.from({ length: term.buffer.normal.length }, (_, index) =>
    term.buffer.normal.getLine(index)?.translateToString(true) ?? "").filter(Boolean);
}

function inputs(socket: TerminalSocket) {
  return sentFrames(socket).filter(frame => frame.type === "input").map(frame => frame.data);
}

function shiftEnter(term: View["term"], socket: TerminalSocket) {
  const before = inputs(socket).length;
  pressInGhostty(term, { key: "Enter", code: "Enter", shiftKey: true });
  return inputs(socket).slice(before);
}

test("a reloaded legacy snapshot does not give a restarted session the dead program's keyboard modes", async () => {
  const old = await openView();
  await output(old.socket, "\x1b[>4;2m\x1b[>8uOLD\r\n");
  const saved = serializeKeyboardProtocolState(old.tab.keyboardProtocol);
  expect(saved).toEqual({ x: 2, km: 8 });
  resetTerminals();
  await tick();
  const [tab] = seatTerminals([terminalTab({
    terminalSessionId: SESSION,
    keyboardProtocol: restoreKeyboardProtocolState(saved!),
  })]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  expect(dial(socket)).toEqual({ since: "0", generation: null });
  socket.onopen?.();
  await receive(socket, session(5, 5, 0, GENERATION + 1));
  await output(socket, "NEW\r\n");
  await ready(socket);
  expect(rows(term)).toEqual(["NEW"]);
  expect.soft(tab!.keyboardProtocol!.xtermModifyOtherKeys).toBe(0);
  expect.soft(tab!.keyboardProtocol!.kitty.mainFlags).toBe(0);
  expect.soft(shiftEnter(term, socket)).toEqual(["\n"]);
});

test.each([false, true])("a fresh remount preserves keyboard modes only in the same generation (restarted=%s)", async (restarted) => {
  const view = await openView();
  await output(view.socket, "\x1b[>4;2m\x1b[>8u");
  resetTerminals();
  await tick();
  const [tab] = seatTerminals([view.tab]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  expect(dial(socket)).toEqual({ since: "0", generation: null });
  socket.onopen?.();
  // The negotiation is outside the retained ring, so replay cannot restore it.
  await receive(socket, session(100, 5, 95, GENERATION + Number(restarted)));
  await output(socket, "ROW\r\n");
  await ready(socket);
  expect.soft(tab!.keyboardProtocol!.xtermModifyOtherKeys).toBe(restarted ? 0 : 2);
  expect.soft(tab!.keyboardProtocol!.kitty.mainFlags).toBe(restarted ? 0 : 8);
  expect.soft(shiftEnter(term, socket)).toEqual([restarted ? "\n" : "\x1b[27;2;13~"]);
});

test.each([undefined, -1, 1.5, Number.MAX_SAFE_INTEGER + 1, NaN])(
  "a fresh answer rejects invalid keyboard provenance %s before a cut replay",
  async (generation) => {
    const [tab] = seatTerminals([terminalTab({
      terminalSessionId: SESSION,
      keyboardProtocol: restoreKeyboardProtocolState({ x: 2, km: 8, ka: 8 }),
      keyboardProtocolGeneration: generation,
    })]);
    const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
    const socket = TerminalSocket.all.at(-1)!;
    socket.onopen?.();
    await receive(socket, session(6, 6));
    await output(socket, "NE");
    socket.close();
    await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MIN_MS);
    const next = TerminalSocket.all.at(-1)!;
    expect(dial(next)).toEqual({ since: "0", generation: null });
    next.onopen?.();
    await receive(next, session(6, 6));
    await output(next, "NEW!\r\n");
    await ready(next);
    expect(tab!.keyboardProtocol!.kitty.mainFlags).toBe(0);
    expect(tab!.keyboardProtocol!.kitty.alternateFlags).toBe(0);
    expect(tab!.keyboardProtocol!.xtermModifyOtherKeys).toBe(0);
    expect(shiftEnter(term, next)).toEqual(["\n"]);
  },
);

test("a fresh answer for another id rejects an otherwise matching generation", async () => {
  const view = await openView();
  await output(view.socket, "\x1b[>4;2m\x1b[>8u");
  resetTerminals();
  await tick();
  const [tab] = seatTerminals([view.tab]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  socket.onopen?.();
  await receive(socket, { ...session(0, 0), id: "another-session" });
  await ready(socket);
  expect(tab!.keyboardProtocol!.kitty.mainFlags).toBe(0);
  expect(tab!.keyboardProtocol!.xtermModifyOtherKeys).toBe(0);
  expect(tab!.keyboardProtocolGeneration).toBe(GENERATION);
  expect(shiftEnter(term, socket)).toEqual(["\n"]);
});

test("a fresh answer retains keyboard modes negotiated by the new program", async () => {
  const [tab] = seatTerminals([terminalTab({ terminalSessionId: SESSION })]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  socket.onopen?.();
  const replay = "\x1b[>8uNEW\r\n";
  await receive(socket, session(replay.length, replay.length, 0, GENERATION + 1));
  await output(socket, replay);
  await ready(socket);
  expect(tab!.keyboardProtocol!.kitty.mainStack).toEqual([0]);
  expect(shiftEnter(term, socket)).toEqual(["\x1b[13;2u"]);
});

test.each(["clean", "cut"])("a replacement reset reconstructs rows and kitty pushes once after a %s close", async (close) => {
  const view = await openView();
  const ring = "\x1b[>8uRETAINED\r\n";
  let socket = view.socket;
  if (close === "cut") {
    await output(socket, "prompt\r\n");
    socket = await redial(socket, 8);
    await receive(socket, session(8 + ring.length, ring.length));
    await output(socket, ring.slice(0, 9));
    socket = await redial(socket, 17);
  } else {
    await output(socket, ring + "LOST\r\n");
    socket = await redial(socket, ring.length + 6);
  }
  // The server owns this RIS; its ordering is pinned by the route tests.
  await output(socket, "\x1bc");
  const retained = close === "cut" ? "prompt\r\n" + ring : ring;
  await receive(socket, session(retained.length, retained.length, close === "clean" ? 6 : 0, GENERATION + 1,
    close === "clean" ? "normal" : undefined));
  await output(socket, retained);
  if (close === "clean") await output(socket, NORMAL_SUFFIX);
  await ready(socket);
  expect(rows(view.term).filter(row => row === "RETAINED")).toHaveLength(1);
  expect(rows(view.term)).not.toContain("LOST");
  expect(view.tab.keyboardProtocol!.kitty.mainStack).toEqual([0]);
  await output(socket, "\x1b[<u");
  expect(view.tab.keyboardProtocol!.kitty.mainFlags).toBe(0);
  expect(view.tab.keyboardProtocol!.kitty.mainStack).toEqual([]);
  expect(shiftEnter(view.term, socket)).toEqual(["\n"]);
});

test("a replacement reset does not revive a keyboard disable seen beyond the restored ring", async () => {
  const view = await openView();
  const enabled = "\x1b[>4;2m";
  const ring = "rows\r\n";
  await output(view.socket, enabled + ring);
  const restored = enabled.length + ring.length;
  const second = await redial(view.socket, restored);
  const disabled = "\x1b[>4;0m";
  await receive(second, session(restored + disabled.length + 10, disabled.length + 10));
  await output(second, disabled);
  const third = await redial(second, restored + disabled.length);
  await output(third, "\x1bc");
  // The enable predates the retained ring, and the disable is beyond its end.
  await receive(third, session(restored, ring.length, disabled.length, GENERATION + 1, "normal"));
  await output(third, ring);
  await output(third, NORMAL_SUFFIX);
  await ready(third);
  expect(view.tab.keyboardProtocol!.xtermModifyOtherKeys).toBe(0);
  expect(shiftEnter(view.term, third)).toEqual(["\n"]);
});

async function alternateView(flags: number) {
  const view = await openView();
  const prefix = `\x1b[>1u\x1b[?1049h\x1b[>4u\x1b[>${flags}uOLD-ALT`;
  await output(view.socket, prefix);
  expect(ghosttyAlternateScreen(view.term)).toBe(true);
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0, 4]);
  return { ...view, cursor: prefix.length };
}

test.each([1, 8])("a lossy recovery clears alternate flags %s and its stack before the next program", async (flags) => {
  const view = await alternateView(flags);
  const socket = await redial(view.socket, view.cursor);
  const replay = "RECOVERED\r\n";
  await receive(socket, session(view.cursor + 20 + replay.length, replay.length, 20, GENERATION, "normal"));
  await output(socket, replay);
  if (flags === 1) {
    const split = NORMAL_SUFFIX.indexOf("l");
    await output(socket, NORMAL_SUFFIX.slice(0, split));
    expect(view.tab.keyboardProtocol!.kitty.alternateStack, "a partial suffix has not reconciled the state").toEqual([0, 4]);
    await output(socket, NORMAL_SUFFIX.slice(split));
  } else {
    await output(socket, NORMAL_SUFFIX);
  }
  expect.soft(view.tab.keyboardProtocol!.kitty.alternateFlags, "reconciliation completes before ready").toBe(0);
  await ready(socket);
  expect(ghosttyAlternateScreen(view.term)).toBe(false);
  expect(rows(view.term).filter(row => row === "RECOVERED")).toHaveLength(1);
  expect(view.tab.keyboardProtocol!.kitty.mainFlags).toBe(1);
  expect(view.tab.keyboardProtocol!.kitty.mainStack).toEqual([0]);
  await output(socket, "\x1b[?1049hNEXT\x1b[?u");
  expect.soft(inputs(socket).at(-1)).toBe("\x1b[?0u");
  expect.soft(view.tab.keyboardProtocol!.kitty.alternateFlags).toBe(0);
  expect.soft(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([]);
  expect.soft(shiftEnter(view.term, socket)).toEqual(["\n"]);
  await output(socket, "\x1b[<u\x1b[?u");
  expect.soft(inputs(socket).at(-1), "a later pop cannot resurrect the older flags").toBe("\x1b[?0u");
});

test("a cut after the recovery suffix cannot restore abandoned alternate keyboard state", async () => {
  const view = await alternateView(8);
  const socket = await redial(view.socket, view.cursor);
  const replay = "RECOVERED\r\n";
  const end = view.cursor + 20 + replay.length;
  await receive(socket, session(end, replay.length, 20, GENERATION, "normal"));
  await output(socket, replay);
  await output(socket, NORMAL_SUFFIX);
  // No ready: the next dial must retain the parsed reconciliation.
  const next = await redial(socket, end);
  await receive(next, session(end, 0));
  await ready(next);
  await output(next, "\x1b[?1049h\x1b[?u");
  expect.soft(inputs(next).at(-1)).toBe("\x1b[?0u");
  expect.soft(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([]);
  expect.soft(shiftEnter(view.term, next)).toEqual(["\n"]);
});

test("a lossless exit preserves independent per-screen kitty stacks", async () => {
  const view = await alternateView(8);
  const socket = await redial(view.socket, view.cursor);
  const replay = "\x1b[?1049lNORMAL\r\n";
  await receive(socket, session(view.cursor + replay.length, replay.length));
  await output(socket, replay);
  await ready(socket);
  await output(socket, "\x1b[?1049h\x1b[?u");
  expect(inputs(socket).at(-1)).toBe("\x1b[?8u");
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0, 4]);
  expect(shiftEnter(view.term, socket)).toEqual(["\x1b[13;2u"]);
});

test("a lossy replay starting normal preserves the alternate protocol when its suffix keeps that screen", async () => {
  const view = await alternateView(8);
  const socket = await redial(view.socket, view.cursor);
  const replay = "NORMAL\r\n\x1b[?1047hSTILL-ALT";
  await receive(socket, session(view.cursor + 20 + replay.length, replay.length, 20, GENERATION, "normal"));
  await output(socket, replay);
  await output(socket, ALTERNATE_SUFFIX);
  await ready(socket);
  expect(ghosttyAlternateScreen(view.term)).toBe(true);
  expect(view.tab.keyboardProtocol!.kitty.alternateFlags).toBe(8);
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0, 4]);
  expect(shiftEnter(view.term, socket)).toEqual(["\x1b[13;2u"]);
});

test.each([1, 2, 21, NORMAL_SUFFIX.length - 1])("a cut at suffix byte %s re-asks the loss before clearing alternate state", async (split) => {
  const view = await alternateView(8);
  const socket = await redial(view.socket, view.cursor);
  const replay = "RECOVERED\r\n";
  const end = view.cursor + 20 + replay.length;
  await receive(socket, session(end, replay.length, 20, GENERATION, "normal"));
  await output(socket, replay + NORMAL_SUFFIX.slice(0, split));
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0, 4]);
  const next = await redial(socket, view.cursor);
  await receive(next, session(end, replay.length, 20, GENERATION, "normal"));
  // Repeated raw bytes are skipped; the suffix cancels its partial predecessor.
  for (const byte of replay + NORMAL_SUFFIX) await output(next, byte);
  expect(view.tab.keyboardProtocol!.kitty.alternateFlags).toBe(0);
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([]);
  expect(rows(view.term).filter(row => row === "RECOVERED")).toHaveLength(1);
  await ready(next);
  await output(next, "\x1b[?1049h\x1b[?u");
  expect(inputs(next).at(-1)).toBe("\x1b[?0u");
});

test("a completed suffix clears the reset-replay snapshot before a replacement cut", async () => {
  const view = await alternateView(8);
  const socket = await redial(view.socket, view.cursor);
  const replay = "RECOVERED\r\n";
  // An older server's lossy predecessor answer carries no RIS. Generation
  // mismatch alone must not synthesize one, but its suffix still reconciles.
  await receive(socket, session(replay.length, replay.length, 20, GENERATION + 1, "normal"));
  await output(socket, replay + NORMAL_SUFFIX);
  expect(view.tab.keyboardProtocol!.kitty.alternateFlags).toBe(0);
  socket.close();
  await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MIN_MS);
  const next = TerminalSocket.all.at(-1)!;
  expect(dial(next)).toEqual({ since: "0", generation: null });
  next.onopen?.();
  await receive(next, session(replay.length, replay.length, 0, GENERATION + 1));
  await output(next, replay);
  await ready(next);
  await output(next, "\x1b[?1049h\x1b[?u");
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([]);
  expect(inputs(next).at(-1)).toBe("\x1b[?0u");
  expect(shiftEnter(view.term, next)).toEqual(["\n"]);
});

test("suffix cleanup keeps modifyOtherKeys and runs before following output in the same frame", async () => {
  const view = await alternateView(8);
  const mode = "\x1b[>4;2m";
  await output(view.socket, mode);
  const cursor = view.cursor + mode.length;
  const socket = await redial(view.socket, cursor);
  await receive(socket, session(cursor + 20, 0, 20, GENERATION, "normal"));
  await output(socket, NORMAL_SUFFIX + "\x1b[?1049h\x1b[>1u");
  await ready(socket);
  expect(view.tab.keyboardProtocol!.kitty.alternateFlags).toBe(1);
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0]);
  expect(view.tab.keyboardProtocol!.xtermModifyOtherKeys).toBe(2);
  expect(view.tab.keyboardProtocol!.kitty.mainFlags).toBe(1);
});

test("an older answer without replay_bytes retains legacy alternate keyboard behavior", async () => {
  const view = await alternateView(8);
  const socket = await redial(view.socket, view.cursor);
  const { replay_bytes: _replayBytes, ...legacy } = session(view.cursor + 20, 0, 20, GENERATION, "normal");
  await receive(socket, legacy);
  await output(socket, NORMAL_SUFFIX);
  await ready(socket);
  await output(socket, "\x1b[?1049h\x1b[?u");
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0, 4]);
  expect(inputs(socket).at(-1)).toBe("\x1b[?8u");
});

test("a remount after a live restart keeps the new program's modes", async () => {
  const view = await openView();
  await output(view.socket, "\x1b[>4;2mOLD\r\n");
  await output(view.socket, "\x1bc");
  await receive(view.socket, session(0, 0, 0, GENERATION + 1));
  await ready(view.socket);
  await output(view.socket, "\x1b[>8uNEW\r\n");
  expect.soft(view.tab.keyboardProtocolGeneration).toBe(GENERATION + 1);
  resetTerminals();
  await tick();
  const [tab] = seatTerminals([view.tab]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  expect(dial(socket)).toEqual({ since: "0", generation: null });
  socket.onopen?.();
  await receive(socket, session(100, 5, 95, GENERATION + 1));
  await output(socket, "ROW\r\n");
  await ready(socket);
  expect(tab!.keyboardProtocol!.xtermModifyOtherKeys).toBe(0);
  expect(tab!.keyboardProtocol!.kitty.mainFlags).toBe(8);
  expect(shiftEnter(term, socket)).toEqual(["\x1b[13;2u"]);
});

test("a fresh re-ask after a cut does not restore a life that ended meanwhile", async () => {
  const [tab] = seatTerminals([terminalTab({
    terminalSessionId: SESSION,
    keyboardProtocol: restoreKeyboardProtocolState({ x: 2, km: 8 }),
    keyboardProtocolGeneration: GENERATION,
  })]);
  const { term } = await mountGhosttyTerminal(TerminalTab, tab!);
  const socket = TerminalSocket.all.at(-1)!;
  socket.onopen?.();
  await receive(socket, session(6, 6));
  await output(socket, "OL");
  expect(tab!.keyboardProtocol!.xtermModifyOtherKeys, "fixture: the matching generation kept the modes").toBe(2);
  socket.close();
  await vi.advanceTimersByTimeAsync(WS_RECONNECT_BACKOFF_MIN_MS);
  const next = TerminalSocket.all.at(-1)!;
  expect(dial(next)).toEqual({ since: "0", generation: null });
  next.onopen?.();
  await receive(next, session(6, 6, 0, GENERATION + 1));
  await output(next, "NEW!\r\n");
  await ready(next);
  expect.soft(tab!.keyboardProtocol!.xtermModifyOtherKeys).toBe(0);
  expect.soft(tab!.keyboardProtocol!.kitty.mainFlags).toBe(0);
  expect.soft(shiftEnter(term, next)).toEqual(["\n"]);
});

test("a lossy recovery of a view already on normal keeps the alternate stack", async () => {
  const view = await openView();
  const prefix = "\x1b[?1049h\x1b[>8uALT\x1b[?1049lNORMAL\r\n";
  await output(view.socket, prefix);
  expect(view.tab.keyboardProtocol!.kitty).toMatchObject({ screen: "main", alternateFlags: 8, alternateStack: [0] });
  const socket = await redial(view.socket, prefix.length);
  const replay = "RECOVERED\r\n";
  await receive(socket, session(prefix.length + 20 + replay.length, replay.length, 20, GENERATION, "normal"));
  await output(socket, replay + NORMAL_SUFFIX);
  await ready(socket);
  expect(view.tab.keyboardProtocol!.kitty.alternateFlags).toBe(8);
  expect(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([0]);
});

test("a lossy recovery on the live socket clears the abandoned alternate state", async () => {
  const view = await alternateView(8);
  const replay = "RECOVERED\r\n";
  await receive(view.socket, session(view.cursor + 20 + replay.length, replay.length, 20, GENERATION, "normal"));
  await output(view.socket, replay);
  await output(view.socket, NORMAL_SUFFIX);
  expect.soft(view.tab.keyboardProtocol!.kitty.alternateFlags, "before ready").toBe(0);
  await ready(view.socket);
  expect(ghosttyAlternateScreen(view.term)).toBe(false);
  await output(view.socket, "\x1b[?1049hNEXT\x1b[?u");
  expect.soft(inputs(view.socket).at(-1)).toBe("\x1b[?0u");
  expect.soft(view.tab.keyboardProtocol!.kitty.alternateStack).toEqual([]);
  expect.soft(view.tab.keyboardProtocol!.kitty.mainFlags).toBe(1);
  expect.soft(shiftEnter(view.term, view.socket)).toEqual(["\n"]);
});
