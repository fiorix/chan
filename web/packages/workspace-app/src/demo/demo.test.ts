import { describe, expect, test } from "vitest";
import type {
  FileResponse,
  GraphView,
  MoveResponse,
  TreeEntry,
  WorkspaceInfo,
} from "../api/types";
import type { MockWorkspaceData } from "./data";
import { DemoGraph, parseMarkdown } from "./graph";
import { MockReports } from "./report";
import { createDemoFetch } from "./router";
import { MockWorkspaceStore } from "./store";
import { applyUpload, createDemoUploadXhr } from "./upload";

const A_MD = [
  "# Alpha",
  "",
  "See [[README]] and [design](../design.md#goals) plus [[missing-note]].",
  "Tagged #demo and #web/ui, mentions @@Alex.",
  "",
  "## Usage",
  "```",
  "#not-a-tag [[not-a-link]]",
  "```",
].join("\n");

function fixture(): MockWorkspaceData {
  return {
    metadata: {
      workspaceRoot: "demo",
      label: "demo",
      generatedAt: 1_700_000_000_000,
      fileCount: 4,
      textCount: 4,
    },
    files: [
      { path: "README.md", kind: "document", size: 5, mtime: 100, content: "hello" },
      { path: "design.md", kind: "document", size: 5, mtime: 100, content: "specs" },
      { path: "docs/a.md", kind: "document", size: A_MD.length, mtime: 100, content: A_MD },
      { path: "src/main.rs", kind: "text", size: 4, mtime: 100, content: "fn()" },
      { path: "src/util.rs", kind: "text", size: 4, mtime: 100, content: "fn()" },
    ],
    reports: {
      files: [
        { path: "src/main.rs", language: "Rust", code: 40, comments: 8, blanks: 6, complexity: 5, bytes: 900, mtime: null },
        { path: "src/util.rs", language: "Rust", code: 60, comments: 2, blanks: 4, complexity: 7, bytes: 700, mtime: null },
        { path: "docs/a.md", language: "Markdown", code: 10, comments: 0, blanks: 3, complexity: 0, bytes: 120, mtime: null },
      ],
    },
  };
}

function demoFetch(store: MockWorkspaceStore, data?: MockWorkspaceData) {
  return createDemoFetch(store, new DemoGraph(store), new MockReports(data?.reports?.files ?? []));
}

describe("MockWorkspaceStore", () => {
  test("lists root: directories first, then files, sorted", () => {
    const s = new MockWorkspaceStore(fixture());
    const names = s.list("").map((e: TreeEntry) => `${e.is_dir ? "d:" : "f:"}${e.path}`);
    expect(names).toEqual(["d:docs", "d:src", "f:design.md", "f:README.md"]);
  });

  test("lists a subdirectory", () => {
    const s = new MockWorkspaceStore(fixture());
    expect(s.list("docs").map((e) => e.path)).toEqual(["docs/a.md"]);
  });

  test("reads a file and returns null for missing", () => {
    const s = new MockWorkspaceStore(fixture());
    expect(s.read("README.md")?.content).toBe("hello");
    expect(s.read("nope.md")).toBeNull();
  });

  test("write is in-memory and readable back", () => {
    const s = new MockWorkspaceStore(fixture());
    s.write("README.md", "changed");
    expect(s.read("README.md")?.content).toBe("changed");
  });

  test("create adds a new file that lists and reads", () => {
    const s = new MockWorkspaceStore(fixture());
    s.create("docs/new.md", false, "n");
    expect(s.list("docs").map((e) => e.path).sort()).toEqual(["docs/a.md", "docs/new.md"]);
    expect(s.read("docs/new.md")?.content).toBe("n");
  });

  test("remove drops a file", () => {
    const s = new MockWorkspaceStore(fixture());
    s.remove("docs/a.md");
    expect(s.read("docs/a.md")).toBeNull();
    expect(s.list("").some((e) => e.path === "docs")).toBe(false);
  });

  test("move renames a file and reports it", () => {
    const s = new MockWorkspaceStore(fixture());
    const res: MoveResponse = s.move("README.md", "READ.md");
    expect(res.renamed).toEqual([["README.md", "READ.md"]]);
    expect(s.read("READ.md")?.content).toBe("hello");
    expect(s.read("README.md")).toBeNull();
  });

  test("move renames a whole directory subtree", () => {
    const s = new MockWorkspaceStore(fixture());
    s.move("docs", "documentation");
    expect(s.read("documentation/a.md")?.content).toBe(A_MD);
    expect(s.read("docs/a.md")).toBeNull();
  });

  test("an empty folder survives a later mutation until it is moved or removed", () => {
    const st = new MockWorkspaceStore(fixture());
    st.create("empty", true);
    st.create("docs/new.md", false, "x");
    expect(st.isDir("empty")).toBe(true);
    expect(st.list("").map((e) => e.path)).toContain("empty");

    st.move("empty", "kept");
    st.write("docs/other.md", "y");
    expect(st.isDir("empty")).toBe(false);
    expect(st.list("").map((e) => e.path)).toContain("kept");

    st.remove("kept");
    st.create("docs/last.md", false, "z");
    expect(st.isDir("kept")).toBe(false);
    expect(st.list("").map((e) => e.path)).not.toContain("kept");
  });

  test("session is in-memory per window", () => {
    const s = new MockWorkspaceStore(fixture());
    expect(s.getSession("w1")).toBeNull();
    s.putSession("w1", { layout: 1 });
    expect(s.getSession("w1")).toEqual({ layout: 1 });
    s.deleteSession("w1");
    expect(s.getSession("w1")).toBeNull();
  });
});

