// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { AdminUser } from "@/lib/auth/users";
import type { ApiKey, BudgetUsage, FairshareLiveView, ManagedModelSpec, ModelReplica, Tenant, ModelHealthSummary, ModelRoute } from "@/lib/obleth";
import type { OverviewWindow } from "@/lib/overview-data";
import { EMPTY_OVERVIEW_SUMMARY } from "@/lib/overview-summary";
import { hydrationProblems, SERVER_MOMENT } from "./hydration.test-util";
import { OverviewDashboard } from "./overview-dashboard";
import { AppShell } from "./app-shell";
import { RequestLogs } from "./logs/request-logs";
import { TenantsList } from "./access/tenants-list";
import { KeyAccessView } from "./access/key-access-view";
import { AuditLog } from "./audit/audit-log";
import { filtersFromParams } from "@/lib/audit-model";
import { ManagedPage } from "./deployments/managed-page";
import { TenantPage } from "./access/tenant-page";
import { PortalKeys } from "./portal/portal-keys";
import { PortalUsage } from "./portal/portal-usage";
import { ModelPage } from "./models/model-page";
import { settingsData } from "./settings/fixtures";
import { SettingsPage } from "./settings/settings-page";

vi.mock("next/link", () => ({ default: ({ href, children, ...rest }: { href: string; children: React.ReactNode }) => <a href={href} {...rest}>{children}</a> }));
vi.mock("next/navigation", () => ({ useRouter: () => ({ push: vi.fn(), refresh: vi.fn(), replace: vi.fn() }), usePathname: () => "/audit", useSearchParams: () => new URLSearchParams() }));
vi.mock("@/app/actions", () => ({
  saveSettingsAction: vi.fn(),
  testAlertAction: vi.fn(),
  compactUsageAction: vi.fn(),
  resyncCacheAction: vi.fn(),
  testEnergyQueryAction: vi.fn(),
  restoreBackupAction: vi.fn(),
  applyAdviceFixAction: vi.fn(),
  snoozeAdviceAction: vi.fn(),
  restoreAdviceAction: vi.fn(),
  launchRecipeAction: vi.fn(),
  saveRecipeFromFormAction: vi.fn(),
  lookupHfModelAction: vi.fn(),
  setDeploymentEnabledAction: vi.fn(),
  setDeploymentReplicasAction: vi.fn(),
  saveDeploymentSettingsAction: vi.fn(),
  saveRecipeFromDeploymentAction: vi.fn(),
  removeDeploymentAction: vi.fn(),
  restartReplicaAction: vi.fn(),
  retryDeploymentAction: vi.fn(),
  rollDeploymentAction: vi.fn(),
  setModelStatusAction: vi.fn(),
  deleteTemplateAction: vi.fn(),
  saveTemplateAction: vi.fn(),
  setSlurmClusterAction: vi.fn(),
  deleteSlurmClusterAction: vi.fn(),
  testSlurmConnectionAction: vi.fn(),
  createKeyAction: vi.fn(),
  createTenantAction: vi.fn(),
  deleteKeyAction: vi.fn(),
  deleteKeysAction: vi.fn(),
  deleteTenantAction: vi.fn(),
  moveKeysAction: vi.fn(),
  replaceKeyAction: vi.fn(),
  saveKeySettingsAction: vi.fn(),
  saveTenantSettingsAction: vi.fn(),
  setKeysBudgetAction: vi.fn(),
  setKeysDisabledAction: vi.fn(),
  setTenantStatusAction: vi.fn(),
  setTenantWeightAction: vi.fn(),
}));
vi.mock("@/app/actions/portal", () => ({ createPortalKey: vi.fn(), deletePortalKey: vi.fn(), disablePortalKey: vi.fn() }));
vi.mock("next/image", () => ({ default: ({ priority: _priority, ...p }: Record<string, unknown>) => <img alt="" {...(p as object)} /> }));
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
  vi.stubGlobal("IntersectionObserver", class { observe() {} unobserve() {} disconnect() {} });
  Element.prototype.scrollIntoView = () => {};
  // No read ever answers: the page keeps what the server gave it for the whole test.
  vi.stubGlobal("fetch", vi.fn(() => new Promise<Response>(() => {})));
  Object.defineProperty(window, "matchMedia", { configurable: true, value: () => ({ matches: false }) });
});
afterEach(() => { process.env.TZ = "UTC"; vi.restoreAllMocks(); vi.unstubAllGlobals(); });

