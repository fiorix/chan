import { afterEach, beforeEach, describe, expect, test, vi } from "vitest";

import {
  isTauriDesktop,
  openWebInspector,
  listDroppedFiles,
  readClipboardText,
  readPrimarySelection,
  writePrimarySelection,
  readDroppedFile,
  readGatewayCsrfToken,
  reloadWindow,
  runDesktopDownload,
  runDesktopUpload,
  saveBytesToDownloads,
  setWindowFullscreen,
  tauriInvoke,
  writeClipboardText,
} from "./desktop";
import { readClipboardPayload } from "./clipboard";
import { hostVocabulary, resetHostVocabularyForTests } from "./nativeVocabulary";
import { registerBeforeReloadHook } from "./reloadHooks";
import { sessionWindowId } from "./client";
import { transfers } from "../state/transfers.svelte";
import { closeCurrentLibraryWindow } from "./libraryCommand";

vi.mock("./libraryCommand", async (importOriginal) => ({
  ...(await importOriginal<typeof import("./libraryCommand")>()),
  closeCurrentLibraryWindow: vi.fn(async () => {}),
}));

type W = Window & typeof globalThis & {
  __TAURI__?: unknown;
  __TAURI_INTERNALS__?: unknown;
};

function clearTauriGlobals(): void {
  delete (window as W).__TAURI__;
  delete (window as W).__TAURI_INTERNALS__;
}

afterEach(() => {
  transfers.items = [];
  transfers.shown = false;
  vi.useRealTimers();
});

function setTauriInternals(invoke: (cmd: string, args?: unknown) => Promise<unknown>): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: { invoke },
    configurable: true,
  });
}

/// Tauri publishes the current window and webview labels through
/// `__TAURI_INTERNALS__.metadata`; the refusal record reads them from there.
function setTauriInternalsWithLabel(
  invoke: (cmd: string, args?: unknown) => Promise<unknown>,
  label: string,
): void {
  Object.defineProperty(window, "__TAURI_INTERNALS__", {
    value: {
      invoke,
      metadata: { currentWindow: { label }, currentWebview: { label } },
    },
    configurable: true,
  });
}

/// A fresh module instance, so the module-level refusal record starts null and
/// these cases stay order-independent.
async function freshDesktopModule(): Promise<typeof import("./desktop")> {
  vi.resetModules();
  return await import("./desktop");
}

describe("isTauriDesktop", () => {
  afterEach(clearTauriGlobals);

  test("returns false when neither global is set (web build)", () => {
    expect(isTauriDesktop()).toBe(false);
  });

  test("returns true when __TAURI__ is present (old Tauri runtime)", () => {
    Object.defineProperty(window, "__TAURI__", { value: {}, configurable: true });
    expect(isTauriDesktop()).toBe(true);
  });

  test("returns true when __TAURI_INTERNALS__ is present (Tauri 2 runtime)", () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    expect(isTauriDesktop()).toBe(true);
  });
});

describe("tauriInvoke", () => {
  afterEach(clearTauriGlobals);

  test("throws when no Tauri runtime is present", async () => {
    await expect(tauriInvoke("anything")).rejects.toThrow(/not running under Tauri/);
  });

  test("dispatches via __TAURI_INTERNALS__.invoke", async () => {
    const spy = vi.fn().mockResolvedValue("ok");
    setTauriInternals(spy);
    await expect(tauriInvoke("ping")).resolves.toBe("ok");
    expect(spy).toHaveBeenCalledWith("ping", undefined);
  });
});

