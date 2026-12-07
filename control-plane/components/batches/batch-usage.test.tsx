import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { BatchUsagePanel } from "./batch-usage";
import type { BatchUsageView } from "@/lib/obleth";

const replace = vi.fn();
vi.mock("next/navigation", () => ({ useRouter: () => ({ replace }), usePathname: () => "/batches" }));

const DAY = 86_400_000;
const view: BatchUsageView = {
  since_ms: 20_000 * DAY,
  until_ms: 20_002 * DAY,
  bucket_ms: DAY,
  first_ms: 19_990 * DAY,
  totals: { requests: 2_500, total_tokens: 3_000_000, input_tokens: 2_000_000, output_tokens: 1_000_000, cost_usd: 12.5, active_tenants: 1, errors: 3 },
  series: [],
  models: [{
    model: "qwen-big", requests: 2_500, input_tokens: 2_000_000, output_tokens: 1_000_000, total_tokens: 3_000_000, gen_tokens_per_sec: 0, agg_tokens_per_sec: 0,
    avg_ttft_ms: 0, avg_total_ms: 0, p50_ttft_ms: 0, p50_total_ms: 0, avg_prompt_tokens: 0, avg_gen_tokens: 0, users: 2, energy_wh: 0, energy_cost_usd: 0, co2_g: 0,
  }],
  keys: [
    { key_id: "k1", key_name: "classifier", tenant_id: "t1", tenant_name: "research", requests: 2_000, input_tokens: 1_500_000, output_tokens: 500_000, total_tokens: 2_000_000, cost_usd: 10 },
    { key_id: "k2", key_name: null, tenant_id: "t1", tenant_name: "research", requests: 500, input_tokens: 500_000, output_tokens: 500_000, total_tokens: 1_000_000, cost_usd: 2.5 },
  ],
};

let root: Root;
let host: HTMLDivElement;
const calls: string[] = [];

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  calls.length = 0;
  replace.mockClear();
  vi.stubGlobal("fetch", vi.fn(async (url: string) => {
    calls.push(url);
    return { ok: true, json: async () => view } as Response;
  }));
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

async function render() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () => root.render(<QueryClientProvider client={client}><BatchUsagePanel initial={view} initialRange="30d" /></QueryClientProvider>));
}

it("shows the totals and who used them", async () => {
  await render();
  const text = host.textContent ?? "";
  expect(text).toContain("Last 30 days");
  expect(text).toContain("3 failed");
  expect(text).toContain("$12.50");
  expect(text).toContain("in 1 tenant");
  expect(text).toContain("classifier");
  expect(text).toContain("Deleted key");
  expect(text).toContain("qwen-big");
  // Nothing in the series: the chart says so instead of drawing a flat line.
  expect(text).toContain("No batch requests in this range");
});

it("reads the chosen range and keeps it in the address", async () => {
  await render();
  const all = [...host.querySelectorAll("button")].find((b) => b.textContent === "All")!;
  await act(async () => all.click());
  expect(calls.at(-1)).toBe("/api/live/batches/usage?range=all");
  expect(replace).toHaveBeenCalledWith("/batches?tab=usage&range=all", { scroll: false });
});
