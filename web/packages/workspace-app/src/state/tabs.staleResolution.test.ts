// @vitest-environment jsdom
//
// A disk conflict's resolution decides only over what the page showed the
// person. Every resolve names the session's version and the id of the object
// that counts it, as the question showed them: the conflict dialog's from the
// refusal or the read that opened it, Reload from disk's and Overwrite disk's
// from the tab, whose base follows the session while an editor carries its
// text. chan-server refuses a resolve the session has moved past (409
// `stale_resolution`) and takes nothing. The page then reads the path once and
// asks the question again, and sends nothing more until the person answers
// it: a refused request is never sent again blind. The dialog's question is
// asked over what that read names. Reload from disk's and Overwrite disk's
// yes names, as the first one did, what the tab shows as the person answers:
// the read can hold text the editor has not shown.

import { afterEach, beforeEach, describe, expect, test, vi, type MockInstance } from "vitest";
import { api, type ConflictDisk } from "../api/client";
import { ApiError } from "../api/errors";
import type { FileResponse } from "../api/types";
import {
  conflictDialog,
  dismissConflict,
  forceReloadFromDisk,
  overwriteConflictedTab,
  overwriteDiskConflict,
  registerLiveSessionKind,
  reloadConflictedTab,
  reloadTabFromDisk,
  saveTab,
  type FileTab,
} from "./tabs.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

const TAB = "stale-resolution-tab";

const KINDS = {
  document: { path: "notes/a.md", epoch: "object-1" as string | null },
  drawing: { path: "boards/a.excalidraw", epoch: null as string | null },
} as const;
type Kind = keyof typeof KINDS;

/// A tab the server's session holds in disk conflict, as the page last
/// heard it: at version 3 of the kind's object.
function conflicted(kind: Kind): FileTab {
  const k = KINDS[kind];
  return fileTab({
    id: TAB,
    path: k.path,
    fileKind: kind === "document" ? "document" : "text",
    mode: "source",
    content: "base",
    saved: "base",
    savedMtime: 1,
    savedMtimeNs: "100",
    authorityVersion: 3,
    authorityEpoch: k.epoch,
    diskConflicted: true,
  });
}

/// The conflict dialog a save that met the server's disk conflict opened,
/// naming version 3 of the kind's object.
function dialogFor(kind: Kind): void {
  Object.assign(conflictDialog, {
    open: true, kind: "classic", tabId: TAB, path: KINDS[kind].path, currentMtime: 1, currentMtimeNs: "100",
    currentAuthorityVersion: 3, currentAuthorityEpoch: KINDS[kind].epoch, diskConflicted: true,
  });
}

/// What the resolve route answers: the session's text at version 4.
function answer(kind: Kind, content: string): FileResponse {
  return { path: KINDS[kind].path, content, mtime: 2, mtime_ns: "2000000000", authority_version: 4,
    authority_epoch: KINDS[kind].epoch ?? undefined, disk_conflicted: false, writable: true };
}

/// What a read of the path finds once the session has moved on: version 5,
/// still in conflict over the disk side of time 500, named `side@500`,
/// unless `conflicted` says otherwise.
function moved(kind: Kind, conflicted = true): FileResponse {
  return { path: KINDS[kind].path, content: "moved on", mtime: 1, mtime_ns: "100", authority_version: 5,
    authority_epoch: KINDS[kind].epoch ?? undefined, disk_conflicted: conflicted,
    ...(conflicted ? { conflict_disk_mtime_ns: "500", conflict_disk_side: "side@500" } : {}), writable: true };
}

/// The resolve route as chan-server judges an Overwrite's disk side: one that
/// names a side other than the one its conflict holds (`held`) is refused as
/// stale and takes nothing; one that names none is not judged by it.
function judgingSide(kind: Kind, held: () => string) {
  return async (_path: string, _action: string, over?: { diskSide?: string }) => {
    if (over?.diskSide !== undefined && over.diskSide !== held()) throw stale(kind);
    return answer(kind, "base");
  };
}

