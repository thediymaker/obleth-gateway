import { describe, expect, it } from "vitest";
import type { AuditEntry, FairshareLiveView, ModelHealthSummary, ModelRoute, TenantFairshareView, UsageModelAgg } from "@/lib/obleth";
import { buildAttention, buildFleet, buildSeries, changeLabel, clusterAllocated, clusterUse, clusterWorking, describeAudit, filterFleet, fleetFilterOrDefault, modelsAmongOther, tilesCapacity } from "./overview-model";

const HOUR = 3_600_000;
const model = (name: string, extra: Partial<ModelRoute> = {}) =>
  ({ id: `id-${name}`, model_name: name, upstream_model: name, api_base: "http://backend", model_type: "chat", enabled: true, max_in_flight: 8, tags: [], ...extra }) as ModelRoute;
const health = (name: string, status: string, extra: Partial<ModelHealthSummary> = {}) =>
  ({ model_id: `id-${name}`, model_name: name, status, consecutive_failures: 0, maintenance_until: null, last_http_status: null, last_message: null, last_checked_at: null, ...extra }) as ModelHealthSummary;
const fairshare = (extra: Partial<FairshareLiveView> = {}) =>
  ({ algorithm: "drr", max_in_flight: 64, global_in_flight: 0, global_queued: 0, groups: [], tenants: [], ...extra }) as FairshareLiveView;

describe("buildSeries", () => {
  it("lays the current window out bucket by bucket, each with the bucket one window earlier", () => {
    const now = 10 * HOUR + 90_000; // 10:01:30
    const at = (t: number, requests: number, errors = 0, platform_errors = 0) => ({ bucket_ms: t, requests, input_tokens: 0, output_tokens: 0, total_tokens: requests * 10, errors, platform_errors, p50_ttft_ms: 300 });
    const points = [at(10 * HOUR, 5, 2, 1), at(9 * HOUR, 3), at(10 * HOUR - 60_000, 2)];
    const series = buildSeries(points, "1h", now);
    expect(series).toHaveLength(60);
    expect(series.at(-1)).toMatchObject({ t: 10 * HOUR + 60_000, requests: 0, prevRequests: 0 });
    // 10:00 this window lines up with 09:00 the hour before.
    expect(series.at(-2)).toMatchObject({ t: 10 * HOUR, requests: 5, errors: 2, platformErrors: 1, tokens: 50, ttft: 300, prevRequests: 3 });
    // Missing buckets are zero, never skipped.
    expect(series.filter((p) => p.requests === 0 && p.t < 10 * HOUR - 60_000)).toHaveLength(57);
  });

  it("reads latency as missing, not zero, when a bucket produced no first token", () => {
    const series = buildSeries([{ bucket_ms: 0, requests: 1, input_tokens: 0, output_tokens: 0, total_tokens: 0, p50_ttft_ms: 0 }], "1h", 30_000);
    expect(series.at(-1)?.ttft).toBeNull();
  });
});

describe("window comparisons", () => {
  it("says which way things moved, and stays quiet with nothing to compare", () => {
    expect(changeLabel(111, 100, "yesterday")).toBe("▲ 11% vs yesterday");
    expect(changeLabel(96, 100, "yesterday")).toBe("▼ 4.0% vs yesterday");
    expect(changeLabel(100, 100, "yesterday")).toBe("Same as yesterday");
    expect(changeLabel(5, 0, "yesterday")).toBeNull();
  });
});

