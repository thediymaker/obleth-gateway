// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AppShell } from "./app-shell";

const nav = vi.hoisted(() => ({ path: "/logs" }));
vi.mock("next/navigation", () => ({ usePathname: () => nav.path, useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }) }));
vi.mock("@/lib/auth/client", () => ({ authClient: { signOut: vi.fn() } }));
vi.mock("@/components/status-footer", () => ({ StatusFooter: () => null }));
vi.mock("@/components/obleth-logo", () => ({ OblethLogo: () => null }));

let host: HTMLDivElement;
let root: Root;
const scrolled = vi.fn();

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  Object.defineProperty(window, "matchMedia", { configurable: true, value: () => ({ matches: false }) });
  HTMLElement.prototype.scrollTo = scrolled as unknown as typeof HTMLElement.prototype.scrollTo;
  scrolled.mockReset();
  nav.path = "/logs";
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.restoreAllMocks();
});

const show = () => act(async () => root.render(<AppShell username="ada@example.org" version="1"><p>page</p></AppShell>));

it("scrolls the page area back to the top when another page opens", async () => {
  await show();
  expect(scrolled).not.toHaveBeenCalled();
  nav.path = "/models/glm";
  await show();
  expect(scrolled).toHaveBeenCalledWith({ top: 0 });
  expect(scrolled.mock.contexts.at(-1)).toBe(host.querySelector("main"));
});

it("keeps the scroll when the same page only changes its query string", async () => {
  await show();
  await show();
  expect(scrolled).not.toHaveBeenCalled();
});

it("goes back to where a page was left when the browser's back button returns to it", async () => {
  await show();
  const page = host.querySelector("main")!;
  page.scrollTop = 640;
  await act(async () => { page.dispatchEvent(new Event("scroll", { bubbles: true })); });
  nav.path = "/models/glm";
  await show();
  expect(scrolled).toHaveBeenLastCalledWith({ top: 0 });
  nav.path = "/logs";
  window.history.replaceState(null, "", "/logs");
  await act(async () => { window.dispatchEvent(new PopStateEvent("popstate")); });
  await show();
  expect(scrolled).toHaveBeenLastCalledWith({ top: 640 });
});

it("still opens the next page at the top after going back within one page", async () => {
  await show();
  window.history.replaceState(null, "", "/logs");
  await act(async () => { window.dispatchEvent(new PopStateEvent("popstate")); });
  nav.path = "/models/glm";
  await show();
  expect(scrolled).toHaveBeenCalledWith({ top: 0 });
});

it("works without browser storage: reading is refused and writing is over quota", async () => {
  vi.spyOn(Storage.prototype, "getItem").mockImplementation(() => { throw new DOMException("denied", "SecurityError"); });
  vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => { throw new DOMException("full", "QuotaExceededError"); });
  await show();
  expect(host.textContent).toContain("page");
  await act(async () => host.querySelector<HTMLButtonElement>('button[aria-label="Collapse sidebar"]')!.click());
  expect(host.querySelector('button[aria-label="Expand sidebar"]')).not.toBeNull();
  nav.path = "/models/glm";
  await show();
  expect(host.textContent).toContain("page");
  expect(host.querySelector('button[aria-label="Expand sidebar"]')).not.toBeNull();
});
