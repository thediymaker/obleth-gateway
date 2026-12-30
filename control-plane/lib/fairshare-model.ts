import type {
  CapacityDiscoveryView,
  FairshareHistoryPoint,
  FairshareHistoryView,
  FairshareLiveView,
  GroupFairshareView,
  KeyFairshareView,
  ModelRoute,
  SharedOrderView,
  TenantFairshareView,
} from "@/lib/obleth";
import { isAboveShare, isWaitingBelowShare, shareSlots, slotsAboveShare, wholeShares } from "@/lib/fairshare";
import { poolOccupancy, slotsInUse } from "@/lib/occupancy";
import { clockSeconds, formatNumber } from "@/lib/format";

// ---------------------------------------------------------------------------
// Scope and gateway modes
// ---------------------------------------------------------------------------

/** Present one pool with the same shape as the all-models view so every panel
 *  can render either without knowing which it got. */
export function scopedView(view: FairshareLiveView | undefined, model: string): FairshareLiveView | undefined {
  if (!view || model === "all") return view;
  const pool = view.pools?.find((p) => p.model === model);
  if (!pool) return view;
  return {
    ...view,
    max_in_flight: pool.cap,
    global_in_flight: pool.in_flight,
    global_queued: pool.queued,
    global_borrowed: pool.borrowed,
    groups: pool.groups,
    tenants: pool.tenants,
    keys: pool.keys,
    model_in_flight: { [pool.model]: pool.in_flight },
    model_queued: { [pool.model]: pool.queued },
  };
}

/** A gateway's share of a cluster-wide limit in split mode, as the gateway computes it. */
export function replicaShare(configured: number, replicas: number): number {
  return Math.max(Math.ceil(configured / Math.max(replicas, 1)), 1);
}

/** What the answering gateway divides the configured limits by in its current mode. */
export function limitDivisor(view: FairshareLiveView): number {
  const n = Math.max(view.replicas ?? 1, 1);
  switch (view.mode) {
    case "split":
      return n;
    case "fallback":
      return view.replica_aware === false ? 1 : n;
    case "shared":
    case "local":
      return 1;
    default:
      return view.replica_aware ? n : 1;
  }
}

/** Short label for the header badge; empty for a single gateway. */
export function slotModeBadge(view: FairshareLiveView): string {
  const n = Math.max(view.replicas ?? 1, 1);
  switch (view.mode) {
    case "shared":
      return `Shared slots · ${formatNumber(n)} gateways`;
    case "fallback":
      return view.replica_aware === false ? "Fallback · per gateway" : "Fallback · split";
    case "split":
      return `Split across ${formatNumber(n)} gateways`;
    default:
      return "";
  }
}

/** Whether one order for all gateways decides, at least for some models. */
const orderedTogether = (order?: SharedOrderView) => order?.state === "on" && !order.set_aside?.includes("*");

/** The models left out of the shared order for now, as a list to read. */
function setAside(order?: SharedOrderView): string {
  const names = order?.set_aside ?? [];
  if (names.length < 2) return names[0] ?? "";
  const last = names.length > 4 ? `${formatNumber(names.length - 3)} other models` : names[names.length - 1];
  return `${names.slice(0, names.length > 4 ? 3 : -1).join(", ")} and ${last}`;
}

