// @vitest-environment node
import { readFileSync, writeFileSync } from "node:fs";
import { env } from "node:process";
import { beforeAll, describe, expect, test } from "vitest";
import { ABI, GhosttyVt } from "@chan/ghostty-web-ng/vt";

import { FRESH_SHELL_RESET_MODES } from "./freshShellReset";

// The vendored terminal core's reading of the byte streams in
// `crates/chan-library/tests/fixtures/core-screen-modes.json`: for each case,
// whether a fresh core of 80 by 24 fed the case's chunks in order is on the
// alternate screen, and which of the server's tracked private modes are on;
// for each family, the one reading every one of its streams gives, whole or
// split in two at any byte, between the family's reads before and after it.
// `crates/chan-library/src/terminal_sessions/tests/alt_screen_tests.rs` holds
// the server's screen and mode tracker to the same readings, and
// `crates/chan-server/src/routes/terminal_streamlag_tests.rs` the redial
// tests' models, so the server, its tests and a view's core are compared on
// the same bytes.
//
// The families are generated here (`FAMILIES`), not written by hand: the
// recorder writes each one whole, its reads and its reading, and the guard
// fails when the fixture's families are not the ones generated, so a stream
// dropped from a family, or the reads around its streams changed, is seen.
//
// By default this file is the guard: it fails when a recorded reading is not
// the core's, naming the case, or the family with each stream and split the
// core reads otherwise, when the fixture was recorded from another core, or
// when its families differ from `FAMILIES`. With CHAN_RECORD_CORE_MODES=1 it
// is the recorder: it rewrites each case's `core` and the `recorded` header
// in place, keeping the cases, their order and their input text, writes the
// families from `FAMILIES` with each one's reading, and fails when a family's
// streams do not all read alike. From the checkout root:
//
//   CHAN_RECORD_CORE_MODES=1 npm --prefix web run test -w @chan/workspace-app -- src/terminal/coreScreenModes.test.ts
//
// A new case is added with `"core": null` and recorded; a new family is added
// to `FAMILIES` and recorded.

// Relative to the package directory vitest runs from.
const FIXTURE = "../../../crates/chan-library/tests/fixtures/core-screen-modes.json";
const WASM = "../ghostty-web-ng/vendor/ghostty-vt/ghostty-vt.wasm";
const RECORD = env.CHAN_RECORD_CORE_MODES === "1";
const RECORD_COMMAND =
  "CHAN_RECORD_CORE_MODES=1 npm --prefix web run test -w @chan/workspace-app -- src/terminal/coreScreenModes.test.ts";

type Reading = { alternate: boolean; modes: number[] };
type Case = { name: string; chunks: string[]; core: Reading | null };
type FamilyReads = { name: string; before: string[]; streams: string[]; after: string[] };
type Family = FamilyReads & { core: Reading | null };
type Fixture = {
  recorded: { wasm: string; version: string; sha256: string; command: string; date: string };
  format: string;
  tracked: number[];
  cases: Case[];
  families: Family[];
};

// The server's tracked set; `TerminalTab.freshShellModes.test.ts` ties this
// list to it.
const TRACKED = [...FRESH_SHELL_RESET_MODES].sort((a, b) => a - b);

