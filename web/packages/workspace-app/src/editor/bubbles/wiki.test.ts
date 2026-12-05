// @vitest-environment jsdom
//
// The wiki link bubble: `[[query` lists the graph's link targets (files and
// headings) beside workspace paths completed from the file tree, `#` switches
// to a target's headings and `^` to its blocks, and a commit writes relative
// markdown, or a wiki link in a file that already uses them. Inside an
// existing `[label](url)` slot it searches the URL's basename, fills the slot
// with a bare path, and offers to open the link already there. A block
// picked without an anchor gets one written into its file first, a write
// that carries the token and the text the bubble read.

import { EditorState } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";
vi.mock("../../state/store.svelte", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../state/store.svelte")>();
  return { ...actual, openGraphFromLink: vi.fn(() => true) };
});
import { api } from "../../api/client";
import { openGraphFromLink } from "../../state/store.svelte";
import type { LinkTarget, TreeEntry } from "../../api/types";
import { openWikiBubble, type WikiBubbleOpts } from "./wiki";
import { json, recordRequests, stopRecordingRequests, type RecordedRequest } from "../../__tests__/fetch";
import { serveMeta } from "../../__tests__/standalone";

// Node's WebCrypto and hash, typed here: the package declares no types for
// Node's modules, and jsdom's `crypto` has no `subtle`.
const { createHash, webcrypto } = await vi.importActual<{
  createHash(algorithm: string): { update(text: string, encoding: string): { digest(encoding: string): string } };
  webcrypto: Crypto;
}>("node:crypto");

// CodeMirror measures text ranges to place the bubble; jsdom has no layout.
Range.prototype.getClientRects = () => [] as unknown as DOMRectList;
Range.prototype.getBoundingClientRect = () => new DOMRect();

function target(path: string, over: Partial<LinkTarget> = {}): LinkTarget {
  return { kind: "File", path, title: null, heading: null, anchor: null, level: null, mtime: 1, ...over };
}

function entry(path: string): TreeEntry {
  return { path, is_dir: false, mtime: 1, size: 1 } as TreeEntry;
}

let views: EditorView[] = [];
let handles: ReturnType<typeof openWikiBubble>[] = [];

beforeEach(() => {
  vi.spyOn(api, "linkTargets").mockResolvedValue([]);
  vi.spyOn(api, "list").mockResolvedValue([]);
});

afterEach(() => {
  for (const handle of handles.splice(0)) handle.dismiss();
  for (const view of views.splice(0)) view.destroy();
  document.body.innerHTML = "";
  vi.restoreAllMocks();
  vi.useRealTimers();
});