/** One line saying whose numbers the page shows and how the limits hold across gateways. */
export function limitsNote(view: FairshareLiveView): string {
  const n = Math.max(view.replicas ?? 1, 1);
  const here = `this gateway ${formatNumber(view.replica_in_flight ?? view.global_in_flight)}`;
  switch (view.mode) {
    case "shared": {
      const configured = view.configured_max_in_flight ?? view.max_in_flight;
      const cluster = view.cluster_in_flight == null ? "—" : formatNumber(view.cluster_in_flight);
      const reporting = view.replicas_reporting ?? n;
      const counts = view.scope === "cluster"
        ? `Waiting, tenants and fair shares below count every gateway${reporting < n ? ` that has reported so far (${formatNumber(reporting)} of ${formatNumber(n)})` : ""}; ${orderedTogether(view.shared_order) ? `one order for all of them decides who goes next${setAside(view.shared_order) ? `, except for ${setAside(view.shared_order)}` : ""}` : "each gateway still picks who goes next from its own queue"}.`
        : "Waiting, tenants and fair shares below are this gateway's own: the other gateways' queues could not be read.";
      return `In flight ${cluster} of ${formatNumber(configured)} (cluster-wide, ${formatNumber(n)} gateways) · ${here}. Any gateway can use a model's whole pool; pool sizes, tenant and key caps and the ceiling hold across all of them. ${counts}`;
    }
    case "fallback":
      return view.replica_aware === false
        ? `Fallback: shared slots are unavailable, so each of ${formatNumber(n)} gateways enforces the full configured limits until Redis answers again. Counts are this gateway's own.`
        : `Fallback: shared slots are unavailable, so each of ${formatNumber(n)} gateways enforces ceil(configured / ${formatNumber(n)}) of every limit until Redis answers again. Counts are this gateway's own.`;
    case "split":
      return `Shared slots are off: each of ${formatNumber(n)} live gateways enforces ceil(configured / ${formatNumber(n)}) of every limit. Counts are this gateway's own.`;
    case "local":
      return n > 1
        ? `Shared slots and replica-aware sizing are off: each of ${formatNumber(n)} gateways enforces the full configured limits. Counts are this gateway's own.`
        : "1 live gateway: pools, caps and the ceiling are enforced at their configured size.";
    default:
      return "";
  }
}

/**
 * One line saying which order waiting requests are served in with several
 * gateways that share their slots; empty when there is nothing to tell (one
 * gateway, slots not shared, or a gateway that does not say).
 */
