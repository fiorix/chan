// @vitest-environment jsdom
//
// A disk conflict's resolution over a tab no live session holds. The answer
// replaces the tab's text and the base it names only where the tab holds
// nothing past that base. Overwrite and Overwrite disk keep a tab's unsaved
// text and its base, a drawing's too, so the tab's next save meets the
// server that is settled now as a write or a conflict; Reload is the choice
// of the disk's text and replaces both. Every caller adopts the answer on the
// tab the layout holds once its awaits are over, however a move replaced the
// object in the meantime.

import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
import { api } from "../api/client";
import { ApiError } from "../api/errors";
import {
  cancelPaneMode,
  commitPaneMode,
  conflictDialog,
  dismissConflict,
  enterPaneMode,
  forceReloadFromDisk,
  isDirty,
  isDocSavePaused,
  overwriteConflictedTab,
  overwriteDiskConflict,
  paneMode,
  registerLiveSessionKind,
  reloadConflictedTab,
  type FileTab,
  type LeafNode,
} from "./tabs.svelte";
import { confirmState, resolveConfirm } from "./confirm.svelte";
import { setNotifyHandler } from "./notify.svelte";
import { fileTab, readTab, resetLayout } from "../__tests__/tabs";

const TAB = "resolved-tab";

const scene = (label: string): string => JSON.stringify({ type: "excalidraw", elements: [], label });

const KINDS = {
  document: { path: "notes/a.md", base: "base", mine: "base and mine", server: "the server's" },
  drawing: { path: "boards/a.excalidraw", base: scene("base"), mine: scene("base and mine"), server: scene("the server's") },
} as const;
type Kind = keyof typeof KINDS;

function answer(kind: Kind, content: string) {
  return { path: KINDS[kind].path, content, mtime: 2, mtime_ns: "2000000000", authority_version: 4,
    authority_epoch: "object-2", disk_conflicted: false, writable: true };
}

/// A tab the server's session holds in disk conflict, holding `content`
/// over the base it loaded, with the disk side a read named for it (time
/// 200, named `side@200`), which an Overwrite names.
function conflicted(kind: Kind, content: string): FileTab {
  const k = KINDS[kind];
  return fileTab({
    id: TAB,
    path: k.path,
    fileKind: kind === "document" ? "document" : "text",
    mode: "source",
    content,
    saved: k.base,
    savedMtime: 1,
    savedMtimeNs: "100",
    authorityVersion: 3,
    authorityEpoch: "object-1",
    diskConflicted: true,
    diskConflictMtimeNs: "200",
    diskConflictSide: "side@200",
  });
}

/// The conflict dialog a save that met the server's disk conflict opened.
function dialogFor(kind: Kind): void {
  Object.assign(conflictDialog, {
    open: true, kind: "classic", tabId: TAB, path: KINDS[kind].path, currentMtime: 1, currentMtimeNs: "100",
    currentAuthorityVersion: 3, currentAuthorityEpoch: "object-1", diskConflicted: true,
  });
}

const BUTTONS = {
  "the dialog's Overwrite": async (kind: Kind) => {
    dialogFor(kind);
    await overwriteConflictedTab();
  },
  "the banner's Overwrite disk": async () => {
    const overwriting = overwriteDiskConflict(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await overwriting;
  },
} as const;

function base(t: FileTab) {
  return { content: t.content, saved: t.saved, token: t.savedMtimeNs ?? null, version: t.authorityVersion ?? null,
    epoch: t.authorityEpoch ?? null, conflicted: t.diskConflicted ?? false, dirty: isDirty(t) };
}

let notes: string[] = [];

/// The tabs a live session holds, for a test that needs one: the session
/// says it holds their saves and takes no answer itself.
const sessionHeld = new Set<string>();
/// The tabs whose session was told the tab took the disk's text.
const tookDisk: string[] = [];
registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  savePaused: (tabId) => sessionHeld.has(tabId),
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: (tabId) => {
    tookDisk.push(tabId);
  },
  tookResolution: () => false,
});

/// The tabs whose live session keeps the scene it heard past a Reload's
/// answer (`keptPastReload`), each with the scene its board then puts on the
/// tab, as a board's `replaceScene` mirrors it at once.
const keepsHeard = new Map<string, string>();
registerLiveSessionKind({
  save: async () => "classic",
  release: () => {},
  savePaused: () => false,
  unflushed: () => false,
  fallbackSaved: () => {},
  tookDisk: () => {},
  tookResolution: () => false,
  keptPastReload: (tabId) => {
    const kept = keepsHeard.get(tabId);
    if (kept === undefined) return false;
    const t = readTab(tabId)!;
    t.content = kept;
    t.saved = kept;
    return true;
  },
});

