// @vitest-environment jsdom
//
// The app's autosave effect arms for every tab that reads unsaved, the one
// a live session left unsaved included: its buffer equals its saved text,
// which is what the session's authority confirmed and the file may lack.

import { afterEach, expect, test, vi } from "vitest";

import { api } from "./api/client";
import { demoData, mountApp, settle, stubAppEnvironment, unmountApp } from "./__tests__/app";
import { fileTab, readTab, resetLayout } from "./__tests__/tabs";
import { isDirty } from "./state/tabs.svelte";

stubAppEnvironment();

afterEach(async () => {
  await unmountApp();
  vi.restoreAllMocks();
  localStorage.clear();
});

test("autosave writes a tab left unsaved with its buffer equal to its saved text, and leaves a saved tab alone", async () => {
  localStorage.setItem("chan.docsync", "0");
  await mountApp(demoData([
    { path: "notes/a.md", kind: "document", size: 5, mtime: 100, content: "hello" },
    { path: "notes/b.md", kind: "document", size: 5, mtime: 100, content: "hello" },
  ]));
  const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000000" });
  resetLayout([
    fileTab({ id: "left", path: "notes/a.md", mode: "source", content: "helloY", saved: "helloY", unresolvedLiveSave: true }),
    fileTab({ id: "saved", path: "notes/b.md", mode: "source", content: "hello", saved: "hello" }),
  ]);
  await settle();
  await new Promise((r) => setTimeout(r, 1100));
  await settle();
  expect({ writes: write.mock.calls.map((call) => [call[0], call[1]]), unsaved: isDirty(readTab("left")!) }).toEqual({
    writes: [["notes/a.md", "helloY"]], unsaved: false,
  });
});
