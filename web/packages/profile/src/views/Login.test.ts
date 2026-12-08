// @vitest-environment jsdom
//
// The sign-in page shows one button per provider the gateway answers with.
// A label in the answer (the operator's text for a generic OpenID Connect
// issuer) replaces the page's own name; the other providers keep theirs.

import { flushSync, mount, unmount } from "svelte";
import { afterEach, expect, test, vi } from "vitest";

const store = vi.hoisted(() => ({
  status: "anon",
  me: null,
  providers: [] as string[],
  labels: {} as Record<string, string>,
  error: null,
}));

vi.mock("../state/me.svelte", () => ({ meStore: store }));

import Login from "./Login.svelte";

let view: Record<string, unknown> | null = null;

afterEach(() => {
  if (view) unmount(view);
  view = null;
  document.body.innerHTML = "";
});

function buttons(providers: string[], labels: Record<string, string>): [string, string | null][] {
  store.providers = providers;
  store.labels = labels;
  const target = document.body.appendChild(document.createElement("div"));
  view = mount(Login, { target });
  flushSync();
  return [...target.querySelectorAll("a.provider")].map((a) => [
    a.textContent?.trim() ?? "",
    a.getAttribute("href"),
  ]);
}

test("an OIDC-only gateway shows one button with the operator's label", () => {
  expect(buttons(["oidc"], { oidc: "Acme SSO" })).toEqual([["Continue with Acme SSO", "/auth/oidc"]]);
});

test("the fixed providers keep the page's names beside a labelled issuer", () => {
  expect(buttons(["github", "gitlab", "oidc"], { oidc: "Acme SSO" })).toEqual([
    ["Continue with GitHub", "/auth/github"],
    ["Continue with GitLab", "/auth/gitlab"],
    ["Continue with Acme SSO", "/auth/oidc"],
  ]);
});

test("a gateway that sends no labels keeps every name", () => {
  expect(buttons(["google"], {})).toEqual([["Continue with Google", "/auth/google"]]);
});