// The server renders in UTC; a browser hydrates in its own zone, a few seconds later. Anything a
// page prints from the clock or the zone on first render shows up as a mismatch here.
it("hydrates the Overview, in another time zone, without a recoverable error", async () => {
  expect(await hydrationProblems(app)).toEqual([]);
});

const queries = () => new QueryClient({ defaultOptions: { queries: { retry: false, refetchInterval: false } } });

it("hydrates Request logs", async () => {
  const page = () => (
    <QueryClientProvider client={queries()}>
      <RequestLogs tenants={[{ id: "t1", name: "research" }]} models={["alpha"]} keys={[]} />
    </QueryClientProvider>
  );
  expect(await hydrationProblems(page)).toEqual([]);
});

const tenant = (id: string, name: string, over: Partial<Tenant> = {}): Tenant => ({
  id, name, fairshare_group: "default", weight: 100, tokens_per_minute: 0, max_in_flight: null, description: "",
  organization: "", contact_email: "", status: "active", timezone: "America/New_York", active_from: null, active_until: null,
  weekly_windows: null, budget_tokens: null, budget_cost_usd: null, budget_period: null, budget_started_at: null,
  allowed_models: null, guardrails_policy: null, compression_policy: null, tracing_enabled: false, synthetic: false,
  created_at: "2026-11-01T00:00:00Z", updated_at: "2026-11-01T00:00:00Z", ...over,
});
const tenants = [tenant("t1", "research"), tenant("t2", "teaching", { weekly_windows: [{ day: 1, start_min: 540, end_min: 1020 }] })];

it("hydrates Tenants", async () => {
  const page = () => (
    <QueryClientProvider client={queries()}>
      <TenantsList tenants={tenants} keyCounts={{ t1: { keys: 2, off: 0 } }} users={[]} usage24h={[{ tenant_id: "t1", requests: 10, input_tokens: 1, output_tokens: 1, total_tokens: 2, cost_usd: 1 }]} budgets={[]} monthSpend={{ t1: 12.5 }} />
    </QueryClientProvider>
  );
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates Reports > Key access", async () => {
  const at = SERVER_MOMENT;
  const initial = {
    sinceMs: at - 86_400_000,
    sources: [{ key_id: "k-1", key_name: "nightly-eval", tenant_id: "t1", tenant_name: "research", network: "192.0.2.0/24", client_country: "US", requests: 412, distinct_ips: 2, last_seen_ms: at - 5 * 60_000, first_seen_ms: at - 3_600_000, network_first_seen_ms: at - 3_600_000 }],
    rejections: [{ key_id: "k-2", key_name: "old-script", tenant_id: "t1", tenant_name: "research", reason: "disabled", client_ip: "198.51.100.9", client_country: "DE", count: 37, first_seen_ms: at - 3_600_000, last_seen_ms: at - 60_000, sample_user_agent: "curl/8", sample_path: "/v1/chat/completions" }],
  };
  const page = () => (
    <QueryClientProvider client={queries()}>
      <KeyAccessView tenants={[{ id: "t1", name: "research" }]} initialRange="24h" initialTenant="" initialSearch="" initial={initial as never} />
    </QueryClientProvider>
  );
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates Settings, with the Needs you report", async () => {
  const at = SERVER_MOMENT;
  const advice = {
    generated_at_ms: at - 52_000, window_hours: 24, judge: { model: "judge-31b" },
    snoozed: [{ key: "repeating:x", title: "a key keeps sending requests a model refuses", until_ms: at + 86_400_000, by: "ada@example.org", at_ms: at - 3_600_000 }],
    findings: [],
  };
  const page = () => <SettingsPage data={settingsData({ advice: advice as never })} />;
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates the Audit log", async () => {
  const at = SERVER_MOMENT;
  const entries = [
    { id: 3, ts: new Date(at - 60_000).toISOString(), actor: "admin", action: "update_model", entity_type: "model", entity_id: "m1", detail: {} },
    { id: 2, ts: new Date(at - 6 * 3_600_000).toISOString(), actor: "admin", action: "create_key", entity_type: "api_key", entity_id: "k1", detail: { tenant_id: "t1", prefix: "sk_22e7" } },
    { id: 1, ts: new Date(at - 30 * 3_600_000).toISOString(), actor: "ada@example.org", action: "update_model", entity_type: "model", entity_id: "m1", detail: {} },
  ];
  const page = () => <AuditLog entries={entries as never} filters={filtersFromParams({ range: "7d" })} names={{ m1: "alpha", k1: "nightly" }} live={{ model: ["m1"] }} total={null} />;
  expect(await hydrationProblems(page)).toEqual([]);
});