describe("createDemoFetch router", () => {
  const store = () => new MockWorkspaceStore(fixture());

  test("GET /api/workspace returns WorkspaceInfo with demo preferences", async () => {
    const f = demoFetch(store());
    const info = (await (await f("/api/workspace")).json()) as WorkspaceInfo;
    expect(info.root).toBe("demo");
    // No folder of the workspace is the drafts folder, so none is named.
    expect(info).not.toHaveProperty("drafts_dir");
    expect(info.preferences).not.toHaveProperty("attachments_dir");
    expect(info.preferences.terminal.default_term).toBe("xterm-256color");
  });

  test("GET /api/config then PATCH round-trips a preference", async () => {
    const f = demoFetch(store());
    const cfg = (await (await f("/api/config")).json()) as {
      revision: number;
      preferences: { theme: string };
    };
    const patched = (await (
      await f("/api/config", {
        method: "PATCH",
        body: JSON.stringify({
          expected_revision: cfg.revision,
          preferences: { theme: "light" },
        }),
      })
    ).json()) as { revision: number; preferences: { theme: string } };
    expect(patched.revision).toBe(cfg.revision + 1);
    expect(patched.preferences.theme).toBe("light");
  });

  test("GET /api/fs lists root and ?dir lists a subdir", async () => {
    const f = demoFetch(store());
    const root = (await (await f("/api/fs")).json()) as TreeEntry[];
    expect(root.map((e) => e.path)).toContain("README.md");
    const docs = (await (await f("/api/fs?dir=docs")).json()) as TreeEntry[];
    expect(docs.map((e) => e.path)).toEqual(["docs/a.md"]);
  });

  test("GET /api/fs/<path> reads content; missing is 404", async () => {
    const f = demoFetch(store());
    const ok = await f("/api/fs/README.md");
    expect(ok.status).toBe(200);
    expect(((await ok.json()) as FileResponse).content).toBe("hello");
    expect((await f("/api/fs/missing.md")).status).toBe(404);
  });

  test("PUT /api/fs/<path> writes and DELETE removes", async () => {
    const st = store();
    const f = demoFetch(st);
    await f("/api/fs/README.md", { method: "PUT", body: "x" });
    expect(st.read("README.md")?.content).toBe("x");
    const del = await f("/api/fs/README.md", { method: "DELETE" });
    expect(del.status).toBe(204);
    expect(st.read("README.md")).toBeNull();
  });

  test("POST /api/fs/transfer is not consumed by the file wildcard", async () => {
    const st = store();
    const f = demoFetch(st);
    const response = await f("/api/fs/transfer", {
      method: "POST",
      body: JSON.stringify({ op: "move", sources: ["docs/a.md"], dest_dir: "" }),
    });

    expect(response.status).toBe(200);
    expect(st.read("a.md")?.content).toBe(A_MD);
    expect(st.read("docs/a.md")).toBeNull();
  });

  test("a transfer answers a move and a copy with from/to pairs", async () => {
    for (const op of ["move", "copy"]) {
      const f = demoFetch(store());
      const response = await f("/api/fs/transfer", {
        method: "POST",
        body: JSON.stringify({ op, sources: ["docs/a.md"], dest_dir: "" }),
      });
      expect(await response.json(), op).toEqual({
        moved: [{ from: "docs/a.md", to: "a.md" }],
        skipped: [],
        conflicts: [],
      });
    }
  });

  test("a copy writes the destination, indexes it and keeps the source", async () => {
    const st = store();
    const f = demoFetch(st);
    await f("/api/fs/transfer", {
      method: "POST",
      body: JSON.stringify({ op: "copy", sources: ["docs/a.md", "src"], dest_dir: "docs" }),
    });
    await f("/api/fs/transfer", {
      method: "POST",
      body: JSON.stringify({ op: "copy", sources: ["docs/a.md"], dest_dir: "" }),
    });

    expect(st.read("a.md")?.content).toBe(A_MD);
    expect(st.read("docs/a.md")?.content).toBe(A_MD);
    expect(st.read("docs/src/main.rs")?.content).toBe("fn()");
    expect(st.read("src/main.rs")?.content).toBe("fn()");
    const headings = await (await f("/api/headings/a.md")).json();
    expect(headings.length).toBeGreaterThan(0);
    expect(headings).toEqual(await (await f("/api/headings/docs/a.md")).json());
  });

  test("streaming read emits meta/chunk/done NDJSON", async () => {
    const f = demoFetch(store());
    const body = await (await f("/api/fs/README.md?stream=1")).text();
    const events = body.trim().split("\n").map((l) => JSON.parse(l));
    expect(events.map((e) => e.type)).toEqual(["meta", "chunk", "done"]);
    expect(events[0]).toMatchObject({
      authority_version: null,
      disk_conflicted: false,
    });
    expect(events[1].content).toBe("hello");
  });

  test("a streamed read's size and chunk count the file's UTF-8 bytes, as the server's do", async () => {
    // Two and three bytes per character in UTF-8, one unit each in UTF-16.
    const content = `caf${String.fromCharCode(0xe9)} ${String.fromCharCode(0x2713)}\n`;
    const bytes = new TextEncoder().encode(content).length;
    const data = fixture();
    data.files.push({ path: "accents.md", kind: "document", size: bytes, mtime: 100, content });
    const st = new MockWorkspaceStore(data);
    const body = await (await demoFetch(st, data)("/api/fs/accents.md?stream=1")).text();
    const events = body.trim().split("\n").map((l) => JSON.parse(l));
    expect({ size: events[0].size, bytes: events[1].bytes, content: events[1].content }).toEqual({ size: bytes, bytes, content });
  });

  test("GET /api/session is 204 until PUT, then returns the payload", async () => {
    const f = demoFetch(store());
    expect((await f("/api/session?w=default")).status).toBe(204);
    await f("/api/session?w=default", { method: "PUT", body: JSON.stringify({ a: 1 }) });
    expect(await (await f("/api/session?w=default")).json()).toEqual({ a: 1 });
  });

  // The drafts are kept outside the workspace store, as the server keeps
  // them outside the workspace: a request names a draft's file by its root,
  // its path and the id of the draft's lifetime.
  type Created = { path: string; name: string; primary: { root: string; path: string; draft_id: string } };
  const newDraft = async (f: ReturnType<typeof demoFetch>) => {
    const draft = (await (await f("/api/drafts/new", { method: "POST" })).json()) as Created;
    expect(draft.primary, "a new draft is answered with its tagged primary").toMatchObject({ root: "draft" });
    return draft;
  };
  const tag = (draft: Created) => `root=draft&draft_id=${draft.primary.draft_id}`;
  const post = (f: ReturnType<typeof demoFetch>, route: string, body: unknown) =>
    f(route, { method: "POST", body: JSON.stringify(body) });
  const png = (name: string) => new File([new Uint8Array([9, 9])], name, { type: "image/png" });
  const attach = async (f: ReturnType<typeof demoFetch>, draft: Created, name: string) => {
    const form = new FormData();
    form.append("file", png(name));
    form.append("root", "draft");
    form.append("dir", draft.name);
    form.append("draft_id", draft.primary.draft_id);
    return f("/api/attachments", { method: "POST", body: form });
  };

  test("POST /api/drafts/new answers the draft's tagged primary and writes nothing into the workspace", async () => {
    const st = store();
    const before = st.entries().map((e) => e.path);
    const draft = await newDraft(demoFetch(st));

    expect(draft.name).toBe("untitled-1");
    expect(draft.path).toBe("untitled-1/draft.md");
    expect(draft.primary).toEqual({ root: "draft", path: "untitled-1/draft.md", draft_id: expect.any(String) });
    expect(st.entries().map((e) => e.path)).toEqual(before);
    expect(st.list("").map((e) => e.path)).not.toContain(".Drafts");
  });

  test("a draft's file is read and written by its tag, apart from a workspace file at the same path", async () => {
    const st = store();
    const f = demoFetch(st);
    const draft = await newDraft(f);
    st.create(draft.path, false, "the workspace's own");

    const wrote = await f(`/api/fs/${draft.path}?${tag(draft)}`, { method: "PUT", body: "the draft's" });
    expect(wrote.status).toBe(200);

    expect(((await (await f(`/api/fs/${draft.path}?${tag(draft)}`)).json()) as FileResponse).content).toBe("the draft's");
    expect(((await (await f(`/api/fs/${draft.path}`)).json()) as FileResponse).content).toBe("the workspace's own");
  });

  test("a request with the id of another lifetime is answered stale, by code, and changes nothing", async () => {
    const f = demoFetch(store());
    const draft = await newDraft(f);

    const res = await f(`/api/fs/${draft.path}?root=draft&draft_id=gone`, { method: "PUT", body: "late" });

    expect(res.status).toBe(409);
    expect(await res.json()).toMatchObject({ code: "draft_stale", name: "untitled-1" });
    expect(((await (await f(`/api/fs/${draft.path}?${tag(draft)}`)).json()) as FileResponse).content).toBe("");
  });

  test("a delete refuses a draft tag, and a path holding U+0000 names no file of either root", async () => {
    const st = store();
    const f = demoFetch(st);
    const draft = await newDraft(f);
    st.create(draft.path, false, "kept");

    expect((await f(`/api/fs/${draft.path}?${tag(draft)}`, { method: "DELETE" })).status).toBe(400);
    expect(st.read(draft.path)?.content).toBe("kept");
    expect((await f("/api/fs/%00life%3Auntitled-1/draft.md", { method: "PUT", body: "x" })).status).toBe(400);
    expect((await f("/api/fs/%00life%3Auntitled-1/draft.md")).status).toBe(400);
  });

  test("GET /api/drafts lists each draft by its primary and says which hold more than it", async () => {
    const f = demoFetch(store());
    const plain = await newDraft(f);
    const withImage = await newDraft(f);
    await attach(f, withImage, "shot.png");

    expect(await (await f("/api/drafts")).json()).toEqual({
      drafts: [
        { name: "untitled-1", primary: plain.primary, has_attachments: false, busy: false },
        { name: "untitled-2", primary: withImage.primary, has_attachments: true, busy: false },
      ],
      warnings: [],
    });
  });

  test("an image attached to a draft lands in the draft and is named by the draft's identity", async () => {
    const st = store();
    const f = demoFetch(st);
    const draft = await newDraft(f);

    const res = await attach(f, draft, "shot.png");

    expect(await res.json()).toEqual({ root: "draft", path: "untitled-1/shot.png", draft_id: draft.primary.draft_id });
    expect(st.get("untitled-1/shot.png")).toBeUndefined();
    const inspected = await post(f, "/api/drafts/inspect", { source: draft.primary });
    expect(await inspected.json()).toMatchObject({ name: "untitled-1", file_count: 2, has_attachments: true, primary: draft.primary });
  });

  test("discarding a draft ends its lifetime", async () => {
    const f = demoFetch(store());
    const draft = await newDraft(f);

    expect((await post(f, "/api/drafts/discard", { source: draft.primary })).status).toBe(204);

    expect(((await (await f("/api/drafts")).json()) as { drafts: unknown[] }).drafts).toEqual([]);
    expect((await f(`/api/fs/${draft.path}?${tag(draft)}`)).status).toBe(409);
  });

  test("a draft is outside the graph until promoted; a lone draft becomes the target file", async () => {
    const st = store();
    const graph = new DemoGraph(st);
    const f = createDemoFetch(st, graph, new MockReports([]));
    const draft = await newDraft(f);
    await f(`/api/fs/${draft.path}?${tag(draft)}`, { method: "PUT", body: "# Draft heading\n" });
    expect(graph.headings(draft.path)).toEqual([]);

    const res = await post(f, "/api/drafts/promote", { source: draft.primary, target: "docs/promoted.md" });

    expect(await res.json()).toEqual({
      path: "docs/promoted.md",
      name: "untitled-1",
      mode: "file",
      primary: { root: "workspace", path: "docs/promoted.md" },
      target: "docs/promoted.md",
    });
    expect(st.read("docs/promoted.md")?.content).toBe("# Draft heading\n");
    expect(graph.headings("docs/promoted.md")).toHaveLength(1);
    expect((await f(`/api/fs/${draft.path}?${tag(draft)}`)).status).toBe(409);
  });

  test("a draft with an image goes whole into the folder named after the chosen file's stem", async () => {
    const st = store();
    const f = demoFetch(st);
    const draft = await newDraft(f);
    await attach(f, draft, "shot.png");

    const res = await post(f, "/api/drafts/promote", { source: draft.primary, target: "docs/report.md" });

    expect(await res.json()).toEqual({
      path: "docs/report/draft.md",
      name: "untitled-1",
      mode: "directory_created",
      primary: { root: "workspace", path: "docs/report/draft.md" },
      target: "docs/report",
    });
    expect(st.list("docs/report").map((e) => e.path)).toEqual(["docs/report/draft.md", "docs/report/shot.png"]);
  });

  test("a draft with an image merges into that folder when it is already there and overwrites nothing in it", async () => {
    const st = store();
    const f = demoFetch(st);
    const merged = await newDraft(f);
    await attach(f, merged, "shot.png");

    const res = await post(f, "/api/drafts/promote", { source: merged.primary, target: "docs.md" });
    expect(await res.json()).toMatchObject({ path: "docs/draft.md", mode: "directory_merged", target: "docs" });
    expect(st.get("docs/shot.png")).toBeDefined();

    const second = await newDraft(f);
    await attach(f, second, "other.png");
    const refused = await post(f, "/api/drafts/promote", { source: second.primary, target: "docs.md" });
    expect(refused.status).toBe(409);
    expect(st.get("docs/other.png")).toBeUndefined();
  });

  test("a draft with an image is refused a folder or a taken file as its target, and stays", async () => {
    const st = store();
    const f = demoFetch(st);
    const draft = await newDraft(f);
    await attach(f, draft, "shot.png");

    // The target is the file the user chose: a folder is no editable text
    // file, and the chosen file must name nothing yet.
    expect.soft((await post(f, "/api/drafts/promote", { source: draft.primary, target: "docs/report/" })).status).toBe(400);
    expect.soft((await post(f, "/api/drafts/promote", { source: draft.primary, target: "docs/report" })).status).toBe(400);
    expect.soft((await post(f, "/api/drafts/promote", { source: draft.primary, target: "docs/a.md" })).status).toBe(409);
    expect.soft(st.isDir("docs/report")).toBe(false);
    expect.soft((await f(`/api/fs/${draft.path}?${tag(draft)}`)).status).toBe(200);
  });

  test("an occupied target refuses with no code and the draft stays", async () => {
    const f = demoFetch(store());
    const draft = await newDraft(f);

    const res = await post(f, "/api/drafts/promote", { source: draft.primary, target: "docs/a.md" });

    expect(res.status).toBe(409);
    expect(((await res.json()) as { code?: string }).code).toBeUndefined();
    expect((await f(`/api/fs/${draft.path}?${tag(draft)}`)).status).toBe(200);
  });

  test("terminal paths answer in request order and refuse the whole request for one stale source", async () => {
    const f = demoFetch(store());
    const draft = await newDraft(f);
    await attach(f, draft, "shot.png");
    const image = { ...draft.primary, path: "untitled-1/shot.png" };

    const paths = (await (await post(f, "/api/drafts/terminal-paths", { sources: [image, draft.primary] })).json()) as {
      paths: Array<{ source: unknown; absolute_path: string }>;
    };
    expect(paths.paths.map((entry) => entry.source)).toEqual([image, draft.primary]);
    expect(paths.paths[0]!.absolute_path).toMatch(/^\/.*\/Drafts\/untitled-1\/shot\.png$/);

    const refused = await post(f, "/api/drafts/terminal-paths", { sources: [image, { ...image, draft_id: "gone" }] });
    expect(refused.status).toBe(409);
    expect(await refused.json()).toMatchObject({ code: "draft_stale" });
  });

  test("the terminal shells list is routed and empty", async () => {
    const response = await demoFetch(store())("/api/terminal/shells");
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ profiles: [], default_profile: null });
  });

  test("the extensions list is routed and empty", async () => {
    const response = await demoFetch(store())("/api/extensions");
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual([]);
  });

  test("unhandled GET path is 404", async () => {
    const f = demoFetch(store());
    expect((await f("/api/nope")).status).toBe(404);
  });

  const transfer = (f: ReturnType<typeof demoFetch>, op: string, sources: string[], dest_dir: string) =>
    f("/api/fs/transfer", { method: "POST", body: JSON.stringify({ op, sources, dest_dir }) });

  test("a copy carries a folder created empty, alone or inside a copied tree", async () => {
    const st = store();
    const f = demoFetch(st);
    await f("/api/fs", { method: "POST", body: JSON.stringify({ path: "empty", is_dir: true }) });
    await f("/api/fs", { method: "POST", body: JSON.stringify({ path: "src/vendor", is_dir: true }) });

    const response = await transfer(f, "copy", ["empty", "src"], "docs");
    expect(await response.json()).toEqual({
      moved: [
        { from: "empty", to: "docs/empty" },
        { from: "src", to: "docs/src" },
      ],
      skipped: [],
      conflicts: [],
    });
    expect({
      copied: st.isDir("docs/empty"),
      nested: st.isDir("docs/src/vendor"),
      sources: [st.isDir("empty"), st.isDir("src/vendor")],
    }).toEqual({ copied: true, nested: true, sources: [true, true] });
  });

  test("a move into the source's own directory is listed as skipped", async () => {
    const st = store();
    const response = await transfer(demoFetch(st), "move", ["docs/a.md", "src"], "docs");
    expect(await response.json()).toEqual({
      moved: [{ from: "src", to: "docs/src" }],
      skipped: ["docs/a.md"],
      conflicts: [],
    });
    expect(st.read("docs/a.md")?.content).toBe(A_MD);
  });

  test("a copy into the source's own directory takes a free name, and overwrites nothing", async () => {
    const st = store();
    const f = demoFetch(st);
    const first = await transfer(f, "copy", ["docs/a.md", "src"], "docs");
    const second = await transfer(f, "copy", ["docs/a.md", "src"], "");
    const third = await transfer(f, "copy", ["docs/a.md", "docs/a.md"], "docs");

    expect([await first.json(), await second.json(), await third.json()].map((body) => body.moved)).toEqual([
      [
        { from: "docs/a.md", to: "docs/a copy.md" },
        { from: "src", to: "docs/src" },
      ],
      [
        { from: "docs/a.md", to: "a.md" },
        { from: "src", to: "src copy" },
      ],
      [
        { from: "docs/a.md", to: "docs/a copy 2.md" },
        { from: "docs/a.md", to: "docs/a copy 3.md" },
      ],
    ]);
    expect({
      source: st.read("docs/a.md")?.content,
      copy: st.read("docs/a copy.md")?.content,
      folder: st.read("src copy/main.rs")?.content,
      original: st.read("src/main.rs")?.content,
    }).toEqual({ source: A_MD, copy: A_MD, folder: "fn()", original: "fn()" });
  });

});

