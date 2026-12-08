// @vitest-environment jsdom
//
// The tab's half of the server's document session id: a file tab keeps the id
// beside its authority version, takes it from every HTTP answer that carries
// the version, and sends it back with the version on a write. A tab that
// holds none sends the request a server that names no object expects.

import { afterEach, describe, expect, test, vi } from "vitest";

import { api } from "../api/client";
import { ApiError } from "../api/errors";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";
import {
  activePane,
  commitPaneMode,
  conflictDialog,
  dismissConflict,
  enterPaneMode,
  moveTab,
  openInPane,
  overwriteConflictedTab,
  reloadConflictedTab,
  saveMissingTabHere,
  saveTab,
  serializeLayout,
  splitPane,
  type FileTab,
} from "./tabs.svelte";

const HELD = "object-held";
const OTHER = "object-other";

afterEach(() => {
  dismissConflict();
  vi.restoreAllMocks();
});

/// A dirty tab that last read version 7 of the session object `epoch`.
function dirtyTab(epoch: string | null): FileTab {
  return fileTab({
    content: "changed",
    saved: "saved",
    savedMtime: 1,
    savedMtimeNs: "1000000001",
    authorityVersion: 7,
    authorityEpoch: epoch,
  });
}

function writeConflict(version: number, epoch: string | undefined): ApiError {
  return new ApiError(409, "file changed on disk since it was read", {
    error: "file changed on disk since it was read",
    code: "write_conflict",
    current_mtime: 12,
    current_mtime_ns: "12000000034",
    current_authority_version: version,
    ...(epoch === undefined ? {} : { current_authority_epoch: epoch }),
    disk_conflicted: false,
  });
}

describe("a classic write names the session object its version was read from", () => {
  test("a tab that holds the id sends it and keeps the one the answer names", async () => {
    resetLayout([dirtyTab(HELD)]);
    const live = activePane().tabs[0] as FileTab;
    const write = vi.spyOn(api, "write").mockResolvedValue({
      mtime: 2,
      mtime_ns: "2000000002",
      authority_version: 8,
      authority_epoch: HELD,
      disk_conflicted: false,
    });

    await saveTab(live);

    // The saved text is the base the write names, before the id.
    expect(write.mock.calls).toEqual([["notes/a.md", "changed", "1000000001", 1, 7, "saved", HELD]]);
    expect({ version: live.authorityVersion, epoch: live.authorityEpoch, saved: live.saved })
      .toEqual({ version: 8, epoch: HELD, saved: "changed" });
  });

  test("a tab that holds none names no object, as the previous release's request did", async () => {
    resetLayout([dirtyTab(null)]);
    const live = activePane().tabs[0] as FileTab;
    const write = vi.spyOn(api, "write").mockResolvedValue({
      mtime: 2,
      mtime_ns: "2000000002",
      authority_version: 8,
      disk_conflicted: false,
    });

    await saveTab(live);

    expect(write.mock.calls).toEqual([["notes/a.md", "changed", "1000000001", 1, 7, "saved"]]);
    expect({ version: live.authorityVersion, epoch: live.authorityEpoch ?? null })
      .toEqual({ version: 8, epoch: null });
  });

  test("an answer from the disk path clears the id with the version", async () => {
    resetLayout([dirtyTab(HELD)]);
    const live = activePane().tabs[0] as FileTab;
    vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000002" });

    await saveTab(live);

    expect({ version: live.authorityVersion, epoch: live.authorityEpoch }).toEqual({ version: null, epoch: null });
  });
});