beforeEach(() => {
  notes = [];
  setNotifyHandler((msg) => notes.push(msg));
  window.history.replaceState(null, "", "/?t=token&w=w-ws");
});

afterEach(() => {
  keepsHeard.clear();
  sessionHeld.clear();
  tookDisk.length = 0;
  setNotifyHandler(() => {});
  if (confirmState.open) resolveConfirm(false);
  cancelPaneMode();
  dismissConflict();
  vi.restoreAllMocks();
  window.history.replaceState(null, "", "/");
});

describe("Overwrite over a tab that holds text past its base", () => {
  test.each([
    ["document", "the dialog's Overwrite"],
    ["document", "the banner's Overwrite disk"],
    ["drawing", "the dialog's Overwrite"],
    ["drawing", "the banner's Overwrite disk"],
  ] as const)("a %s, %s: the tab keeps its text and its base, and the conflict ends", async (kind, button) => {
    const k = KINDS[kind];
    resetLayout([conflicted(kind, k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(kind, k.server));
    await BUTTONS[button](kind);

    expect(base(readTab(TAB)!)).toEqual({
      content: k.mine, saved: k.base, token: "100", version: 3, epoch: "object-1", conflicted: false, dirty: true,
    });
  });

  test.each([
    ["document", "the dialog's Overwrite"],
    ["document", "the banner's Overwrite disk"],
    ["drawing", "the dialog's Overwrite"],
    ["drawing", "the banner's Overwrite disk"],
  ] as const)("a %s, %s: a line says the server's text was written and the tab's was not", async (kind, button) => {
    const k = KINDS[kind];
    resetLayout([conflicted(kind, k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(kind, k.server));
    await BUTTONS[button](kind);

    expect(notes).toEqual([
      `Overwrite wrote the server's text to ${k.path}. This tab's unsaved changes were not written; the tab keeps them.`,
    ]);
  });

  // Guards: where the tab holds nothing past its base the answer replaces
  // both, and Reload replaces both whatever the tab held.
  test.each([
    ["document", "the dialog's Overwrite"],
    ["drawing", "the banner's Overwrite disk"],
  ] as const)("a %s that holds nothing past its base, %s: the tab takes the answer's text and base", async (kind, button) => {
    const k = KINDS[kind];
    resetLayout([conflicted(kind, k.base)]);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer(kind, k.server));
    await BUTTONS[button](kind);

    expect(base(readTab(TAB)!)).toEqual({
      content: k.server, saved: k.server, token: "2000000000", version: 4, epoch: "object-2", conflicted: false, dirty: false,
    });
  });

  test("Reload over a tab that holds text past its base takes the disk's text and base", async () => {
    const k = KINDS.document;
    resetLayout([conflicted("document", k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer("document", "the disk's"));
    dialogFor("document");
    await reloadConflictedTab();

    expect(base(readTab(TAB)!)).toEqual({
      content: "the disk's", saved: "the disk's", token: "2000000000", version: 4, epoch: "object-2", conflicted: false,
      dirty: false,
    });
  });
});

describe("an answer that replaces a buffer over a push its released session left in doubt", () => {
  // A guard: the doubt goes with the buffer the answer replaces, so the
  // tab's saves are not held for it, and nothing is said.
  test.each([
    ["the dialog's Overwrite", (kind: Kind) => BUTTONS["the dialog's Overwrite"](kind)],
    ["the banner's Overwrite disk", (_kind: Kind) => BUTTONS["the banner's Overwrite disk"]()],
    ["the dialog's Reload", async (kind: Kind) => {
      dialogFor(kind);
      await reloadConflictedTab();
    }],
  ] as const)("%s over a tab that holds nothing past its base ends the doubt", async (_button, press) => {
    resetLayout([{ ...conflicted("document", KINDS.document.base), unresolvedLivePush: true }]);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer("document", KINDS.document.server));
    await press("document");

    const t = readTab(TAB)!;
    expect({ push: t.unresolvedLivePush === true, held: isDocSavePaused(t), notes }).toEqual({
      push: false, held: false, notes: [],
    });
  });
});

describe("a resolution's caller adopts the answer on the tab the layout holds after its awaits", () => {
  test("Hybrid Nav committed while the dialog's Overwrite waits for the resolve route", async () => {
    const k = KINDS.document;
    resetLayout([conflicted("document", k.base)]);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      enterPaneMode();
      commitPaneMode();
      return answer("document", k.server);
    });
    dialogFor("document");
    await overwriteConflictedTab();

    expect(base(readTab(TAB)!)).toMatchObject({ content: k.server, saved: k.server, conflicted: false });
  });

  test("Hybrid Nav committed while the dialog's Reload waits for the resolve route", async () => {
    resetLayout([conflicted("document", KINDS.document.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      enterPaneMode();
      commitPaneMode();
      return answer("document", "the disk's");
    });
    dialogFor("document");
    await reloadConflictedTab();

    expect(base(readTab(TAB)!)).toMatchObject({ content: "the disk's", saved: "the disk's", conflicted: false });
  });

  test("Hybrid Nav committed while Reload from disk asks to confirm", async () => {
    const k = KINDS.document;
    resetLayout([conflicted("document", k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockResolvedValue(answer("document", "the disk's"));
    const reloading = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    enterPaneMode();
    commitPaneMode();
    resolveConfirm(true);
    await reloading;

    expect(base(readTab(TAB)!)).toMatchObject({ content: "the disk's", saved: "the disk's", conflicted: false });
  });
});

describe("the dialog's Reload answered while Hybrid Nav is up", () => {
  // The mode is entered while the Reload's request is out. Its draft's pane
  // holds the tab the layout holds, so the answer replaces the text the
  // person sees, and what they type next goes over it. A disk conflict's
  // Reload goes through the resolve route, which answers with the file, or
  // 404 where no session holds the path, so the file is read; a write
  // conflict's Reload reads the file.
  const RELOADS = [
    ["a disk conflict's Reload, through the resolve route", true, "answers"],
    ["a disk conflict's Reload the resolve route answers 404, by a read of the file", true, "404"],
    ["a write conflict's Reload, by a read of the file", false, "unasked"],
  ] as const;
  const CASES = RELOADS.flatMap(([how, diskConflicted, route]) => ([
    ["Enter", ""],
    ["more typed, then Enter", " more"],
  ] as const).map(([then, typed]) => [how, then, diskConflicted, route, typed] as const));

  test.each(CASES)("%s, then %s: the tab the mode shows takes the file's text at once, and the committed tab holds that text and its base, not the text the tab held before the Reload", async (_how, _then, diskConflicted, route, typed) => {
    const k = KINDS.document;
    resetLayout([{ ...conflicted("document", k.mine), diskConflicted }]);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      enterPaneMode();
      if (route === "404") throw new ApiError(404, "path has no live document or scene session");
      return answer("document", "the disk's");
    });
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      enterPaneMode();
      return { path: k.path, content: "the disk's", mtime: 2, mtime_ns: "2000000000", writable: true } as Awaited<
        ReturnType<typeof api.readStream>>;
    });
    dialogFor("document");
    conflictDialog.diskConflicted = diskConflicted;
    await reloadConflictedTab();
    const shown = (paneMode.draft!.nodes["pane-test"] as LeafNode).tabs.find((t) => t.id === TAB) as FileTab;
    const shownAtOnce = { content: shown.content, saved: shown.saved, token: shown.savedMtimeNs ?? null };
    shown.content += typed;
    commitPaneMode();

    const answered = route === "answers";
    expect({ shownAtOnce, committed: base(readTab(TAB)!) }).toEqual({
      shownAtOnce: { content: "the disk's", saved: "the disk's", token: "2000000000" },
      committed: { content: `the disk's${typed}`, saved: "the disk's", token: "2000000000", version: answered ? 4 : null,
        epoch: answered ? "object-2" : null, conflicted: false, dirty: typed !== "" },
    });
  });
});

describe("a Reload the resolve route answers 404 over a file another program deleted", () => {
  // chan-server answers 404 where no session holds the path, and where the
  // session's reload found the file gone (`disk_read_response`); the read
  // that follows finds it gone too. No session holds a conflict then.
  const RELOADS = {
    "the dialog's Reload": async (kind: Kind) => {
      dialogFor(kind);
      await reloadConflictedTab();
    },
    "Reload from disk": async () => {
      const reloading = forceReloadFromDisk(TAB);
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(true);
      await reloading;
    },
  } as const;

  test.each([
    ["document", "the dialog's Reload"],
    ["document", "Reload from disk"],
    ["drawing", "the dialog's Reload"],
    ["drawing", "Reload from disk"],
  ] as const)("a %s that no session holds, marked in conflict as its read said, then %s: the tab keeps its text, missing its file and unsaved, and the conflict ends", async (kind, reload) => {
    const k = KINDS[kind];
    resetLayout([conflicted(kind, k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "path has no live document or scene session"));
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, `io error: not found: ${k.path}`));
    await RELOADS[reload](kind);

    const t = readTab(TAB)!;
    expect({ missing: t.fileMissing !== null, content: t.content, conflicted: t.diskConflicted ?? false, dirty: isDirty(t) })
      .toEqual({ missing: true, content: k.mine, conflicted: false, dirty: true });
  });

  // A drawing's session over a file that went answers its conflict's Reload
  // 404, as the disk's read does, and says `removed` on its sockets: the
  // board's scene stays the tab's, missing its file and unsaved, so Save here
  // writes it again, as a document's does.
  test.each(["the dialog's Reload", "Reload from disk"] as const)("a drawing a live session holds in conflict, %s answered 404 over a file that went: the board's scene stays in the tab, missing its file and unsaved, with Save here", async (reload) => {
    const k = KINDS.drawing;
    resetLayout([conflicted("drawing", k.mine)]);
    sessionHeld.add(TAB);
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, `not found: ${k.path}`));
    vi.spyOn(api, "readStream").mockRejectedValue(new ApiError(404, `io error: not found: ${k.path}`));
    await RELOADS[reload]("drawing");

    const t = readTab(TAB)!;
    expect({ missing: t.fileMissing !== null, content: t.content, conflicted: t.diskConflicted ?? false, saveHere: t.unresolvedLiveSave === true })
      .toEqual({ missing: true, content: k.mine, conflicted: false, saveHere: true });
  });

  // One over a file it cannot read, or that holds no drawing, answers 409 and
  // holds its conflict still: the tab keeps the board's scene and the
  // conflict, and the status line says the Reload failed and why.
  test.each(["the dialog's Reload", "Reload from disk"] as const)("a drawing a live session holds in conflict, %s answered 409 over a file the server cannot read: the scene and the conflict stay, and the status line says why", async (reload) => {
    const k = KINDS.drawing;
    resetLayout([conflicted("drawing", k.mine)]);
    sessionHeld.add(TAB);
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(409, "scene session conflict could not be resolved"));
    const stream = vi.spyOn(api, "readStream");
    await RELOADS[reload]("drawing");

    const t = readTab(TAB)!;
    expect({ missing: t.fileMissing !== null, content: t.content, conflicted: t.diskConflicted ?? false, reads: stream.mock.calls.length,
      said: notes.some((n) => n.includes("failed") && n.includes("scene session conflict could not be resolved")) })
      .toEqual({ missing: false, content: k.mine, conflicted: true, reads: 0, said: true });
  });
});

