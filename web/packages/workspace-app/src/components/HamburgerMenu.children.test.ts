// @vitest-environment jsdom
//
// The menu mounts its rows each time it opens and unmounts them as it
// closes, so a row component reads fresh state on every open (the pane
// menu's Tunnels rows list the phone's tunnels as they mount).

import { createRawSnippet, flushSync, mount, unmount } from "svelte";
import { afterEach, expect, test, vi } from "vitest";
import HamburgerMenu from "./HamburgerMenu.svelte";

afterEach(() => {
  vi.unstubAllGlobals();
  document.body.innerHTML = "";
});

test("the rows mount as the menu opens and unmount as it closes", () => {
  vi.stubGlobal("requestAnimationFrame", () => 0);
  let mounts = 0;
  let unmounts = 0;
  const host = document.createElement("div");
  document.body.append(host);
  const menu = mount(HamburgerMenu, {
    target: host,
    props: {
      children: createRawSnippet(() => ({
        render: () => '<li class="probe-row">row</li>',
        setup: () => {
          mounts += 1;
          return () => {
            unmounts += 1;
          };
        },
      })),
    },
  });
  flushSync();
  try {
    const trigger = host.querySelector<HTMLButtonElement>(".hamburger-trigger")!;
    expect(document.querySelector(".probe-row"), "closed: no rows").toBeNull();
    trigger.click();
    flushSync();
    expect(document.querySelector(".probe-row")).not.toBeNull();
    expect([mounts, unmounts]).toEqual([1, 0]);
    trigger.click();
    flushSync();
    expect(document.querySelector(".probe-row"), "closed again: no rows").toBeNull();
    expect([mounts, unmounts]).toEqual([1, 1]);
    trigger.click();
    flushSync();
    expect([mounts, unmounts], "a second open mounts the rows again").toEqual([2, 1]);
  } finally {
    unmount(menu);
  }
});