describe("requestCloseWindow outcome", () => {
  beforeEach(() => {
    clearTauriGlobals();
    resetHostVocabularyForTests();
    vi.mocked(closeCurrentLibraryWindow).mockReset().mockResolvedValue(undefined);
  });
  afterEach(clearTauriGlobals);

  test("names the browser-owned lifecycle without attempting a close", async () => {
    const { requestCloseWindow } = await import("./desktop");
    await expect(requestCloseWindow()).resolves.toEqual({ ok: false, reason: "The browser owns this window's lifecycle" });
  });

  test.each(["destroy failed", "Command request_close_window not allowed by ACL"])("reports %s", async (reason) => {
    setTauriInternals(async () => { throw `  ${reason}  `; });
    const { requestCloseWindow } = await import("./desktop");
    await expect(requestCloseWindow()).resolves.toEqual({ ok: false, reason });
  });

  test("reports a Tauri shell with no invoke bridge", async () => {
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {}, configurable: true });
    const { requestCloseWindow } = await import("./desktop");
    await expect(requestCloseWindow()).resolves.toEqual({ ok: false, reason: "tauriInvoke(request_close_window): not running under Tauri" });
  });

  test("reports a native close that succeeded", async () => {
    setTauriInternals(async () => {});
    const { requestCloseWindow } = await import("./desktop");
    await expect(requestCloseWindow()).resolves.toEqual({ ok: true });
  });

  test.each(["success", "library failure", "navigation failure"])("reports the mobile fallback's %s", async (outcome) => {
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") return { commands: ["mobile_back_to_computers"] };
      if (cmd === "request_close_window") throw "Command request_close_window not allowed by ACL";
      if (cmd === "mobile_back_to_computers" && outcome === "navigation failure") throw "  navigation failed  ";
    });
    setTauriInternals(invoke);
    if (outcome === "library failure") vi.mocked(closeCurrentLibraryWindow).mockRejectedValueOnce(new Error("  library failed  "));
    const { requestCloseWindow } = await import("./desktop");
    await expect(requestCloseWindow()).resolves.toEqual(outcome === "success"
      ? { ok: true }
      : { ok: false, reason: outcome === "library failure" ? "library failed" : "navigation failed" });
    expect(closeCurrentLibraryWindow).toHaveBeenCalledTimes(1);
    expect(invoke.mock.calls.some(([cmd]) => cmd === "mobile_back_to_computers")).toBe(outcome !== "library failure");
  });
});

// The desktop's write_clipboard_text returns Result<(), String>, and Tauri
// rejects a failed command with that bare string.
// The phone apps list a page's tunnels only where the host advertises the
// command; the desktop and a browser list none without asking.
describe("listPhoneTunnels", () => {
  beforeEach(() => resetHostVocabularyForTests());
  afterEach(() => {
    clearTauriGlobals();
    resetHostVocabularyForTests();
  });

  test("asks a host that offers the list", async () => {
    const rows = [{ id: "tun-1", url: "http://127.0.0.1:8080/", devserverPort: 3000 }];
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") return { commands: ["list_reverse_tunnels"] };
      if (cmd === "list_reverse_tunnels") return rows;
    });
    setTauriInternals(invoke);
    const { listPhoneTunnels } = await import("./desktop");
    await expect(listPhoneTunnels()).resolves.toEqual(rows);
  });

  test("lists nothing where the host does not offer it", async () => {
    const invoke = vi.fn(async (cmd: string) => {
      if (cmd === "native_vocabulary") return { commands: ["reload_window"] };
      throw new Error(`unexpected ${cmd}`);
    });
    setTauriInternals(invoke);
    const { listPhoneTunnels } = await import("./desktop");
    await expect(listPhoneTunnels()).resolves.toEqual([]);
    expect(invoke.mock.calls.map(([cmd]) => cmd)).toEqual(["native_vocabulary"]);
  });

  test("lists nothing in a browser", async () => {
    clearTauriGlobals();
    const { listPhoneTunnels } = await import("./desktop");
    await expect(listPhoneTunnels()).resolves.toEqual([]);
  });

  test("opens a tunnel's view by its id", async () => {
    const invoke = vi.fn(async () => {});
    setTauriInternals(invoke);
    const { openPhoneTunnel } = await import("./desktop");
    await openPhoneTunnel("tun-1");
    expect(invoke).toHaveBeenCalledWith("open_reverse_tunnel_view", { tunnelId: "tun-1" });
  });
});

describe("writeClipboardText", () => {
  afterEach(() => {
    clearTauriGlobals();
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: undefined });
    vi.restoreAllMocks();
  });

  test("falls back to the Clipboard API when the native write fails", async () => {
    setTauriInternals(async () => Promise.reject("not allowed"));
    const writeText = vi.fn(async () => {});
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    vi.spyOn(console, "warn").mockImplementation(() => {});

    await writeClipboardText("hello");

    expect(writeText).toHaveBeenCalledWith("hello");
  });

  test("fails with the native error when there is no Clipboard API to fall back on", async () => {
    setTauriInternals(async () => Promise.reject("not allowed"));
    vi.spyOn(console, "warn").mockImplementation(() => {});

    await expect(writeClipboardText("hello")).rejects.toBe("not allowed");
  });
});

