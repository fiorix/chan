// @vitest-environment jsdom
//
// Uploading goes through the transfer bubble: one row per upload (or per
// replaced file), its progress fed by the request's upload progress, a Cancel
// that aborts the request, and the tree refreshed with what landed. A name
// that already exists fails before anything is sent. The status bar carries
// only a launcher for the bubble. The client uploads with XMLHttpRequest, the
// one browser request that reports upload progress.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import { api, sessionWindowId, UploadAbortError, type TransferCancelOutcome } from "../api/client";
import { setXhrFactory } from "../api/transport";
import AppStatusBar from "../components/AppStatusBar.svelte";
import TransferBubble from "../components/TransferBubble.svelte";
import { demoData } from "../__tests__/app";
import { installDemoWorkspace, uninstallDemoWorkspace } from "../demo/install";
import { browserSelection, fileOps, loadTreeDir, raiseReplacePicker, raiseUploadPicker, tree, ui } from "./store.svelte";
import { transfers, restoreTransfers } from "./transfers.svelte";
import { fileTab, resetLayout } from "../__tests__/tabs";

beforeEach(async () => {
  installDemoWorkspace(
    demoData([
      { path: "a.md", kind: "document", size: 8, mtime: 100, content: "old body" },
      { path: "docs/b.md", kind: "document", size: 5, mtime: 100, content: "hello" },
    ]),
  );
  tree.entries = [];
  tree.loadedDirs = {};
  await loadTreeDir("");
  await loadTreeDir("docs");
});

afterEach(() => {
  uninstallDemoWorkspace();
  transfers.items = [];
  transfers.shown = false;
  ui.status = null;
  window.dispatchEvent(new Event("pageshow"));
  sessionStorage.clear();
  vi.useRealTimers();
});

/// An upload request that stays open until the test finishes it, recording
/// what the client sent.
class HeldXhr {
  static last: HeldXhr | null = null;
  method = "";
  url = "";
  body: FormData | null = null;
  aborted = false;
  status = 0;
  statusText = "";
  responseText = "";
  upload: { onprogress: ((event: { loaded: number; total: number; lengthComputable: boolean }) => void) | null } = {
    onprogress: null,
  };
  onload: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onabort: (() => void) | null = null;
  onloadend: (() => void) | null = null;
  constructor() {
    HeldXhr.last = this;
  }
  open(method: string, url: string): void {
    this.method = method;
    this.url = url;
  }
  setRequestHeader(): void {}
  getResponseHeader(): string | null {
    return null;
  }
  send(body: FormData): void {
    this.body = body;
  }
  abort(): void {
    this.aborted = true;
    this.onabort?.();
    this.onloadend?.();
  }
  progress(loaded: number, total: number): void {
    this.upload.onprogress?.({ loaded, total, lengthComputable: true });
  }
  finish(path: string, size: number): void {
    this.status = 200;
    this.responseText = JSON.stringify({ path, size });
    this.onload?.();
    this.onloadend?.();
  }
}

function holdUploads(): void {
  HeldXhr.last = null;
  setXhrFactory(() => new HeldXhr() as unknown as XMLHttpRequest);
}