describe("parseMarkdown", () => {
  test("extracts wiki links, md links, tags, mentions, headings", () => {
    const idx = parseMarkdown(A_MD);
    expect(idx.links).toEqual([
      { target: "README", anchor: null, wiki: true },
      { target: "missing-note", anchor: null, wiki: true },
      { target: "../design.md", anchor: "goals", wiki: false },
    ]);
    expect(idx.tags.sort()).toEqual(["demo", "web/ui"]);
    expect(idx.mentions).toEqual(["Alex"]);
    expect(idx.headings).toEqual([
      { level: 1, text: "Alpha", anchor: "alpha", ord: 0 },
      { level: 2, text: "Usage", anchor: "usage", ord: 1 },
    ]);
  });

  test("a heading-looking line stays code until its own fence closes", () => {
    const idx = parseMarkdown("~~~\n```\n# Inside\n~~~\n# Outside\n");
    expect(idx.headings.map((h) => h.text)).toEqual(["Outside"]);
  });

  test("a shorter run inside a longer fence keeps its tags code", () => {
    const idx = parseMarkdown("````\n```\n#inside\n```\n````\n#outside\n");
    expect(idx.tags).toEqual(["outside"]);
  });

  test("an indented fence keeps its tags code", () => {
    const idx = parseMarkdown("  ```\n#inside\n  ```\n#outside\n");
    expect(idx.tags).toEqual(["outside"]);
  });

  test("code blocks produce no tags or links", () => {
    const idx = parseMarkdown("```\n#tag [[link]]\n```\nand `#inline [[x]]` code");
    expect(idx.tags).toEqual([]);
    expect(idx.links).toEqual([]);
  });
});

