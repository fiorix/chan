import { expect, test } from "vitest";
import { retainedTerminalLayout } from "./nativeTerminalLayout";
import type { SerNode } from "./tabs.svelte";

const saved: SerNode = {
  k: "s", d: "r",
  a: { k: "l", t: [{ k: "t", tsid: "ended", n: "shell" }, { k: "f", p: "notes.md" }] },
  b: { k: "l", t: [], bt: [{ k: "t", tsid: "ended-b" }, { k: "b" }], sb: 1 },
};

test("a retained exit boot keeps files and both pane sides without creating terminal tabs", () => {
  expect(retainedTerminalLayout(saved, true)).toEqual({
    k: "s", d: "r",
    a: { k: "l", t: [{ k: "f", p: "notes.md" }] },
    b: { k: "l", t: [], bt: [{ k: "b" }], sb: 1 },
  });
  expect(JSON.stringify(saved)).toContain("ended-b");
});

test("a co-view apply preserves output slots but cannot attach stale session ids", () => {
  const filtered = retainedTerminalLayout(saved, false);
  expect(filtered.k).toBe("s");
  expect(JSON.stringify(filtered)).not.toContain("tsid");
  expect(JSON.stringify(filtered)).toContain('"n":"shell"');
  expect(JSON.stringify(saved)).toContain("ended-b");
});