describe("an upload lists its destination once, when it ends", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });
  const named = (count: number, prefix = "u") =>
    Array.from({ length: count }, (_, i) => new File([`body ${i}`], `${prefix}${i}.md`));
  const listingsOf = (dir: string, calls: unknown[][]) => calls.filter(([listed]) => listed === dir).length;
  const docsRows = () => tree.entries.map((entry) => entry.path).filter((path) => path.startsWith("docs/u"));

  /// Pass uploads through to the demo, letting `step` see each call's index.
  function uploadsThrough(step: (index: number) => void | Promise<void>) {
    const upload = api.uploadFile.bind(api);
    let index = 0;
    return vi.spyOn(api, "uploadFile").mockImplementation(async (file, dir, opts) => {
      const at = index++;
      await step(at);
      return upload(file, dir, opts);
    });
  }

  test("an upload of five files lists the folder once, after the last file and before its row is done", async () => {
    const order: string[] = [];
    const rowAtListing: string[] = [];
    const upload = api.uploadFile.bind(api);
    vi.spyOn(api, "uploadFile").mockImplementation(async (file, dir, opts) => {
      const landed = await upload(file, dir, opts);
      order.push(`landed ${landed.path}`);
      return landed;
    });
    const list = api.list.bind(api);
    vi.spyOn(api, "list").mockImplementation(async (dir) => {
      order.push(`list ${dir}`);
      if (dir === "docs") rowAtListing.push(transfers.items[0]?.state ?? "none");
      return list(dir);
    });

    await fileOps.uploadFilesTo("docs", named(5));

    expect(order.filter((step) => step === "list docs"), "one listing of the folder").toHaveLength(1);
    expect(order.at(-1), "after the last file landed").toBe("list docs");
    expect(rowAtListing, "listed while the row is active").toEqual(["active"]);
    expect(transfers.items[0]?.state).toBe("done");
  });

  test("an upload's rows are all present when it resolves, the last selected", async () => {
    await fileOps.uploadFilesTo("docs", named(5));

    expect(docsRows().sort()).toEqual(["docs/u0.md", "docs/u1.md", "docs/u2.md", "docs/u3.md", "docs/u4.md"]);
    expect(browserSelection.path).toBe("docs/u4.md");
  });

  test("a second upload lists the folder again", async () => {
    const list = vi.spyOn(api, "list");
    await fileOps.uploadFilesTo("docs", named(3, "u"));
    await fileOps.uploadFilesTo("docs", named(3, "v"));

    expect(listingsOf("docs", list.mock.calls), "one listing per upload").toBe(2);
  });

  test("an upload whose third file fails lists the folder once, with the two that landed, before its row fails", async () => {
    uploadsThrough((index) => {
      if (index === 2) throw new Error("disk full");
    });
    const rowAtListing: string[] = [];
    const listDir = api.list.bind(api);
    const list = vi.spyOn(api, "list").mockImplementation(async (dir) => {
      if (dir === "docs") rowAtListing.push(transfers.items[0]?.state ?? "none");
      return listDir(dir);
    });

    await fileOps.uploadFilesTo("docs", named(5));

    expect(listingsOf("docs", list.mock.calls)).toBe(1);
    expect(docsRows().sort()).toEqual(["docs/u0.md", "docs/u1.md"]);
    expect(rowAtListing, "listed while the row is active").toEqual(["active"]);
    expect(transfers.items[0]?.state).toBe("failed");
  });

  test("an upload whose first file fails lists nothing", async () => {
    uploadsThrough(() => {
      throw new Error("disk full");
    });
    const list = vi.spyOn(api, "list");

    await fileOps.uploadFilesTo("docs", named(5));

    expect(list).not.toHaveBeenCalled();
  });

  test("a cancel after two files landed lists the folder once", async () => {
    uploadsThrough((index) => {
      if (index !== 2) return;
      transfers.items[0]!.cancel!();
      const aborted = new Error("aborted");
      aborted.name = "AbortError";
      throw aborted;
    });
    const list = vi.spyOn(api, "list");

    await fileOps.uploadFilesTo("docs", named(5));

    expect(listingsOf("docs", list.mock.calls)).toBe(1);
    expect(docsRows().sort()).toEqual(["docs/u0.md", "docs/u1.md"]);
    expect(transfers.items[0]?.state).toBe("cancelled");
  });

  test("a first file whose request answered as the cancel was asked shows in the tree", async () => {
    const upload = api.uploadFile.bind(api);
    vi.spyOn(api, "uploadFile").mockImplementation(async (file, dir, opts) => {
      const landed = await upload(file, dir, opts);
      transfers.items[0]!.cancel!();
      return landed;
    });

    await fileOps.uploadFilesTo("docs", named(5));

    expect(docsRows()).toEqual(["docs/u0.md"]);
    expect(transfers.items[0]?.state).toBe("cancelled");
  });

  test("an upload to the filesystem in a workspace window lists nothing", async () => {
    vi.spyOn(api, "uploadFile").mockImplementation(async (file, dir) => ({ path: `${dir}/${file.name}`, size: file.size }));
    const list = vi.spyOn(api, "list");

    await fileOps.uploadFilesTo("/tmp/in", named(3), "filesystem");

    expect(list).not.toHaveBeenCalled();
  });

  describe("through the native picker", () => {
    const nativeWindow = window as unknown as { __TAURI__?: unknown };
    afterEach(() => {
      delete nativeWindow.__TAURI__;
    });

    function nativeUpload(answer: () => unknown): void {
      nativeWindow.__TAURI__ = {
        core: {
          invoke: vi.fn(async (cmd: string) => {
            if (cmd === "native_transfer_status") return null;
            if (cmd === "upload_files_native") return answer();
            throw new Error(`unexpected ${cmd}`);
          }),
        },
      };
    }

    test("a native batch of four files lists the folder once", async () => {
      nativeUpload(() => [0, 1, 2, 3].map((i) => ({ path: `docs/n${i}.bin`, size: 1 })));
      const list = vi.spyOn(api, "list");

      raiseUploadPicker("docs");
      await vi.waitFor(() => expect(ui.status).toBe("Uploaded 4 files"));

      expect(list.mock.calls.map(([dir]) => dir)).toEqual(["docs"]);
    });

    test("a native batch that fails lists the folder, not its parent", async () => {
      nativeUpload(() => {
        throw new Error("disk full");
      });
      const list = vi.spyOn(api, "list");

      raiseUploadPicker("docs");
      await vi.waitFor(() => expect(ui.status).toBe("upload failed: disk full"));

      expect(list.mock.calls.map(([dir]) => dir)).toEqual(["docs"]);
    });

    /// Native pickers that stay open until the test answers each, in order.
    function heldNativeUploads(): ((files: { path: string; size: number }[]) => void)[] {
      const answers: ((files: { path: string; size: number }[]) => void)[] = [];
      nativeUpload(() => new Promise((resolve) => answers.push(resolve)));
      return answers;
    }

    test("an upload picker's row is named by the picked files, not by its destination", async () => {
      const answers = heldNativeUploads();
      const target = document.body.appendChild(document.createElement("div"));
      const bubble = mount(TransferBubble, { target });
      transfers.shown = true;
      const lines = (): (string | null)[] => {
        flushSync();
        return [...target.querySelectorAll(".tb-line")].map((line) => line.textContent);
      };
      try {
        raiseUploadPicker("docs");
        raiseUploadPicker("");
        await vi.waitFor(() => expect(answers).toHaveLength(2));
        expect(lines(), "into a folder and into the root, while the pickers are open").toEqual([
          "Waiting for file selection",
          "Waiting for file selection",
        ]);
        expect(transfers.items.map((t) => t.filename), "no name of the row's own").toEqual([null, null]);

        answers[0]!([{ path: "docs/n0.bin", size: 1 }]);
        answers[1]!([0, 1].map((i) => ({ path: `n${i}.bin`, size: 1 })));
        await vi.waitFor(() => expect(lines()).toEqual(["Uploaded n0.bin", "Uploaded 2 files"]));
      } finally {
        unmount(bubble);
        target.remove();
      }
    });

    test("a replace picker's row is named after the file being replaced", async () => {
      const answers = heldNativeUploads();

      raiseReplacePicker("docs/b.md");
      await vi.waitFor(() => expect(answers).toHaveLength(1));
      expect(transfers.items.map((t) => t.filename)).toEqual(["b.md"]);

      answers[0]!([{ path: "docs/b.md", size: 5 }]);
      await vi.waitFor(() => expect(ui.status).toBe("Replaced 'docs/b.md'"));
      expect(transfers.items.map((t) => [t.filename, t.state])).toEqual([["b.md", "done"]]);
    });

    const pickers = [
      ["an upload", () => raiseUploadPicker("docs")],
      ["a replace", () => raiseReplacePicker("docs/b.md")],
    ] as const;
    // A desktop that predates named failures refuses with the bare reason;
    // one asked for a named failure refuses a cancel as one, marked.
    const cancels = [
      ["the bare reason", "upload cancelled"],
      ["a named failure", { message: "upload cancelled", cancelled: true, picked: { name: "n0.bin", count: 1 } }],
    ] as const;

    test.each(
      pickers.flatMap(([picker, raise]) => cancels.map(([shape, refusal]) => [picker, shape, raise, refusal] as const)),
    )("%s picker's cancel reads as a browser upload's, refused as %s", async (_picker, _shape, raise, refusal) => {
      nativeUpload(() => Promise.reject(refusal));

      raise();
      await vi.waitFor(() => expect(ui.status).toBe("Upload cancelled"));
      expect(ui.statusKind, "no failure line").toBe("transient");
      expect(transfers.items.map((t) => t.state)).toEqual(["cancelled"]);
    });

    test.each(pickers)("%s picker closed without a choice leaves no row and no status line", async (_picker, raise) => {
      const answers = heldNativeUploads();

      raise();
      await vi.waitFor(() => expect(answers).toHaveLength(1));
      expect(transfers.items, "the row shows while the picker is open").toHaveLength(1);
      answers[0]!([]);
      await vi.waitFor(() => expect(transfers.items).toEqual([]));
      expect(ui.status).toBeNull();
    });

    test("a named native failure keeps its failure line, by its reason, and names the row", async () => {
      nativeUpload(() => Promise.reject({ message: "HTTP 409 Conflict", picked: { name: "n0.bin", count: 1 } }));

      raiseUploadPicker("docs");
      await vi.waitFor(() => expect(ui.status).toBe("upload failed: HTTP 409 Conflict"));
      expect(ui.statusKind).toBe("persistent");
      expect(transfers.items.map((t) => [t.filename, t.state])).toEqual([["n0.bin", "failed"]]);
    });

    test("a named native failure whose reason mentions a cancel keeps its failure line", async () => {
      const reason = "HTTP 409 Conflict: upload cancelled upstream";
      nativeUpload(() => Promise.reject({ message: reason, picked: { name: "n0.bin", count: 1 } }));

      raiseUploadPicker("docs");
      await vi.waitFor(() => expect(ui.status).toBe(`upload failed: ${reason}`));
      expect(ui.statusKind).toBe("persistent");
      expect(transfers.items.map((t) => [t.filename, t.state])).toEqual([["n0.bin", "failed"]]);
    });
  });
});