describe("DemoGraph", () => {
  const build = () => {
    const s = new MockWorkspaceStore(fixture());
    return { s, g: new DemoGraph(s) };
  };

  test("view has file nodes per document plus tag/mention/ghost nodes", () => {
    const { g } = build();
    const view = g.view();
    const byId = new Map(view.nodes.map((n) => [n.id, n]));
    expect(byId.get("README.md")?.kind).toBe("file");
    expect(byId.get("docs/a.md")?.kind).toBe("file");
    expect(byId.get("#demo")?.kind).toBe("tag");
    expect(byId.get("@@Alex")?.kind).toBe("mention");
    const ghost = byId.get("docs/missing-note.md");
    expect(ghost?.kind).toBe("file");
    expect((ghost as { missing?: boolean }).missing).toBe(true);
  });

  test("view includes the filesystem spine: root, directories, all files", () => {
    const { g } = build();
    const view = g.view();
    const byId = new Map(view.nodes.map((n) => [n.id, n]));
    const root = byId.get("");
    expect(root).toMatchObject({ kind: "directory", label: "/", path: "" });
    expect(byId.get("directory:docs")?.kind).toBe("directory");
    expect(byId.get("src/main.rs")?.kind).toBe("file");
    const contains = view.edges.filter((e) => e.kind === "contains");
    expect(contains).toContainEqual({ source: "", target: "directory:docs", kind: "contains" });
    expect(contains).toContainEqual({ source: "directory:docs", target: "docs/a.md", kind: "contains" });
    expect(contains).toContainEqual({ source: "", target: "README.md", kind: "contains" });
  });

  test("wiki basename resolution links docs/a.md to root README.md", () => {
    const { g } = build();
    const edges = g.view().edges.filter((e) => e.source === "docs/a.md" && e.kind === "link");
    const targets = edges.map((e) => e.target).sort();
    expect(targets).toEqual(["README.md", "design.md", "docs/missing-note.md"]);
    const broken = edges.filter((e) => e.broken).map((e) => e.target);
    expect(broken).toEqual(["docs/missing-note.md"]);
  });

  test("language layer: language nodes + language->file edges from reports", () => {
    const d = fixture();
    const g = new DemoGraph(new MockWorkspaceStore(d), d.reports?.files ?? []);
    const view = g.view();
    const rust = view.nodes.find((n) => n.id === "language:Rust");
    expect(rust).toMatchObject({ kind: "language", label: "Rust", files: 2, code: 100 });
    const langEdges = view.edges.filter((e) => e.kind === "language");
    expect(langEdges).toContainEqual({ source: "language:Rust", target: "src/main.rs", kind: "language" });
    // docs/a.md is a report row (Markdown) AND a graph file node -> gets an edge.
    expect(langEdges).toContainEqual({ source: "language:Markdown", target: "docs/a.md", kind: "language" });
  });

  test("backlinks returns incoming raw edges with anchors", () => {
    const { g } = build();
    expect(g.backlinks("README.md")).toEqual([
      { src: "docs/a.md", dst: "README.md", kind: "link", anchor: null },
    ]);
    expect(g.backlinks("design.md")).toEqual([
      { src: "docs/a.md", dst: "design.md", kind: "link", anchor: "goals" },
    ]);
  });

  test("indexFile after a write reshapes the graph", () => {
    const { s, g } = build();
    s.write("README.md", "now links [[design]] and #fresh");
    g.indexFile("README.md", "now links [[design]] and #fresh");
    const edges = g.view().edges.filter((e) => e.source === "README.md");
    expect(edges.map((e) => `${e.kind}:${e.target}`).sort()).toEqual([
      "link:design.md",
      "tag:#fresh",
    ]);
  });
});

