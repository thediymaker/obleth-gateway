// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { TenantsList } from "./tenants-list";
import type { Tenant } from "@/lib/obleth";

vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn(), refresh: vi.fn() }), usePathname: () => "/tenants" }));

const tenant: Tenant = {
  id: "t1", name: "research", fairshare_group: "default", weight: 100, tokens_per_minute: 0, max_in_flight: null, description: "",
  organization: "", contact_email: "", status: "active", timezone: "UTC", active_from: null, active_until: null,
  weekly_windows: null, budget_tokens: null, budget_cost_usd: null, budget_period: null, budget_started_at: null,
  allowed_models: null, guardrails_policy: null, compression_policy: null, tracing_enabled: false, synthetic: false,
  created_at: "", updated_at: "",
};

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.stubGlobal("fetch", vi.fn(async () => new Response("{}", { status: 503 })));
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

async function render(monthSpend: Record<string, number> | null) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () => root.render(
    <QueryClientProvider client={client}>
      <TenantsList tenants={[tenant]} keyCounts={{}} users={[]} usage24h={[]} budgets={[]} monthSpend={monthSpend} />
    </QueryClientProvider>,
  ));
}
const spendTile = () => [...host.querySelectorAll("*")].find((el) => el.children.length > 0 && el.textContent?.startsWith("Spend · this month"))!;

describe("this month's spend", () => {
  it("shows as unknown when it can't be read, not as $0", async () => {
    await render(null);
    expect(spendTile().textContent).toContain("Can't read spend right now");
    expect(host.textContent).not.toContain("$0");
    expect(host.textContent).toContain("— · no budget");
  });

  it("shows $0 when nothing was spent", async () => {
    await render({});
    expect(spendTile().textContent).toContain("$0");
    expect(host.textContent).toContain("$0 · no budget");
  });
});
