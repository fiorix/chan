// The sign-in page reads the provider labels from this store. An identity
// older than the labels answers /api/providers without them; the store must
// still hold an object, or the page throws on its first lookup.

import { afterEach, expect, test, vi } from "vitest";

const api = vi.hoisted(() => ({ providers: vi.fn(), me: vi.fn() }));

vi.mock("../lib/api", async (original) => ({
  ...(await original<typeof import("../lib/api")>()),
  api,
}));

import { HttpError } from "../lib/api";
import { meStore } from "./me.svelte";

afterEach(() => {
  vi.clearAllMocks();
});

test("an answer without labels leaves an empty label map", async () => {
  api.providers.mockResolvedValue({ providers: ["github"] });
  api.me.mockRejectedValue(new HttpError(401, "unauthorized"));
  await meStore.load();
  expect(meStore.status).toBe("anon");
  expect(meStore.providers).toEqual(["github"]);
  expect(meStore.labels).toEqual({});
});

test("an answer with labels keeps them", async () => {
  api.providers.mockResolvedValue({ providers: ["oidc"], labels: { oidc: "Acme SSO" } });
  api.me.mockRejectedValue(new HttpError(401, "unauthorized"));
  await meStore.load();
  expect(meStore.labels).toEqual({ oidc: "Acme SSO" });
});