describe("a cancel the server answers after the file landed", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });
  const docsRows = () => tree.entries.map((entry) => entry.path).filter((path) => path.startsWith("docs/u"));
  const named = (count: number) => Array.from({ length: count }, (_, i) => new File([`body ${i}`], `u${i}.md`));

  /// The request layer as the server answers a cancel of the file at `at`:
  /// the files before it land, its own writer publishes, the person's cancel
  /// aborts it, and the server's answer to the cancel is `answer`.
  function cancelLands(at: number, answer: TransferCancelOutcome) {
    const upload = api.uploadFile.bind(api);
    let index = 0;
    vi.spyOn(api, "uploadFile").mockImplementation(async (file, dir, opts) => {
      const landed = await upload(file, dir, opts);
      if (index++ !== at) return landed;
      transfers.items[0]!.cancel!();
      throw new UploadAbortError(Promise.resolve(answer));
    });
  }

  test("reports the file finished before the cancel and lists it", async () => {
    cancelLands(0, "not_cancellable");
    const list = vi.spyOn(api, "list");

    await fileOps.uploadFilesTo("docs", named(1));

    await vi.waitFor(() =>
      expect(transfers.items[0]).toMatchObject({ state: "done", finishedBeforeCancel: "u0.md" }),
    );
    expect(list.mock.calls.filter(([dir]) => dir === "docs"), "the landed file listed").toHaveLength(1);
    expect(docsRows()).toEqual(["docs/u0.md"]);
    expect(ui.status).toBe("Uploaded 'docs/u0.md': it finished before the cancel");
  });

  test("keeps the upload cancelled for the files after the one that landed", async () => {
    cancelLands(1, "not_cancellable");

    await fileOps.uploadFilesTo("docs", named(3));

    await vi.waitFor(() =>
      expect(transfers.items[0]).toMatchObject({ state: "cancelled", finishedBeforeCancel: "u1.md" }),
    );
    expect(docsRows().sort()).toEqual(["docs/u0.md", "docs/u1.md"]);
  });

  test("lists the destination once when the server finds no request to cancel for a first file that may have landed", async () => {
    cancelLands(0, "not_found");
    const list = vi.spyOn(api, "list");

    await fileOps.uploadFilesTo("docs", named(1));

    await vi.waitFor(() => expect(docsRows(), "the landed file shown by the listing made on the answer").toEqual(["docs/u0.md"]));
    expect(list.mock.calls.filter(([dir]) => dir === "docs"), "the one listing").toHaveLength(1);
    expect(transfers.items[0]).toMatchObject({ state: "cancelled", finishedBeforeCancel: null });
    expect(ui.status).toBe("Upload cancelled");
  });

  test.each(["cancel_requested", "not_found"] as const)("leaves the upload cancelled when the server answers %s", async (answer) => {
    // The request is withdrawn or had ended: nothing landed.
    const upload = api.uploadFile.bind(api);
    let answered: Promise<TransferCancelOutcome> | null = null;
    vi.spyOn(api, "uploadFile").mockImplementation(async (file, dir, opts) => {
      if (file.name === "u0.md") return upload(file, dir, opts);
      transfers.items[0]!.cancel!();
      answered = Promise.resolve(answer);
      throw new UploadAbortError(answered);
    });
    const list = vi.spyOn(api, "list");

    await fileOps.uploadFilesTo("docs", named(2));
    await answered;
    await new Promise((resolve) => setTimeout(resolve, 0));

    expect(transfers.items[0]).toMatchObject({ state: "cancelled", finishedBeforeCancel: null });
    expect(list.mock.calls.filter(([dir]) => dir === "docs"), "the one listing at the cancel").toHaveLength(1);
    expect(docsRows()).toEqual(["docs/u0.md"]);
    expect(ui.status).toBe("Upload cancelled");
  });

  test("reports a replaced file finished before the cancel", async () => {
    const replace = api.replaceFile.bind(api);
    vi.spyOn(api, "replaceFile").mockImplementation(async (file, path, opts) => {
      await replace(file, path, opts);
      transfers.items[0]!.cancel!();
      throw new UploadAbortError(Promise.resolve("not_cancellable"));
    });

    await fileOps.replaceFileAt("a.md", new File(["new body"], "other.md"));

    await vi.waitFor(() =>
      expect(transfers.items[0]).toMatchObject({ state: "done", finishedBeforeCancel: "a.md" }),
    );
    expect(ui.status).toBe("Replaced 'a.md': it finished before the cancel");
  });
});