describe("readGatewayCsrfToken", () => {
  afterEach(clearTauriGlobals);

  test("returns null outside Tauri", async () => {
    await expect(readGatewayCsrfToken()).resolves.toBeNull();
  });

  test("dispatches the no-argument gateway command", async () => {
    const invoke = vi.fn(async () => "csrf-current");
    setTauriInternals(invoke);

    await expect(readGatewayCsrfToken()).resolves.toBe("csrf-current");
    expect(invoke).toHaveBeenCalledWith("gateway_csrf_token", undefined);
  });

  test("treats an expected capability denial as unavailable", async () => {
    setTauriInternals(async () => {
      throw new Error("not allowed");
    });

    await expect(readGatewayCsrfToken()).resolves.toBeNull();
  });
});

/// The ACL refuses `gateway_csrf_token` before any command handler runs, so the
/// desktop side never sees the caller. These pin the webview-side record that
/// carries the refused window's origin and label into the console, which is what
/// distinguishes an origin that was never minted from a mismatched one.
describe("gateway CSRF refusal diagnostics", () => {
  afterEach(() => {
    clearTauriGlobals();
    vi.restoreAllMocks();
  });

  test("records the refused window's origin and label on a lib window", async () => {
    const desktop = await freshDesktopModule();
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    setTauriInternalsWithLabel(async () => {
      throw new Error("Not allowed to request resource");
    }, "lib-0a1b2c3d::w-4e5f6a7b");

    await expect(desktop.readGatewayCsrfToken()).resolves.toBeNull();

    expect(desktop.gatewayCsrfRefusal()).toEqual({
      origin: window.location.origin,
      windowLabel: "lib-0a1b2c3d::w-4e5f6a7b",
      webviewLabel: "lib-0a1b2c3d::w-4e5f6a7b",
      message: "Not allowed to request resource",
    });
    expect(errors).toHaveBeenCalledTimes(1);
  });

  test("records a refusal whatever label the window presents", async () => {
    const desktop = await freshDesktopModule();
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    setTauriInternalsWithLabel(async () => {
      throw new Error("not allowed");
    }, "workspace-window");

    await expect(desktop.readGatewayCsrfToken()).resolves.toBeNull();
    // A window whose label the minted capability does not match is a candidate
    // explanation, so it must be recorded rather than filtered away.
    expect(desktop.gatewayCsrfRefusal()?.windowLabel).toBe("workspace-window");
    expect(errors).toHaveBeenCalledTimes(1);
  });

  test("logs one line per distinct refusal, not one per request", async () => {
    const desktop = await freshDesktopModule();
    const errors = vi.spyOn(console, "error").mockImplementation(() => {});
    setTauriInternalsWithLabel(async () => {
      throw new Error("Not allowed to request resource");
    }, "lib-0a1b2c3d::w-4e5f6a7b");

    await desktop.readGatewayCsrfToken();
    await desktop.readGatewayCsrfToken();
    await desktop.readGatewayCsrfToken();

    expect(errors).toHaveBeenCalledTimes(1);
  });

  test("blockedWindowMessage keeps the browser wording outside Tauri", async () => {
    const desktop = await freshDesktopModule();
    expect(desktop.blockedWindowMessage("browser wording")).toBe("browser wording");
  });

  /// `window.open` returns null in every chan-desktop webview, so the desktop
  /// wording must not depend on a CSRF refusal having been recorded first --
  /// live testing showed that refusal never happens.
  test("blockedWindowMessage replaces the popup wording on desktop with no refusal", async () => {
    const desktop = await freshDesktopModule();
    setTauriInternals(async () => "unused");

    expect(desktop.gatewayCsrfRefusal()).toBeNull();
    const message = desktop.blockedWindowMessage("The browser blocked the new Chan window");
    expect(message).not.toContain("browser blocked");
    expect(message).toContain("chan-desktop could not open this Chan window natively");
  });
});

