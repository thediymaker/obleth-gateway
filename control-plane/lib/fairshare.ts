import type { FairshareLiveView, TenantFairshareView } from "@/lib/obleth";

// Canonical starvation predicate shared by the overview and fairshare pages so
// both agree on which tenants count as waiting below their fair share.
export interface FairshareTenantSlots {
  tenant_id: string;
  queued: number;
  in_flight: number;
  expected_slots: number;
}

const wholeSharesCache = new WeakMap<readonly FairshareTenantSlots[], Map<string, number>>();

/**
 * Every tenant's fair share of one pool in whole slots: the one rounding rule
 * for every place the dashboard shows a share or compares slots with it.
 *
 * The gateway reports each share exactly (`expected_slots`, fractional), and
 * the scheduler holds whole slots. The pool's slots (the exact shares added
 * up) are split the way the scheduler splits a pool: each tenant gets the
 * whole part of its exact share, every active tenant at least one slot while
 * there are enough, and the slots left over go to the largest remainders
 * (ties to the larger share, then by tenant id, so the split does not change
 * from one poll to the next). The whole shares add up to the pool, so a
 * tenant can only be short of its share while another holds more than its own.
 */
export function wholeShares(poolTenants: readonly FairshareTenantSlots[]): Map<string, number> {
  const cached = wholeSharesCache.get(poolTenants);
  if (cached) return cached;
  const shares = new Map<string, number>(poolTenants.map((t) => [t.tenant_id, 0]));
  const active = poolTenants.filter((t) => t.expected_slots > 0);
  // The exact shares add up to the pool; the small epsilon absorbs float sums like 7.9999999.
  const slots = Math.floor(active.reduce((n, t) => n + t.expected_slots, 0) + 1e-6);
  const rows = active.map((t) => ({ id: t.tenant_id, exact: t.expected_slots, whole: Math.floor(t.expected_slots + 1e-9) }));
  const remainder = (r: (typeof rows)[number]) => r.exact - r.whole;
  if (slots >= rows.length) for (const r of rows) r.whole = Math.max(r.whole, 1);
  let used = rows.reduce((n, r) => n + r.whole, 0);
  // Paying for the at-least-one raises: take from the largest shares, never below one.
  while (used > slots) {
    const donor = rows.filter((r) => r.whole > 1).sort((a, b) => b.whole - a.whole || remainder(a) - remainder(b) || b.id.localeCompare(a.id))[0];
    if (!donor) break;
    donor.whole -= 1;
    used -= 1;
  }
  const byRemainder = [...rows].sort((a, b) => remainder(b) - remainder(a) || b.exact - a.exact || a.id.localeCompare(b.id));
  for (let i = 0; used < slots && i < byRemainder.length; i++, used++) byRemainder[i].whole += 1;
  for (const r of rows) shares.set(r.id, r.whole);
  wholeSharesCache.set(poolTenants, shares);
  return shares;
}

/** A tenant's fair share of one pool in whole slots; see {@link wholeShares}. */
export function shareSlots(t: FairshareTenantSlots, poolTenants: readonly FairshareTenantSlots[]): number {
  return wholeShares(poolTenants).get(t.tenant_id) ?? 0;
}

/** Slots a tenant's row in one pool holds above its whole share, 0 when none. */
export function slotsAboveShare(t: FairshareTenantSlots, poolTenants: readonly FairshareTenantSlots[]): number {
  return Math.max(0, t.in_flight - shareSlots(t, poolTenants));
}

/** Whether a tenant's row in one pool holds more slots than its whole share. */
export function isAboveShare(t: FairshareTenantSlots, poolTenants: readonly FairshareTenantSlots[]): boolean {
  return slotsAboveShare(t, poolTenants) > 0;
}

/**
 * Whether a tenant's row in one pool is waiting below its fair share: it has
 * requests queued while it holds fewer slots than its whole share of that
 * pool, and another tenant in the same pool holds more than its own.
 * Admission never takes a slot back, so a tenant only waits short of its
 * share while someone else is borrowing. Without a borrower the wait is the
 * pool or a cap being full, which counts gathered from several gateways can
 * blur by a slot or two. Only meaningful inside one pool; see
 * {@link belowShareInPools}.
 */
export function isWaitingBelowShare(t: FairshareTenantSlots, poolTenants: readonly FairshareTenantSlots[]): boolean {
  return (
    t.queued > 0 &&
    t.in_flight < shareSlots(t, poolTenants) &&
    poolTenants.some((o) => o.tenant_id !== t.tenant_id && isAboveShare(o, poolTenants))
  );
}

/**
 * A tenant's fair share in whole slots across every pool it is in: its whole
 * share of each pool, added up. A view without per-pool detail (an older
 * gateway) reads its aggregated rows as one pool.
 */