export function orderNote(view: Pick<FairshareLiveView, "mode" | "replicas" | "shared_order">): string {
  const order = view.shared_order;
  const n = Math.max(view.replicas ?? 1, 1);
  if (!order || view.mode !== "shared" || n < 2) return "";
  const own = "Each gateway picks who goes next from its own queue";
  switch (order.state) {
    case "on":
      if (!orderedTogether(order)) return `${own} for now, for every model: there are more short requests than Redis can keep in one order. The models return to it by themselves.`;
      return `One order for all ${formatNumber(n)} gateways decides who goes next${setAside(order) ? `, except for ${setAside(order)}: with more short requests than Redis can keep in one order, each gateway serves its own queue there until there are fewer` : ""}.`;
    case "off":
      return `${own}. OBLETH_FAIRSHARE_SHARED_ORDER is off.`;
    case "starting":
      return `${own} until the shared order starts, in a few seconds.`;
    case "waiting":
      return `${own}. The shared order is switched on and starts once ${order.waiting_for === 1 ? "1 gateway" : `${formatNumber(order.waiting_for)} gateways`} without it ${order.waiting_for === 1 ? "is" : "are"} gone: an earlier release, or other fairshare settings.`;
    case "failing":
      return `${own} for now: the shared order failed in Redis, and the gateway's log says why. The gateways try it again by themselves.`;
    default:
      return "";
  }
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

export interface GroupHistoryPoint {
  time: string;
  ts: number;
  queued: number;
  /** 1 when the point counts only the gateway that sampled it. */
  alone: number;
  [key: string]: number | string;
}

export interface GroupKey {
  name: string;
  key: string;
}

/** Cache of formatted clock times keyed by `ts_ms`, so re-running
 *  `buildHistoryChart` over an appended history only formats the new points
 *  instead of the whole retained window every poll. Bounded so a long-lived
 *  tab does not grow this without limit. */
const TIME_LABEL_CACHE_MAX = 4096;
const timeLabelCache = new Map<number, string>();

function formatPointTime(tsMs: number): string {
  let label = timeLabelCache.get(tsMs);
  if (label === undefined) {
    if (timeLabelCache.size >= TIME_LABEL_CACHE_MAX) timeLabelCache.clear();
    label = clockSeconds(tsMs);
    timeLabelCache.set(tsMs, label);
  }
  return label;
}

export const MAX_CHART_ROWS = 600;

/** Downsample `rows` to at most `max` entries, always keeping the last row so
 *  the chart's right edge stays current. Returns `rows` itself, unchanged,
 *  when it is already within budget. */
export function thinHistory<T>(rows: T[], max: number): T[] {
  if (rows.length <= max) return rows;
  const step = Math.ceil(rows.length / max);
  const thinned: T[] = [];
  for (let i = 0; i < rows.length; i += step) thinned.push(rows[i]);
  const last = rows[rows.length - 1];
  if (thinned[thinned.length - 1] !== last) {
    // Swap in the last row rather than appending when we are already at
    // budget, so the result never exceeds `max`.
    if (thinned.length >= max) thinned[thinned.length - 1] = last;
    else thinned.push(last);
  }
  return thinned;
}

function historyQs(params: { model?: string; since_ms?: number }) {
  const q = new URLSearchParams();
  if (params.model) q.set("model", params.model);
  if (params.since_ms !== undefined) q.set("since_ms", String(params.since_ms));
  const s = q.toString();
  return s ? `?${s}` : "";
}

export async function fetchHistory(model: string | undefined, sinceMs?: number) {
  const res = await fetch(`/api/live/fairshare/history${historyQs({ model, since_ms: sinceMs })}`);
  if (!res.ok) throw new Error("fairshare history unavailable");
  return (await res.json()) as FairshareHistoryView;
}

/** Merge tail points onto `prev`: only strictly newer timestamps are added,
 *  and points older than `retentionMs` before the newest are dropped. Returns
 *  `prev` itself when nothing changes. */
export function appendHistoryTail(
  prev: FairshareHistoryPoint[],
  fresh: FairshareHistoryPoint[],
  retentionMs: number,
): FairshareHistoryPoint[] {
  const newest = prev.length ? prev[prev.length - 1].ts_ms : -Infinity;
  const added = fresh.filter((p) => p.ts_ms > newest);
  if (added.length === 0) return prev;
  const merged = [...prev, ...added];
  const cutoff = retentionMs > 0 ? merged[merged.length - 1].ts_ms - retentionMs : -Infinity;
  return merged.filter((p) => p.ts_ms >= cutoff);
}

export function groupDataKey(name: string) {
  return `group:${name}`;
}

/** Project server points into the stacked chart's rows and the sorted group
 *  series. Every row carries every group so the stack never has holes. */
export function buildHistoryChart(points: FairshareHistoryPoint[]): {
  history: GroupHistoryPoint[];
  groupKeys: GroupKey[];
} {
  const names = new Set<string>();
  for (const p of points) for (const g of Object.keys(p.groups)) names.add(g);
  const groupKeys: GroupKey[] = [...names].sort((a, b) => a.localeCompare(b)).map((name) => ({ name, key: groupDataKey(name) }));
  const history = points.map((p) => {
    const row: GroupHistoryPoint = { time: formatPointTime(p.ts_ms), ts: p.ts_ms, queued: p.queued, alone: p.cluster ? 0 : 1 };
    for (const g of groupKeys) row[g.key] = p.groups[g.name] ?? 0;
    return row;
  });
  return { history, groupKeys };
}

/**
 * Monochrome tones for group series, lightest first, stepped in lightness so
 * they stay apart without hue. More groups than tones fold into "Other".
 */
export const GROUP_TONES = ["hsl(240 5% 84%)", "hsl(240 4% 58%)", "hsl(240 4% 42%)", "hsl(240 5% 70%)"];
export const OTHER_TONE = "hsl(240 4% 30%)";

// ---------------------------------------------------------------------------
// Pools
// ---------------------------------------------------------------------------

export type PoolState = "full" | "busy" | "normal" | "idle" | "no_servers";

export interface PoolRow {
  model: string;
  inFlight: number;
  /** Requests the model runs as background work: they hold its slots too. */
  background: number;
  cap: number;
  queued: number;
  /** Tenants with work running or waiting in the pool, in the view's scope. */
  tenants: number;
  state: PoolState;
}

export function poolState(inFlight: number, cap: number, queued: number): PoolState {
  if (queued > 0 && cap > 0 && inFlight >= cap) return "full";
  if (cap > 0 && inFlight / cap >= 0.8) return "busy";
  return inFlight > 0 || queued > 0 ? "normal" : "idle";
}

/**
 * Every enabled model's pool, fullest first. Occupancy comes from the view's
 * pool where it has one, else capacity discovery, else the configured size —
 * the same reading as the Overview.
 */
export function buildPoolRows(models: ModelRoute[], view: FairshareLiveView | undefined, discovery?: CapacityDiscoveryView): PoolRow[] {
  const byName = new Map((view?.pools ?? []).map((p) => [p.model, p]));
  // Models with nowhere to send a request right now. Their pool keeps its size
  // for when servers return, but the slot totals leave it out, so the row
  // says so instead of reading as idle capacity.
  const noServers = new Set(view?.models_without_servers ?? []);
  const rows = models
    .filter((m) => m.enabled)
    .map<PoolRow>((m) => {
      const occ = poolOccupancy(m.model_name, m, view, discovery);
      const pool = byName.get(m.model_name);
      const tenants = pool?.tenants.filter((t) => t.in_flight > 0 || t.queued > 0).length ?? 0;
      // Background work holds the same slots, so it counts toward full and busy.
      const state: PoolState = noServers.has(m.model_name) ? "no_servers" : poolState(slotsInUse(occ), occ.cap, occ.queued);
      return { model: m.model_name, ...occ, tenants, state };
    });
  const order: Record<PoolState, number> = { full: 0, busy: 1, normal: 2, idle: 3, no_servers: 4 };
  const ratio = (r: PoolRow) => (r.cap > 0 ? slotsInUse(r) / r.cap : 0);
  return rows.sort((a, b) => order[a.state] - order[b.state] || ratio(b) - ratio(a) || b.inFlight - a.inFlight || a.model.localeCompare(b.model));
}

// ---------------------------------------------------------------------------
// Tenants inside a pool
// ---------------------------------------------------------------------------

/**
 * Where a tenant stands in a pool: waiting below its share (next in line),
 * waiting at or above it, holding more than its share, or within it.
 */
export type Standing = "next" | "waiting" | "above" | "within";

export interface PoolTenantRow {
  tenant: TenantFairshareView;
  standing: Standing;
  /** Fair share in whole slots (see `wholeShares`): what the row, its bar and its badge show. */
  share: number;
  /** Slots held above the fair share, whole slots. */
  above: number;
  /** 1-based place among waiting tenants, in the order freed slots go to them. */
  place: number | null;
}

/** Whether a tenant is held at its own per-model cap, so no freed slot can go to it. */
export function heldAtCap(t: Pick<TenantFairshareView, "in_flight" | "max_in_flight">): boolean {
  return t.max_in_flight != null && t.max_in_flight > 0 && t.in_flight >= t.max_in_flight;
}

/**
 * One pool's waiting tenants in the order its scheduler hands them freed
 * slots, read from the live view the way the gateway picks (`pick_tenant` in
 * obleth-fairshare). Group, then tenant (the default): first the tenants
 * under their share whose group is also under its share (whole slots, see
 * {@link wholeShares}), then the rest, who only get slots no one under their
 * share can take; within each, the group that has had the least for its
 * weight (its `share_score`), then that group's tenant that has had the least
 * for its own. Tenant only (`weighted`): the tenant's `share_score` alone. A
 * tenant held at its own cap is left out, since no slot can go to it until
 * one of its own requests finishes. Each grant moves the scores, so this is
 * the order as of this moment, and with several gateways each orders its own
 * queue.
 */
export function nextInLine(tenants: TenantFairshareView[], groups: GroupFairshareView[] = [], algorithm?: string): TenantFairshareView[] {
  const waiting = tenants.filter((t) => t.queued > 0 && !heldAtCap(t));
  const byScore = (a: TenantFairshareView, b: TenantFairshareView) => a.share_score - b.share_score || a.tenant_id.localeCompare(b.tenant_id);
  if (algorithm === "weighted") return waiting.sort(byScore);
  const shares = wholeShares(tenants);
  const share = (t: TenantFairshareView) => shares.get(t.tenant_id) ?? 0;
  const groupOf = (t: TenantFairshareView) => t.fairshare_group || "default";
  const groupShare = new Map<string, number>();
  const groupRunning = new Map<string, number>();
  for (const t of tenants) {
    groupShare.set(groupOf(t), (groupShare.get(groupOf(t)) ?? 0) + share(t));
    groupRunning.set(groupOf(t), (groupRunning.get(groupOf(t)) ?? 0) + t.in_flight);
  }
  const under = (t: TenantFairshareView) => t.in_flight < share(t) && (groupRunning.get(groupOf(t)) ?? 0) < (groupShare.get(groupOf(t)) ?? 0);
  const groupScore = new Map(groups.map((g) => [g.name, g.share_score]));
  const scoreOf = (t: TenantFairshareView) => groupScore.get(groupOf(t)) ?? 0;
  return waiting.sort((a, b) => Number(under(b)) - Number(under(a)) || scoreOf(a) - scoreOf(b) || byScore(a, b));
}

export function poolTenantRows(tenants: TenantFairshareView[], groups: GroupFairshareView[] = [], algorithm?: string): PoolTenantRow[] {
  const line = nextInLine(tenants, groups, algorithm);
  const place = new Map(line.map((t, i) => [t.tenant_id, i + 1]));
  const standingOf = (t: TenantFairshareView): Standing =>
    isWaitingBelowShare(t, tenants) ? "next" : t.queued > 0 ? "waiting" : isAboveShare(t, tenants) ? "above" : "within";
  const order: Record<Standing, number> = { next: 0, waiting: 1, above: 2, within: 3 };
  return tenants
    .filter((t) => t.in_flight > 0 || t.queued > 0)
    .map((t) => ({ tenant: t, standing: standingOf(t), share: shareSlots(t, tenants), above: slotsAboveShare(t, tenants), place: place.get(t.tenant_id) ?? null }))
    .sort((a, b) =>
      order[a.standing] - order[b.standing] ||
      (a.place ?? Infinity) - (b.place ?? Infinity) ||
      b.tenant.in_flight - a.tenant.in_flight ||
      a.tenant.name.localeCompare(b.tenant.name),
    );
}

/** The short story behind a waiting tenant, for its (?) tip. */
export function whyWaiting(row: PoolTenantRow, rows: PoolTenantRow[]) {
  const holders = rows.filter((r) => r.above > 0).sort((a, b) => b.above - a.above);
  const line = rows.filter((r) => r.place !== null).sort((a, b) => (a.place ?? 0) - (b.place ?? 0));
  return { holders, line, place: row.place };
}

// ---------------------------------------------------------------------------
// Weight previews
// ---------------------------------------------------------------------------

export interface WeightPreviewRow {
  model: string;
  cap: number;
  /** Fair share now, whole slots. */
  from: number;
  /** Fair share after the change, whole slots. */
  to: number;
  /** Other active tenants in the same group, who give up (or gain) the difference. */
  groupPeers: string[];
}

/**
 * What a tenant's fair share would be in each pool it is active in if its
 * weight changed, everything else held still. A pool's slots split between
 * its active groups by group weight, then between each group's active
 * tenants by tenant weight, so a tenant's weight only moves slots inside its
 * own group. Both sides are whole slots by the same rule as the pool page
 * ({@link wholeShares}): `from` is the tenant's share now, from the
 * gateway's own figures; `to` the same once the tenant's and its group
 * peers' exact shares are scaled to the new weight, so the preview never
 * disagrees with the page about where things stand now.
 */
export function previewTenantWeight(view: FairshareLiveView | undefined, tenantId: string, weight: number): WeightPreviewRow[] {
  const rows: WeightPreviewRow[] = [];
  for (const pool of view?.pools ?? []) {
    const me = pool.tenants.find((t) => t.tenant_id === tenantId);
    if (!me || (me.in_flight === 0 && me.queued === 0)) continue;
    const active = pool.tenants.filter((t) => t.in_flight > 0 || t.queued > 0 || t.tenant_id === tenantId);
    const peers = active.filter((t) => t.fairshare_group === me.fairshare_group && t.tenant_id !== tenantId);
    const after = reweighted(pool.tenants, tenantId, weight);
    const cap = pool.configured_cap ?? pool.cap;
    rows.push({ model: pool.model, cap, from: shareSlots(me, pool.tenants), to: wholeShares(after).get(tenantId) ?? 0, groupPeers: peers.map((p) => p.name) });
  }
  return rows.sort((a, b) => Math.abs(b.to - b.from) - Math.abs(a.to - a.from) || a.model.localeCompare(b.model));
}

/**
 * One pool's tenant rows with one tenant's weight changed, everything else
 * held still: its group keeps its slots, which the tenant and the group's
 * other active tenants split again by weight, and every other tenant keeps
 * its exact share. Returns `tenants` itself when nothing changes.
 */
export function reweighted(tenants: TenantFairshareView[], tenantId: string, weight: number): TenantFairshareView[] {
  const me = tenants.find((t) => t.tenant_id === tenantId);
  if (!me || me.weight === weight) return tenants;
  const isActive = (t: TenantFairshareView) => t.in_flight > 0 || t.queued > 0;
  const peers = tenants.filter((t) => t.tenant_id !== tenantId && isActive(t) && t.fairshare_group === me.fairshare_group);
  const peerWeight = peers.reduce((n, t) => n + t.weight, 0);
  const groupBefore = Math.max(peerWeight + me.weight, 1);
  const groupAfter = Math.max(peerWeight + weight, 1);
  const inGroup = new Set(peers.map((p) => p.tenant_id));
  return tenants.map((t) =>
    t.tenant_id === tenantId
      ? { ...t, weight, expected_slots: me.weight > 0 ? (me.expected_slots * weight * groupBefore) / (me.weight * groupAfter) : me.expected_slots }
      : inGroup.has(t.tenant_id)
        ? { ...t, expected_slots: (t.expected_slots * groupBefore) / groupAfter }
        : t,
  );
}

/**
 * The live view with weights just saved on this page applied, until the
 * scheduler reports them itself: it takes a tenant's new weight with that
 * tenant's next request, a few seconds later on a busy pool. Pools are
 * re-split as {@link reweighted} does; the aggregated rows only change weight.
 */
export function withSavedWeights(view: FairshareLiveView | undefined, saved: Record<string, number>): FairshareLiveView | undefined {
  const ids = Object.keys(saved);
  if (!view || ids.length === 0) return view;
  const apply = (tenants: TenantFairshareView[]) => ids.reduce((rows, id) => reweighted(rows, id, saved[id]), tenants);
  return {
    ...view,
    tenants: view.tenants.map((t) => (t.tenant_id in saved ? { ...t, weight: saved[t.tenant_id] } : t)),
    pools: view.pools?.map((p) => ({ ...p, tenants: apply(p.tenants) })),
  };
}

/** The saved weights the live view does not report yet; a tenant it no longer lists is dropped. */
export function pendingWeights(view: FairshareLiveView | undefined, saved: Record<string, number>): Record<string, number> {
  if (!view) return saved;
  const rows = view.pools ? view.pools.flatMap((p) => p.tenants) : view.tenants;
  return Object.fromEntries(Object.entries(saved).filter(([id, weight]) => rows.some((t) => t.tenant_id === id && t.weight !== weight)));
}

export interface GroupShareRow {
  name: string;
  weight: number;
  active: boolean;
  /** Share of a full pool with every active group busy, 0–1. */
  share: number;
}

/**
 * Each group's share of a full pool: its weight over the weights of the
 * groups with work. With nothing active anywhere, every group counts, so the
 * page still says what the weights would mean.
 */
export function groupShares(groups: { name: string; weight: number; active: boolean }[]): GroupShareRow[] {
  const counted = groups.some((g) => g.active) ? groups.filter((g) => g.active) : groups;
  const total = counted.reduce((n, g) => n + g.weight, 0);
  return groups.map((g) => ({ ...g, share: counted.includes(g) && total > 0 ? g.weight / total : 0 }));
}

/**
 * How a key row is named. An end user of a key with per-end-user fairshare
 * reads as the key's name and the user the app named, since their row's id
 * is derived rather than a real key.
 */
export function keyRowLabel(k: KeyFairshareView): string {
  const name = k.name || k.key_id.slice(0, 8);
  return k.end_user ? `${name} · ${k.end_user}` : name;
}

/** The keys to show under a tenant: that tenant's active ones, least served against weight first. */
export function tenantKeys(keys: KeyFairshareView[] | undefined, tenantId: string): KeyFairshareView[] {
  // The scheduler keeps a key's row a while after its last request ends;
  // only keys with requests running or waiting are active.
  return (keys ?? []).filter((k) => k.tenant_id === tenantId && (k.in_flight > 0 || k.queued > 0)).sort((a, b) => a.share_score - b.share_score);
}

/** Across pools: how many a tenant has work in, and the one it uses most. */
export function tenantPools(view: FairshareLiveView | undefined, tenantId: string) {
  const used = (view?.pools ?? [])
    .map((p) => ({ model: p.model, t: p.tenants.find((t) => t.tenant_id === tenantId) }))
    .filter((p): p is { model: string; t: TenantFairshareView } => !!p.t && (p.t.in_flight > 0 || p.t.queued > 0))
    .sort((a, b) => b.t.in_flight - a.t.in_flight || b.t.queued - a.t.queued);
  return { count: used.length, top: used[0]?.model ?? null };
}
