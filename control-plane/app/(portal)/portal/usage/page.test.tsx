import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { ReactElement } from "react";

const request = vi.hoisted(() => ({ headers: new Headers() }));
vi.mock("next/headers", () => ({ headers: async () => request.headers }));
vi.mock("@/lib/auth/roles", () => ({ requireTenant: async () => "t1" }));
vi.mock("@/lib/obleth", () => ({ obleth: { usage: async () => [], usageKeysSummary: async () => [], usageLogs: async () => [] } }));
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