describe("the write conflict's Overwrite adopts the id with the version", () => {
  test("a refusal that names another object: Overwrite names that object and is accepted", async () => {
    resetLayout([dirtyTab(HELD)]);
    const live = activePane().tabs[0] as FileTab;
    // The server as it judges: the object that holds the path now is
    // OTHER, at version 3. It refuses any write that names another id.
    const write = vi.spyOn(api, "write").mockImplementation(
      async (_path, _content, _ns, _mtime, version, _loaded, epoch) => {
        if (epoch !== OTHER || version !== 3) throw writeConflict(3, OTHER);
        return { mtime: 13, mtime_ns: "13000000000", authority_version: 4, authority_epoch: OTHER, disk_conflicted: false };
      },
    );

    await saveTab(live);
    expect(conflictDialog).toMatchObject({ open: true, tabId: live.id, currentAuthorityVersion: 3, currentAuthorityEpoch: OTHER });
    expect(live.saved).toBe("saved");

    await overwriteConflictedTab();

    expect(write.mock.calls.map((call) => [call[4], call[6]])).toEqual([[7, HELD], [3, OTHER]]);
    expect(write.mock.calls[1]).toEqual(["notes/a.md", "changed", "12000000034", 12, 3, null, OTHER]);
    expect({ open: conflictDialog.open, saved: live.saved, version: live.authorityVersion, epoch: live.authorityEpoch, saveError: live.saveError ?? null })
      .toEqual({ open: false, saved: "changed", version: 4, epoch: OTHER, saveError: null });
  });

  test("a refusal that names no object leaves the tab holding none", async () => {
    resetLayout([dirtyTab(HELD)]);
    const live = activePane().tabs[0] as FileTab;
    const write = vi.spyOn(api, "write")
      .mockRejectedValueOnce(writeConflict(9, undefined))
      .mockResolvedValue({ mtime: 13, mtime_ns: "13000000000" });

    await saveTab(live);
    expect(conflictDialog).toMatchObject({ open: true, currentAuthorityVersion: 9, currentAuthorityEpoch: null });

    await overwriteConflictedTab();

    expect(write.mock.calls[1]).toEqual(["notes/a.md", "changed", "12000000034", 12, 9]);
  });

  test("dismissing the dialog forgets the id it was shown with", async () => {
    resetLayout([dirtyTab(HELD)]);
    vi.spyOn(api, "write").mockRejectedValue(writeConflict(3, OTHER));
    await saveTab(activePane().tabs[0] as FileTab);
    expect(conflictDialog.currentAuthorityEpoch).toBe(OTHER);

    dismissConflict();

    expect({ version: conflictDialog.currentAuthorityVersion, epoch: conflictDialog.currentAuthorityEpoch })
      .toEqual({ version: null, epoch: null });
  });
});

describe("every read that carries the version carries the id to the tab", () => {
  const meta = (epoch: string | null) => ({
    path: "notes/a.md",
    mtime: 10,
    mtime_ns: "10",
    authority_version: 5,
    ...(epoch === null ? {} : { authority_epoch: epoch }),
    disk_conflicted: false,
    writable: true,
  });

  test("a load stamps the pair of its answer at its install, and its stream's meta stamps nothing", async () => {
    resetLayout([]);
    let atMeta: { version: number | null | undefined; epoch: string | null | undefined } | null = null;
    // A server sends one pair in both places. Two pairs here tell the meta's
    // from the answer's.
    vi.spyOn(api, "readStream").mockImplementation(async (_path, opts) => {
      opts?.onMeta?.({ ...meta(HELD), size: 4 });
      const tab = activePane().tabs[0] as FileTab;
      atMeta = { version: tab.authorityVersion, epoch: tab.authorityEpoch };
      return { ...meta(OTHER), authority_version: 6, content: "body" };
    });

    await openInPane(activePane().id, "notes/a.md");

    const tab = activePane().tabs[0] as FileTab;
    expect(atMeta).toEqual({ version: null, epoch: null });
    expect({ version: tab.authorityVersion, epoch: tab.authorityEpoch, saved: tab.saved }).toEqual({ version: 6, epoch: OTHER, saved: "body" });
  });

  test("a load whose read names no object leaves the tab holding none", async () => {
    resetLayout([]);
    let atMeta: { version: number | null | undefined; epoch: string | null | undefined } | null = null;
    vi.spyOn(api, "readStream").mockImplementation(async (_path, opts) => {
      opts?.onMeta?.({ ...meta(null), size: 4 });
      const tab = activePane().tabs[0] as FileTab;
      atMeta = { version: tab.authorityVersion, epoch: tab.authorityEpoch };
      return { ...meta(null), content: "body" };
    });

    await openInPane(activePane().id, "notes/a.md");

    const tab = activePane().tabs[0] as FileTab;
    expect(atMeta).toEqual({ version: null, epoch: null });
    expect({ version: tab.authorityVersion, epoch: tab.authorityEpoch }).toEqual({ version: 5, epoch: null });
  });

  test("a reload keeps the tab's pair while it reads, and its install clears the id with the version", async () => {
    resetLayout([dirtyTab(HELD)]);
    conflictDialog.open = true;
    conflictDialog.tabId = "file-1";
    conflictDialog.path = "notes/a.md";
    let atStart: { version: number | null | undefined; epoch: string | null | undefined } | null = null;
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      const tab = readTab("file-1")!;
      atStart = { version: tab.authorityVersion, epoch: tab.authorityEpoch };
      return { ...meta(null), content: "disk" };
    });

    await reloadConflictedTab();

    expect(atStart).toEqual({ version: 7, epoch: HELD });
    const tab = readTab("file-1")!;
    expect({ version: tab.authorityVersion, epoch: tab.authorityEpoch }).toEqual({ version: 5, epoch: null });
  });

  // Overwrite keeps a tab's text past its base and the base with it, so its
  // answer is adopted, id and all, over a tab that holds nothing past it.
  test.each(["reload", "overwrite"] as const)("a resolved session conflict (%s) stamps the id of its answer", async (action) => {
    resetLayout([action === "reload" ? dirtyTab(HELD) : { ...dirtyTab(HELD), content: "saved" }]);
    conflictDialog.open = true;
    conflictDialog.tabId = "file-1";
    conflictDialog.path = "notes/a.md";
    conflictDialog.diskConflicted = true;
    // A read named the disk side the conflict holds, its time and its name.
    conflictDialog.diskMtimeNs = "200";
    conflictDialog.diskSide = "side@200";
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue({ ...meta(OTHER), content: "resolved" });

    await (action === "reload" ? reloadConflictedTab() : overwriteConflictedTab());

    const tab = readTab("file-1")!;
    expect({ version: tab.authorityVersion, epoch: tab.authorityEpoch, saved: tab.saved }).toEqual({ version: 5, epoch: OTHER, saved: "resolved" });
  });

  test("Save here on a file that is gone names neither a version nor an object, and creates only", async () => {
    resetLayout([{ ...dirtyTab(HELD), fileMissing: { path: "notes/a.md", fragment: null, suggestedPath: null } }]);
    vi.spyOn(api, "read").mockRejectedValue(new ApiError(404, "not found: notes/a.md", { error: "not found: notes/a.md" }));
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2, mtime_ns: "2000000002" });

    await saveMissingTabHere("file-1");

    expect(write.mock.calls).toEqual([["notes/a.md", "changed", null, null, null, null, null, true]]);
  });
});

