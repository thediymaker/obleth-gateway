import { act } from "react";
import type { Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { queryRoot } from "@/components/query-root.test-util";

vi.mock("next/navigation", () => ({ usePathname: () => "/portal/models", useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }) }));
vi.mock("@/lib/auth/client", () => ({ authClient: { signOut: vi.fn() } }));
vi.mock("@/app/actions/portal", () => ({ selectPortalTenant: vi.fn(async () => ({ ok: true })) }));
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

const lab = { id: "t1", name: "lab", level: "linked" as const, personal: false };
const klass = { id: "t2", name: "class", level: "manager" as const, personal: false };

it("shows no gateway-wide figures, which are an administrator's, and asks for none", async () => {
  await act(async () => root.render(<PortalShell username="Ada Lee" tenant={lab} tenants={[lab]} role="user" version="1.0.0"><p>page</p></PortalShell>));
  await act(async () => new Promise((r) => setTimeout(r, 10)));
  expect(host.textContent).toContain("page");
  expect(host.textContent).not.toContain("Metrics unavailable");
  expect(fetchMock.mock.calls.map(([url]) => String(url))).not.toContain("/api/live/summary");
});

it("with one tenant shows its name and no menu, and no People page for a linked account", async () => {
  await act(async () => root.render(<PortalShell username="Ada Lee" tenant={lab} tenants={[lab]} role="user" version="1.0.0"><p>page</p></PortalShell>));
  expect(host.textContent).toContain("lab");
  expect(host.querySelector('[aria-label^="Tenant: lab"]')).toBeNull();
  expect([...host.querySelectorAll("a")].map((a) => a.getAttribute("href"))).not.toContain("/portal/people");
});

it("with several tenants offers the others, and a manager gets the People page", async () => {
  await act(async () => root.render(<PortalShell username="Ada Lee" tenant={klass} tenants={[lab, klass]} role="user" version="1.0.0"><p>page</p></PortalShell>));
  expect(host.querySelector('[aria-label="Tenant: class. Show another tenant"]')).not.toBeNull();
  expect(host.textContent).toContain("Manager");
  expect([...host.querySelectorAll("a")].map((a) => a.getAttribute("href"))).toContain("/portal/people");
});