/// The fixture's families: streams the core reads alike, each between the
/// same reads before and after it. They hold the trackers' and the models'
/// grammar to the core's: the controls passed over inside a sequence and the
/// parameters a CSI keeps.
const FAMILIES: FamilyReads[] = (() => {
  // The alternate screen with mouse tracking on and a frame drawn.
  const frame = "\x1b[?1049h\x1b[?1000hframe";
  const off = "\x1b[?1049;1000l";
  // `byte` inside `off` after its ESC, its `[`, its `?`, the first two
  // digits, the first parameter, the `;`, and the second parameter.
  const positions = [1, 2, 3, 5, 7, 8, 12];
  const inside = (at: number, byte: string) => off.slice(0, at) + byte + off.slice(at);
  // The C0 controls the core passes over inside a sequence, and DEL: all but
  // CAN and SUB, which end it, and ESC, which begins another.
  const passed = [...Array.from({ length: 0x20 }, (_, code) => code).filter((code) => ![0x18, 0x1a, 0x1b].includes(code)), 0x7f]
    .map((code) => String.fromCharCode(code));
  const cancels = ["\x18", "\x1a"];
  const params = (count: number) => "1007;".repeat(count);
  const past24 = [
    `\x1b[?${"0;".repeat(30)}1;1049h`,
    `\x1b[?1049;${params(23)}1000h`,
    `\x1b[?1000;${params(23)}1049h`,
    `\x1b[?1049;${params(31)}1000h`,
    `\x1b[?1049;;${params(22)}1000h`,
    `\x1b[?;1049;${params(22)}1000h`,
    `\x1b[?1049;${params(22)}1000;h`,
  ];
  const family = (name: string, before: string[], streams: string[], after: string[] = []): FamilyReads => ({ name, before, streams, after });
  return [
    family("?1049;1000l with a C0 control or DEL inside it, at each position", [frame],
      positions.flatMap((at) => passed.map((byte) => inside(at, byte)))),
    family("?1049;1000l with CAN or SUB inside it, at each position", [frame],
      positions.flatMap((at) => cancels.map((byte) => inside(at, byte)))),
    family("?1049;1000l with an ESC inside it, at each position after its ESC", [frame],
      positions.slice(1).map((at) => inside(at, "\x1b"))),
    family("?1049;1000l after a doubled ESC", [frame], [`\x1b${off}`]),
    family("ESC c with a C0 control or DEL between ESC and c", [frame], [...passed, "\x1b"].map((byte) => `\x1b${byte}c`)),
    family("ESC c with CAN or SUB between ESC and c", [frame], cancels.map((byte) => `\x1b${byte}c`)),
    family("a grouped switch and mode change past 24 parameters", [], past24),
    family("a grouped switch and mode change past 24 parameters, then a switch", [], past24, ["\x1b[?1049hframe"]),
    family("a grouped switch and mode change of 24 parameters", [], [
      `\x1b[?1049;${params(22)}1000h`,
      `\x1b[?1000;${params(22)}1049h`,
      `\x1b[?1049;;${params(21)}1000h`,
      `\x1b[?1049;${params(21)}1000;h`,
    ]),
    family("a switch padded with 300 zeros, CRs or DELs", [], [
      `\x1b[?${"0".repeat(300)}1049h`,
      `\x1b[?10${"\r".repeat(300)}49h`,
      `\x1b[?10${"\x7f".repeat(300)}49h`,
    ]),
  ];
})();

const wasm = readFileSync(WASM);
const fixture = JSON.parse(readFileSync(FIXTURE, "utf8")) as Fixture;

let vendored: WebAssembly.Module;
let core: { version: string; sha256: string };

beforeAll(async () => {
  vendored = await WebAssembly.compile(wasm);
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", wasm));
  core = {
    version: buildVersion(await WebAssembly.instantiate(vendored, {})),
    sha256: Array.from(digest, (b) => b.toString(16).padStart(2, "0")).join(""),
  };
});

/// The core's own version string, asked through `ghostty_build_info` with
/// the selector and the string layout its `ghostty_type_json()` gives.
function buildVersion(instance: WebAssembly.Instance): string {
  const exports = instance.exports as Record<string, unknown>;
  const call = (name: string, ...args: number[]) => (exports[name] as (...a: number[]) => number)(...args);
  const memory = exports.memory as WebAssembly.Memory;
  const start = call("ghostty_type_json");
  const bytes = new Uint8Array(memory.buffer);
  const types = (
    JSON.parse(new TextDecoder().decode(bytes.subarray(start, bytes.indexOf(0, start)))) as {
      types: Record<string, { values?: Record<string, number>; fields?: Record<string, { offset: number }> }>;
    }
  ).types;
  const selector = types.GhosttyBuildInfo?.values?.VERSION_STRING;
  const field = types.GhosttyString?.fields;
  if (selector === undefined || field?.ptr === undefined || field.len === undefined) {
    throw new Error("the core names no version string");
  }
  const out = call("ghostty_wasm_alloc", 16);
  if (call("ghostty_build_info", selector, out) !== ABI.GhosttyResult.SUCCESS) throw new Error("the core gave no version string");
  const view = new DataView(memory.buffer);
  const ptr = view.getUint32(out + field.ptr.offset, true);
  const len = view.getUint32(out + field.len.offset, true);
  return new TextDecoder().decode(new Uint8Array(memory.buffer, ptr, len));
}