describe("graph endpoints", () => {
  test("GET /api/graph returns the view; ?stream=1 frames NDJSON events", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = createDemoFetch(st, new DemoGraph(st), new MockReports([]));
    const view = (await (await f("/api/graph")).json()) as GraphView;
    expect(view.nodes.length).toBeGreaterThan(3);
    const body = await (await f("/api/graph?stream=1")).text();
    const events = body.trim().split("\n").map((l) => JSON.parse(l));
    expect(events.map((e) => e.type)).toEqual(["meta", "nodes", "edges", "done"]);
    expect(events[0]).toMatchObject({ scope: "workspace", path: "", depth: 6 });
    expect(events[1].nodes.length).toBe(view.nodes.length);
  });

  test("backlinks stream frames meta/edge/done", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = createDemoFetch(st, new DemoGraph(st), new MockReports([]));
    const body = await (await f("/api/backlinks/README.md?stream=1")).text();
    const events = body.trim().split("\n").map((l) => JSON.parse(l));
    expect(events.map((e) => e.type)).toEqual(["meta", "edge", "done"]);
    expect(events[1].edge.src).toBe("docs/a.md");
  });

  test("headings endpoint serves the outline", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = createDemoFetch(st, new DemoGraph(st), new MockReports([]));
    const rows = (await (await f("/api/headings/docs/a.md")).json()) as Array<{ text: string }>;
    expect(rows.map((r) => r.text)).toEqual(["Alpha", "Usage"]);
  });

  test("resolve-link resolves wiki targets and 404s broken ones", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = createDemoFetch(st, new DemoGraph(st), new MockReports([]));
    const ok = (await (await f("/api/resolve-link?target=README")).json()) as { path: string };
    expect(ok.path).toBe("README.md");
    expect((await f("/api/resolve-link?target=nope-note")).status).toBe(404);
  });

  test("resolve-link answers a target nothing matches with the route's code", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = createDemoFetch(st, new DemoGraph(st), new MockReports([]));
    const refusal = await f("/api/resolve-link?target=nope-note");
    expect({ status: refusal.status, body: await refusal.json() }).toEqual({
      status: 404,
      body: { error: "link target not found", code: "link_not_found" },
    });
  });
});

