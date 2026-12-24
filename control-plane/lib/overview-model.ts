import type {
  AuditEntry,
  CapacityDiscoveryView,
  FairshareLiveView,
  HardwareKind,
  HardwareInventory,
  InventorySourceKind,
  ModelHardware,
  ModelHealthSummary,
  ModelRoute,
  UsageModelAgg,
  UsageTimePoint,
} from "@/lib/obleth";
import { BACKGROUND_POOL_SUFFIX, belowShareInPools, countsScope, isBackgroundPool } from "@/lib/fairshare";
import { modelHref } from "@/lib/model-links";
import { poolOccupancy, slotsInUse } from "@/lib/occupancy";
import { ago, clock, formatNumber, plural } from "@/lib/format";

/** The Overview's one time control. Every tile, chart and table follows it. */
export type OverviewRange = "1h" | "24h" | "7d";

export const RANGE_MS: Record<OverviewRange, number> = { "1h": 3_600_000, "24h": 86_400_000, "7d": 604_800_000 };
/** Bucket widths that divide each range evenly, so the previous window lines up bucket for bucket. */
export const RANGE_BUCKET_MS: Record<OverviewRange, number> = { "1h": 60_000, "24h": 1_800_000, "7d": 21_600_000 };
export const RANGE_LABEL: Record<OverviewRange, string> = { "1h": "Last hour", "24h": "Last 24 hours", "7d": "Last 7 days" };
export const PREVIOUS_LABEL: Record<OverviewRange, string> = { "1h": "the hour before", "24h": "yesterday", "7d": "the week before" };
export const BUCKET_LABEL: Record<OverviewRange, string> = { "1h": "Every minute", "24h": "Every 30 minutes", "7d": "Every 6 hours" };

export function isOverviewRange(value: unknown): value is OverviewRange {
  return value === "1h" || value === "24h" || value === "7d";
}

export interface SeriesPoint {
  t: number;
  requests: number;
  tokens: number;
  errors: number;
  /** The part of `errors` that were the platform's failures. */
  platformErrors: number;
  cost: number;
  /** Median time to first token in the bucket, or null when nothing produced a first token. */
  ttft: number | null;
  prevRequests: number;
  prevTokens: number;
  prevErrors: number;
  prevTtft: number | null;
}

/**
 * Lay one series read (covering two windows) out as the current window's
 * buckets, each carrying the matching bucket one window earlier. Missing
 * buckets are zero, not skipped, so gaps read as quiet time.
 */
export function buildSeries(points: UsageTimePoint[], range: OverviewRange, now: number): SeriesPoint[] {
  const span = RANGE_MS[range];
  const bucket = RANGE_BUCKET_MS[range];
  const byBucket = new Map(points.map((p) => [Number(p.bucket_ms), p]));
  const last = Math.floor(now / bucket) * bucket;
  const first = last - span + bucket;
  const out: SeriesPoint[] = [];
  for (let t = first; t <= last; t += bucket) {
    const cur = byBucket.get(t);
    const prev = byBucket.get(t - span);
    out.push({
      t,
      requests: Number(cur?.requests ?? 0),
      tokens: Number(cur?.total_tokens ?? 0),
      errors: Number(cur?.errors ?? 0),
      platformErrors: Number(cur?.platform_errors ?? 0),
      cost: Number(cur?.cost_usd ?? 0),
      ttft: cur?.p50_ttft_ms ? Number(cur.p50_ttft_ms) : null,
      prevRequests: Number(prev?.requests ?? 0),
      prevTokens: Number(prev?.total_tokens ?? 0),
      prevErrors: Number(prev?.errors ?? 0),
      prevTtft: prev?.p50_ttft_ms ? Number(prev.p50_ttft_ms) : null,
    });
  }
  return out;
}

/** Additive totals for the window before the current one: (both windows) − (current window). */
/** "▲ 11% vs yesterday"; null when there is nothing to compare with. */
export function changeLabel(current: number, previous: number, against: string): string | null {
  if (!previous) return null;
  const pct = ((current - previous) / previous) * 100;
  if (Math.abs(pct) < 0.5) return `Same as ${against}`;
  return `${pct > 0 ? "▲" : "▼"} ${Math.abs(pct) >= 10 ? Math.round(Math.abs(pct)) : Math.abs(pct).toFixed(1)}% vs ${against}`;
}

export type HealthState = "healthy" | "unhealthy" | "unknown" | "maintenance";