/// A chunk's bytes: each character is one byte.
function chunkBytes(name: string, chunk: string): Uint8Array {
  const codes = Array.from(chunk, (c) => c.codePointAt(0)!);
  const wide = codes.find((code) => code > 0xff);
  if (wide !== undefined) throw new Error(`${name}: U+${wide.toString(16)} is not a byte`);
  return Uint8Array.from(codes);
}

/// What a fresh core reads after `chunks`, written one call per chunk as a
/// view receives the session's reads.
function readChunks(vt: GhosttyVt, name: string, chunks: string[]): Reading {
  const term = vt.createTerminal(80, 24);
  try {
    for (const chunk of chunks) term.write(chunkBytes(name, chunk));
    return { alternate: term.isAlternateScreen(), modes: TRACKED.filter((mode) => term.getMode(mode)) };
  } finally {
    term.free();
  }
}

/// What a fresh core reads after `c`'s chunks.
async function read(c: Case): Promise<Reading> {
  return readChunks(new GhosttyVt(await WebAssembly.instantiate(vendored, {})), c.name, c.chunks);
}

/// `stream` in one read, then in two split at each character after its
/// first; each character is one byte.
function everySplit(stream: string): string[][] {
  return [[stream], ...Array.from({ length: stream.length - 1 }, (_, at) => [stream.slice(0, at + 1), stream.slice(at + 1)])];
}

/// Each stream of `f` and split of it the core reads otherwise than
/// `reading`, named, with the count of reads; a fresh terminal per read.
async function familyDifferences(f: FamilyReads, reading: Reading): Promise<{ reads: number; differ: string[] }> {
  const vt = new GhosttyVt(await WebAssembly.instantiate(vendored, {}));
  const differ: string[] = [];
  let reads = 0;
  f.streams.forEach((stream, index) => {
    for (const split of everySplit(stream)) {
      reads += 1;
      const core = readChunks(vt, f.name, [...f.before, ...split, ...f.after]);
      if (JSON.stringify(core) !== JSON.stringify(reading)) {
        differ.push(`stream ${index} split after ${split[0]!.length} of ${stream.length}: ${JSON.stringify(core)}`);
      }
    }
  });
  return { reads, differ };
}

/// JSON with every character outside printable ASCII written as a `\u`
/// escape, the short escapes (`\r`, `\n`) included, so the file shows each
/// control byte by its number.
function json(value: unknown): string {
  return JSON.stringify(value).replace(/\\.|[^ -~]/g, (m) => {
    const code = m.length === 1 ? m.charCodeAt(0) : SHORT_ESCAPES[m[1]!];
    return code === undefined ? m : `\\u${code.toString(16).padStart(4, "0")}`;
  });
}

const SHORT_ESCAPES: Record<string, number> = { b: 0x08, f: 0x0c, n: 0x0a, r: 0x0d, t: 0x09 };

/// The fixture as the recorder writes it: the header's fields one per line
/// and one case per line, so a reading that changes changes its case's line.
function serialize(f: Fixture): string {
  const header = Object.entries(f.recorded).map(([key, value]) => `    ${json(key)}: ${json(value)}`);
  const reading = (core: Reading | null) =>
    core === null ? "null" : `{"alternate": ${core.alternate}, "modes": [${core.modes.join(", ")}]}`;
  const strings = (values: string[]) => `[${values.map(json).join(", ")}]`;
  const cases = f.cases.map((c) => `    {"name": ${json(c.name)}, "chunks": ${strings(c.chunks)}, "core": ${reading(c.core)}}`);
  const families = f.families.map((family) =>
    `    {"name": ${json(family.name)}, "before": ${strings(family.before)}, "streams": ${strings(family.streams)}, ` +
    `"after": ${strings(family.after)}, "core": ${reading(family.core)}}`);
  return [
    "{",
    `  "recorded": {\n${header.join(",\n")}\n  },`,
    `  "format": ${json(f.format)},`,
    `  "tracked": [${f.tracked.join(", ")}],`,
    `  "cases": [\n${cases.join(",\n")}\n  ],`,
    `  "families": [\n${families.join(",\n")}\n  ]`,
    "}",
    "",
  ].join("\n");
}