describe("buildFleet", () => {
  it("puts failing models first, then full pools, then the busiest", () => {
    const models = [model("idle"), model("busy"), model("down"), model("full"), model("new"), model("off", { enabled: false }), model("benchmark-endpoint")];
    const fleet = buildFleet(
      models,
      [health("idle", "healthy"), health("busy", "healthy"), health("down", "unhealthy"), health("full", "healthy")],
      fairshare({ model_in_flight: { busy: 6, full: 8 }, model_queued: { full: 3 } }),
      [{ model: "idle", requests: 50, p50_ttft_ms: 200 } as UsageModelAgg],
    );
    expect(fleet.map((t) => t.name)).toEqual(["down", "full", "busy", "idle", "benchmark-endpoint", "new"]);
    expect(fleet[0].attention).toBe("down");
    expect(fleet[1]).toMatchObject({ attention: "full", inFlight: 8, cap: 8, queued: 3 });
    expect(fleet.find((t) => t.name === "new")?.health).toBe("unknown");
  });

  it("leaves out retired models, kept enabled only to redirect, but keeps deprecated ones", () => {
    const fleet = buildFleet([
      model("live"),
      model("gone", { lifecycle: { status: "retired", replacement: "live", redirect: true } }),
      model("overdue", { lifecycle: { status: "deprecated" }, effective_status: "retired" }),
      model("retiring", { lifecycle: { status: "deprecated" }, effective_status: "deprecated" }),
    ], [], fairshare(), []);
    expect(fleet.map((t) => t.name).sort()).toEqual(["live", "retiring"]);
  });

  it("carries a model's background work and counts it toward full", () => {
    const pool = (name: string, in_flight: number, queued = 0) => ({ model: name, cap: 16, in_flight, queued, borrowed: 0, groups: [], tenants: [], keys: [] });
    const [tile] = buildFleet([model("qwen", { max_in_flight: 16 })], [health("qwen", "healthy")], fairshare({
      pools: [pool("qwen", 4, 2), pool("qwen (background)", 12)],
    }), []);
    expect(tile).toMatchObject({ inFlight: 4, background: 12, cap: 16, attention: "full" });
    const [idle] = buildFleet([model("qwen", { max_in_flight: 16 })], [health("qwen", "healthy")], fairshare({ pools: [pool("qwen", 4)] }), []);
    expect(idle).toMatchObject({ background: 0, attention: null });
  });

  it("reads cluster-wide occupancy and the configured pool size in shared mode", () => {
    const [tile] = buildFleet([model("kimi")], [health("kimi", "healthy")], fairshare({
      mode: "shared",
      pools: [{ model: "kimi", cap: 22, configured_cap: 64, in_flight: 20, cluster_in_flight: 58, queued: 0, borrowed: 0, groups: [], tenants: [], keys: [] }],
    }), []);
    expect(tile).toMatchObject({ inFlight: 58, cap: 64, attention: null });
  });

  it("falls back to capacity discovery for a model the answering gateway has not served yet", () => {
    const [tile] = buildFleet([model("glm", { max_in_flight: 4 })], [health("glm", "healthy")], fairshare({
      mode: "shared",
      pools: [],
      model_in_flight: { glm: 1 },
    }), [], Date.now(), {
      enabled: true, interval_secs: 15, namespaces: [], default_service: "", replicas: 5,
      models: [{ model_id: "id-glm", model_name: "glm", enabled: true, static_max_in_flight: 4, enforced_max_in_flight: 48, cluster_in_flight: 30, in_flight: 6, status: "discovered" } as never],
    });
    expect(tile).toMatchObject({ inFlight: 30, cap: 48 });
  });

  it("treats a maintenance window as maintenance, whatever the last check said", () => {
    const [tile] = buildFleet([model("m")], [health("m", "unhealthy", { maintenance_until: new Date(Date.now() + HOUR).toISOString() })], undefined, []);
    expect(tile).toMatchObject({ health: "maintenance", attention: null });
  });
});

