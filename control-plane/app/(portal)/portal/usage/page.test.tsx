import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ReactElement } from "react";

const request = vi.hoisted(() => ({ headers: new Headers() }));
vi.mock("next/headers", () => ({ headers: async () => request.headers }));
const portal = vi.hoisted(() => ({ level: "linked", identity: null as { issuer: string; subject: string } | null }));
vi.mock("@/lib/portal-context", () => ({
  requirePortal: async () => ({ current: { id: "t1", name: "lab", kind: "standard", level: portal.level }, identity: portal.identity }),
}));
const row = (key_id: string) => ({ key_id, requests: 1 });
vi.mock("@/lib/obleth", () => ({
  obleth: {
    usage: async () => [{ model: "alpha", requests: 3 }],
    usageKeysSummary: async () => [row("mine"), row("theirs"), row("plain")],
    usageLogs: async () => [row("mine"), row("theirs"), row("plain")],
    listKeys: async () => [{ id: "mine" }, { id: "theirs" }, { id: "plain" }],
  },
}));
vi.mock("@/lib/obleth-accounts", () => ({
  accounts: {
    listOwnedKeys: async () => [
      { id: "mine", owner_issuer: "iss", owner_subject: "me" },
      { id: "theirs", owner_issuer: "iss", owner_subject: "them" },
    ],
  },
}));
import PortalUsagePage from "./page";

beforeEach(() => {
  vi.stubEnv("OBLETH_PROXY_BASE_URL", "http://gw-obleth:8080");
  request.headers = new Headers({ host: "obleth-control-plane:3000", "x-forwarded-host": "ai.example.edu", "x-forwarded-proto": "https" });
});
afterEach(() => vi.unstubAllEnvs());

const base = async () => ((await PortalUsagePage()) as ReactElement<{ gatewayBase: string }>).props.gatewayBase;

it("gives callers the address they reach the gateway by, never the dashboard's in-cluster one", async () => {
  expect(await base()).toBe("https://ai.example.edu");
  vi.stubEnv("OBLETH_PUBLIC_BASE_URL", "https://gateway.example.edu");
  expect(await base()).toBe("https://gateway.example.edu");
});

type Props = { usage: unknown[]; keyUsage: { key_id: string }[]; recent: { key_id: string }[] };
const shown = async () => {
  const props = ((await PortalUsagePage()) as ReactElement<Props>).props;
  return { totals: props.usage.length, keys: props.keyUsage.map((k) => k.key_id), recent: props.recent.map((k) => k.key_id) };
};

it("shows a member what their own keys did, and the tenant's totals", async () => {
  Object.assign(portal, { level: "member", identity: { issuer: "iss", subject: "me" } });
  expect(await shown()).toEqual({ totals: 1, keys: ["mine"], recent: ["mine"] });
});

it("shows a linked account the keys nobody is recorded as having made, and a manager all of them", async () => {
  Object.assign(portal, { level: "linked", identity: null });
  expect(await shown()).toEqual({ totals: 1, keys: ["plain"], recent: ["plain"] });
  Object.assign(portal, { level: "manager", identity: { issuer: "iss", subject: "me" } });
  expect((await shown()).keys).toEqual(["mine", "theirs", "plain"]);
});