describe("dropped files", () => {
  test("lists the drop's files by name", async () => {
    const invoke = vi.fn().mockResolvedValue(["a.png", "b c.jpg"]);
    setTauriInternals(invoke);
    await expect(listDroppedFiles()).resolves.toEqual(["a.png", "b c.jpg"]);
    expect(invoke).toHaveBeenCalledExactlyOnceWith("dropped_files", undefined);
  });

  test("reads a file by its place in the list and answers its raw bytes", async () => {
    const invoke = vi.fn().mockResolvedValue(new Uint8Array([1, 2, 3]).buffer);
    setTauriInternals(invoke);
    await expect(readDroppedFile(1)).resolves.toEqual(new Uint8Array([1, 2, 3]));
    expect(invoke).toHaveBeenCalledExactlyOnceWith("read_dropped_file", { index: 1 });
  });

  test("takes the bytes as a number array too", async () => {
    setTauriInternals(vi.fn().mockResolvedValue([4, 5]));
    await expect(readDroppedFile(0)).resolves.toEqual(new Uint8Array([4, 5]));
  });

  test("rejects with the desktop's refusal", async () => {
    setTauriInternals(vi.fn().mockRejectedValue("no such file was just dropped on this window"));
    await expect(readDroppedFile(0)).rejects.toBe("no such file was just dropped on this window");
  });
});

describe("reloadWindow dispatch", () => {
  let reloadSpy: ReturnType<typeof vi.fn>;
  let originalLocation: Location;

  beforeEach(() => {
    reloadSpy = vi.fn();
    originalLocation = window.location;
    // jsdom's `window.location.reload` is non-configurable, so swap
    // the whole `location` object instead of patching the field.
    Object.defineProperty(window, "location", {
      value: { ...originalLocation, reload: reloadSpy },
      configurable: true,
      writable: true,
    });
  });

  afterEach(() => {
    clearTauriGlobals();
    Object.defineProperty(window, "location", {
      value: originalLocation,
      configurable: true,
      writable: true,
    });
  });

  test("falls back to window.location.reload() on web", async () => {
    await reloadWindow();
    expect(reloadSpy).toHaveBeenCalledTimes(1);
  });

  test("invokes reload_window IPC on chan-desktop", async () => {
    const invokeSpy = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invokeSpy);
    await reloadWindow();
    expect(invokeSpy).toHaveBeenCalledWith("reload_window", { tokenStored: false });
    expect(reloadSpy).not.toHaveBeenCalled();
  });

  test("falls back to window.location.reload() when reload_window IPC throws", async () => {
    const invokeSpy = vi.fn().mockRejectedValue(new Error("ipc fail"));
    setTauriInternals(invokeSpy);
    const consoleWarn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await reloadWindow();
    expect(invokeSpy).toHaveBeenCalledWith("reload_window", { tokenStored: false });
    expect(reloadSpy).toHaveBeenCalledTimes(1);
    consoleWarn.mockRestore();
  });

  test("runs departure hooks only at the reload boundary after mobile_recover_connection succeeds, never when recovery refuses", async () => {
    resetHostVocabularyForTests();
    const order: string[] = [];
    const unregister = registerBeforeReloadHook(() => {
      order.push("departure-flush");
    });
    const invokeSpy = vi.fn(async (cmd: string): Promise<unknown> => {
      order.push(cmd);
      if (cmd === "native_vocabulary") {
        return {
          version: "0.137.0",
          build: "mobile-test",
          commands: ["native_vocabulary", "mobile_recover_connection", "reload_window"],
        };
      }
      return undefined;
    });
    setTauriInternals(invokeSpy);
    try {
      await hostVocabulary();
      order.length = 0;

      await reloadWindow();
      expect(order).toEqual(["mobile_recover_connection", "departure-flush", "reload_window"]);
      expect(reloadSpy).not.toHaveBeenCalled();

      // Any resolved outcome (recovered or tooSoon) must proceed to departure hooks + reload_window.
      for (const outcome of ["recovered", "tooSoon"] as const) {
        order.length = 0;
        invokeSpy.mockImplementation(async (cmd: string) => {
          order.push(cmd);
          if (cmd === "mobile_recover_connection") return { outcome };
          return undefined;
        });
        await reloadWindow();
        expect(order, `resolved outcome ${outcome} must proceed to reload`).toEqual([
          "mobile_recover_connection",
          "departure-flush",
          "reload_window",
        ]);
      }

      order.length = 0;
      invokeSpy.mockImplementation(async (cmd: string) => {
        order.push(cmd);
        if (cmd === "mobile_recover_connection") throw new Error("listener bind failed");
        return undefined;
      });
      const consoleWarn = vi.spyOn(console, "warn").mockImplementation(() => {});
      await expect(reloadWindow()).rejects.toThrow("listener bind failed");
      expect(order, "departure hooks must not run when recovery refuses").toEqual([
        "mobile_recover_connection",
      ]);
      expect(reloadSpy).not.toHaveBeenCalled();
      consoleWarn.mockRestore();
    } finally {
      unregister();
      resetHostVocabularyForTests();
    }
  });
});