describe("buildAttention", () => {
  it("orders failing models, full pools and tenants below share, with the evidence", () => {
    const fleet = buildFleet(
      [model("flux"), model("kimi", { max_in_flight: 4 }), model("new"), model("maint")],
      [
        health("flux", "unhealthy", { consecutive_failures: 5, last_http_status: 503, last_message: "upstream connect error" }),
        health("kimi", "healthy"),
        health("maint", "healthy", { maintenance_until: new Date(Date.now() + HOUR).toISOString() }),
      ],
      fairshare({ model_in_flight: { kimi: 4 }, model_queued: { kimi: 2 }, global_queued: 2 }),
      [],
    );
    const short = { tenant_id: "t1", name: "cs-teaching", fairshare_group: "", weight: 1, in_flight: 1, queued: 2, served_tokens: 0, share_score: 0, weight_share: 0, expected_slots: 3.6 };
    // Another tenant holds the slots cs-teaching is short of.
    const borrower = { ...short, tenant_id: "t2", name: "ops", in_flight: 3, queued: 0, expected_slots: 0.4 };
    const { items, watching } = buildAttention(fleet, fairshare({
      global_queued: 2,
      tenants: [short, borrower],
      pools: [{ model: "kimi", cap: 4, in_flight: 4, queued: 2, borrowed: 0, groups: [], tenants: [short, borrower], keys: [] }],
    }));
    expect(items.map((i) => i.key)).toEqual(["down:flux", "full:kimi", "share:kimi:t1"]);
    expect(items[0]).toMatchObject({ badge: "Down", urgent: true });
    expect(items[0].detail).toContain("5 failed checks in a row");
    expect(items[0].detail).toContain("HTTP 503");
    expect(items[1].detail).toBe("4 of 4 slots in use · 2 queued");
    expect(items[2]).toMatchObject({ badge: "Below share", title: "cs-teaching is waiting below its fair share on kimi" });
    expect(items[2].detail).toBe("2 requests queued while it holds 1 slot against a fair share of 3");
    expect(items[2].actions).toEqual([{ label: "Open the pool", href: "/fairshare?pool=kimi", primary: true }]);
    expect(watching[0]).toBe("new has no health data yet");
    expect(watching[1]).toMatch(/^maint is in maintenance until /);
  });

  it("reports a queue with no full pool on its own", () => {
    const { items } = buildAttention([], fairshare({ global_queued: 3, tenants: [] }));
    expect(items).toEqual([expect.objectContaining({ key: "queued", title: "3 requests waiting for admission" })]);
  });

  it("says a queue is one gateway's when the view could not count the others", () => {
    const { items } = buildAttention([], fairshare({ global_queued: 3, tenants: [], mode: "shared", replicas: 3, scope: "replica" }));
    expect(items[0].title).toBe("3 requests waiting for admission on this gateway");
    const cluster = buildAttention([], fairshare({ global_queued: 3, tenants: [], mode: "shared", replicas: 3, scope: "cluster" }));
    expect(cluster.items[0].title).toBe("3 requests waiting for admission");
  });

  // The case behind the cluster-wide view: one tenant held all 256 slots
  // of a pool across three gateways with 767 requests queued, and the
  // Overview said it was "waiting below its fair share" because it compared
  // one gateway's 92 slots with the whole pool's 256.
  it("reads a single tenant holding a whole full pool as full, not below share", () => {
    const acme = { tenant_id: "b", name: "acme", fairshare_group: "default", weight: 100, in_flight: 256, queued: 767, served_tokens: 0, share_score: 0, weight_share: 1, expected_slots: 256 };
    const view = fairshare({
      mode: "shared", scope: "cluster", replicas: 3, replicas_reporting: 3,
      global_in_flight: 256, global_queued: 767, replica_in_flight: 92, replica_queued: 245,
      tenants: [acme],
      pools: [{ model: "chat-large", cap: 256, configured_cap: 256, in_flight: 256, cluster_in_flight: 256, queued: 767, replica_in_flight: 92, replica_queued: 245, borrowed: 0, groups: [], tenants: [acme], keys: [] }],
    });
    const fleet = buildFleet([model("chat-large", { max_in_flight: 256 })], [health("chat-large", "healthy")], view, []);
    const { items } = buildAttention(fleet, view);
    expect(items.map((i) => i.key)).toEqual(["full:chat-large"]);
    expect(items[0].detail).toBe("256 of 256 slots in use · 767 queued");
  });

  it("names each pool a tenant is short in, even when it is over its share in another", () => {
    const row = (o: Pick<TenantFairshareView, "in_flight" | "queued" | "expected_slots">): TenantFairshareView => ({ tenant_id: "t", name: "lab", fairshare_group: "default", weight: 100, served_tokens: 0, share_score: 0, weight_share: 0.5, ...o });
    const view = fairshare({
      global_queued: 4,
      tenants: [row({ in_flight: 11, queued: 4, expected_slots: 10 })],
      pools: [
        { model: "a", cap: 10, in_flight: 10, queued: 0, borrowed: 0, groups: [], keys: [], tenants: [row({ in_flight: 10, queued: 0, expected_slots: 5 })] },
        { model: "b", cap: 10, in_flight: 10, queued: 4, borrowed: 0, groups: [], keys: [], tenants: [row({ in_flight: 1, queued: 4, expected_slots: 5 }), { ...row({ in_flight: 9, queued: 0, expected_slots: 5 }), tenant_id: "u", name: "other" }] },
      ],
    });
    const { items } = buildAttention([], view);
    expect(items.filter((i) => i.badge === "Below share").map((i) => i.title)).toEqual(["lab is waiting below its fair share on b"]);
  });

  it("is empty on a quiet day", () => {
    expect(buildAttention([], fairshare()).items).toEqual([]);
  });
});