const route = (over: object = {}) => ({
  id: "m1", model_name: "alpha", upstream_model: "alpha-31b", api_base: "http://192.0.2.10:8000/v1", model_type: "chat", enabled: true, max_in_flight: 8, tags: [], aliases: [], boons: [],
  description: "", quantization: "", context_window: 32768, ...over,
}) as unknown as ModelRoute;

it("hydrates a model's page", async () => {
  const at = SERVER_MOMENT;
  const summary = {
    model_id: "m1", model_name: "alpha", checks_enabled: true, alerts_enabled: true, check_interval_secs: 900, failure_threshold: 2, maintenance_until: null, maintenance_note: null,
    status: "healthy", consecutive_failures: 0, alert_state: "ok", next_check_at: new Date(at + 600_000).toISOString(), last_checked_at: new Date(at - 52_000).toISOString(),
    last_latency_ms: 80, last_http_status: 200, last_message: null, updated_at: new Date(at).toISOString(),
  } as unknown as ModelHealthSummary;
  const page = () => (
    <QueryClientProvider client={queries()}>
      <ModelPage model={route({ retire_at: new Date(at + 86_400_000 * 30).toISOString(), lifecycle_status: "deprecated" })} summary={summary} managed={false} mcpServers={[]} modelNames={["alpha"]} boonBlockers={{} as never}
        callers={[{ value: "k1", label: "nightly", requests: 4, errors: 0 }] as never} />
    </QueryClientProvider>
  );
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates a Slurm deployment's page", async () => {
  const at = SERVER_MOMENT;
  const spec = {
    model_id: "m1", enabled: true, partition: "gpu", gres: "gpu:1", nodes: 1, constraints: null, exclude: null, account: null, qos: null,
    time_limit: "1-00:00:00", cpus_per_task: 8, mem: "64G", image: "", preamble: "", log_output_dir: "logs", launch_command: "", script_body: "serve",
    serving_port: 8000, health_path: "/health", min_replicas: 1, target_replicas: 1, max_job_failures: 3, handoff_mins: 15, launcher_spec: { name: "Serve" }, created_at: "", updated_at: "",
  } as unknown as ManagedModelSpec;
  const replica = {
    id: "r1", model_id: "m1", slurm_job_id: "42", nodes: "node-a", endpoint_id: null, state: "healthy", last_message: "RUNNING", port: 8000,
    created_at: new Date(at - 3_600_000).toISOString(), updated_at: new Date(at - 5_000).toISOString(), job_started_at: new Date(at - 1_800_000).toISOString(), job_ends_at: new Date(at + 3 * 3_600_000).toISOString(),
  } as unknown as ModelReplica;
  const initial = { model: route(), spec, replicas: [replica], discovery: { enabled: false, interval_secs: 15, namespaces: [], default_service: "", replicas: 0, models: [] }, slurm: { enabled: true, provisioner_running: true, provisioner_last_seen_secs: 4 }, failed: [] };
  const page = () => (
    <QueryClientProvider client={queries()}>
      <ManagedPage modelId="m1" initial={initial as never} changes={[]} />
    </QueryClientProvider>
  );
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates a tenant's page, with its budget", async () => {
  const budget = {
    scope: "tenant", id: "t1", tenant_id: "t1", period: "monthly", budget_tokens: null, budget_cost_usd: 20, used_tokens: 1000, used_cost_usd: 6.5,
    period_start: "2026-12-01T00:00:00Z", resets_at: "2027-01-01T00:00:00Z",
  } as unknown as BudgetUsage;
  const page = () => (
    <QueryClientProvider client={queries()}>
      <TenantPage tenant={tenant("t1", "research", { budget_cost_usd: 20, budget_period: "monthly" })} tenants={[tenant("t1", "research")]} keys={[] as ApiKey[]} people={[]} candidates={[]} peopleComplete budgets={[budget]} models={["alpha"]} />
    </QueryClientProvider>
  );
  expect(await hydrationProblems(page)).toEqual([]);
});

