// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { mount, tick, unmount } from "svelte";
import { afterEach, describe, expect, test, vi } from "vitest";
import EmptyPaneCarousel from "./EmptyPaneCarousel.svelte";
import { setNotifyHandler } from "../state/notify.svelte";

const pluginScript = readFileSync("src/components/__tests__/fixtures/opener-init-iife.js.txt", "utf8");
const mounted: Array<Record<string, any>> = [];
let pluginListener: EventListener | undefined;

afterEach(() => {
  if (pluginListener) window.removeEventListener("click", pluginListener);
  pluginListener = undefined;
  for (const component of mounted.splice(0)) unmount(component);
  setNotifyHandler((message) => console.warn(message));
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
});

async function aboutLinks(): Promise<HTMLAnchorElement[]> {
  const target = document.createElement("div");
  document.body.append(target);
  mounted.push(mount(EmptyPaneCarousel, { target, props: { slide: 2, active: false } }));
  await tick();
  const links = [...target.querySelectorAll<HTMLAnchorElement>(".about-link")];
  expect(links.map((link) => link.href)).toEqual([
    "https://chan.app/",
    "https://github.com/hexcroft/chan",
  ]);
  return links;
}

function injectPluginListener(): void {
  const add = vi.spyOn(window, "addEventListener");
  new Function(pluginScript)();
  const call = add.mock.calls.find(([name]) => name === "click");
  expect(call).toBeDefined();
  pluginListener = call![1] as EventListener;
  add.mockRestore();
}

describe("dashboard external links", () => {
  test.each([{}, { ctrlKey: true }, { shiftKey: true }, { metaKey: true }])(
    "routes desktop clicks through chan before the plugin listener: %j",
    async (modifiers) => {
      const links = await aboutLinks();
      const invoke = vi.fn().mockResolvedValue(undefined);
      vi.stubGlobal("__TAURI_INTERNALS__", { invoke });
      injectPluginListener();
      for (const link of links) {
        const event = new MouseEvent("click", { bubbles: true, cancelable: true, ...modifiers });
        link.querySelector("span")!.dispatchEvent(event);
        expect(event.defaultPrevented).toBe(true);
        expect(invoke).toHaveBeenLastCalledWith("open_external_url", { url: link.href });
      }
      expect(invoke).toHaveBeenCalledTimes(links.length);
    },
  );

  test.each([
    "Command open_external_url not found",
    "Command open_external_url not allowed by ACL",
    "open_external_url not allowed. Command not found",
  ])("an older shell opens an About link once after %s", async (error) => {
    const [link] = await aboutLinks();
    const invoke = vi.fn().mockRejectedValueOnce(error).mockResolvedValue(undefined);
    vi.stubGlobal("__TAURI_INTERNALS__", { invoke });
    injectPluginListener();
    const event = new MouseEvent("click", { bubbles: true, cancelable: true });
    link.querySelector("span")!.dispatchEvent(event);
    expect(event.defaultPrevented).toBe(true);
    await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));
    expect(invoke.mock.calls).toEqual([
      ["open_external_url", { url: link.href }],
      ["plugin:opener|open_url", { url: link.href }],
    ]);
  });

  test.each(["external links must use http, https, mailto or tel", "opening an external link: no app found"])(
    "an About opener failure keeps navigation cancelled without invoking the plugin: %s",
    async (error) => {
      const [link] = await aboutLinks();
      const invoke = vi.fn().mockRejectedValueOnce(error).mockResolvedValue(undefined);
      vi.stubGlobal("__TAURI_INTERNALS__", { invoke });
      injectPluginListener();
      const notifications: string[] = [];
      setNotifyHandler((message) => notifications.push(message));
      const event = new MouseEvent("click", { bubbles: true, cancelable: true });
      link.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(true);
      await vi.waitFor(() => expect(notifications).toEqual(["Couldn't open link in browser - URL copied to clipboard"]));
      expect(invoke.mock.calls).toEqual([
        ["open_external_url", { url: link.href }],
        ["write_clipboard_text", { text: link.href }],
      ]);
    },
  );

  test("preserves normal browser anchor navigation, including modified clicks", async () => {
    const links = await aboutLinks();
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    for (const modifiers of [{}, { ctrlKey: true }, { shiftKey: true }, { metaKey: true }]) {
      for (const link of links) {
        const event = new MouseEvent("click", { bubbles: true, cancelable: true, ...modifiers });
        link.dispatchEvent(event);
        expect(event.defaultPrevented).toBe(false);
      }
    }
    expect(open).not.toHaveBeenCalled();
  });

  test("does not open a desktop link whose click is already handled", async () => {
    const [link] = await aboutLinks();
    const invoke = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("__TAURI_INTERNALS__", { invoke });
    const event = new MouseEvent("click", { bubbles: true, cancelable: true });
    event.preventDefault();
    link.dispatchEvent(event);
    expect(invoke).not.toHaveBeenCalled();
  });

  test("does not turn non-primary desktop clicks into a new open", async () => {
    const [link] = await aboutLinks();
    const invoke = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("__TAURI_INTERNALS__", { invoke });
    for (const button of [1, 2]) {
      const event = new MouseEvent("click", { bubbles: true, cancelable: true, button });
      link.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(false);
    }
    expect(invoke).not.toHaveBeenCalled();
  });

  test.each(["main.rs", "terminal_mode.rs"])(
    "disables automatic plugin URL dispatch in %s",
    (file) => {
      const source = readFileSync(`../../../desktop/src-tauri/src/${file}`, "utf8");
      expect(source.includes("tauri_plugin_opener::init()")).toBe(false);
      expect(/tauri_plugin_opener::Builder::new\(\)\s*\.open_js_links_on_click\(false\)\s*\.build\(\)/.test(source)).toBe(true);
    },
  );
});
