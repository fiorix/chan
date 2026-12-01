import { describe, expect, test } from "vitest";
import { AttachReplay, resumesTerminalView, type ReplaySession } from "./attachReplay";
import { createTerminalKeyboardProtocolState, resetTerminalKeyboardProtocolState } from "./keymap";

function fixture() {
  const machine = new AttachReplay();
  const protocol = createTerminalKeyboardProtocolState();
  const frame: ReplaySession = { id: "session", generation: 4, seq: 100, replay_bytes: 8, missed_bytes: 0 };
  const view = { priorId: "session", keyboardProtocolGeneration: 4, keyboardScreen: "main" as const, hasKeyboardProtocol: true };
  function consume<T extends { type: string }>(effects: Iterable<T>): T[] {
    const result: T[] = [];
    for (const effect of effects) {
      result.push(effect);
      if (effect.type === "resetKeyboard") resetTerminalKeyboardProtocolState(protocol);
      if (effect.type === "snapshotKeyboard") machine.rememberKeyboard(protocol);
    }
    return result;
  }
  let dial = machine.dial(true).dial;
  function redial() { dial = machine.dial(true).dial; }
  return { machine, protocol, frame, view, consume, redial, get dial() { return dial; } };
}

const kinds = (effects: Iterable<{ type: string }>) => Array.from(effects, (effect) => effect.type);

describe("attach replay effect order", () => {
  test("a replacement after a cut clears tracked modes before resetting the fresh shell", () => {
    const f = fixture();
    const { machine, frame, view, consume, redial } = f;
    consume(machine.session(f.dial, frame, view));
    consume(machine.close());
    redial();
    const effects = consume(machine.session(f.dial, { ...frame, id: "replacement", generation: 5 }, view));
    expect(kinds(effects)).toEqual([
      "resetObservers", "trackedModesOff", "resetKeyboard", "snapshotKeyboard",
      "adoptStream", "resetKeyboard", "snapshotKeyboard", "freshShellReset", "acceptSession", "missedBytes",
    ]);
  });

  test.each(["normal", "alternate"] as const)("a reset replay restores keyboard state before the notice and %s screen switch", (screen) => {
    const f = fixture();
    const { machine, protocol, frame, view, consume, redial } = f;
    protocol.kitty.mainFlags = 4;
    protocol.kitty.alternateFlags = 8;
    protocol.kitty.alternateStack = [0, 2];
    consume(machine.session(f.dial, frame, view));
    consume(machine.close());
    redial();
    consume(machine.session(f.dial, { ...frame, missed_bytes: 5, replay_screen: screen }, view));
    const effects = consume(machine.chunk(f.dial, 8));
    expect(kinds(effects)).toEqual([
      "ack", "resetScreen", "restoreKeyboard",
      ...(screen === "normal" ? ["screen", "notice"] : ["notice", "screen"]), "output",
    ]);
    expect(effects.find((effect) => effect.type === "restoreKeyboard")).toEqual({
      type: "restoreKeyboard", protocol,
    });
    expect(effects.find((effect) => effect.type === "notice")).toEqual({ type: "notice", count: 5, parsed: true });
  });

  test.each(["normal", "alternate"] as const)("a continuing loss cancels the partial sequence before its notice and %s screen switch", (screen) => {
    const f = fixture();
    const { machine, frame, view, consume, redial } = f;
    consume(machine.session(f.dial, frame, view));
    consume(machine.ready(f.dial, "main"));
    consume(machine.close());
    redial();
    const effects = consume(machine.session(f.dial, { ...frame, seq: 113, missed_bytes: 5, replay_screen: screen }, view));
    expect(kinds(effects)).toEqual([
      "snapshotKeyboard", "adoptStream", "acceptSession", "missedBytes", "cancelSequence",
      ...(screen === "normal" ? ["screen", "notice"] : ["notice", "screen"]),
    ]);
    expect(effects.find((effect) => effect.type === "notice")).toEqual({ type: "notice", count: 5, parsed: false });
  });

  test("a failed tracked-mode write does not adopt the unanswered session's cursor", () => {
    const f = fixture();
    const { machine, frame, view, consume, redial } = f;
    consume(machine.session(f.dial, frame, view));
    consume(machine.close());
    redial();
    const effects = machine.session(f.dial, { ...frame, generation: 5, seq: 300 }, view);
    expect(effects.next().value).toEqual({ type: "resetObservers" });
    expect(effects.next().value).toEqual({ type: "trackedModesOff" });
    // The consumer stops here when the widget throws. No later effect or
    // state transition has run, including cursor and generation adoption.
    expect(machine.receivedSeq).toBe(0);
    expect(machine.generation).toBeNull();
    expect(f.dial.sawSession).toBe(false);
  });
});

test.each([
  [0, 4, false], [10, 4, true], [10, 3, false], [10, undefined, false], [undefined, 4, false],
] as const)("server resume rule: cursor %s, generation %s", (since, generation, expected) => {
  expect(resumesTerminalView(since, generation, 4)).toBe(expected);
});

test("a suspended message keeps its own dial's session flag when another dial starts", () => {
  const f = fixture();
  f.consume(f.machine.session(f.dial, f.frame, f.view));
  f.consume(f.machine.ready(f.dial, "main"));
  const oldDial = f.dial;
  f.consume(f.machine.close());
  f.redial();
  expect(f.dial.sawSession).toBe(false);
  f.consume(f.machine.chunk(oldDial, 2));
  expect(f.machine.receivedSeq).toBe(102);
  expect(f.dial.sawSession).toBe(false);
});