export function tenantShareSlots(view: FairshareLiveView | undefined, tenantId: string): number {
  if (!view) return 0;
  if (!view.pools) {
    const t = view.tenants.find((r) => r.tenant_id === tenantId);
    return t ? shareSlots(t, view.tenants) : 0;
  }
  return view.pools.reduce((n, p) => {
    const t = p.tenants.find((r) => r.tenant_id === tenantId);
    return n + (t ? shareSlots(t, p.tenants) : 0);
  }, 0);
}

/**
 * Whose queues, tenants and fair shares a view holds: every gateway
 * (`cluster`), the answering one of several (`gateway`), or the only one
 * (`single`, where the two are the same).
 */
export type CountsScope = "cluster" | "gateway" | "single";

export function countsScope(view: FairshareLiveView | undefined): CountsScope {
  if (view?.scope === "cluster") return "cluster";
  return Math.max(view?.replicas ?? 1, 1) > 1 ? "gateway" : "single";
}

/** The live view names a model's background pool after the model with this suffix. */
export const BACKGROUND_POOL_SUFFIX = " (background)";

export function isBackgroundPool(model: string | null | undefined): boolean {
  return !!model && model.endsWith(BACKGROUND_POOL_SUFFIX);
}

/**
 * How much of its model a background pool may fill: its own size (what the
 * gateway reports for it, already the background share) against the model's
 * whole pool, taken from the interactive pool of the same model when the
 * view lists it.
 */
export function backgroundRoom(view: FairshareLiveView | undefined, model: string): { cap: number; modelCap: number | null } | null {
  if (!isBackgroundPool(model)) return null;
  const sizeOf = (p: { cap: number; configured_cap?: number }) => (view?.mode === "shared" ? p.configured_cap ?? p.cap : p.cap);
  const pool = view?.pools?.find((p) => p.model === model);
  if (!pool) return null;
  const base = model.slice(0, -BACKGROUND_POOL_SUFFIX.length);
  const sibling = view?.pools?.find((p) => p.model === base);
  return { cap: sizeOf(pool), modelCap: sibling ? sizeOf(sibling) : null };
}

/**
 * Requests a model's background work runs, from its background pool in the
 * view: each takes one of the model's slots on its servers, whatever slots
 * its prompt holds in the background pool. 0 for a background pool itself
 * or a model with none.
 */
export function backgroundRunning(view: FairshareLiveView | undefined, model: string | undefined): number {
  if (!model || isBackgroundPool(model)) return 0;
  const pool = view?.pools?.find((p) => p.model === `${model}${BACKGROUND_POOL_SUFFIX}`);
  if (!pool) return 0;
  return view?.mode === "shared" ? pool.cluster_in_flight ?? pool.in_flight : pool.in_flight;
}

/** A tenant waiting below its fair share in one pool. */
export interface BelowShare {
  /** The pool's model, or null when the view has no per-pool detail. */
  model: string | null;
  tenant: TenantFairshareView;
  /** Its fair share of that pool, whole slots. */
  share: number;
}

/**
 * Every pool where a tenant is waiting below its fair share, judged inside
 * each pool: a tenant can hold more than its share in one pool and be short
 * in another, and its rows added up across pools would hide that. A view
 * without per-pool detail (an older gateway) falls back to the tenants
 * aggregated across pools.
 */
export function belowShareInPools(view: FairshareLiveView | undefined, options: { background?: boolean } = {}): BelowShare[] {
  if (!view) return [];
  const short = (model: string | null, tenants: TenantFairshareView[]) =>
    tenants.filter((t) => isWaitingBelowShare(t, tenants)).map((tenant) => ({ model, tenant, share: shareSlots(tenant, tenants) }));
  if (!view.pools) return short(null, view.tenants);
  const pools = options.background === false ? view.pools.filter((p) => !isBackgroundPool(p.model)) : view.pools;
  return pools.flatMap((p) => short(p.model, p.tenants));
}

/**
 * Tenants waiting below their fair share in at least one pool. With
 * `background: false`, background pools are left out: background work waits
 * whenever its share of a model is full, by design, so it is not a problem
 * to flag.
 */
export function tenantsBelowShare(view: FairshareLiveView | undefined, options: { background?: boolean } = {}): Set<string> {
  return new Set(belowShareInPools(view, options).map((b) => b.tenant.tenant_id));
}

/** Tenants holding at least one slot above their fair share in some pool. */
export function tenantsAboveShare(view: FairshareLiveView | undefined): Set<string> {
  const pools = view?.pools ? view.pools.map((p) => p.tenants) : [view?.tenants ?? []];
  return new Set(pools.flatMap((tenants) => tenants.filter((t) => isAboveShare(t, tenants))).map((t) => t.tenant_id));
}