/// Open the bubble over `doc`, triggered by the text from `start` to the end.
function open(doc: string, start: number, over: Partial<WikiBubbleOpts> = {}) {
  const parent = document.createElement("div");
  document.body.append(parent);
  const view = new EditorView({ state: EditorState.create({ doc }), parent });
  views.push(view);
  const handle = openWikiBubble({
    view,
    triggerStart: start,
    triggerEnd: doc.length,
    initialQuery: doc.slice(start).replace(/^\[\[/, ""),
    fromPath: "notes/here.md",
    onDismiss: () => {},
    ...over,
  });
  handles.push(handle);
  const key = (key: string, init: KeyboardEventInit = {}) =>
    handle.handleKey(new KeyboardEvent("keydown", { key, ...init }));
  return { view, handle, key };
}

function rows(): string[] {
  return [...document.querySelectorAll(".md-bubble-row")].map((row) => row.textContent ?? "");
}

function selectedRow(): number {
  return [...document.querySelectorAll(".md-bubble-row")].findIndex((row) =>
    row.classList.contains("md-bubble-row-selected"),
  );
}

describe("the link-target search", () => {
  test("is a GET of /api/link-targets with the query and a limit", async () => {
    vi.mocked(api.linkTargets).mockRestore();
    const hits = [target("notes/other.md")];
    const requests = recordRequests(() => json(hits));
    try {
      await expect(api.linkTargets("oth", 5)).resolves.toEqual(hits);
    } finally {
      stopRecordingRequests();
    }
    expect(requests).toMatchObject([{ method: "GET", path: "/api/link-targets" }]);
    expect(Object.fromEntries(requests[0]!.query)).toMatchObject({ q: "oth", limit: "5" });
  });
});

describe("the file picker", () => {
  test("lists the graph's link targets for the query, five at a time", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([
      target("notes/other.md", { title: "Other" }),
      target("notes/other.md", { kind: "Heading", heading: "Intro", anchor: "intro", level: 2 }),
    ]);
    open("see [[oth", 4);

    await vi.waitFor(() => expect(rows()).toEqual(["Other - notes/other.md", "H2Intro notes/other.md"]));
    expect(api.linkTargets).toHaveBeenCalledWith("oth", 5);
  });

  test("completes workspace paths beside the names, once per file", async () => {
    vi.mocked(api.list).mockResolvedValue([entry("docs/a.md"), entry("docs/b.md"), entry("notes/n.md")]);
    vi.mocked(api.linkTargets).mockResolvedValue([target("docs/a.md")]);
    open("[[docs/", 0);

    await vi.waitFor(() => expect(rows()).toEqual(["docs/a.md", "PATHdocs/b.md"]));
  });

  test("keeps the selection on a path row when the named results arrive after it", async () => {
    let answer: (hits: LinkTarget[]) => void = () => {};
    vi.mocked(api.linkTargets).mockReturnValue(new Promise((resolve) => (answer = resolve)));
    vi.mocked(api.list).mockResolvedValue([entry("docs/a.md"), entry("docs/b.md")]);
    const { key } = open("[[docs/", 0);
    await vi.waitFor(() => expect(rows()).toHaveLength(2));
    key("ArrowDown");
    answer([target("notes/docs.md")]);

    await vi.waitFor(() => expect(rows()).toHaveLength(3));
    expect(selectedRow()).toBe(1);
  });

  test("a pick writes a relative markdown link from the file being edited", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([target("notes/other.md")]);
    const { view, key } = open("see [[oth", 4);
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    key("Enter");

    expect(view.state.doc.toString()).toBe("see [other](./other.md)");
  });

  test("a heading pick links to its anchor", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([
      target("docs/a b.md", { kind: "Heading", heading: "Intro", anchor: "intro", level: 2 }),
    ]);
    const { view, key } = open("see [[intr", 4);
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    key("Enter");

    expect(view.state.doc.toString()).toBe("see [a b](../docs/a%20b.md#intro)");
  });

  test("a file that already uses wiki links gets a wiki link", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([
      target("notes/other.md", { kind: "Heading", heading: "Intro", anchor: "intro", level: 2 }),
    ]);
    const doc = "[[old]] see [[intr";
    const { view, key } = open(doc, doc.indexOf("[[intr"));
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    key("Enter");

    expect(view.state.doc.toString()).toBe("[[old]] see [[notes/other.md#intro]]");
  });
});

