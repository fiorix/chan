// The devserver form in the phone app, which runs no connect script: the
// script and auto-hide controls are greyed out, and a devserver is saved only
// with the token its pasted address carries. `isMobileAppShell` is a boot-time
// const, so it is pinned with a module mock for the whole file.
import { describe, it, expect, afterEach, vi } from "vitest";
import { mount, unmount, flushSync, tick } from "svelte";
import DevserverForm from "./DevserverForm.svelte";
import type { DevserverEntry } from "../api/library";

vi.mock("../state/capabilities", () => ({
  readOnly: false,
  canMutateRegistry: true,
  hasDesktopBridge: true,
  selfManagedWindows: false,
  hostOs: "other",
  isIOS: true,
  isMobile: true,
  isMobileAppShell: true,
}));

const saved = vi.hoisted(() => ({ calls: [] as unknown[][] }));
vi.mock("../state/library.svelte", () => ({
  saveDevserver: async (...args: unknown[]) => {
    saved.calls.push(args);
    return "ds-1";
  },
}));

let app: Record<string, unknown> | null = null;

function mountForm(editing: DevserverEntry | null = null): { onsaved: ReturnType<typeof vi.fn> } {
  const onsaved = vi.fn();
  app = mount(DevserverForm, { target: document.body, props: { editing, onsaved } });
  flushSync();
  return { onsaved };
}

function type(input: HTMLInputElement, value: string): void {
  input.value = value;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  flushSync();
}

function addressInput(): HTMLInputElement {
  return [...document.querySelectorAll<HTMLInputElement>(".devserver-form input[type='text']")][1];
}

async function submit(): Promise<void> {
  document.querySelector<HTMLButtonElement>(".form-footer .btn.primary")!.click();
  await tick();
  await tick();
  flushSync();
}

afterEach(() => {
  if (app) unmount(app);
  app = null;
  document.body.innerHTML = "";
  saved.calls = [];
});

describe("the devserver form in the phone app", () => {
  it("greys out the connect script and auto-hide, and says how to reach the devserver", () => {
    mountForm();
    expect(document.querySelector<HTMLTextAreaElement>(".devserver-form textarea")!.disabled).toBe(true);
    expect(document.querySelector<HTMLInputElement>(".devserver-form input[type='checkbox']")!.disabled).toBe(true);
    expect(addressInput().disabled).toBe(false);
    const tip = document.querySelector(".devserver-form .tip")!.textContent ?? "";
    expect(tip).toContain("chan devserver status --url");
    expect(tip).toContain("tailscale serve --bg 8787");
    expect(tip).toContain(".ts.net/?t=");
  });

  it("refuses the status URL's loopback address: it is the phone itself", async () => {
    const { onsaved } = mountForm();
    type(addressInput(), "http://127.0.0.1:8787/?t=tok");
    await submit();
    const error = document.querySelector(".devserver-form .error")?.textContent ?? "";
    expect(error).toContain("is this phone");
    expect(error).toContain("tailscale serve --bg 8787");
    expect(saved.calls).toHaveLength(0);
    expect(onsaved).not.toHaveBeenCalled();
  });

  it("refuses a plain-http address on another machine", async () => {
    const { onsaved } = mountForm();
    type(addressInput(), "http://100.101.102.103:8787/?t=tok");
    await submit();
    expect(document.querySelector(".devserver-form .error")?.textContent).toContain("over https only");
    expect(saved.calls).toHaveLength(0);
    expect(onsaved).not.toHaveBeenCalled();
  });

  it("refuses an address without a token", async () => {
    const { onsaved } = mountForm();
    type(addressInput(), "https://devbox.tail1234.ts.net");
    await submit();
    expect(document.querySelector(".devserver-form .error")?.textContent).toContain("with its token");
    expect(saved.calls).toHaveLength(0);
    expect(onsaved).not.toHaveBeenCalled();
  });

  it("saves an address that carries its token", async () => {
    const { onsaved } = mountForm();
    type(addressInput(), "https://devbox.tail1234.ts.net/?t=tok");
    await submit();
    expect(saved.calls).toHaveLength(1);
    expect(saved.calls[0][0]).toMatchObject({ host: "devbox.tail1234.ts.net", port: 443, token: "tok" });
    expect(onsaved).toHaveBeenCalledWith("ds-1");
  });

  it("asks for the token when an edit moves the address to another origin", async () => {
    const editing = {
      id: "ds-1",
      url: "https://devbox.tail1234.ts.net",
      host: "devbox.tail1234.ts.net",
      port: 443,
      label: "",
      script: "",
      status: "disconnected",
      has_token: true,
      auto_hide_control: false,
    } as unknown as DevserverEntry;
    const { onsaved } = mountForm(editing);
    type(addressInput(), "https://other.tail1234.ts.net");
    await submit();
    expect(document.querySelector(".devserver-form .error")?.textContent).toContain("needs its token");
    expect(saved.calls).toHaveLength(0);

    type(addressInput(), "https://other.tail1234.ts.net/?t=tok2");
    await submit();
    expect(saved.calls).toHaveLength(1);
    expect(saved.calls[0][0]).toMatchObject({ host: "other.tail1234.ts.net", token: "tok2" });
    expect(onsaved).toHaveBeenCalledWith("ds-1");
  });

  it("keeps a stored token when an edit leaves the address bare", async () => {
    const editing = {
      id: "ds-1",
      url: "https://devbox.tail1234.ts.net",
      host: "devbox.tail1234.ts.net",
      port: 443,
      label: "",
      script: "",
      status: "disconnected",
      has_token: true,
      auto_hide_control: false,
    } as unknown as DevserverEntry;
    const { onsaved } = mountForm(editing);
    await submit();
    expect(saved.calls).toHaveLength(1);
    expect(onsaved).toHaveBeenCalledWith("ds-1");
  });
});