describe("the id stays with the version through a move and a Hybrid Nav commit", () => {
  test("a move to another pane carries both", () => {
    const pane = resetLayout([dirtyTab(HELD), fileTab({ id: "file-2", path: "notes/b.md" })]);
    const before = readTab("file-1")!;
    const other = splitPane(pane.id, "row")!;
    moveTab(pane.id, "file-1", other);
    const moved = readTab("file-1")!;
    expect(moved).not.toBe(before);
    expect({ version: moved.authorityVersion, epoch: moved.authorityEpoch }).toEqual({ version: 7, epoch: HELD });
  });

  test("the saved session and layout carry neither the version nor the id", () => {
    resetLayout([dirtyTab(HELD)]);
    const saved = JSON.stringify(serializeLayout());
    expect(saved).toContain("notes/a.md");
    expect(saved).not.toContain(HELD);
    expect(saved).not.toMatch(/authority/i);
  });

  test("a Hybrid Nav commit keeps the tab, with the pair a save during the mode left on it", () => {
    resetLayout([dirtyTab(HELD)]);
    enterPaneMode();
    const live = readTab("file-1")!;
    // A save made during the mode names its answer's version and id on the
    // tab.
    live.saved = live.content;
    live.authorityVersion = 8;
    live.authorityEpoch = OTHER;
    commitPaneMode();
    const committed = readTab("file-1")!;
    expect(committed).toBe(live);
    expect({ version: committed.authorityVersion, epoch: committed.authorityEpoch }).toEqual({ version: 8, epoch: OTHER });
  });

  test("a Hybrid Nav commit over a buffer another writer replaced keeps the whole tuple that writer left on the tab", () => {
    resetLayout([fileTab({ ...dirtyTab(HELD), content: "saved" })]);
    enterPaneMode();
    const live = readTab("file-1")!;
    // A reload during the mode: text, version and id move together.
    live.content = "reloaded";
    live.saved = "reloaded";
    live.authorityVersion = 2;
    live.authorityEpoch = OTHER;
    commitPaneMode();
    const committed = readTab("file-1")!;
    expect({ content: committed.content, version: committed.authorityVersion, epoch: committed.authorityEpoch })
      .toEqual({ content: "reloaded", version: 2, epoch: OTHER });
  });
});
