// @vitest-environment jsdom
//
// A menu whose content grows after it opened (rows a host answers once the
// menu is up) is clamped into the viewport again.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, expect, test, vi } from "vitest";
import HamburgerMenu from "./HamburgerMenu.svelte";

let reports: Array<() => void> = [];

class FakeResizeObserver {
  callback: () => void;
  constructor(callback: () => void) {
    this.callback = callback;
  }
  observe(): void {
    reports.push(() => this.callback());
  }
  unobserve(): void {}
  disconnect(): void {
    reports = [];
  }
}

afterEach(() => {
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
  reports = [];
});

function rect(top: number, height: number, width: number): DOMRect {
  return { x: 0, y: top, top, left: 0, width, height, right: width, bottom: top + height, toJSON: () => ({}) } as DOMRect;
}

test("a menu whose rows arrive after it opened is clamped into the viewport again", () => {
  vi.stubGlobal("ResizeObserver", FakeResizeObserver);
  // Frames run at once.
  vi.stubGlobal("requestAnimationFrame", (run: FrameRequestCallback) => {
    run(0);
    return 0;
  });
  vi.stubGlobal("cancelAnimationFrame", () => {});
  const host = document.createElement("div");
  document.body.append(host);
  const menu = mount(HamburgerMenu, { target: host, props: { height: 100 } });
  flushSync();
  const trigger = host.querySelector<HTMLButtonElement>(".hamburger-trigger")!;
  let menuHeight = 100;
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    if (this === trigger) return rect(480, 20, 30);
    // The open animation's transformed box, smaller than the layout box.
    if (this.classList.contains("hamburger-menu")) return rect(0, menuHeight * 0.9, 240);
    return rect(0, 0, 0);
  });
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLElement) {
    return this.classList.contains("hamburger-menu") ? menuHeight : 0;
  });
  vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockImplementation(function (this: HTMLElement) {
    return this.classList.contains("hamburger-menu") ? 240 : 0;
  });
  try {
    trigger.click();
    flushSync();
    const box = document.querySelector<HTMLElement>(".hamburger-menu")!;
    expect(parseFloat(box.style.top), "placed under the trigger").toBe(506);
    for (const report of reports) report();
    expect(parseFloat(box.style.top), "the first report is the box as placed").toBe(506);

    // 260 px under a 506 px anchor ends past the 8 px margin, while the
    // animation's 234 px box would still seem to fit.
    menuHeight = 260;
    for (const report of reports) report();
    flushSync();
    expect(parseFloat(box.style.top) + 260).toBeLessThanOrEqual(window.innerHeight - 8);
  } finally {
    unmount(menu);
  }
});

test("the first frame's clamp measures the layout box, not the opening animation's", () => {
  // No observer: only the first frame's clamp places the menu, and the
  // frame runs once the menu is in the DOM.
  vi.stubGlobal("ResizeObserver", undefined);
  const frames: FrameRequestCallback[] = [];
  vi.stubGlobal("requestAnimationFrame", (run: FrameRequestCallback) => {
    frames.push(run);
    return frames.length;
  });
  const host = document.createElement("div");
  document.body.append(host);
  const menu = mount(HamburgerMenu, { target: host, props: { height: 100 } });
  flushSync();
  const trigger = host.querySelector<HTMLButtonElement>(".hamburger-trigger")!;
  // 260 px under a 506 px anchor ends past the 8 px margin of a 768 px
  // viewport; the animation's 234 px box would still seem to fit.
  vi.spyOn(Element.prototype, "getBoundingClientRect").mockImplementation(function (this: Element) {
    if (this === trigger) return rect(480, 20, 30);
    if (this.classList.contains("hamburger-menu")) return rect(0, 234, 240);
    return rect(0, 0, 0);
  });
  vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockImplementation(function (this: HTMLElement) {
    return this.classList.contains("hamburger-menu") ? 260 : 0;
  });
  vi.spyOn(HTMLElement.prototype, "offsetWidth", "get").mockImplementation(function (this: HTMLElement) {
    return this.classList.contains("hamburger-menu") ? 240 : 0;
  });
  try {
    trigger.click();
    flushSync();
    const box = document.querySelector<HTMLElement>(".hamburger-menu")!;
    expect(parseFloat(box.style.top), "placed by the estimate first").toBe(506);
    expect(frames).toHaveLength(1);
    frames[0](0);
    flushSync();
    expect(parseFloat(box.style.top) + 260).toBeLessThanOrEqual(window.innerHeight - 8);
  } finally {
    unmount(menu);
  }
});