describe("search endpoints", () => {
  const setup = () => {
    const st = new MockWorkspaceStore(fixture());
    return createDemoFetch(st, new DemoGraph(st), new MockReports([]));
  };

  test("search/files matches the complete basename", async () => {
    const f = setup();
    const hits = (await (await f("/api/search/files?q=README.md&limit=5")).json()) as Array<{
      path: string;
    }>;
    expect(hits.map((hit) => hit.path)).toEqual(["README.md"]);
  });

  test("link-targets returns File and Heading rows", async () => {
    const f = setup();
    const rows = (await (await f("/api/link-targets?q=usage&limit=5")).json()) as Array<{
      kind: string;
      path: string;
      heading?: string;
    }>;
    expect(rows.some((r) => r.kind === "Heading" && r.heading === "Usage")).toBe(true);
  });

  test("search/content returns hits with snippet, line, and heading", async () => {
    const f = setup();
    const res = (await (await f("/api/search/content?q=tagged&limit=5")).json()) as {
      ready: boolean;
      hits: Array<{ path: string; start_line: number; snippet: string; heading: string }>;
    };
    expect(res.ready).toBe(true);
    expect(res.hits[0].path).toBe("docs/a.md");
    expect(res.hits[0].start_line).toBe(4);
    expect(res.hits[0].heading).toBe("Alpha");
    expect(res.hits[0].snippet).toContain("Tagged #demo");
  });

  test("search/content names the heading after a mixed fence", async () => {
    const content = ["# First", "~~~", "```", "~~~", "# Second", "zebra"].join("\n");
    const data = fixture();
    data.files.push({ path: "fences.md", kind: "document", size: content.length, mtime: 100, content });
    const st = new MockWorkspaceStore(data);
    const f = createDemoFetch(st, new DemoGraph(st), new MockReports([]));
    const res = (await (await f("/api/search/content?q=zebra&limit=5")).json()) as {
      hits: Array<{ path: string; heading: string }>;
    };
    expect(res.hits.map((h) => [h.path, h.heading])).toEqual([["fences.md", "Second"]]);
  });

  test("mentions serves @@ labels from the corpus", async () => {
    const f = setup();
    const rows = (await (await f("/api/mentions?q=al&limit=5")).json()) as Array<{
      label: string;
    }>;
    expect(rows).toEqual([{ label: "@@Alex" }]);
  });
});