function stale(kind: Kind): ApiError {
  const error = `the ${kind} changed since this choice was asked; nothing was resolved`;
  return new ApiError(409, error, { error, code: "stale_resolution" });
}

/// The four ways a person resolves a disk conflict, each started and its
/// first question answered yes.
const CHOICES = {
  "the dialog's Reload": async (kind: Kind) => {
    dialogFor(kind);
    await reloadConflictedTab();
  },
  "the dialog's Overwrite": async (kind: Kind) => {
    dialogFor(kind);
    await overwriteConflictedTab();
  },
  "Reload from disk": async (_kind: Kind) => {
    const reloading = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;
  },
  "the banner's Overwrite disk": async (_kind: Kind) => {
    const overwriting = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await overwriting;
  },
} as const;
type Choice = keyof typeof CHOICES;
const ACTION: Record<Choice, "reload" | "overwrite"> = {
  "the dialog's Reload": "reload",
  "the dialog's Overwrite": "overwrite",
  "Reload from disk": "reload",
  "the banner's Overwrite disk": "overwrite",
};

let notes: string[] = [];
/// Each resolution's hold on the sessions at its path, as the live session
/// kinds hear it: `true` when the request goes out, `false` when it is
/// dealt with.
let holds: boolean[] = [];

registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  resolving: (_path, out) => {
    holds.push(out);
  },
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
});

/// The disk side each tab's session's conflict named, its file time and its
/// name, as a live session kind answers it. A read of the path that names
/// one is the session's freshest word of it, as the real kinds take it.
const diskAt = new Map<string, ConflictDisk>();
registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
  diskConflictAt: (tabId) => diskAt.get(tabId),
  readConflictDisk: (path, disk) => {
    if (readTab(TAB)?.path === path) diskAt.set(TAB, disk);
  },
});

let resolveSpy: MockInstance;
let readSpy: MockInstance;

beforeEach(() => {
  notes = [];
  holds = [];
  setNotifyHandler((msg) => notes.push(msg));
  window.history.replaceState(null, "", "/?t=token&w=w-ws");
});