export function healthState(row: ModelHealthSummary | undefined, now = Date.now()): HealthState {
  if (!row) return "unknown";
  if (row.maintenance_until && new Date(row.maintenance_until).getTime() > now) return "maintenance";
  if (row.status === "healthy" || row.status === "unhealthy") return row.status;
  return "unknown";
}

export interface FleetTile {
  id: string;
  name: string;
  type: string;
  health: HealthState;
  healthRow?: ModelHealthSummary;
  inFlight: number;
  /** Requests the model runs as background work: they hold its slots too. */
  background: number;
  cap: number;
  queued: number;
  /** It has somewhere to send a request: its slots count toward capacity. */
  serving: boolean;
  /** Hardware its servers hold, when the model has a hardware count;
   *  `null` otherwise. */
  hardware: ModelHardware | null;
  requests: number;
  p50TtftMs: number;
  /** A condition that belongs in Needs attention. */
  attention: "down" | "full" | null;
}

const TILE_ORDER: Record<HealthState, number> = { unhealthy: 0, healthy: 1, unknown: 2, maintenance: 3 };

/**
 * Every enabled model still in service as a fleet tile, problems first
 * (down, then full), then by how busy it is right now, then by traffic in the
 * window. A retired model stays enabled only so its name can redirect; it
 * serves nothing of its own, so it gets no tile.
 */
export function buildFleet(
  models: ModelRoute[],
  health: ModelHealthSummary[],
  fairshare: FairshareLiveView | undefined,
  usage: UsageModelAgg[],
  now = Date.now(),
  discovery?: CapacityDiscoveryView,
): FleetTile[] {
  const healthById = new Map(health.map((h) => [h.model_id, h]));
  const usageByName = new Map(usage.map((u) => [u.model, u]));
  const noServers = new Set(fairshare?.models_without_servers ?? []);
  const tiles = models
    .filter((m) => m.enabled && (m.effective_status ?? m.lifecycle?.status) !== "retired")
    .map<FleetTile>((m) => {
      const row = healthById.get(m.id);
      const state = healthState(row, now);
      const pool = poolOccupancy(m.model_name, m, fairshare, discovery);
      const u = usageByName.get(m.model_name);
      const full = pool.queued > 0 && pool.cap > 0 && slotsInUse(pool) >= pool.cap;
      return {
        id: m.id,
        name: m.model_name,
        type: m.model_type,
        health: state,
        healthRow: row,
        ...pool,
        serving: !noServers.has(m.model_name),
        hardware: fairshare?.model_hardware?.[m.model_name] ?? null,
        requests: Number(u?.requests ?? 0),
        p50TtftMs: Number(u?.p50_ttft_ms ?? 0),
        attention: state === "unhealthy" ? "down" : full ? "full" : null,
      };
    });
  const load = (t: FleetTile) => (t.cap > 0 ? slotsInUse(t) / t.cap : 0);
  return tiles.sort((a, b) =>
    Number(b.attention === "down") - Number(a.attention === "down") ||
    Number(b.attention === "full") - Number(a.attention === "full") ||
    TILE_ORDER[a.health] - TILE_ORDER[b.health] ||
    load(b) - load(a) ||
    b.requests - a.requests ||
    a.name.localeCompare(b.name),
  );
}

/** The fleet filter the Overview opens on. Slots of other kinds (audio,
 *  embeddings) are not interchangeable with chat slots, and mixed in they
 *  read as idle capacity. */
export const DEFAULT_FLEET_FILTER = "Chat";

/** The filter to show: the one picked, else Chat when the fleet has chat models, else all. */
export function fleetFilterOrDefault(fleet: FleetTile[], picked: string | null): string {
  if (picked) return picked;
  return fleet.some((t) => modelTypeLabel(t.type) === DEFAULT_FLEET_FILTER) ? DEFAULT_FLEET_FILTER : "all";
}

/** The tiles a fleet filter keeps: `"all"`, `"attention"`, or a {@link modelTypeLabel}. */
export function filterFleet(fleet: FleetTile[], filter: string): FleetTile[] {
  if (filter === "all") return fleet;
  if (filter === "attention") return fleet.filter((t) => !!t.attention);
  return fleet.filter((t) => modelTypeLabel(t.type) === filter);
}

/** What a fleet filter covers, for the Right now panel's subtitle. */
export function fleetFilterLabel(filter: string): string {
  if (filter === "all") return "All models";
  if (filter === "attention") return "Models needing attention";
  return `${filter} models`;
}