describe("report endpoints", () => {
  const setup = () => {
    const d = fixture();
    return demoFetch(new MockWorkspaceStore(d), d);
  };

  test("reports are enabled in the demo", async () => {
    const f = setup();
    expect(await (await f("/api/index/reports/state")).json()).toEqual({ enabled: true });
  });

  test("report/file returns per-file stats; missing file is 404", async () => {
    const f = setup();
    const stats = (await (await f("/api/report/file?path=src/main.rs")).json()) as {
      language: string;
      code: number;
      complexity: number;
    };
    expect(stats).toMatchObject({ language: "Rust", code: 40, complexity: 5 });
    expect((await f("/api/report/file?path=README.md")).status).toBe(404);
  });

  test("report/file?stream=1 frames meta/report/done; missing frames meta/missing/done", async () => {
    const f = setup();
    const ok = (await (await f("/api/report/file?path=src/main.rs&stream=1")).text())
      .trim().split("\n").map((l) => JSON.parse(l));
    expect(ok.map((e) => e.type)).toEqual(["meta", "report", "done"]);
    expect(ok[1].stats.code).toBe(40);
    const miss = (await (await f("/api/report/file?path=README.md&stream=1")).text())
      .trim().split("\n").map((l) => JSON.parse(l));
    expect(miss.map((e) => e.type)).toEqual(["meta", "missing", "done"]);
  });

  test("report/prefix rolls up a subtree by language with COCOMO", async () => {
    const f = setup();
    const r = (await (await f("/api/report/prefix?path=src")).json()) as {
      totals: { files: number; code: number; complexity: number };
      by_language: Array<{ name: string; code: number; files: number }>;
      cocomo: { model: string; estimated_cost_usd: number };
    };
    expect(r.totals).toMatchObject({ files: 2, code: 100, complexity: 12 });
    expect(r.by_language).toEqual([
      { name: "Rust", files: 2, bytes: 1600, code: 100, comments: 10, blanks: 10, complexity: 12 },
    ]);
    expect(r.cocomo.model).toBe("basic-organic");
    expect(r.cocomo.estimated_cost_usd).toBeGreaterThan(0);
  });

  test("report/dir on empty path is the whole-workspace roll-up", async () => {
    const f = setup();
    const r = (await (await f("/api/report/dir?path=")).json()) as {
      totals: { files: number; code: number };
      by_language: Array<{ name: string }>;
    };
    expect(r.totals).toMatchObject({ files: 3, code: 110 });
    // Rust (100 code) sorts before Markdown (10 code).
    expect(r.by_language.map((l) => l.name)).toEqual(["Rust", "Markdown"]);
  });
});

