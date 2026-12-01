import { describe, expect, test } from "vitest";
import {
  routeTerminalData,
  shouldForwardGeneratedTerminalInput,
  terminalMessageBytes,
  terminalMouseReport,
} from "./connection";

describe("terminal connection invariants", () => {
  test("classifies complete mouse reports without mistaking typed escape data for one", () => {
    expect(terminalMouseReport("\x1b[M !!")).toBe("x10");
    expect(terminalMouseReport("\x1b[<0;10;5M")).toBe("sgr");
    expect(terminalMouseReport("\x1b[<0;10;5m")).toBe("sgr");
    expect(terminalMouseReport("\x1b[Mx")).toBeNull();
    expect(terminalMouseReport("\x1b[<0;10;5Mtyped")).toBeNull();
  });
  test("decodes websocket binary payloads without string coercion", async () => {
    const bytes = await terminalMessageBytes(new Uint8Array([0, 159, 146, 169]).buffer);
    expect(Array.from(bytes ?? [])).toEqual([0, 159, 146, 169]);

    const blob = new Blob([new Uint8Array([0xff, 0x00])]);
    expect(Array.from((await terminalMessageBytes(blob)) ?? [])).toEqual([0xff, 0x00]);
    expect(await terminalMessageBytes(JSON.stringify({ type: "ready" }))).toBeNull();
  });

  test("routes terminal-generated replies to the owning PTY only", () => {
    const direct: string[] = [];
    const user: string[] = [];

    routeTerminalData("\x1b[1;1R", "live", (data) => direct.push(data), (data) => user.push(data));
    routeTerminalData("a", null, (data) => direct.push(data), (data) => user.push(data));

    expect(direct).toEqual(["\x1b[1;1R"]);
    expect(user).toEqual(["a"]);
  });

  test("routes idle focus reports to the owning PTY", () => {
    const direct: string[] = [];
    const user: string[] = [];

    for (const report of ["\x1b[I", "\x1b[O"]) {
      routeTerminalData(report, null, (data) => direct.push(data), (data) => user.push(data));
    }

    expect(direct).toEqual(["\x1b[I", "\x1b[O"]);
    expect(user).toEqual([]);
  });

  test("broadcasts typed input without a pending write", () => {
    const direct: string[] = [];
    const user: string[] = [];

    for (const typed of ["typed", "\x1b[Ityped"]) {
      routeTerminalData(typed, null, (data) => direct.push(data), (data) => user.push(data));
    }

    expect(direct).toEqual([]);
    expect(user).toEqual(["typed", "\x1b[Ityped"]);
  });

  test("routes focus reports to the owning PTY during a live write", () => {
    const direct: string[] = [];
    const user: string[] = [];

    for (const report of ["\x1b[I", "\x1b[O"]) {
      routeTerminalData(report, "live", (data) => direct.push(data), (data) => user.push(data));
    }

    expect(direct).toEqual(["\x1b[I", "\x1b[O"]);
    expect(user).toEqual([]);
  });

  test("drops focus reports generated during a replay write", () => {
    const direct: string[] = [];
    const user: string[] = [];

    for (const report of ["\x1b[I", "\x1b[O"]) {
      routeTerminalData(report, "replay", (data) => direct.push(data), (data) => user.push(data));
    }

    expect(direct).toEqual([]);
    expect(user).toEqual([]);
  });

  test("drops escape-prefixed chunks handed over inside a replay write, replies and unknown shapes alike", () => {
    const direct: string[] = [];
    const user: string[] = [];

    routeTerminalData("\x1b[1;1R", "replay", (data) => direct.push(data), (data) => user.push(data));
    routeTerminalData("\x1b[A", "replay", (data) => direct.push(data), (data) => user.push(data));
    routeTerminalData("typed", "replay", (data) => direct.push(data), (data) => user.push(data));
    expect(shouldForwardGeneratedTerminalInput("replay")).toBe(false);

    expect(direct).toEqual([]);
    expect(user).toEqual(["typed"]);
    expect(shouldForwardGeneratedTerminalInput(null)).toBe(true);
  });
});