// chan-desktop reloads a page in place only while the page still holds its
// token where its own reload looks for it; a local window whose session
// storage was lost is navigated to its tokened URL instead. The page loads
// fresh here, so its transport takes the token from the URL into session
// storage itself, and the reading follows that storage, not the copy the
// page keeps in memory.
describe("reloadWindow reports whether the page still holds its token", () => {
  afterEach(() => {
    clearTauriGlobals();
    sessionStorage.clear();
    window.history.replaceState({}, "", "/");
  });

  test("held after the page takes it from its URL, gone once session storage loses it", async () => {
    window.history.replaceState({}, "", "/?t=tok-1");
    vi.resetModules();
    const page = await import("./desktop");
    expect(window.location.search, "fixture: the page took its token out of the URL").toBe("");
    const invoke = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invoke);

    await page.reloadWindow();
    expect(invoke).toHaveBeenLastCalledWith("reload_window", { tokenStored: true });

    sessionStorage.clear();
    await page.reloadWindow();
    expect(invoke).toHaveBeenLastCalledWith("reload_window", { tokenStored: false });
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  // The page runs on after the loss and writes other keys, such as its layout
  // snapshot, so the storage a Reload finds is rarely empty.
  test("gone while session storage holds the page's later keys", async () => {
    window.history.replaceState({}, "", "/?t=tok-1");
    vi.resetModules();
    const page = await import("./desktop");
    const invoke = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invoke);

    sessionStorage.clear();
    sessionStorage.setItem("chan.layout.reload:w-1", "{}");
    await page.reloadWindow();
    expect(invoke).toHaveBeenCalledExactlyOnceWith("reload_window", { tokenStored: false });
  });

  test("gone when session storage cannot be read", async () => {
    window.history.replaceState({}, "", "/?t=tok-1");
    vi.resetModules();
    const page = await import("./desktop");
    const invoke = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invoke);

    await page.reloadWindow();
    expect(invoke, "fixture: the page holds its token").toHaveBeenLastCalledWith("reload_window", {
      tokenStored: true,
    });

    const read = vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => {
      throw new DOMException("The operation is insecure.", "SecurityError");
    });
    try {
      await page.reloadWindow();
    } finally {
      read.mockRestore();
    }
    expect(invoke).toHaveBeenLastCalledWith("reload_window", { tokenStored: false });
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  // An engine that blocks storage throws from the getter itself, before any
  // read of a key.
  test("gone when session storage cannot be reached", async () => {
    window.history.replaceState({}, "", "/?t=tok-1");
    vi.resetModules();
    const page = await import("./desktop");
    const invoke = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invoke);

    await page.reloadWindow();
    expect(invoke, "fixture: the page holds its token").toHaveBeenLastCalledWith("reload_window", {
      tokenStored: true,
    });

    const reach = vi.spyOn(window, "sessionStorage", "get").mockImplementation(() => {
      throw new DOMException("The operation is insecure.", "SecurityError");
    });
    try {
      await page.reloadWindow();
    } finally {
      reach.mockRestore();
    }
    expect(invoke).toHaveBeenLastCalledWith("reload_window", { tokenStored: false });
    expect(invoke).toHaveBeenCalledTimes(2);
  });
});

describe("setWindowFullscreen dispatch", () => {
  afterEach(clearTauriGlobals);

  test("is a no-op on web (no Tauri runtime)", async () => {
    // Would throw in tauriInvoke if it reached the IPC; the guard returns first.
    await expect(setWindowFullscreen(true)).resolves.toBeUndefined();
  });

  test("invokes the core window set_fullscreen command on chan-desktop", async () => {
    const invokeSpy = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invokeSpy);
    await setWindowFullscreen(true);
    expect(invokeSpy).toHaveBeenCalledWith("plugin:window|set_fullscreen", {
      value: true,
    });
    await setWindowFullscreen(false);
    expect(invokeSpy).toHaveBeenLastCalledWith("plugin:window|set_fullscreen", {
      value: false,
    });
  });

  test("swallows a failed IPC so the caller never throws", async () => {
    const invokeSpy = vi.fn().mockRejectedValue(new Error("acl denied"));
    setTauriInternals(invokeSpy);
    const consoleWarn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await expect(setWindowFullscreen(true)).resolves.toBeUndefined();
    expect(invokeSpy).toHaveBeenCalledTimes(1);
    consoleWarn.mockRestore();
  });
});