describe("uploads", () => {
  const build = () => {
    const s = new MockWorkspaceStore(fixture());
    return { s, g: new DemoGraph(s, []) };
  };

  test("applyUpload writes a text file under dir and returns {path,size}", async () => {
    const { s, g } = build();
    const form = new FormData();
    form.append("file", new File(["# Note\nhi"], "note.md", { type: "text/markdown" }));
    form.append("dir", "docs");
    const res = await applyUpload(s, g, form);
    expect(res).toEqual({ path: "docs/note.md", size: 9 });
    expect(s.read("docs/note.md")?.content).toContain("# Note");
  });

  test("applyUpload replace targets the explicit path", async () => {
    const { s, g } = build();
    const form = new FormData();
    form.append("file", new File(["changed"], "whatever.md"));
    form.append("path", "README.md");
    expect((await applyUpload(s, g, form)).path).toBe("README.md");
    expect(s.read("README.md")?.content).toBe("changed");
  });

  test("applyUpload stores an image as media with byte size, no content", async () => {
    const { s, g } = build();
    const form = new FormData();
    form.append("file", new File([new Uint8Array([1, 2, 3, 4])], "pic.png", { type: "image/png" }));
    form.append("dir", "assets");
    const res = await applyUpload(s, g, form);
    expect(res).toEqual({ path: "assets/pic.png", size: 4 });
    const entry = s.get("assets/pic.png");
    expect(entry).toMatchObject({ kind: "media", size: 4 });
    expect(entry?.content).toBeUndefined();
  });

  test("the mock XHR drives an upload through the XHR surface", async () => {
    const { s, g } = build();
    const xhr = createDemoUploadXhr(s, g);
    const form = new FormData();
    form.append("file", new File(["hello"], "up.txt"));
    form.append("dir", "docs");
    xhr.open("POST", "/api/fs/upload");
    const done = new Promise<void>((resolve, reject) => {
      xhr.onload = () => resolve();
      xhr.onerror = () => reject(new Error(xhr.responseText));
    });
    xhr.send(form);
    await done;
    expect(xhr.status).toBe(200);
    expect(JSON.parse(xhr.responseText)).toEqual({ path: "docs/up.txt", size: 5 });
    expect(s.read("docs/up.txt")?.content).toBe("hello");
  });

  test("POST /api/attachments lands in the directory it names and answers the file's identity", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = demoFetch(st);
    const form = new FormData();
    form.append("file", new File([new Uint8Array([9, 9])], "diagram.png", { type: "image/png" }));
    form.append("dir", "docs");

    const res = await (await f("/api/attachments", { method: "POST", body: form })).json();

    expect(res).toEqual({ root: "workspace", path: "docs/diagram.png" });
    expect(st.list("docs").map((e) => e.path)).toContain("docs/diagram.png");
  });

  test("POST /api/attachments with the empty directory lands at the workspace root, in no attachments folder", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = demoFetch(st);
    const form = new FormData();
    form.append("file", new File([new Uint8Array([9, 9])], "diagram.png", { type: "image/png" }));
    form.append("dir", "");

    const res = await (await f("/api/attachments", { method: "POST", body: form })).json();

    expect(res).toEqual({ root: "workspace", path: "diagram.png" });
    expect(st.isDir("attachments")).toBe(false);
  });
});

describe("metadata export / import", () => {
  test("export carries archive headers and captures live edits", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = demoFetch(st);
    await f("/api/fs/README.md", { method: "PUT", body: "edited" });
    const res = await f("/api/metadata/export", { method: "POST" });
    expect(res.headers.get("content-disposition")).toContain("metadata.json");
    expect(Number(res.headers.get("x-chan-metadata-files"))).toBeGreaterThan(0);
    const archive = JSON.parse(await res.text()) as { format: string; files: Array<{ path: string }> };
    expect(archive.format).toBe("chan-demo-metadata");
    expect(archive.files.find((x) => x.path === "README.md")).toBeTruthy();
  });

  test("import applies an exported archive into a fresh in-memory store", async () => {
    const src = new MockWorkspaceStore(fixture());
    const fsrc = demoFetch(src);
    await fsrc("/api/fs/README.md", { method: "PUT", body: "edited" });
    const archive = await (await fsrc("/api/metadata/export", { method: "POST" })).text();

    const dst = new MockWorkspaceStore(fixture());
    const fdst = demoFetch(dst);
    const form = new FormData();
    form.append("file", new File([archive], "a.json"));
    form.append("rescan", "true");
    const report = (await (await fdst("/api/metadata/import", { method: "POST", body: form })).json()) as {
      files: number;
      rescanned: boolean;
      imported_subtrees: string[];
      manifest: { archive_format_version: number };
    };
    expect(report.files).toBeGreaterThan(0);
    expect(report.rescanned).toBe(true);
    expect(report.imported_subtrees).toContain("README.md");
    expect(report.manifest.archive_format_version).toBe(1);
    expect(dst.read("README.md")?.content).toBe("edited");
  });

  test("importing a non-demo archive is a benign empty report", async () => {
    const st = new MockWorkspaceStore(fixture());
    const f = demoFetch(st);
    const form = new FormData();
    form.append("file", new File(["not an archive"], "x.txt"));
    const report = (await (await f("/api/metadata/import", { method: "POST", body: form })).json()) as {
      files: number;
    };
    expect(report.files).toBe(0);
  });
});

describe("MockReports COCOMO", () => {
  test("organic formula and zero case match chan-report/cocomo.rs", () => {
    const r = new MockReports([
      { path: "a.rs", language: "Rust", code: 32000, comments: 0, blanks: 0, complexity: 0, bytes: 0, mtime: null },
    ]);
    // crates/chan-report/src/cocomo.rs: 32 KSLOC organic ~= 91.34 person-months.
    expect(r.prefix("").cocomo.effort_person_months).toBeCloseTo(91.34, 0);
    const empty = new MockReports([]);
    expect(empty.prefix("").cocomo).toMatchObject({
      model: "basic-organic",
      effort_person_months: 0,
      estimated_cost_usd: 0,
    });
  });
});