/** Live load for some of the fleet's tiles. */
export interface TilesCapacity {
  /** Requests running, background work included. */
  inFlight: number;
  /** Pool sizes of the models that have servers. */
  slots: number;
  /** Requests waiting, background work included. */
  queued: number;
  activeTenants: number;
  belowShare: number;
  /** Hardware weighted by how busy its model is, per kind, when the
   *  gateway reports hardware per model. */
  hardware?: HardwareBusy;
}

export interface HardwareBusy {
  /** One entry per kind of hardware the counted models hold: GPUs, then
   *  accelerator cards, then CPU cores. */
  kinds: HardwareKindBusy[];
  /** Models with servers whose hardware is unknown, left out of every kind. */
  uncounted: number;
}

export interface HardwareKindBusy {
  kind: HardwareKind;
  /** Each model's units times the share of its slots in use (at most all of them). */
  busy: number;
  /** Units held by the models of this kind. */
  total: number;
}

/** How busy the hardware is: each serving model's units, weighted by the
 *  share of its slots in use, totalled per kind (a GPU and a CPU core are not
 *  the same amount of hardware). Slots alone let a small model with many idle
 *  slots outweigh a large one that is full. */
export function hardwareBusy(tiles: FleetTile[]): HardwareBusy {
  const serving = tiles.filter((t) => t.serving && t.cap > 0);
  const kinds = new Map<HardwareKind, HardwareKindBusy>();
  let counted = 0;
  for (const t of serving) {
    if (!t.hardware || t.hardware.units <= 0) continue;
    counted += 1;
    const k = kinds.get(t.hardware.kind) ?? { kind: t.hardware.kind, busy: 0, total: 0 };
    k.busy += t.hardware.units * Math.min(1, slotsInUse(t) / t.cap);
    k.total += t.hardware.units;
    kinds.set(t.hardware.kind, k);
  }
  const order: HardwareKind[] = ["gpu", "accelerator", "cpu"];
  return { kinds: order.flatMap((k) => kinds.get(k) ?? []), uncounted: serving.length - counted };
}

/** One hardware kind across the whole cluster: every unit in service, or
 *  still in use on a cordoned node, is models working, models holding but
 *  idle, other work, or free. */
export interface ClusterKindUse {
  kind: HardwareKind;
  source: InventorySourceKind;
  /** What the parts add up to: the units in service, or more when models
   *  hold more than the source counts (nodes left out by a selector). */
  whole: number;
  /** Units nothing uses on nodes that are cordoned or down. */
  outOfService: number;
  /** Each model's units times the share of its slots in use. */
  modelsWorking: number;
  /** The rest of the units models hold. */
  modelsIdle: number;
  /** What other pods hold; null when the source cannot see them (a fixed total). */
  other: number | null;
  /** Units nothing holds; with a fixed total, every unit models do not hold. */
  free: number;
  error: string | null;
  forbidden: boolean;
}

/** Working (models working plus other work, whose own load is unknown and
 *  counts as working) over the whole, 0-100. */
export function clusterWorking(u: ClusterKindUse): number {
  return u.whole > 0 ? Math.round(((u.modelsWorking + (u.other ?? 0)) / u.whole) * 100) : 0;
}

/** Held by anything over the whole, 0-100. */
export function clusterAllocated(u: ClusterKindUse): number {
  return u.whole > 0 ? Math.round(((u.modelsWorking + u.modelsIdle + (u.other ?? 0)) / u.whole) * 100) : 0;
}

/**
 * The cluster per kind the inventory reads (see {@link HardwareInventory}),
 * with what every model holds laid over it. `all` is every model's tile, not
 * the fleet filter's: a model of another type still holds its hardware, and
 * leaving it out would show its units as other work.
 */