const keyUsage = (at: number) => [{ key_id: "11111111-aaaa-bbbb-cccc-000000000001", tenant_id: "t1", last_used_ms: at - 52_000, last_model: "alpha", last_status_code: 200, requests: 10, input_tokens: 1, output_tokens: 1, total_tokens: 2, cost_usd: 0.1, energy_wh: 0, energy_cost_usd: 0, co2_g: 0 }];

it("hydrates the portal's Usage page", async () => {
  const at = SERVER_MOMENT;
  const recent = [{ request_id: "r1", ts_ms: at - 90_000, tenant_id: "t1", key_id: "k1", model: "alpha", request_type: "chat", status_code: 200, input_tokens: 1, output_tokens: 1, total_tokens: 2, total_ms: 900, ttft_ms: 100, cost_usd: 0.01 }];
  const page = () => <PortalUsage usage={[]} keyUsage={keyUsage(at)} recent={recent as never} gatewayBase="https://gateway.example.org" />;
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates the portal's Keys page", async () => {
  const at = SERVER_MOMENT;
  const keys = [{ id: "11111111-aaaa-bbbb-cccc-000000000001", tenant_id: "t1", name: "nightly", description: "", key_prefix: "sk-abc", kind: "secret", disabled: false, created_at: "2026-11-01T00:00:00Z" }];
  const page = () => <PortalKeys tenantId="t1" keys={keys as never} keyUsage={keyUsage(at)} gatewayBase="https://gateway.example.org" defaultModel="alpha" />;
  expect(await hydrationProblems(page)).toEqual([]);
});

it("hydrates a tenant's page whose browser knows other time zones than the server", async () => {
  // Two copies of the page, each loaded while Intl answers with its own list of zones: the
  // server's and the browser's. A page that reads the list when its module loads would differ (here by one extra zone).
  const known = vi.spyOn(Intl as unknown as { supportedValuesOf: (k: string) => string[] }, "supportedValuesOf");
  known.mockReturnValue(["Africa/Abidjan", "America/Phoenix", "UTC"]);
  vi.resetModules();
  const server = { page: (await import("./access/tenant-page")).TenantPage, rq: await import("@tanstack/react-query") };
  known.mockReturnValue(["Africa/Abidjan", "America/Phoenix", "Asia/Tokyo", "UTC"]);
  vi.resetModules();
  const browser = { page: (await import("./access/tenant-page")).TenantPage, rq: await import("@tanstack/react-query") };
  let renders = 0;
  const page = () => {
    const { page: Page, rq } = renders++ === 0 ? server : browser;
    return (
      <rq.QueryClientProvider client={new rq.QueryClient({ defaultOptions: { queries: { retry: false, refetchInterval: false } } })}>
        <Page tenant={tenant("t1", "research")} tenants={[tenant("t1", "research")]} keys={[] as ApiKey[]} people={[]} candidates={[]} peopleComplete budgets={[]} models={["alpha"]} />
      </rq.QueryClientProvider>
    );
  };
  try {
    expect(await hydrationProblems(page)).toEqual([]);
  } finally {
    known.mockRestore();
  }
});