describe("uploading into a folder", () => {
  test("lands the file, refreshes the tree and finishes the bubble's row", async () => {
    await fileOps.uploadFilesTo("docs", [new File(["fresh"], "c.md")]);

    await expect(api.read("docs/c.md")).resolves.toMatchObject({ content: "fresh" });
    expect(tree.entries.map((entry) => entry.path)).toContain("docs/c.md");
    expect(transfers.items).toMatchObject([{ kind: "upload", filename: "c.md", state: "done" }]);
    expect(ui.status).toBe("Uploaded 'docs/c.md'");
  });

  test("feeds the request's upload progress into the bubble", async () => {
    holdUploads();
    const upload = fileOps.uploadFilesTo("docs", [new File(["0123456789"], "c.md")]);
    await vi.waitFor(() => expect(HeldXhr.last?.body).toBeTruthy());

    HeldXhr.last!.progress(5, 10);
    // The bubble coalesces progress renders, so the half mark lands within one
    // coalescing window.
    await vi.waitFor(() => expect(transfers.items[0].progress).toBe(0.5));

    HeldXhr.last!.finish("docs/c.md", 10);
    await upload;
    expect(transfers.items[0]).toMatchObject({ state: "done", progress: 1 });
  });

  test("Cancel in the bubble aborts the request", async () => {
    holdUploads();
    const upload = fileOps.uploadFilesTo("docs", [new File(["0123456789"], "c.md")]);
    await vi.waitFor(() => expect(HeldXhr.last?.body).toBeTruthy());

    transfers.items[0].cancel!();
    await upload;

    expect(HeldXhr.last!.aborted).toBe(true);
    expect(transfers.items[0].state).toBe("cancelled");
    expect(ui.status).toBe("Upload cancelled");
  });

  test("refuses a name that already exists, before sending anything", async () => {
    const upload = vi.spyOn(api, "uploadFile");

    await fileOps.uploadFilesTo("docs", [new File(["dup"], "b.md")]);

    expect(ui.status).toBe("upload failed: 'docs/b.md' already exists");
    expect(upload).not.toHaveBeenCalled();
    expect(transfers.items).toEqual([]);
  });
});