describe("describeAudit", () => {
  const entry = (e: Partial<AuditEntry>): AuditEntry => ({ id: 1, ts: "2026-09-27T00:00:00Z", actor: "jdoe@example.edu", action: "update_model", entity_type: "model", entity_id: "id-kimi", detail: {}, ...e });
  it("names the target from the registry, then the detail, then a short id", () => {
    const names = { models: new Map([["id-kimi", "kimi-k2"]]), tenants: new Map([["t1", "cs-teaching"]]) };
    expect(describeAudit(entry({}), names)).toEqual({ actor: "jdoe@example.edu", action: "update model", target: "kimi-k2" });
    expect(describeAudit(entry({ action: "set_tenant_budget", entity_type: "tenant", entity_id: "t1" }), names).target).toBe("cs-teaching");
    expect(describeAudit(entry({ entity_type: "key", entity_id: "k", detail: { name: "ci key" } }), names).target).toBe("ci key");
    expect(describeAudit(entry({ entity_type: "settings", entity_id: "0123456789abcdef", actor: "" }), names)).toMatchObject({ actor: "system", target: "settings 01234567" });
  });
});

describe("tilesCapacity", () => {
  const pool = (name: string, in_flight: number, queued = 0, tenants: TenantFairshareView[] = []) => ({ model: name, cap: 16, in_flight, queued, borrowed: 0, groups: [], tenants, keys: [] });
  const tenant = (id: string, in_flight: number, queued = 0) => ({ tenant_id: id, name: id, in_flight, queued, expected_slots: 4 }) as unknown as TenantFairshareView;
  const view = fairshare({
    models_without_servers: ["cold"],
    pools: [
      pool("chat-a", 10, 2, [tenant("t1", 10, 2)]),
      pool("chat-a (background)", 6, 3, [tenant("t2", 6, 3)]),
      pool("voice", 1, 0, [tenant("t3", 1)]),
    ],
  });
  const fleet = buildFleet([
    model("chat-a", { max_in_flight: 32 }),
    model("cold", { max_in_flight: 64 }),
    model("voice", { model_type: "audio_speech", max_in_flight: 4 }),
  ], [], view, []);

  it("adds up one kind's tiles, background work included, and skips pools with no servers", () => {
    expect(tilesCapacity(filterFleet(fleet, "Chat"), view)).toEqual({ inFlight: 16, slots: 16, queued: 5, activeTenants: 2, belowShare: 0 });
  });

  it("adds up every kind for all", () => {
    expect(tilesCapacity(filterFleet(fleet, "all"), view)).toMatchObject({ inFlight: 17, slots: 32, activeTenants: 3 });
    expect(tilesCapacity(filterFleet(fleet, "Audio"), view)).toMatchObject({ inFlight: 1, slots: 16, queued: 0 });
  });

  it("weighs each model's hardware by the share of its slots in use, per kind", () => {
    const withHardware = fairshare({
      models_without_servers: ["cold"],
      model_hardware: { big: { kind: "accelerator", units: 8 }, small: { kind: "accelerator", units: 1 }, cpu: { kind: "cpu", units: 64 } },
      pools: [pool("big", 16), pool("small", 4), pool("unknown", 8), pool("cpu", 4)],
    });
    const tiles = buildFleet([
      model("big", { max_in_flight: 16 }),
      model("small", { max_in_flight: 16 }),
      model("unknown", { max_in_flight: 16 }),
      model("cold", { max_in_flight: 16 }),
      model("cpu", { max_in_flight: 16 }),
    ], [], withHardware, []);
    // big is full (8 of 8 busy), small a quarter (0.25 of 1); the CPU model is a quarter busy and
    // totalled on its own; unknown has no count and cold no servers.
    expect(tilesCapacity(tiles, withHardware).hardware).toEqual({
      kinds: [
        { kind: "accelerator", busy: 8.25, total: 9 },
        { kind: "cpu", busy: 16, total: 64 },
      ],
      uncounted: 1,
    });
    expect(tilesCapacity(tiles, view).hardware).toBeUndefined();
  });

  it("lays every model's hardware over the whole cluster, per kind the inventory reads", () => {
    const withHardware = fairshare({
      model_hardware: { big: { kind: "accelerator", units: 8 }, small: { kind: "accelerator", units: 1 }, cpu: { kind: "cpu", units: 64 } },
      pools: [pool("big", 16), pool("small", 4), pool("cpu", 4)],
    });
    const tiles = buildFleet([
      model("big", { max_in_flight: 16 }),
      model("small", { max_in_flight: 16 }),
      model("cpu", { max_in_flight: 16 }),
    ], [], withHardware, []);
    const use = clusterUse(tiles, [
      { kind: "cpu", source: "fixed", total: 512, out_of_service: 0, forbidden: false },
      { kind: "gpu", source: "kubernetes", total: 0, out_of_service: 0, error: "listing the pods failed: HTTP 403", forbidden: true },
      // 32 cards, 8 of them on a cordoned node; pods on the rest request 14, the models 9 of them.
      { kind: "accelerator", source: "kubernetes", total: 32, out_of_service: 8, requested: 14, nodes: 4, forbidden: false },
    ]);
    expect(use.map((u) => u.kind)).toEqual(["gpu", "accelerator", "cpu"]);
    expect(use[0]).toMatchObject({ error: "listing the pods failed: HTTP 403", forbidden: true, whole: 0 });
    const [, gaudi, cpu] = use;
    expect(gaudi).toMatchObject({ whole: 24, outOfService: 8, modelsWorking: 8.25, modelsIdle: 0.75, other: 5, free: 10 });
    expect(clusterWorking(gaudi)).toBe(55);
    expect(clusterAllocated(gaudi)).toBe(58);
    // A fixed total cannot see other work: everything models do not hold is "not held".
    expect(cpu).toMatchObject({ whole: 512, modelsWorking: 16, modelsIdle: 48, other: null, free: 448 });
    expect(clusterWorking(cpu)).toBe(3);
    // Models counted on nodes the source leaves out still fit in the whole.
    const [small] = clusterUse(tiles, [{ kind: "accelerator", source: "kubernetes", total: 8, out_of_service: 0, requested: 4, forbidden: false }]);
    expect(small).toMatchObject({ whole: 9, other: 0, free: 0 });
    expect(clusterAllocated(small)).toBe(100);
  });

  it("keeps other people's work in view while a node that serves a model is drained", () => {
    const view = fairshare({ model_hardware: { big: { kind: "accelerator", units: 8 } }, pools: [pool("big", 16)] });
    const tiles = buildFleet([model("big", { max_in_flight: 16 })], [], view, []);
    // Two nodes of 8: the model on the cordoned one, someone else's job on the other.
    const node = { kind: "accelerator" as const, source: "kubernetes" as const, total: 16, out_of_service: 8, requested: 8, forbidden: false };
    const [drained] = clusterUse(tiles, [{ ...node, requested_cordoned: 8 }]);
    expect(drained).toMatchObject({ whole: 16, outOfService: 0, modelsWorking: 8, other: 8, free: 0 });
    // Nothing left on it: its units are out of service.
    const [empty] = clusterUse(tiles, [{ ...node, requested_cordoned: 0 }]);
    expect(empty).toMatchObject({ whole: 8, outOfService: 8, modelsWorking: 8, other: 0, free: 0 });
  });

  it("counts the models that may be shown as other work", () => {
    const view = fairshare({ model_hardware: { big: { kind: "accelerator", units: 8 } }, pools: [pool("big", 16), pool("voice", 4)] });
    const tiles = buildFleet([model("big", { max_in_flight: 16 }), model("voice", { max_in_flight: 4 })], [], view, []);
    const kubernetes = { kind: "accelerator" as const, source: "kubernetes" as const, total: 64, out_of_service: 0, forbidden: false };
    expect(modelsAmongOther(tiles, clusterUse(tiles, [{ ...kubernetes, requested: 12 }]))).toBe(1);
    // Nothing is shown as other work, or it cannot be seen.
    expect(modelsAmongOther(tiles, clusterUse(tiles, [{ ...kubernetes, requested: 8 }]))).toBe(0);
    expect(modelsAmongOther(tiles, clusterUse(tiles, [{ ...kubernetes, source: "fixed" }]))).toBe(0);
  });

  it("opens on chat models when there are any, else on all", () => {
    expect(fleetFilterOrDefault(fleet, null)).toBe("Chat");
    expect(fleetFilterOrDefault(fleet, "Audio")).toBe("Audio");
    expect(fleetFilterOrDefault(filterFleet(fleet, "Audio"), null)).toBe("all");
  });
});