describe("a Reload's answer over text typed while its request was out", () => {
  // The resolve route's request leaves the editor writable, where a load
  // makes it read-only, so text can reach the tab between the Reload and its
  // answer. That text is not the text the person chose to give up.
  const k = KINDS.document;
  const SINCE = `${k.mine} and typed since`;
  const NOT_APPLIED = `Reload of ${k.path} was not applied: the tab was edited while it read. The tab keeps its text.`;
  const RELOADS = [
    ["the dialog's Reload", async () => {
      dialogFor("document");
      await reloadConflictedTab();
    }],
    ["Reload from disk", async () => {
      const reloading = forceReloadFromDisk(TAB);
      await vi.waitFor(() => expect(confirmState.open).toBe(true));
      resolveConfirm(true);
      await reloading;
    }],
  ] as const;
  const seen = () => {
    const t = readTab(TAB)!;
    return { ...base(t), banner: t.externalChange === true, notes };
  };

  test.each(RELOADS)("%s: text typed while the resolve route answers stays in the tab under the base it had, the conflict ends, the banner says the file changed and the status line says the reload was not applied", async (_button, press) => {
    resetLayout([conflicted("document", k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      readTab(TAB)!.content = SINCE;
      return answer("document", "the disk's");
    });
    await press();

    expect(seen()).toEqual({
      content: SINCE, saved: k.base, token: "100", version: 3, epoch: "object-1", conflicted: false, dirty: true,
      banner: true, notes: [NOT_APPLIED],
    });
  });

  // Another writer's edit after the Reload is no edit of the person's: the
  // answer is adopted, and the session is told the tab took the disk's text
  // (`tookDisk`), so what it held for the text given up goes, and the
  // snapshot it takes then brings that writer's newer text to the tab.
  test("Reload from disk of a tab a live session holds, whose text and disk conflict the session's frames changed while the resolve route answered, with no edit of the person's: the answer is adopted and the session told", async () => {
    resetLayout([{ ...conflicted("document", k.base), diskConflicted: false }]);
    sessionHeld.add(TAB);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      // The frames name the version past the answer's (4) that another
      // writer's edit made after the Reload.
      const t = readTab(TAB)!;
      t.content = "another writer's";
      t.saved = "another writer's";
      t.authorityVersion = 5;
      t.authorityEpoch = "object-2";
      t.diskConflicted = true;
      return answer("document", "the disk's");
    });
    await forceReloadFromDisk(TAB);

    expect({ seen: seen(), told: tookDisk }).toEqual({
      seen: { content: "the disk's", saved: "the disk's", token: "2000000000", version: 4, epoch: "object-2", conflicted: false,
        dirty: false, banner: false, notes: [] },
      told: [TAB],
    });
  });

  test.each(RELOADS)("%s: a tab whose text became the answer's while the resolve route answered takes the answer", async (_button, press) => {
    resetLayout([conflicted("document", k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      readTab(TAB)!.content = "the disk's";
      return answer("document", "the disk's");
    });
    await press();

    expect(seen()).toEqual({
      content: "the disk's", saved: "the disk's", token: "2000000000", version: 4, epoch: "object-2", conflicted: false,
      dirty: false, banner: false, notes: [],
    });
  });

  test.each(RELOADS)("%s whose route finds no session to resolve: the load that reads the file instead installs nothing over text typed since the Reload was asked for", async (_button, press) => {
    resetLayout([conflicted("document", k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      readTab(TAB)!.content = SINCE;
      throw new ApiError(404, "path has no live document or scene session");
    });
    const read = vi.spyOn(api, "readStream").mockResolvedValue({ path: k.path, content: "the disk's", mtime: 2,
      mtime_ns: "2000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    await press();

    expect({ reads: read.mock.calls.length, ...seen() }).toMatchObject({
      reads: 1, content: SINCE, saved: k.base, token: "100", dirty: true, banner: true, notes: [NOT_APPLIED],
    });
  });

  test.each(RELOADS)("%s whose route finds no session to resolve, nothing typed since: the load installs the file's text", async (_button, press) => {
    resetLayout([conflicted("document", k.mine)]);
    vi.spyOn(api, "resolveSessionConflict").mockRejectedValue(new ApiError(404, "path has no live document or scene session"));
    vi.spyOn(api, "readStream").mockResolvedValue({ path: k.path, content: "the disk's", mtime: 2,
      mtime_ns: "2000000000", writable: true } as Awaited<ReturnType<typeof api.readStream>>);
    await press();

    expect(seen()).toMatchObject({ content: "the disk's", saved: "the disk's", token: "2000000000", dirty: false, notes: [] });
  });
});

// A drawing's Reload answered at a version older than another writer's change
// its session heard, with no edit of the person's since the choice: the tab
// keeps the scene its session heard and takes from the answer only the end
// of its conflict. That is the tab's adoption of the Reload all the same:
// the changed-on-disk banner ends, as an adopted answer ends it, and a clean
// tab of the path in this window takes the scene the tab ends on, as it takes
// the text of an answer the tab adopts.
describe("a drawing's Reload answered past by another writer, its session keeping the scene it heard", () => {
  test("the banner ends, and a clean sibling tab of the path takes the kept scene", async () => {
    const k = KINDS.drawing;
    const KEPT = scene("the scene the session heard");
    resetLayout([
      { ...conflicted("drawing", k.base), authorityEpoch: null, externalChange: true },
      fileTab({ id: "sibling", path: k.path, fileKind: "text", mode: "source", content: k.base, saved: k.base }),
    ]);
    keepsHeard.set(TAB, KEPT);
    vi.spyOn(api, "resolveSessionConflict").mockImplementation(async () => {
      // The session heard another writer's change past the Reload's version.
      readTab(TAB)!.authorityVersion = 5;
      return { ...answer("drawing", scene("the disk's")), authority_epoch: null };
    });
    const reloading = forceReloadFromDisk(TAB);
    await vi.waitFor(() => expect(confirmState.open).toBe(true));
    resolveConfirm(true);
    await reloading;

    const t = readTab(TAB)!;
    expect({ content: t.content, version: t.authorityVersion, banner: t.externalChange === true, conflicted: t.diskConflicted,
      sibling: readTab("sibling")!.content, notes }).toEqual({
      content: KEPT, version: 5, banner: false, conflicted: false, sibling: KEPT, notes: [],
    });
  });
});
