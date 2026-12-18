// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelHealthSummary, ModelRoute } from "@/lib/obleth";
import type { OverviewWindow } from "@/lib/overview-data";
import { EMPTY_OVERVIEW_SUMMARY } from "@/lib/overview-summary";
import { OverviewDashboard } from "@/components/overview-dashboard";
import { ModelsList } from "@/components/models/models-list";
import { modelHealthDetailKey, modelHealthQuery, refreshModelHealth } from "./live-queries";

vi.mock("next/link", () => ({ default: ({ href, children, ...rest }: { href: string; children: React.ReactNode }) => <a href={href} {...rest}>{children}</a> }));
vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn(), refresh: vi.fn(), replace: vi.fn() }), usePathname: () => "/", useSearchParams: () => new URLSearchParams() }));
vi.mock("@/app/actions", () => ({ checkModelsHealthAction: vi.fn(), deleteModelsAction: vi.fn(), setModelsEnabledAction: vi.fn() }));

const models = [{ id: "a", model_name: "alpha", upstream_model: "alpha", api_base: "", model_type: "chat", enabled: true, max_in_flight: 8, tags: [] }] as unknown as ModelRoute[];
const health = [{ model_id: "a", model_name: "alpha", status: "healthy", consecutive_failures: 0, maintenance_until: null }] as unknown as ModelHealthSummary[];
const window: OverviewWindow = {
  range: "24h", now: Date.now(), summary: EMPTY_OVERVIEW_SUMMARY, previous: EMPTY_OVERVIEW_SUMMARY, series: [], models: [], tenants: [],
  otherTenants: { count: 0, requests: 0, tokens: 0, cost: 0 }, cache: { hits: 0, misses: 0, tokens_saved: 0 },
};

let root: Root;
let host: HTMLDivElement;
const urls: string[] = [];
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.stubGlobal("ResizeObserver", class { observe() {} unobserve() {} disconnect() {} });
  urls.length = 0;
  vi.stubGlobal("fetch", vi.fn(async (url: string) => {
    urls.push(url);
    return new Response(url === "/api/live/models/health" ? JSON.stringify(health) : "{}", { status: url === "/api/live/models/health" ? 200 : 503 });
  }));
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

const healthReads = () => urls.filter((u) => u === "/api/live/models/health").length;

describe("model health", () => {
  it("is one read for the Overview and the Models list together", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    await act(async () => root.render(
      <QueryClientProvider client={client}>
        <OverviewDashboard initialModels={models} initialWindow={window} initialContext={{ audit: [], readiness: null, tenantNames: {} }} initialHealth={health} initialFairshare={null as never} />
        <ModelsList models={models} health={health} managed={{}} slurmEnabled={false} />
      </QueryClientProvider>,
    ));
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(healthReads()).toBe(1);
    // Overview's refresh reaches the Models list too.
    await act(async () => { await client.invalidateQueries({ queryKey: modelHealthQuery.queryKey }); });
    expect(healthReads()).toBe(2);
  });

  it("refreshes the summary and the model's own checks after a check by hand", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const read = async () => health;
    for (const queryKey of [modelHealthQuery.queryKey, modelHealthDetailKey("a"), modelHealthDetailKey("b")]) await client.prefetchQuery({ queryKey, queryFn: read });
    await refreshModelHealth(client, ["a"]);
    expect(client.getQueryState(modelHealthQuery.queryKey)!.isInvalidated).toBe(true);
    expect(client.getQueryState(modelHealthDetailKey("a"))!.isInvalidated).toBe(true);
    expect(client.getQueryState(modelHealthDetailKey("b"))!.isInvalidated).toBe(false);
  });
});