describe("openWebInspector dispatch", () => {
  afterEach(clearTauriGlobals);

  test("returns false on web (no Tauri runtime)", async () => {
    await expect(openWebInspector()).resolves.toBe(false);
  });

  test("invokes open_devtools IPC and returns true on chan-desktop", async () => {
    const invokeSpy = vi.fn().mockResolvedValue(undefined);
    setTauriInternals(invokeSpy);
    await expect(openWebInspector()).resolves.toBe(true);
    expect(invokeSpy).toHaveBeenCalledWith("open_devtools", undefined);
  });

  test("returns false when open_devtools IPC throws", async () => {
    const invokeSpy = vi.fn().mockRejectedValue(new Error("ipc fail"));
    setTauriInternals(invokeSpy);
    const consoleWarn = vi.spyOn(console, "warn").mockImplementation(() => {});
    await expect(openWebInspector()).resolves.toBe(false);
    consoleWarn.mockRestore();
  });
});

describe("native streaming transfers", () => {
  afterEach(clearTauriGlobals);

  test("download delegates the URL to Rust without creating an XHR body", async () => {
    const invokeSpy = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "native_transfer_status") return null;
      if (cmd === "download_file_native") return { path: "/Downloads/a.bin" };
      throw new Error(`unexpected ${cmd}`);
    });
    setTauriInternals(invokeSpy);

    await expect(
      runDesktopDownload(
        "http://127.0.0.1:4000/api/fs/a.bin?download=1&t=x",
        "a.bin",
      ),
    ).resolves.toBe("/Downloads/a.bin");

    expect(invokeSpy).toHaveBeenCalledWith(
      "download_file_native",
      expect.objectContaining({
        url: "http://127.0.0.1:4000/api/fs/a.bin?download=1&t=x",
        filename: "a.bin",
        transferId: expect.stringMatching(/^native-/),
      }),
    );
  });

  test("native upload returns server paths without File or byte IPC payloads", async () => {
    const invokeSpy = vi.fn(async (cmd: string): Promise<unknown> => {
      if (cmd === "native_transfer_status") return null;
      if (cmd === "upload_files_native") return [{ path: "docs/a.bin", size: 9 }];
      throw new Error(`unexpected ${cmd}`);
    });
    setTauriInternals(invokeSpy);

    const uploaded = await runDesktopUpload(
      { dir: "docs", multiple: true },
      null,
      "filesystem",
    );

    expect(uploaded).toEqual([{ path: "docs/a.bin", size: 9 }]);
    expect(invokeSpy).toHaveBeenCalledWith(
      "upload_files_native",
      expect.objectContaining({
        url: expect.stringContaining(`/api/fs/upload?w=${sessionWindowId()}&root=filesystem`),
        // The lane travels in the target too, so the desktop's validator
        // accepts an absolute filesystem path (a `C:\...` on Windows).
        target: { dir: "docs", multiple: true, root: "filesystem" },
        transferId: expect.stringMatching(/^native-/),
      }),
    );
  });

  // A standalone Files window is served by the terminal tenant, whose upload
  // route writes through the Files lane only when the query names the app; the
  // other lane has no replace and takes no window.
  test("native upload in a standalone Files window names the app and the window", async () => {
    const meta = document.createElement("meta");
    meta.setAttribute("name", "chan-files");
    meta.setAttribute("content", "1");
    document.head.appendChild(meta);
    window.history.replaceState(null, "", "/?w=w-files&kind=terminal");
    try {
      const urls: string[] = [];
      setTauriInternals(async (cmd: string, args?: unknown) => {
        if (cmd === "native_transfer_status") return null;
        if (cmd === "upload_files_native") {
          urls.push((args as { url: string }).url);
          return [{ path: "home/me/a.txt", size: 1 }];
        }
        throw new Error(`unexpected ${cmd}`);
      });

      await runDesktopUpload({ path: "home/me/a.txt", multiple: false }, "a.txt");
      await runDesktopUpload({ dir: "/srv/in", multiple: true }, null, "filesystem");

      const queries = urls.map((url) => new URL(url).searchParams);
      expect(queries.map((q) => [q.get("app"), q.get("w"), q.get("root")]), "the Files lane, this window").toEqual([
        ["files", "w-files", null],
        ["files", "w-files", "filesystem"],
      ]);
    } finally {
      meta.remove();
      window.history.replaceState(null, "", "/");
    }
  });

  test("a browser that refuses the clipboard read answers as an empty clipboard", async () => {
    clearTauriGlobals();
    const readText = vi.fn(async () => {
      throw new DOMException("Read permission denied.", "NotAllowedError");
    });
    Object.defineProperty(navigator, "clipboard", { value: { readText }, configurable: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    try {
      await expect(readClipboardText(), "nothing to paste").resolves.toBe("");
    } finally {
      delete (navigator as { clipboard?: unknown }).clipboard;
    }
  });

  test("generated bytes cross IPC only in bounded chunks", async () => {
    const appendSizes: number[] = [];
    const invokeSpy = vi.fn(async (cmd: string, args?: unknown) => {
      if (cmd === "begin_generated_download") return { handle: "sink-1" };
      if (cmd === "append_generated_download") {
        appendSizes.push(
          ((args as { bytes: number[] }).bytes).length,
        );
        return undefined;
      }
      if (cmd === "finish_generated_download") return { path: "/Downloads/report.pdf" };
      throw new Error(`unexpected ${cmd}`);
    });
    setTauriInternals(invokeSpy);

    await saveBytesToDownloads(new Uint8Array(128 * 1024 + 7), "report.pdf");

    expect(appendSizes).toEqual([64 * 1024, 64 * 1024, 7]);
  });
});


