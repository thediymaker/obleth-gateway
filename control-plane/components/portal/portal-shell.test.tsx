import { act } from "react";
import type { Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { queryRoot } from "@/components/query-root.test-util";

vi.mock("next/navigation", () => ({ usePathname: () => "/portal/models", useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }) }));
vi.mock("@/lib/auth/client", () => ({ authClient: { signOut: vi.fn() } }));
import { PortalShell } from "./portal-shell";

let root: Root;
let host: HTMLDivElement;
const fetchMock = vi.fn(async (_url: RequestInfo | URL) => new Response("unauthorized", { status: 401 }));
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.stubGlobal("fetch", fetchMock);
  vi.stubGlobal("matchMedia", () => ({ matches: false }));
  host = document.createElement("div");
  document.body.append(host);
  root = queryRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

it("shows no gateway-wide figures, which are an administrator's, and asks for none", async () => {
  await act(async () => root.render(<PortalShell username="Ada Lee" tenantName="lab" role="user" version="1.0.0"><p>page</p></PortalShell>));
  await act(async () => new Promise((r) => setTimeout(r, 10)));
  expect(host.textContent).toContain("page");
  expect(host.textContent).not.toContain("Metrics unavailable");
  expect(fetchMock.mock.calls.map(([url]) => String(url))).not.toContain("/api/live/summary");
});
