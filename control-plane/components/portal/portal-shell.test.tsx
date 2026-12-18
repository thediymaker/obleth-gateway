import { act } from "react";
import type { Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { queryRoot } from "@/components/query-root.test-util";

const nav = vi.hoisted(() => ({ path: "/portal/models" }));
vi.mock("next/navigation", () => ({ usePathname: () => nav.path, useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }) }));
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
  nav.path = "/portal/models";
  host = document.createElement("div");
  document.body.append(host);
  root = queryRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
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

it("works without browser storage: reading is refused and writing is over quota", async () => {
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => { throw new DOMException("denied", "SecurityError"); });
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => { throw new DOMException("full", "QuotaExceededError"); });
  const show = () => act(async () => root.render(<PortalShell username="Ada Lee" tenant={lab} tenants={[lab]} role="user" version="1.0.0"><p>page</p></PortalShell>));
  await show();
  expect(host.textContent).toContain("page");
  await act(async () => host.querySelector<HTMLButtonElement>('button[aria-label="Collapse sidebar"]')!.click());
  expect(host.querySelector('button[aria-label="Expand sidebar"]')).not.toBeNull();
  nav.path = "/portal/keys";
  await show();
  expect(host.textContent).toContain("page");
  expect(host.querySelector('button[aria-label="Expand sidebar"]')).not.toBeNull();
});