export function clusterUse(all: FleetTile[], inventory: HardwareInventory[]): ClusterKindUse[] {
  const held = new Map(hardwareBusy(all).kinds.map((k) => [k.kind, k]));
  const order: HardwareKind[] = ["gpu", "accelerator", "cpu"];
  return [...inventory]
    .sort((a, b) => order.indexOf(a.kind) - order.indexOf(b.kind))
    .map((inv) => {
      const models = held.get(inv.kind);
      const total = models?.total ?? 0;
      const working = Math.min(models?.busy ?? 0, total);
      const base = { kind: inv.kind, source: inv.source, outOfService: inv.out_of_service, error: inv.error ?? null, forbidden: inv.forbidden };
      if (inv.error) return { ...base, whole: 0, modelsWorking: 0, modelsIdle: 0, other: null, free: 0 };
      // What still runs on a cordoned node is in use like the rest; only what is left there is out of service.
      const cordoned = inv.requested_cordoned ?? 0;
      const outOfService = Math.max(0, inv.out_of_service - cordoned);
      const inService = Math.max(0, inv.total - outOfService);
      const requested = inv.requested == null ? null : inv.requested + cordoned;
      const other = requested === null ? null : Math.max(0, requested - total);
      const used = total + (other ?? 0);
      return { ...base, outOfService, whole: Math.max(inService, used), modelsWorking: working, modelsIdle: total - working, other, free: Math.max(0, inService - used) };
    });
}

/** How many serving models have no hardware count, when the inventory sees
 *  other work: what they hold cannot be told from it. 0 when it cannot. */
export function modelsAmongOther(all: FleetTile[], use: ClusterKindUse[]): number {
  return use.some((u) => (u.other ?? 0) > 0) ? hardwareBusy(all).uncounted : 0;
}

/** "accelerator", "GPU" or "CPU core": one unit of a kind, for {@link plural}. */
export function hardwareUnit(kind: HardwareKind): string {
  return kind === "gpu" ? "GPU" : kind === "cpu" ? "CPU core" : "accelerator";
}

/**
 * {@link TilesCapacity} added up from tiles (see {@link filterFleet}), so the
 * totals agree with them: a retired model has no tile and adds no slots, nor
 * does one with nowhere to send a request.
 */
export function tilesCapacity(tiles: FleetTile[], view: FairshareLiveView | undefined): TilesCapacity {
  const names = new Set(tiles.map((t) => t.name));
  const ofType = (pool: string) => names.has(isBackgroundPool(pool) ? pool.slice(0, -BACKGROUND_POOL_SUFFIX.length) : pool);
  const pools = view?.pools?.filter((p) => ofType(p.model));
  const tenants = pools ? pools.flatMap((p) => p.tenants) : view?.tenants ?? [];
  const sum = (values: number[]) => values.reduce((a, b) => a + b, 0);
  return {
    inFlight: sum(tiles.map(slotsInUse)),
    slots: sum(tiles.filter((t) => t.serving).map((t) => t.cap)),
    queued: sum(tiles.map((t) => t.queued)) + sum((pools ?? []).filter((p) => isBackgroundPool(p.model)).map((p) => p.queued)),
    activeTenants: new Set(tenants.filter((t) => t.in_flight > 0 || t.queued > 0).map((t) => t.tenant_id)).size,
    belowShare: new Set(belowShareInPools(view, { background: false }).filter((b) => b.model === null || ofType(b.model)).map((b) => b.tenant.tenant_id)).size,
    hardware: view?.model_hardware ? hardwareBusy(tiles) : undefined,
  };
}

/** Friendly names for the model types a registry uses, for the fleet's filter chips. */
export function modelTypeLabel(type: string): string {
  const labels: Record<string, string> = {
    chat: "Chat", completion: "Chat", image: "Image", video: "Video", mesh: "3D", embedding: "Embed", embeddings: "Embed",
    rerank: "Rerank", audio_transcription: "Audio", audio_speech: "Audio", transcription: "Audio", speech: "Audio", tts: "Audio",
  };
  return labels[type] ?? type.replace(/[_-]+/g, " ").replace(/^\w/, (c) => c.toUpperCase());
}

export interface AttentionItem {
  /** Stable across polls, so a hidden item stays hidden. */
  key: string;
  badge: string;
  /** The inverted badge marks the conditions breaking requests now. */
  urgent: boolean;
  title: string;
  detail: string;
  actions: { label: string; href: string; primary?: boolean }[];
}

/**
 * What the Overview says needs a person, most urgent first: failing models,
 * full pools that are queuing, then tenants waiting below their fair share,
 * one item per pool they are short in. `watching` holds the quieter
 * conditions shown on one line underneath.
 */
