// @vitest-environment jsdom
import { act } from "react";
import { hydrateRoot, type Root } from "react-dom/client";
import { renderToString } from "react-dom/server";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { FairshareLiveView, ModelHealthSummary, ModelRoute } from "@/lib/obleth";
import type { OverviewWindow } from "@/lib/overview-data";
import { EMPTY_OVERVIEW_SUMMARY } from "@/lib/overview-summary";
import { OverviewDashboard } from "./overview-dashboard";
import { AppShell } from "./app-shell";

vi.mock("next/link", () => ({ default: ({ href, children, ...rest }: { href: string; children: React.ReactNode }) => <a href={href} {...rest}>{children}</a> }));
vi.mock("next/image", () => ({ default: ({ priority: _priority, ...p }: Record<string, unknown>) => <img alt="" {...(p as object)} /> }));
vi.mock("next/navigation", () => ({ usePathname: () => "/", useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }) }));
vi.mock("@/lib/auth/client", () => ({ authClient: { signOut: vi.fn() } }));

const models = [{ id: "a", model_name: "alpha", upstream_model: "alpha", api_base: "", model_type: "chat", enabled: true, max_in_flight: 8, tags: [] }] as unknown as ModelRoute[];
const now = Date.now();
const win: OverviewWindow = {
  range: "24h", now,
  summary: { ...EMPTY_OVERVIEW_SUMMARY, detailed: true, classified: true, requests: 1200, tokens: 50_000, errors: 6, platformErrors: 2, cost: 3.2, hasPricing: true, activeTenants: 2, p50TtftMs: 380, avgTtftMs: 520 },
  previous: { ...EMPTY_OVERVIEW_SUMMARY, requests: 1000 },
  series: [],
  models: [], tenants: [], otherTenants: { count: 0, requests: 0, tokens: 0, cost: 0 }, cache: { hits: 20, misses: 80, tokens_saved: 1000 },
};
const fairshare = { algorithm: "drr", max_in_flight: 16, global_in_flight: 3, global_queued: 0, groups: [], tenants: [], model_in_flight: { alpha: 3 } } as unknown as FairshareLiveView;
const health = [{ model_id: "a", model_name: "alpha", status: "healthy", consecutive_failures: 0, maintenance_until: null }] as unknown as ModelHealthSummary[];
const audit = [{ id: 1, created_at: new Date(now - 90_000).toISOString(), actor: "ada@example.org", action: "update_model", entity_type: "model", entity_id: "a", details: {} }];

function app() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, refetchInterval: false } } });
  return (
    <QueryClientProvider client={client}>
      <AppShell username="ada@example.org" version="1">
        <OverviewDashboard initialModels={models} initialWindow={win} initialContext={{ audit: audit as never, readiness: null, tenantNames: {} }} initialHealth={health} initialFairshare={fairshare} />
      </AppShell>
    </QueryClientProvider>
  );
}

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  // No read ever answers: the page keeps what the server gave it for the whole test.
  vi.stubGlobal("fetch", vi.fn(() => new Promise<Response>(() => {})));
  Object.defineProperty(window, "matchMedia", { configurable: true, value: () => ({ matches: false }) });
});
afterEach(() => { process.env.TZ = "UTC"; vi.restoreAllMocks(); vi.unstubAllGlobals(); });

// The server renders in UTC; a browser hydrates in its own zone. Anything the page prints from the
// clock or the zone on first render shows up as a mismatch here.
it("hydrates what the server rendered, in another time zone, without a recoverable error", async () => {
  process.env.TZ = "UTC";
  const html = renderToString(app());
  process.env.TZ = "America/Phoenix";
  const host = document.createElement("div");
  host.innerHTML = html;
  document.body.append(host);
  const errors: string[] = [];
  vi.spyOn(console, "error").mockImplementation((...a) => { errors.push(a.map(String).join(" ").slice(0, 3000)); });
  let root: Root | undefined;
  await act(async () => { root = hydrateRoot(host, app(), { onRecoverableError: (e) => errors.push(String((e as Error).message).slice(0, 3000)) }); });
  expect(errors).toEqual([]);
  await act(async () => root?.unmount());
  host.remove();
});