describe("the heading and block pickers", () => {
  test("# lists the target's headings and links to the one picked", async () => {
    vi.spyOn(api, "headings").mockResolvedValue([
      { level: 1, text: "Other", anchor: "other" },
      { level: 2, text: "Intro", anchor: "intro" },
    ] as never);
    const { view, key } = open("see [[notes/other.md#int", 4);

    await vi.waitFor(() => expect(rows()).toEqual(["H2Intro"]));
    expect(api.headings).toHaveBeenCalledWith("notes/other.md");
    key("Enter");
    expect(view.state.doc.toString()).toBe("see [other](./other.md#intro)");
  });

  test("^ lists the target's blocks and anchors the one picked before linking it", async () => {
    vi.spyOn(api, "read").mockResolvedValue({
      path: "notes/other.md",
      content: "First paragraph.\n\nSecond paragraph.\n",
      mtime: 1,
      mtime_ns: "1",
      authority_version: 1,
    } as never);
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2 } as never);
    const { view, key } = open("see [[notes/other.md^Second", 4);

    await vi.waitFor(() => expect(rows()).toEqual(["BLKSecond paragraph."]));
    key("Enter");

    await vi.waitFor(() => expect(view.state.doc.toString()).toMatch(/^see \[other\]\(\.\/other\.md#\^[\w-]+\)$/));
    const id = /#\^([\w-]+)\)$/.exec(view.state.doc.toString())![1];
    expect(write).toHaveBeenCalledWith(
      "notes/other.md",
      `First paragraph.\n\nSecond paragraph. ^${id}\n`,
      "1",
      1,
      1,
      "First paragraph.\n\nSecond paragraph.\n",
    );
  });
});

describe("the block anchor's write names the session object its read named", () => {
  test("the id read with the version is echoed with it", async () => {
    vi.spyOn(api, "read").mockResolvedValue({
      path: "notes/other.md",
      content: "First paragraph.\n\nSecond paragraph.\n",
      mtime: 1,
      mtime_ns: "1",
      authority_version: 1,
      authority_epoch: "object-1",
    } as never);
    const write = vi.spyOn(api, "write").mockResolvedValue({ mtime: 2 } as never);
    const { view, key } = open("see [[notes/other.md^Second", 4);

    await vi.waitFor(() => expect(rows()).toEqual(["BLKSecond paragraph."]));
    key("Enter");

    await vi.waitFor(() => expect(view.state.doc.toString()).toMatch(/^see \[other\]\(\.\/other\.md#\^[\w-]+\)$/));
    const id = /#\^([\w-]+)\)$/.exec(view.state.doc.toString())![1];
    expect(write.mock.calls).toEqual([[
      "notes/other.md",
      `First paragraph.\n\nSecond paragraph. ^${id}\n`,
      "1",
      1,
      1,
      "First paragraph.\n\nSecond paragraph.\n",
      "object-1",
    ]]);
  });
});

describe("the block anchor's write, as the request it sends", () => {
  const LOADED = "First paragraph.\n\nSecond paragraph.\n";

  afterEach(() => {
    stopRecordingRequests();
    vi.unstubAllGlobals();
    serveMeta("chan-files", false);
    window.history.replaceState(null, "", "/");
  });

  /// Pick the target's second paragraph over a server that holds `LOADED`
  /// under token 1, and return the writes the pick sent.
  async function anchorWrites(): Promise<{ path: string; token: string | null; sha: string | null; body: unknown }[]> {
    vi.stubGlobal("crypto", webcrypto);
    const requests: RecordedRequest[] = recordRequests((request) =>
      request.method === "GET"
        ? json({ path: "notes/other.md", content: LOADED, mtime: 1, mtime_ns: "1", writable: true })
        : json({ mtime: 2, mtime_ns: "2" }),
    );
    const { view, key } = open("see [[notes/other.md^Second", 4);
    await vi.waitFor(() => expect(rows()).toEqual(["BLKSecond paragraph."]));
    key("Enter");
    await vi.waitFor(() => expect(view.state.doc.toString()).toMatch(/^see \[other\]\(\.\/other\.md#\^[\w-]+\)$/));
    const id = /#\^([\w-]+)\)$/.exec(view.state.doc.toString())![1];
    return requests
      .filter((request) => request.method === "PUT")
      .map((put) => ({
        path: put.path,
        token: put.query.get("expected_mtime_ns"),
        sha: put.query.get("expected_sha256"),
        body: put.body === `First paragraph.\n\nSecond paragraph. ^${id}\n` ? "the anchored text" : put.body,
      }));
  }

  test("on the standalone Files surface names the hash of the text the bubble read", async () => {
    serveMeta("chan-files", true);
    window.history.replaceState(null, "", "/?t=token&w=w-files&kind=terminal");

    expect(await anchorWrites()).toEqual([
      {
        path: "/api/fs/notes/other.md",
        token: "1",
        sha: createHash("sha256").update(LOADED, "utf8").digest("hex"),
        body: "the anchored text",
      },
    ]);
  });

  test("in a workspace window names no hash", async () => {
    window.history.replaceState(null, "", "/?t=token&w=w-ws");

    expect(await anchorWrites()).toEqual([
      { path: "/api/fs/notes/other.md", token: "1", sha: null, body: "the anchored text" },
    ]);
  });
});

describe("inside an existing link's URL", () => {
  const doc = "see [x](../../team-x/bootstrap.md#setup)";
  const start = doc.indexOf("../");

  test("searches the linked file's basename, not the verbatim path", async () => {
    open(doc, start, { templateMode: "raw", initialQuery: doc.slice(start, -1) });

    await vi.waitFor(() => expect(api.linkTargets).toHaveBeenCalledWith("bootstrap.md", 5));
  });

  test("a pick fills the slot with a bare relative path", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([target("notes/other.md")]);
    const slot = "see [x](old.md";
    const at = slot.indexOf("old.md");
    const { view, key } = open(slot, at, { templateMode: "raw", initialQuery: "old.md" });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    key("Enter");

    expect(view.state.doc.toString()).toBe("see [x](./other.md");
  });

  test.each(["raw", "code"] as const)("encodes a filename containing spaces in a %s slot", async (templateMode) => {
    vi.mocked(api.linkTargets).mockResolvedValue([target("notes/My Photo.md")]);
    const slot = templateMode === "raw" ? "see [x](old.md)" : "see `old.md`";
    const { view, key } = open(slot, slot.indexOf("old.md"), {
      templateMode, initialQuery: "old.md", triggerEnd: slot.length - 1,
    });
    await vi.waitFor(() => expect(rows()).toHaveLength(1));
    key("Enter");

    expect(view.state.doc.toString()).toBe(templateMode === "raw"
      ? "see [x](./My%20Photo.md)"
      : "see `./My%20Photo.md`");
  });

  test("offers to open the link already there, and opening it leaves the text alone", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([target("notes/other.md")]);
    const onOpenLink = vi.fn();
    const slot = "see [x](other.md#intro";
    const at = slot.indexOf("other.md");
    const { view, key } = open(slot, at, { templateMode: "raw", initialQuery: "other.md#intro", onOpenLink });
    await vi.waitFor(() => expect(rows()).toEqual(["OPENother.md#intro", "notes/other.md"]));
    key("Enter");

    expect(onOpenLink).toHaveBeenCalledWith("notes/other.md", "intro");
    expect(view.state.doc.toString()).toBe(slot);
  });

  test("Mod+Enter opens the selected row instead of filling the slot", async () => {
    vi.mocked(api.linkTargets).mockResolvedValue([target("notes/other.md")]);
    const onOpenLink = vi.fn();
    const slot = "see [x](other.md";
    const at = slot.indexOf("other.md");
    const { view, key } = open(slot, at, { templateMode: "raw", initialQuery: "other.md", onOpenLink });
    await vi.waitFor(() => expect(rows()).toHaveLength(2));
    key("ArrowDown");
    key("Enter", { ctrlKey: true });

    expect(onOpenLink).toHaveBeenCalledWith("notes/other.md", null);
    expect(view.state.doc.toString()).toBe(slot);
  });
});

describe("external URL rows", () => {
  const urls = ["https://chan.app", "mailto:a@example.com", "tel:+15551212"];

  test.each(urls)("%s has only an OPEN row, and Enter opens once", async (url) => {
    vi.mocked(api.linkTargets).mockResolvedValue([target("notes/other.md")]);
    vi.mocked(api.list).mockResolvedValue([entry(url)]);
    const browser = vi.spyOn(window, "open").mockReturnValue(null);
    const doc = `[x](${url})`;
    const { key } = open(doc, doc.indexOf(url), { triggerEnd: doc.length - 1, initialQuery: url, templateMode: "raw", onOpenLink: vi.fn() });
    await vi.waitFor(() => expect(rows()).toEqual([`OPEN${url}`]));
    expect(browser).not.toHaveBeenCalled();
    key("Enter");
    expect(browser).toHaveBeenCalledExactlyOnceWith(url, "_blank", "noopener,noreferrer");
  });

  test.each([{ metaKey: true }, { ctrlKey: true }])("modifier Enter opens the URL once", (modifier) => {
    const browser = vi.spyOn(window, "open").mockReturnValue(null);
    const url = "https://chan.app";
    const doc = `[x](${url})`;
    const { key } = open(doc, doc.indexOf(url), { triggerEnd: doc.length - 1, initialQuery: url, templateMode: "raw", onOpenLink: vi.fn() });
    key("Enter", modifier);
    expect(browser).toHaveBeenCalledExactlyOnceWith(url, "_blank", "noopener,noreferrer");
  });

  test("clicking the row opens a graph link once", () => {
    const url = "chan://graph?s=one";
    const doc = `[x](${url})`;
    open(doc, doc.indexOf(url), { triggerEnd: doc.length - 1, initialQuery: url, templateMode: "raw", onOpenLink: vi.fn() });
    expect(rows()).toEqual([`OPEN${url}`]);
    const row = document.querySelector(".md-bubble-row")!;
    row.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true }));
    expect(openGraphFromLink).toHaveBeenCalledExactlyOnceWith(url);
  });

  test("the copy button copies the URL without opening it", async () => {
    const url = "https://chan.app";
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    const browser = vi.spyOn(window, "open").mockReturnValue(null);
    const doc = `[x](${url})`;
    open(doc, doc.indexOf(url), { triggerEnd: doc.length - 1, initialQuery: url, templateMode: "raw", onOpenLink: vi.fn() });
    const copy = document.querySelector<HTMLButtonElement>(".md-bubble-row .copy-btn");
    expect(copy?.querySelector("svg")).toBeTruthy();
    copy!.dispatchEvent(new MouseEvent("mousedown", { bubbles: true, cancelable: true }));
    copy!.click();
    await vi.waitFor(() => expect(writeText).toHaveBeenCalledExactlyOnceWith(url));
    expect(browser).not.toHaveBeenCalled();
  });

  test("an external row does not ask the file index or tree for candidates", async () => {
    vi.useFakeTimers();
    const url = "https://chan.app";
    const doc = `[x](${url})`;
    open(doc, doc.indexOf(url), { triggerEnd: doc.length - 1, initialQuery: url, templateMode: "raw", onOpenLink: vi.fn() });
    await vi.advanceTimersByTimeAsync(80);
    expect(rows()).toEqual([`OPEN${url}`]);
    expect(api.linkTargets).not.toHaveBeenCalled();
    expect(api.list).not.toHaveBeenCalled();
  });
});

describe("a search that fails", () => {
  test("takes the earlier rows off the list and says so", async () => {
    vi.mocked(api.linkTargets).mockResolvedValueOnce([target("notes/other.md", { title: "Other" })]);
    const { handle } = open("see [[oth", 4);
    await vi.waitFor(() => expect(rows()).toEqual(["Other - notes/other.md"]));
    vi.mocked(api.linkTargets).mockRejectedValueOnce(new Error("offline"));
    handle.setQuery("othe");
    await vi.waitFor(() =>
      expect(document.querySelector(".md-wiki-bubble .md-bubble-status")?.textContent).toBe(
        "Search failed: offline",
      ),
    );
    expect(rows()).toEqual([]);
  });
});
