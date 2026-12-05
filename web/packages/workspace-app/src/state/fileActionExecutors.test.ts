// @vitest-environment jsdom
//
// The PDF export names the document it exports by its last path component,
// cut at `/` alone: a name that holds `\` is shown and saved whole.

import { afterEach, describe, expect, test, vi } from "vitest";

const h = vi.hoisted(() => ({
  statuses: [] as string[],
  read: null as null | (() => Promise<{ content: string }>),
  app: false,
  phone: false,
  android: false,
}));

vi.mock("./store.svelte", () => ({
  effectiveHybridSurfaceTheme: () => "light",
  setTransientStatus: (text: string) => h.statuses.push(text),
  ui: { status: null, statusKind: null },
}));
vi.mock("../api/client", () => ({
  api: { read: vi.fn(async () => h.read!()) },
}));
// A Tauri app runs the desktop's generated download only when it advertises
// it: chan-desktop does, the phone apps do not.
vi.mock("../api/desktop", () => ({
  isTauriDesktop: () => h.app,
  saveBytesToDownloads: vi.fn(),
}));
vi.mock("../api/nativeVocabulary", () => ({
  hostRunsTransfer: (command: string) => h.app && !h.phone && command === "begin_generated_download",
  hostSavesPageBytes: () => !h.android,
}));
vi.mock("../api/download", () => ({ downloadBytes: vi.fn() }));
vi.mock("../editor/pdf_export", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../editor/pdf_export")>()),
  exportMarkdownToPdf: vi.fn(async () => new Uint8Array([37, 80, 68, 70])),
}));

import { saveBytesToDownloads } from "../api/desktop";
import { downloadBytes } from "../api/download";
import { exportPathToPdf } from "./fileActionExecutors";
import { ui } from "./store.svelte";

afterEach(() => {
  h.statuses = [];
  h.read = null;
  h.app = false;
  h.phone = false;
  h.android = false;
  vi.clearAllMocks();
});

describe("exporting a document whose name holds a backslash", () => {
  test("the status names the document whole", async () => {
    h.read = async () => {
      throw new Error("unreadable");
    };

    await exportPathToPdf("dir/a\\b.md");

    expect(h.statuses[0]).toBe("exporting a\\b.md...");
    expect(ui.status).toBe("PDF export failed: unreadable");
  });

  test("the saved file keeps the whole name", async () => {
    h.read = async () => ({ content: "# a" });

    await exportPathToPdf("dir/a\\b.md");

    expect(downloadBytes).toHaveBeenCalledWith(expect.any(Uint8Array), "a\\b.pdf", "application/pdf");
    expect(h.statuses.at(-1)).toBe("exported a\\b.pdf");
  });
});

describe("where the PDF goes", () => {
  test("chan-desktop saves it through its own Downloads pipeline", async () => {
    h.app = true;
    h.read = async () => ({ content: "# a" });

    await exportPathToPdf("notes/a.md");

    expect(saveBytesToDownloads).toHaveBeenCalledWith(expect.any(Uint8Array), "a.pdf");
    expect(downloadBytes).not.toHaveBeenCalled();
  });

  test("a phone app hands it to the WebView's own download, as a browser does", async () => {
    h.app = true;
    h.phone = true;
    h.read = async () => ({ content: "# a" });

    await exportPathToPdf("notes/a.md");

    expect(downloadBytes).toHaveBeenCalledWith(expect.any(Uint8Array), "a.pdf", "application/pdf");
    expect(saveBytesToDownloads).not.toHaveBeenCalled();
    expect(h.statuses.at(-1)).toBe("exported a.pdf");
  });
});

describe("in the Android app", () => {
  test("the export says it is not available rather than claiming a file it cannot save", async () => {
    h.app = true;
    h.phone = true;
    h.android = true;
    h.read = async () => ({ content: "# a" });

    await exportPathToPdf("notes/a.md");

    expect(downloadBytes).not.toHaveBeenCalled();
    expect(saveBytesToDownloads).not.toHaveBeenCalled();
    expect(h.statuses).not.toContain("exported a.pdf");
    expect(ui.status).toBe("PDF export failed: not available in the Android app yet");
  });
});