describe.skipIf(RECORD)("the recorded readings are the vendored core's", () => {
  test("the fixture was recorded from the vendored core over the tracked modes", () => {
    expect(fixture.recorded.sha256, "the recorded core's SHA-256").toBe(core.sha256);
    expect(fixture.recorded.version, "the recorded core's version").toBe(core.version);
    expect(fixture.tracked, "the modes read").toEqual(TRACKED);
    expect(new Set(fixture.cases.map((c) => c.name)).size, "case names are unique").toBe(fixture.cases.length);
    expect(new Set(fixture.families.map((f) => f.name)).size, "family names are unique").toBe(fixture.families.length);
  });

  test("the fixture holds the generated families, in order", () => {
    expect(fixture.families.map((f) => f.name)).toEqual(FAMILIES.map((f) => f.name));
  });

  // A stream dropped from a family, or the reads around its streams changed,
  // fails here, where the readings below would still agree with the core.
  test.for(FAMILIES)("generated family: $name", (generated) => {
    const recorded = fixture.families.find((f) => f.name === generated.name);
    expect(recorded, `${generated.name}: in the fixture`).toBeDefined();
    const { name, before, streams, after } = recorded!;
    expect({ name, before, streams, after }, `${generated.name}: the fixture's reads are the generated ones`).toEqual(generated);
  });

  // The title is cut short in the report; the messages carry the whole name.
  test.for(fixture.cases)("$name", async (c) => {
    expect(c.core, `${c.name}: recorded`).not.toBeNull();
    expect(await read(c), c.name).toEqual(c.core);
  });

  test.for(fixture.families)("family: $name", async (f) => {
    expect(f.core, `${f.name}: recorded`).not.toBeNull();
    const { reads, differ } = await familyDifferences(f, f.core!);
    // Counted from the streams, not from `everySplit`, so a pass that skips
    // a split, or all of them, fails here while the readings still agree.
    const expected = f.streams.reduce((sum, stream) => sum + 1 + (stream.length - 1), 0);
    expect(reads, `${f.name}: reads, per stream 1 whole + (length - 1) splits`).toBe(expected);
    expect(differ, `${f.name}: the streams and splits the core reads otherwise than ${JSON.stringify(f.core)}`).toEqual([]);
  });
});

describe.runIf(RECORD)("recording the core's readings", () => {
  test("records every case and the core it read them with", async () => {
    expect(fixture.cases.length, "cases to record").toBeGreaterThan(0);
    for (const c of fixture.cases) c.core = await read(c);
    const families: Family[] = [];
    for (const f of FAMILIES) {
      const vt = new GhosttyVt(await WebAssembly.instantiate(vendored, {}));
      const reading = readChunks(vt, f.name, [...f.before, f.streams[0]!, ...f.after]);
      const { differ } = await familyDifferences(f, reading);
      expect(differ, `${f.name}: a family's streams all read as its first does, ${JSON.stringify(reading)}`).toEqual([]);
      families.push({ ...f, core: reading });
    }
    fixture.families = families;
    fixture.recorded = {
      wasm: "web/packages/ghostty-web-ng/vendor/ghostty-vt/ghostty-vt.wasm",
      version: core.version,
      sha256: core.sha256,
      command: RECORD_COMMAND,
      date: new Date().toISOString().replace(/\.\d+Z$/, "Z"),
    };
    fixture.tracked = TRACKED;
    writeFileSync(FIXTURE, serialize(fixture));
  });
});