export function buildAttention(fleet: FleetTile[], fairshare: FairshareLiveView | undefined, now = Date.now()) {
  const items: AttentionItem[] = [];
  for (const t of fleet.filter((f) => f.attention === "down")) {
    const h = t.healthRow;
    const parts = [
      h?.consecutive_failures ? `${plural(h.consecutive_failures, "failed check")} in a row` : "Failing its health check",
      h?.last_http_status ? `last check HTTP ${h.last_http_status}${h.last_message ? ` “${h.last_message.slice(0, 80)}”` : ""}` : h?.last_message ? `“${h.last_message.slice(0, 80)}”` : null,
      h?.last_checked_at ? ago(h.last_checked_at, now) : null,
    ].filter(Boolean);
    items.push({
      key: `down:${t.name}`,
      badge: "Down",
      urgent: true,
      title: `${t.name} is failing health checks`,
      detail: parts.join(" · "),
      actions: [{ label: "Open model", href: modelHref(t.name), primary: true }, { label: "Request logs", href: `/logs?model=${encodeURIComponent(t.name)}&status=error` }],
    });
  }
  const full = fleet.filter((f) => f.attention === "full");
  for (const t of full) {
    items.push({
      key: `full:${t.name}`,
      badge: "Full",
      urgent: true,
      title: `${t.name} is at capacity and queuing`,
      detail: `${formatNumber(slotsInUse(t))} of ${plural(t.cap, "slot")} in use · ${formatNumber(t.queued)} queued`,
      actions: [{ label: "Open the pool", href: `/fairshare?pool=${encodeURIComponent(t.name)}`, primary: true }, { label: "Capacity", href: modelHref(t.name, "capacity") }],
    });
  }
  // Outside a cluster-wide view with several gateways, queues are the
  // answering gateway's alone; say so rather than let them read as the fleet's.
  const here = countsScope(fairshare) === "gateway" ? " on this gateway" : "";
  const queued = fairshare?.global_queued ?? 0;
  if (queued > 0 && full.length === 0) {
    const waiting = fairshare?.tenants.filter((t) => t.queued > 0).length ?? 0;
    items.push({
      key: "queued",
      badge: "Queued",
      urgent: false,
      title: `${plural(queued, "request")} waiting for admission${here}`,
      detail: `${plural(waiting, "tenant")} waiting`,
      actions: [{ label: "Open Fairshare", href: "/fairshare", primary: true }],
    });
  }
  // Background work waits whenever its share of a model is full, by design:
  // the pool page shows it, Needs attention does not.
  for (const { model, tenant: t, share } of belowShareInPools(fairshare, { background: false })) {
    items.push({
      key: model === null ? `share:${t.tenant_id}` : `share:${model}:${t.tenant_id}`,
      badge: "Below share",
      urgent: false,
      title: `${t.name || "A tenant"} is waiting below its fair share${model === null ? "" : ` on ${model}`}`,
      detail: `${plural(t.queued, "request")} queued${here} while it holds ${plural(t.in_flight, "slot")} against a fair share of ${formatNumber(share)}`,
      actions: model === null
        ? [{ label: "Open Fairshare", href: "/fairshare" }]
        : [{ label: "Open the pool", href: `/fairshare?pool=${encodeURIComponent(model)}`, primary: true }],
    });
  }
  const watching = [
    ...fleet.filter((f) => f.health === "unknown").map((f) => `${f.name} has no health data yet`),
    ...fleet.filter((f) => f.health === "maintenance").map((f) => {
      const until = f.healthRow?.maintenance_until ? clock(f.healthRow.maintenance_until) : null;
      return `${f.name} is in maintenance${until ? ` until ${until}` : ""}`;
    }),
  ];
  return { items, watching };
}

/** One audit entry as a short sentence: who did what to which thing. */
export function describeAudit(entry: AuditEntry, names: { models: Map<string, string>; tenants: Map<string, string> }) {
  const detail = entry.detail && typeof entry.detail === "object" && !Array.isArray(entry.detail) ? (entry.detail as Record<string, unknown>) : {};
  const fromDetail = [detail.name, detail.model_name, detail.tenant_name].find((v): v is string => typeof v === "string" && !!v.trim());
  const named = entry.entity_type === "model" ? names.models.get(entry.entity_id) : entry.entity_type === "tenant" ? names.tenants.get(entry.entity_id) : undefined;
  const entity = entry.entity_type.replace(/[_-]+/g, " ");
  const target = named ?? fromDetail ?? (entry.entity_id ? `${entity} ${entry.entity_id.length > 12 ? entry.entity_id.slice(0, 8) : entry.entity_id}` : entity);
  const action = entry.action.replace(/[_-]+/g, " ").trim().toLowerCase();
  return { actor: entry.actor || "system", action, target };
}