describe("cs paste text through the real desktop reader", () => {
  afterEach(() => {
    clearTauriGlobals();
    delete (navigator as { clipboard?: unknown }).clipboard;
    vi.restoreAllMocks();
  });

  test("a refused text read retains the permission hint", async () => {
    setTauriInternals(async () => { throw new Error("IPC not allowed"); });
    const readText = vi.fn().mockRejectedValue(new DOMException("Read permission denied.", "NotAllowedError"));
    Object.defineProperty(navigator, "clipboard", { value: { readText }, configurable: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    await expect(readClipboardPayload("text"), "the refusal keeps its explanation").rejects.toThrow(
      "clipboard access denied; focus the window or grant clipboard permission",
    );
    expect(readText).toHaveBeenCalledTimes(2);
  });

  test("a refused native text fallback still reaches the web payload reader", async () => {
    setTauriInternals(async () => { throw new Error("IPC not allowed"); });
    const readText = vi.fn().mockRejectedValueOnce(new DOMException("Read permission denied.", "NotAllowedError"))
      .mockResolvedValueOnce("permitted on retry");
    Object.defineProperty(navigator, "clipboard", { value: { readText }, configurable: true });
    vi.spyOn(console, "warn").mockImplementation(() => {});
    const result = await readClipboardPayload("text").catch((error: Error) => error.message);
    expect(result, "the web payload fallback can succeed").toEqual({ mime: "text/plain;charset=utf-8", bytes: new TextEncoder().encode("permitted on retry") });
    expect(readText).toHaveBeenCalledTimes(2);
  });
});


describe("PRIMARY selection bridge", () => {
  afterEach(() => { clearTauriGlobals(); vi.restoreAllMocks(); });

  test("the page reads and writes PRIMARY through its named commands", async () => {
    const invoke = vi.fn(async (cmd: string, _args?: unknown) => cmd === "read_primary_selection" ? "selected text" : undefined);
    setTauriInternals(invoke);
    expect(await readPrimarySelection()).toBe("selected text");
    await writePrimarySelection("joined selection\nwith a hard break");
    expect(invoke.mock.calls).toEqual([
      ["read_primary_selection", undefined],
      ["write_primary_selection", { text: "joined selection\nwith a hard break" }],
    ]);
  });

  test("an unsupported native selection never falls back to CLIPBOARD", async () => {
    const invoke = vi.fn(async (_cmd: string, _args?: unknown) => { throw new Error("PRIMARY not supported"); });
    setTauriInternals(invoke);
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    expect(await readPrimarySelection()).toBeNull();
    await writePrimarySelection("selected");
    expect(invoke.mock.calls.map(([cmd]) => cmd)).toEqual(["read_primary_selection", "write_primary_selection"]);
    expect(warn).toHaveBeenCalledTimes(2);
  });

  test("a browser cannot use PRIMARY", async () => {
    clearTauriGlobals();
    expect(await readPrimarySelection()).toBeNull();
    await expect(writePrimarySelection("selection")).resolves.toBeUndefined();
  });
});