describe("replacing a file", () => {
  test("goes through the bubble under the replaced file's name", async () => {
    await fileOps.replaceFileAt("a.md", new File(["new body"], "other.md"));

    expect(transfers.items).toMatchObject([{ kind: "upload", filename: "a.md", state: "done" }]);
  });

  test("whose open tab's reload fails says so, not only that the file was replaced", async () => {
    resetLayout([fileTab({ id: "replaced-tab", path: "a.md", content: "old body", saved: "old body" })]);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("read failed"));
    try {
      await fileOps.replaceFileAt("a.md", new File(["new body"], "other.md"));
      expect(ui.status).toBe("Replaced 'a.md'; reloading its open tab failed, and the tab keeps the text it had");
    } finally {
      resetLayout([]);
      vi.restoreAllMocks();
    }
  });

  test("whose open tab's reload finds the file gone says so, not only that the file was replaced", async () => {
    resetLayout([fileTab({ id: "replaced-tab", path: "a.md", content: "old body", saved: "old body" })]);
    vi.spyOn(api, "readStream").mockRejectedValue(new Error("not found: a.md"));
    try {
      await fileOps.replaceFileAt("a.md", new File(["new body"], "other.md"));
      expect(ui.status).toBe("Replaced 'a.md'; reloading its open tab failed, and the tab keeps the text it had");
    } finally {
      resetLayout([]);
      vi.restoreAllMocks();
    }
  });

  test("with several open tabs says what happened to each one that did not take the new text", async () => {
    resetLayout([
      fileTab({ id: "reloads", path: "a.md", content: "old body", saved: "old body" }),
      fileTab({ id: "unsaved", path: "a.md", content: "typed", saved: "old body" }),
      fileTab({ id: "fails", path: "a.md", content: "old body", saved: "old body" }),
    ]);
    let reads = 0;
    vi.spyOn(api, "readStream").mockImplementation(async () => {
      reads += 1;
      if (reads === 2) throw new Error("read failed");
      return { path: "a.md", content: "new body", mtime: 2, mtime_ns: "2", writable: true };
    });
    try {
      await fileOps.replaceFileAt("a.md", new File(["new body"], "other.md"));
      expect(ui.status).toBe(
        "Replaced 'a.md'; 1 of its 3 open tabs has unsaved changes and was not reloaded; " +
          "reloading 1 of its 3 open tabs failed, and the tab keeps the text it had",
      );
    } finally {
      resetLayout([]);
      vi.restoreAllMocks();
    }
  });
});