afterEach(() => {
  diskAt.clear();
  setNotifyHandler(() => {});
  if (confirmState.open) resolveConfirm(false);
  dismissConflict();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("a resolution names what the page showed", () => {
  test.each([
    ["document", "the dialog's Reload"],
    ["document", "the dialog's Overwrite"],
    ["document", "Reload from disk"],
    ["document", "the banner's Overwrite disk"],
    ["drawing", "the dialog's Reload"],
    ["drawing", "the dialog's Overwrite"],
    ["drawing", "Reload from disk"],
    ["drawing", "the banner's Overwrite disk"],
  ] as const)("a %s, %s: the request names version 3 of the object the page holds", async (kind, choice) => {
    resetLayout([conflicted(kind)]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(kind, "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue({ ...moved(kind), authority_version: 3 });
    await CHOICES[choice](kind);

    // The refusal's file time (100) is the session's, never the disk's. An
    // Overwrite the page was told no disk side for reads the path first and
    // names the disk side the conflict holds then (500, by its name), never
    // none; a Reload reads nothing.
    const disk = ACTION[choice] === "overwrite" ? { diskMtimeNs: "500", diskSide: "side@500" } : {};
    expect({ reads: readSpy.mock.calls.length, sent: resolveSpy.mock.calls }).toEqual({
      reads: ACTION[choice] === "overwrite" ? 1 : 0,
      sent: [[KINDS[kind].path, ACTION[choice], { version: 3, epoch: KINDS[kind].epoch, ...disk }]],
    });
  });

  // An Overwrite decides over the disk's file as its conflict showed it: the
  // server writes over the disk only while the file is still that one, and
  // refuses it otherwise, and the page asks again over what it hears then.
  test.each(["document", "drawing"] as const)("a %s, the banner's Overwrite disk: the request names the disk side the session's conflict named, and once refused over a newer file, the one it names then", async (kind) => {
    resetLayout([conflicted(kind)]);
    diskAt.set(TAB, { mtimeNs: "700", side: "side@700" });
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockImplementationOnce(async () => {
        // Another program wrote the file after the conflict was shown.
        diskAt.set(TAB, { mtimeNs: "800", side: "side@800" });
        throw stale(kind);
      })
      .mockResolvedValue(answer(kind, "base"));
    // The read that asks again names the file the session's conflict holds
    // now, as its frame does.
    readSpy = vi.spyOn(api, "read").mockResolvedValue({ ...moved(kind), authority_version: 3, conflict_disk_mtime_ns: "800",
      conflict_disk_side: "side@800" });
    const done = CHOICES["the banner's Overwrite disk"](kind);
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await done;
    await vi.waitFor(() => expect(resolveSpy).toHaveBeenCalledTimes(2));

    expect(resolveSpy.mock.calls.map((call) => call[2])).toEqual([
      { version: 3, epoch: KINDS[kind].epoch, diskMtimeNs: "700", diskSide: "side@700" },
      { version: 3, epoch: KINDS[kind].epoch, diskMtimeNs: "800", diskSide: "side@800" },
    ]);
  });

  // A document's conflict takes in each change of the file, so a read that
  // names the state an Overwrite was refused over is a word the server has
  // not caught up with: the Overwrite is asked again, never Reload offered
  // in its place, which would discard the live text.
  test("the banner's Overwrite disk of a document refused, and a read naming what it was refused over: the Overwrite is asked again", async () => {
    resetLayout([{ ...conflicted("document"), diskConflictMtimeNs: "500", diskConflictSide: "side@500" }]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale("document"))
      .mockResolvedValue(answer("document", "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue({ ...moved("document"), authority_version: 3 });
    const done = CHOICES["the banner's Overwrite disk"]("document");
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asked = confirmState.title;
    resolveConfirm(true);
    await done;
    await vi.waitFor(() => expect(resolveSpy).toHaveBeenCalledTimes(2));

    expect({ asked, sent: resolveSpy.mock.calls.map((call) => [call[1], call[2]]) }).toEqual({
      asked: "Choose the live document or the disk file",
      sent: [["overwrite", { version: 3, epoch: "object-1", diskMtimeNs: "500", diskSide: "side@500" }],
        ["overwrite", { version: 3, epoch: "object-1", diskMtimeNs: "500", diskSide: "side@500" }]],
    });
  });

  // chan-server refuses a write a session takes while it holds a conflict
  // with the disk, naming the disk side that conflict holds, its file time
  // (`conflict_disk_mtime_ns`) and its name (`conflict_disk_side`): the
  // dialog the refusal opens decides over it, so its Overwrite names it and
  // reads nothing first.
  test("a save refused because the session holds a disk conflict opens the dialog over the disk side the refusal names, which its Overwrite names", async () => {
    resetLayout([{ ...conflicted("document"), content: "base and mine", diskConflicted: false }]);
    vi.spyOn(api, "write").mockRejectedValue(new ApiError(409, "file changed on disk since it was read", {
      code: "write_conflict", current_mtime: 0.0000001, current_mtime_ns: "100", current_authority_version: 3,
      current_authority_epoch: "object-1", disk_conflicted: true, conflict_disk_mtime_ns: "777", conflict_disk_side: "side@777",
    }));
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer("document", "base"));
    readSpy = vi.spyOn(api, "read");
    await saveTab(readTab(TAB)!).catch(() => {});
    const asked = { open: conflictDialog.open, disk: conflictDialog.diskMtimeNs, side: conflictDialog.diskSide };
    await overwriteConflictedTab();

    expect({ asked, reads: readSpy.mock.calls.length, sent: resolveSpy.mock.calls }).toEqual({
      asked: { open: true, disk: "777", side: "side@777" }, reads: 0,
      sent: [["notes/a.md", "overwrite", { version: 3, epoch: "object-1", diskMtimeNs: "777", diskSide: "side@777" }]],
    });
  });

  // A rewrite of the conflicted file with the same bytes moves the time the
  // server's conflict holds, and the page can choose before the frame that
  // says so reaches it, so the session's last conflict frame still names the
  // old side. The question asked again decides over the disk side the read
  // that asked it named, as the dialog's does, so its yes lands and the
  // choice is not asked again for ever.
  test.each(["document", "drawing"] as const)("a %s, the banner's Overwrite disk refused after the file was rewritten with the same bytes: the question asked again names the read's disk side, and its yes lands", async (kind) => {
    resetLayout([conflicted(kind)]);
    diskAt.set(TAB, { mtimeNs: "700", side: "side@700" });
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockImplementation(async (_path, _action, over) => {
      if (over?.diskMtimeNs !== "887" || over?.diskSide !== "side@887") throw stale(kind);
      return answer(kind, "base");
    });
    readSpy = vi.spyOn(api, "read").mockResolvedValue({ ...moved(kind), authority_version: 3, conflict_disk_mtime_ns: "887",
      conflict_disk_side: "side@887" });
    const done = CHOICES["the banner's Overwrite disk"](kind);
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await vi.waitFor(() => expect(resolveSpy).toHaveBeenCalledTimes(2));
    await new Promise((resolve) => setTimeout(resolve, 20));
    const after = { named: resolveSpy.mock.calls.map((call) => {
      const over = call[2] as { diskMtimeNs?: string; diskSide?: string };
      return [over.diskMtimeNs, over.diskSide];
    }), reads: readSpy.mock.calls.length, asking: confirmState.open };
    if (confirmState.open) resolveConfirm(false);
    await done;

    expect(after).toEqual({ named: [["700", "side@700"], ["887", "side@887"]], reads: 1, asking: false });
  });

  // A tab with no session takes the conflict's disk side from its read, its
  // time and its name; a conflict over a file that is gone names null.
  test.each([["600", "600"], ["a file that is gone", null]] as const)("a document, the banner's Overwrite disk over a read that named the conflict's disk side at %s: the request names it, with no read first", async (_what, at) => {
    resetLayout([{ ...conflicted("document"), diskConflicted: false, authorityVersion: null }]);
    vi.spyOn(api, "readStream").mockResolvedValue({ path: "notes/a.md", content: "base", mtime: 1, mtime_ns: "100",
      authority_version: 3, authority_epoch: "object-1", disk_conflicted: true, conflict_disk_mtime_ns: at,
      conflict_disk_side: "side@load", writable: true });
    await reloadTabFromDisk(TAB);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer("document", "base"));
    readSpy = vi.spyOn(api, "read");
    await CHOICES["the banner's Overwrite disk"]("document");

    expect({ named: resolveSpy.mock.calls[0]?.[2], reads: readSpy.mock.calls.length }).toEqual({
      named: { version: 3, epoch: "object-1", diskMtimeNs: at, diskSide: "side@load" }, reads: 0,
    });
  });

  // A read that names the very state an Overwrite was refused over, its disk
  // side's name included, is a word the server has not caught up with: the
  // file is not that side, and the conflict takes it in, a drawing's as a
  // document's. The Overwrite is asked again over what the read names, never
  // Reload offered in its place, which would discard the live text or
  // strokes.
  test.each([
    ["the banner's Overwrite disk", "drawing"],
    ["the dialog's Overwrite", "drawing"],
    ["the dialog's Overwrite", "document"],
  ] as const)("%s of a %s refused, and a read naming what it was refused over: the Overwrite is asked again, never Reload offered", async (choice, kind) => {
    resetLayout([{ ...conflicted(kind), diskConflictMtimeNs: "500", diskConflictSide: "side@500" }]);
    const same = { ...moved(kind), authority_version: 3 };
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale(kind))
      .mockResolvedValue(answer(kind, "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(same);
    let asked: unknown;
    if (choice === "the dialog's Overwrite") {
      dialogFor(kind);
      Object.assign(conflictDialog, { diskMtimeNs: "500", diskSide: "side@500" });
      const done = overwriteConflictedTab();
      await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
      await new Promise((resolve) => setTimeout(resolve, 20));
      asked = { dialog: conflictDialog.open, confirm: confirmState.open ? confirmState.title : null };
      if (confirmState.open) resolveConfirm(true);
      await done;
      if (conflictDialog.open) await overwriteConflictedTab();
    } else {
      const done = CHOICES[choice](kind);
      await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      asked = { dialog: conflictDialog.open, confirm: confirmState.title };
      resolveConfirm(true);
      await done;
    }
    await vi.waitFor(() => expect(resolveSpy).toHaveBeenCalledTimes(2), { timeout: 200 }).catch(() => {});

    expect({ asked, sent: resolveSpy.mock.calls.map((call) => call[1]) }).toEqual({
      asked: choice === "the dialog's Overwrite"
        ? { dialog: true, confirm: null }
        : { dialog: false, confirm: "Choose the live document or the disk file" },
      sent: ["overwrite", "overwrite"],
    });
  });

  // Another program rewrote the file and put its time back after the
  // question was shown: the server's conflict took in that side, at the same
  // time, under another name. An Overwrite names the side it was shown by its
  // name, so the server refuses it and writes nothing over bytes the person
  // never chose over; the page reads, and asks again over the read's side,
  // whose yes lands. A drawing's conflict takes in each change of its file
  // as a document's does, so its Overwrite is asked again too.
  test.each([
    ["document", "the banner's Overwrite disk"],
    ["drawing", "the banner's Overwrite disk"],
    ["document", "the dialog's Overwrite"],
    ["drawing", "the dialog's Overwrite"],
  ] as const)("a %s, %s chosen over a side its conflict replaced at the same time: refused, asked again over the read's side, and its yes lands", async (kind, choice) => {
    resetLayout([conflicted(kind)]);
    diskAt.set(TAB, { mtimeNs: "700", side: "side@700a" });
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockImplementation(judgingSide(kind, () => "side@700b"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue({ ...moved(kind), authority_version: 3, conflict_disk_mtime_ns: "700",
      conflict_disk_side: "side@700b" });
    let asked: unknown;
    if (choice === "the dialog's Overwrite") {
      // The dialog a refusal opened, naming the side the refusal named.
      dialogFor(kind);
      Object.assign(conflictDialog, { diskMtimeNs: "700", diskSide: "side@700a" });
      await overwriteConflictedTab();
      await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
      asked = { dialog: conflictDialog.open, disk: conflictDialog.diskMtimeNs, side: conflictDialog.diskSide };
      if (conflictDialog.open) await overwriteConflictedTab();
    } else {
      const done = CHOICES[choice](kind);
      await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1), { timeout: 200 }).catch(() => {});
      await vi.waitFor(() => expect(confirmState.open).toBe(true), { timeout: 200 }).catch(() => {});
      asked = { title: confirmState.open ? confirmState.title : null };
      if (confirmState.open) resolveConfirm(true);
      await done;
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
    const named = resolveSpy.mock.calls.map((call) => {
      const over = call[2] as { diskMtimeNs?: string; diskSide?: string };
      return [call[1], over.diskMtimeNs, over.diskSide];
    });

    expect({ asked, named, reads: readSpy.mock.calls.length }).toEqual({
      asked: choice === "the dialog's Overwrite"
        ? { dialog: true, disk: "700", side: "side@700b" }
        : { title: "Choose the live document or the disk file" },
      named: [["overwrite", "700", "side@700a"], ["overwrite", "700", "side@700b"]],
      reads: 1,
    });
  });

  // Overwrite disk's question is asked over the disk side its conflict holds
  // as the page last heard it, and a yes decides over that side. A side the
  // conflict takes in while the question is open is a file the person was not
  // shown: the yes names the side shown, which the server refuses, and the
  // page asks again over the side it holds, as the dialog's Overwrite is
  // refused and asked again. The question asked again after a refusal is
  // asked over the side the read named, and decides over that one.
  test.each([
    ["document", "first asked"],
    ["drawing", "first asked"],
    ["document", "asked again"],
    ["drawing", "asked again"],
  ] as const)("a %s, the banner's Overwrite disk %s, a frame naming another disk side while the question is open: the yes names the side shown, is refused, and is asked again over the new side", async (kind, when) => {
    resetLayout([conflicted(kind)]);
    diskAt.set(TAB, { mtimeNs: "700", side: "side@700a" });
    // The side the server's conflict holds.
    let held = when === "first asked" ? "side@700a" : "side@700b";
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockImplementation(judgingSide(kind, () => held));
    const readOf = (side: string) => ({ ...moved(kind), authority_version: 3, conflict_disk_mtime_ns: "700", conflict_disk_side: side });
    readSpy = vi.spyOn(api, "read").mockResolvedValueOnce(readOf("side@700b")).mockResolvedValueOnce(readOf("side@700c"));
    /// Another program rewrites the file while the question is open, and the
    /// session's conflict frame names the side the conflict took in.
    const frameNames = (side: string) => {
      held = side;
      diskAt.set(TAB, { mtimeNs: "700", side });
    };
    const overwriting = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    if (when === "first asked") {
      frameNames("side@700b");
      resolveConfirm(true);
    } else {
      // The first yes meets a side the conflict took in before the question,
      // and the page asks again over the side the read names.
      resolveConfirm(true);
      await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      frameNames("side@700c");
      resolveConfirm(true);
    }
    // The yes is refused, and the question is asked again over the new side.
    await vi.waitFor(() => expect(confirmState.open).toBe(true), { timeout: 200 }).catch(() => {});
    const askedAgain = confirmState.open;
    if (confirmState.open) resolveConfirm(true);
    await overwriting;
    const named = resolveSpy.mock.calls.map((call) => (call[2] as { diskSide?: string }).diskSide);

    expect({ named, askedAgain, reads: readSpy.mock.calls.length, asking: confirmState.open }).toEqual(when === "first asked"
      ? { named: ["side@700a", "side@700b"], askedAgain: true, reads: 1, asking: false }
      : { named: ["side@700a", "side@700b", "side@700c"], askedAgain: true, reads: 2, asking: false });
  });

  // A disk side whose name the page was not told (a time alone) is no side
  // shown: the Overwrite reads the path first and names the side that read
  // names, as where it was told no time.
  test.each([
    ["document", "the banner's Overwrite disk"],
    ["drawing", "the banner's Overwrite disk"],
    ["document", "the dialog's Overwrite"],
    ["drawing", "the dialog's Overwrite"],
  ] as const)("a %s, %s told the disk side's time and not its name: reads the path first and names the side the read names", async (kind, choice) => {
    resetLayout([{ ...conflicted(kind), diskConflictMtimeNs: "450" }]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(kind, "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue({ ...moved(kind), authority_version: 3 });
    if (choice === "the dialog's Overwrite") {
      dialogFor(kind);
      conflictDialog.diskMtimeNs = "450";
      await overwriteConflictedTab();
    } else {
      await CHOICES[choice](kind);
    }

    expect({ reads: readSpy.mock.calls.length, named: resolveSpy.mock.calls.map((call) => call[2]) }).toEqual({
      reads: 1, named: [{ version: 3, epoch: KINDS[kind].epoch, diskMtimeNs: "500", diskSide: "side@500" }],
    });
  });

  test("Reload from disk names the version the tab holds when the person answers, not one it held before", async () => {
    resetLayout([conflicted("document")]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer("document", "base"));
    const reloading = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    // The session's frames move the base the tab names while the question
    // is open, as an editor that carries the tab's text takes them.
    readTab(TAB)!.authorityVersion = 7;
    resolveConfirm(true);
    await reloading;

    expect(resolveSpy.mock.calls).toEqual([["notes/a.md", "reload", { version: 7, epoch: "object-1" }]]);
  });
});

describe("a resolution the server refuses as asked over a version it has moved past", () => {
  // The session's conflict named the disk side at time 400 before the
  // question was asked, so the first Overwrite names that, and reads nothing
  // first.
  beforeEach(() => {
    diskAt.set(TAB, { mtimeNs: "400", side: "side@400" });
  });

  test.each([
    ["document", "the dialog's Reload"],
    ["document", "the dialog's Overwrite"],
    ["drawing", "the dialog's Reload"],
    ["drawing", "the dialog's Overwrite"],
  ] as const)("a %s, %s: the page reads the path once and asks the dialog's question again over what it read", async (kind, choice) => {
    resetLayout([conflicted(kind)]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale(kind))
      .mockResolvedValue(answer(kind, "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved(kind));
    await CHOICES[choice](kind);

    expect({ reads: readSpy.mock.calls.length, resolves: resolveSpy.mock.calls.length, open: conflictDialog.open,
      version: conflictDialog.currentAuthorityVersion, epoch: conflictDialog.currentAuthorityEpoch })
      .toEqual({ reads: 1, resolves: 1, open: true, version: 5, epoch: KINDS[kind].epoch });

    // Answered again, the request names what the read found, the disk side
    // with an Overwrite.
    await (ACTION[choice] === "reload" ? reloadConflictedTab() : overwriteConflictedTab());
    const disk = ACTION[choice] === "overwrite" ? { diskMtimeNs: "500", diskSide: "side@500" } : {};
    expect(resolveSpy.mock.calls.at(-1)).toEqual([KINDS[kind].path, ACTION[choice], { version: 5, epoch: KINDS[kind].epoch, ...disk }]);
  });

  test.each([
    ["document", "Reload from disk"],
    ["document", "the banner's Overwrite disk"],
    ["drawing", "Reload from disk"],
    ["drawing", "the banner's Overwrite disk"],
  ] as const)("a %s, %s: the page reads the path once, asks again saying why, and on yes names what the tab shows, not what the read named", async (kind, choice) => {
    resetLayout([conflicted(kind)]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale(kind))
      .mockResolvedValue(answer(kind, "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved(kind));
    const done = CHOICES[choice](kind);
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));

    expect({ resolves: resolveSpy.mock.calls.length, says: confirmState.message.includes(`${KINDS[kind].path} changed after`) })
      .toEqual({ resolves: 1, says: true });
    // The read names version 5, which no frame has brought the tab: the
    // person has not been shown it, and the yes does not choose over it.
    resolveConfirm(true);
    await done;
    await vi.waitFor(() => expect(resolveSpy).toHaveBeenCalledTimes(2));
    const disk = ACTION[choice] === "overwrite" ? { diskMtimeNs: "500", diskSide: "side@500" } : {};
    expect(resolveSpy.mock.calls[1]).toEqual([KINDS[kind].path, ACTION[choice], { version: 3, epoch: KINDS[kind].epoch, ...disk }]);
  });

  test.each([
    ["document", "Reload from disk"],
    ["document", "the banner's Overwrite disk"],
    ["drawing", "Reload from disk"],
    ["drawing", "the banner's Overwrite disk"],
  ] as const)("a %s, %s asked again: the yes names the version the tab shows when the person answers, which its frames moved past the read's", async (kind, choice) => {
    resetLayout([conflicted(kind)]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale(kind))
      .mockResolvedValue(answer(kind, "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved(kind));
    const done = CHOICES[choice](kind);
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    // The session's frames reach the tab while the question asked again is
    // open, as an editor that carries the tab's text takes them, and bring it
    // past what the read named.
    readTab(TAB)!.authorityVersion = 6;
    resolveConfirm(true);
    await done;
    await vi.waitFor(() => expect(resolveSpy).toHaveBeenCalledTimes(2));
    const disk = ACTION[choice] === "overwrite" ? { diskMtimeNs: "500", diskSide: "side@500" } : {};
    expect(resolveSpy.mock.calls[1]).toEqual([KINDS[kind].path, ACTION[choice], { version: 6, epoch: KINDS[kind].epoch, ...disk }]);
  });

  test("Reload from disk refused again where the tab still shows the version the server refused: the page asks again, and sends nothing unasked", async () => {
    resetLayout([conflicted("document")]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(stale("document"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved("document"));
    const done = CHOICES["Reload from disk"]("document");
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(2));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    const asking = { resolves: resolveSpy.mock.calls.length, named: resolveSpy.mock.calls.map((call) => call[2]) };
    resolveConfirm(false);
    await done;

    expect({ asking, resolves: resolveSpy.mock.calls.length, content: readTab(TAB)!.content }).toEqual({
      asking: { resolves: 2, named: [{ version: 3, epoch: "object-1" }, { version: 3, epoch: "object-1" }] },
      resolves: 2,
      content: "base",
    });
  });

  test.each([
    ["Reload from disk"],
    ["the banner's Overwrite disk"],
  ] as const)("%s answered no the second time: nothing more is sent and the tab keeps its text", async (choice) => {
    resetLayout([conflicted("document")]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale("document"))
      .mockResolvedValue(answer("document", "the disk's"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved("document"));
    const done = CHOICES[choice]("document");
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(false);
    await done;

    expect({ resolves: resolveSpy.mock.calls.length, content: readTab(TAB)!.content }).toEqual({ resolves: 1, content: "base" });
  });

  test("Reload from disk lets the sessions at the path send again before it asks the second time", async () => {
    resetLayout([conflicted("document")]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict")
      .mockRejectedValueOnce(stale("document"))
      .mockResolvedValue(answer("document", "base"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved("document"));
    const done = CHOICES["Reload from disk"]("document");
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(confirmState.open).toBe(true));

    expect(holds).toEqual([true, false]);
    resolveConfirm(true);
    await done;
    await vi.waitFor(() => expect(holds).toEqual([true, false, true, false]));
  });

  test("Overwrite disk refused where the read finds the conflict over: nothing is asked or sent again", async () => {
    resetLayout([conflicted("document")]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(stale("document"));
    readSpy = vi.spyOn(api, "read").mockResolvedValue(moved("document", false));
    await CHOICES["the banner's Overwrite disk"]("document");
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));

    expect({ resolves: resolveSpy.mock.calls.length, asking: confirmState.open, said: notes.at(-1) }).toEqual({
      resolves: 1,
      asking: false,
      said: "Overwrite disk was not applied: notes/a.md changed after it was chosen, and its conflict with the disk is over.",
    });
  });

  test("a read that fails asks nothing, and the status line says so", async () => {
    resetLayout([conflicted("document")]);
    resolveSpy = vi.spyOn(api, "resolveSessionConflict").mockRejectedValueOnce(stale("document"));
    readSpy = vi.spyOn(api, "read").mockRejectedValue(new Error("offline"));
    const done = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await done;
    await vi.waitFor(() => expect(readSpy).toHaveBeenCalledTimes(1));

    expect({ resolves: resolveSpy.mock.calls.length, asking: confirmState.open, said: notes.at(-1),
      content: readTab(TAB)!.content }).toEqual({
      resolves: 1,
      asking: false,
      said: "notes/a.md could not be read to ask again: offline. The tab keeps its text.",
      content: "base",
    });
  });
});
