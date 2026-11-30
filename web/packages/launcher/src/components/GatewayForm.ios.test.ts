// iOS surface: GatewayForm hides the desktop-only WireGuard file path input
// and desktop-specific copy while keeping Generate WireGuard key enrollment
// and gateway add/edit submission active.
import { describe, it, expect, afterEach, vi } from "vitest";
import { mount, unmount, flushSync } from "svelte";
import GatewayForm from "./GatewayForm.svelte";
import { backend } from "../api/backend";
import type { GatewayEntry } from "../api/library";
import { library } from "../state/library.svelte";

vi.mock("../state/capabilities", () => ({
  readOnly: false,
  canMutateRegistry: true,
  hasDesktopBridge: true,
  selfManagedWindows: false,
  hostOs: "other",
  isIOS: true,
  isMobile: true,
}));

vi.mock("../api/backend", async () => {
  const { mockApi } = await import("../api/mock");
  return { backend: mockApi };
});

const URL_ = "https://gw.chan.app";

function gw(over: Partial<GatewayEntry> = {}): GatewayEntry {
  return {
    id: "gw-ios-1",
    url: URL_,
    label: "",
    enabled: true,
    status: "disconnected",
    pending_signin: false,
    devserver_count: 0,
    last_error: null,
    wireguard: null,
    ...over,
  };
}

let target: HTMLElement | null = null;
let app: Record<string, unknown> | null = null;

function render(editing: GatewayEntry | null = null): {
  el: HTMLElement;
  onsaved: ReturnType<typeof vi.fn>;
} {
  const onsaved = vi.fn();
  target = document.createElement("div");
  document.body.appendChild(target);
  app = mount(GatewayForm, { target, props: { editing, onsaved } });
  flushSync();
  return { el: target, onsaved };
}

function setInput(input: HTMLInputElement, value: string): void {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
}

function btn(el: HTMLElement, text: string): HTMLButtonElement {
  const found = [...el.querySelectorAll("button")].find((x) => x.textContent?.includes(text));
  if (!found) throw new Error(`no button containing "${text}"`);
  return found as HTMLButtonElement;
}

async function settle(): Promise<void> {
  for (let i = 0; i < 4; i++) await new Promise((r) => setTimeout(r, 0));
  flushSync();
}

afterEach(async () => {
  if (app) unmount(app);
  target?.remove();
  target = null;
  app = null;
  library.gateways = [];
  vi.restoreAllMocks();
  const { resetMockGateways } = await import("../api/mock");
  resetMockGateways();
});

describe("GatewayForm on the iOS surface", () => {
  it("hides the desktop WireGuard file path input and desktop key copy", () => {
    const { el } = render();
    expect(el.querySelector('input[placeholder="~/.config/chan/gateway.conf"]')).toBeNull();
    expect(el.textContent).not.toContain("WireGuard file");
    expect(el.textContent).not.toContain("chmod 600");
    expect(el.textContent).not.toContain("The desktop keeps the private key");
    expect(el.textContent).toContain("The device keeps the private key");
    expect(btn(el, "Generate WireGuard key")).toBeTruthy();

    unmount(app!);
    target!.remove();
    app = null;
    target = null;

    const edit = render(gw({ label: "prod" }));
    expect(edit.el.querySelector('input[placeholder="~/.config/chan/gateway.conf"]')).toBeNull();
    expect(edit.el.querySelector(".intro")?.textContent).not.toContain("WireGuard file");
    expect(edit.el.querySelector(".intro")?.textContent).toContain("Rename this gateway.");
  });

  it("generates a WireGuard key and saves the gateway without a file path", async () => {
    const add = vi.spyOn(backend, "addGateway");
    const generate = vi.spyOn(backend, "generateWireguardKey");
    const update = vi.spyOn(backend, "updateGateway");
    const { el, onsaved } = render();

    const urlInput = el.querySelector<HTMLInputElement>(
      'input[placeholder="https://gateway.example.com"]',
    )!;
    const nameInput = el.querySelector<HTMLInputElement>(
      'input[placeholder="Defaults to the URL host"]',
    )!;

    setInput(urlInput, URL_);
    btn(el, "Generate WireGuard key").click();
    await settle();

    expect(add).toHaveBeenCalledTimes(1);
    expect(JSON.stringify(add.mock.calls[0][0])).toBe(JSON.stringify({ url: URL_ }));
    expect(generate).toHaveBeenCalledTimes(1);
    const id = generate.mock.calls[0][0];

    const keyInput = el.querySelector<HTMLInputElement>('input[aria-label="WireGuard public key"]');
    expect(keyInput).not.toBeNull();
    expect(keyInput!.value).toHaveLength(44);
    expect(btn(el, "Done")).toBeTruthy();

    setInput(nameInput, "ios-prod");
    btn(el, "Done").click();
    await settle();

    expect(update).toHaveBeenCalledTimes(1);
    expect(update.mock.calls[0][0]).toBe(id);
    expect(JSON.stringify(update.mock.calls[0][1])).toBe(
      JSON.stringify({ url: URL_, label: "ios-prod" }),
    );
    expect(onsaved).toHaveBeenCalledExactlyOnceWith(id);
  });

  it("submits a new gateway directly without WireGuard file fields", async () => {
    const add = vi.spyOn(backend, "addGateway");
    const { el, onsaved } = render();

    const urlInput = el.querySelector<HTMLInputElement>(
      'input[placeholder="https://gateway.example.com"]',
    )!;
    const nameInput = el.querySelector<HTMLInputElement>(
      'input[placeholder="Defaults to the URL host"]',
    )!;

    setInput(urlInput, URL_);
    setInput(nameInput, "direct-ios");
    btn(el, "Add gateway").click();
    await settle();

    expect(add).toHaveBeenCalledTimes(1);
    expect(JSON.stringify(add.mock.calls[0][0])).toBe(
      JSON.stringify({ url: URL_, label: "direct-ios" }),
    );
    expect(onsaved).toHaveBeenCalledTimes(1);
  });
});