describe("api.uploadFile", () => {
  test("posts the folder and the file to /api/fs/upload", async () => {
    holdUploads();
    const file = new File(["fresh"], "c.md");
    const sent = api.uploadFile(file, "docs");

    const xhr = HeldXhr.last!;
    expect(xhr.method).toBe("POST");
    expect(new URL(xhr.url, "http://x").pathname).toBe("/api/fs/upload");
    expect(xhr.body?.get("dir")).toBe("docs");
    expect(xhr.body?.get("file")).toBe(file);
    xhr.finish("docs/c.md", 5);
    await expect(sent).resolves.toEqual({ path: "docs/c.md", size: 5 });
  });

  test("aborts the request when its signal fires", async () => {
    holdUploads();
    const abort = new AbortController();
    const sent = api.uploadFile(new File(["fresh"], "c.md"), "docs", { signal: abort.signal });

    abort.abort();

    await expect(sent).rejects.toMatchObject({ name: "AbortError" });
    expect(HeldXhr.last!.aborted).toBe(true);
  });
});

describe("the status bar", () => {
  test("offers a Transfers launcher counting the rows, which opens the bubble", async () => {
    holdUploads();
    void fileOps.uploadFilesTo("docs", [new File(["fresh"], "c.md")]);
    await vi.waitFor(() => expect(transfers.items).toHaveLength(1));
    const target = document.createElement("div");
    document.body.append(target);
    const view = mount(AppStatusBar, { target });
    try {
      flushSync();
      const launcher = target.querySelector<HTMLButtonElement>('[aria-label="Show transfers"]')!;
      expect(launcher.textContent?.replace(/\s+/g, " ").trim()).toBe("⇅ Transfers (1)");
      expect(target.textContent).not.toContain("uploading");

      launcher.click();
      expect(transfers.shown).toBe(true);
    } finally {
      unmount(view);
      target.remove();
      HeldXhr.last?.abort();
    }
  });
});


test("pagehide keeps an aborted browser upload interrupted after its rejection settles", async () => {
  vi.useFakeTimers();
  holdUploads();
  const upload = fileOps.uploadFilesTo("docs", [new File(["0123456789"], "c.md")]);
  await vi.waitFor(() => expect(HeldXhr.last?.body).toBeTruthy());
  HeldXhr.last!.progress(5, 10);
  const key = `chan.transfers:${sessionWindowId()}`;

  window.dispatchEvent(new Event("pagehide"));
  const record = sessionStorage.getItem(key);
  await upload;
  expect(HeldXhr.last!.aborted, "XHR abort rejects the request").toBe(true);
  expect(transfers.items[0].state, "the transport settled in memory").toBe("cancelled");
  expect(sessionStorage.getItem(key), "cancel's rejection cannot replace the teardown record").toBe(record);
  await vi.advanceTimersByTimeAsync(100);
  expect(sessionStorage.getItem(key), "pending progress cannot replace the teardown record").toBe(record);

  transfers.items = [];
  restoreTransfers(() => vi.fn());
  expect(transfers.items[0], "a fresh page reads an interrupted upload").toMatchObject({ state: "interrupted", retry: null });
});
