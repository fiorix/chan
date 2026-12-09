import { describe, expect, test } from "vitest";
import { linesHeld } from "./linesHeld";

/// The lines `linesHeld` finds, by its definition.
function byDefinition(sought: readonly string[], within: readonly string[]): string[] {
  return [...new Set(sought.filter((line) => within.some((w) => w.includes(line))))].sort();
}

const held = (sought: readonly string[], within: readonly string[]): string[] => [...linesHeld(sought, within)].sort();

describe("linesHeld", () => {
  test("finds a line held whole or inside a longer line, and not one that is in neither", () => {
    expect(held(["keep", "say", "hello", "there", "gone"], ["keep", "say hello there"])).toEqual(["hello", "keep", "say", "there"]);
  });

  test("does not find a line only spread over two lines", () => {
    expect(held(["ab", "a"], ["xa", "bx"])).toEqual(["a"]);
  });

  // Lines looked for that end inside one another are found where the text
  // read so far ends with them, not only where it began with one: "bc" and
  // "bcd" after "abc" turned away from "abcd", and "cd" at the end of "bcd".
  test("finds lines that overlap and nest in one another", () => {
    const sought = ["abcd", "bcd", "cd", "bc", "abc", "d"];
    const within = ["abcbcd"];
    expect(held(sought, within)).toEqual(byDefinition(sought, within));
    expect(held(sought, within)).toEqual(["abc", "bc", "bcd", "cd", "d"]);
  });

  test("finds the empty line wherever there is a line, and a line asked twice once", () => {
    expect({
      none: held(["", "a", "a"], []),
      other: held(["", "a", "a"], ["b"]),
      same: held(["", "a", "a"], ["a"]),
    }).toEqual({ none: [], other: [""], same: ["", "a"] });
  });

  test("reads UTF-16 code units, as includes does", () => {
    expect({
      half: held(["\ud83d"], ["😀"]),
      split: held(["😀"], ["\ud83d x \ude00"]),
    }).toEqual({ half: ["\ud83d"], split: [] });
  });

  // Few units, so lines hold, overlap, repeat and nest in one another often;
  // a surrogate half and a whole astral character check code units.
  test("finds what its definition finds, over generated lines", () => {
    let seed = 7;
    const next = (n: number): number => {
      seed = (seed + 0x6d2b79f5) | 0;
      let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
      t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
      return ((t ^ (t >>> 14)) >>> 0) % n;
    };
    const units = ["a", "b", "ab", "\ud83d", "😀", " ", "x"];
    const word = (max: number) => Array.from({ length: next(max + 1) }, () => units[next(units.length)]).join("");
    const cut = (s: string) => {
      const at = next(s.length + 1);
      return s.slice(at, at + next(s.length - at + 1));
    };
    let differs = 0;
    let found = 0;
    for (let round = 0; round < 5_000; round++) {
      const within = Array.from({ length: next(13) }, () => word(12));
      const sought: string[] = [];
      for (let k = next(16); k > 0; k--) {
        const pick = next(4);
        if (pick === 0 && within.length > 0) sought.push(cut(within[next(within.length)]!));
        else if (pick === 1 && sought.length > 0) sought.push(cut(sought[next(sought.length)]!));
        else sought.push(word(6));
      }
      const want = byDefinition(sought, within);
      if (JSON.stringify(held(sought, within)) !== JSON.stringify(want)) differs += 1;
      found += want.length;
    }
    expect({ differs, foundMany: found > 10_000 }).toEqual({ differs: 0, foundMany: true });
  });
});
