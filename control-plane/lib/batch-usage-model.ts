import type { BatchUsageView, UsageTimePoint } from "@/lib/obleth";

/** The Batches page's usage ranges; `all` starts at the first batch request in the ledger. */
export type BatchUsageRange = "7d" | "30d" | "90d" | "all";
export type BatchUsageMeasure = "tokens" | "requests" | "spend";

const HOUR = 3_600_000;
const DAY = 24 * HOUR;

export const BATCH_USAGE_RANGES: Record<BatchUsageRange, { label: string; ms: number | null; bucketMs: number }> = {
  "7d": { label: "7d", ms: 7 * DAY, bucketMs: 3 * HOUR },
  "30d": { label: "30d", ms: 30 * DAY, bucketMs: 12 * HOUR },
  "90d": { label: "90d", ms: 90 * DAY, bucketMs: DAY },
  all: { label: "All", ms: null, bucketMs: DAY },
};

export function isBatchUsageRange(v: unknown): v is BatchUsageRange {
  return typeof v === "string" && Object.hasOwn(BATCH_USAGE_RANGES, v);
}

/** The read's start for `range`: undefined for `all`, which the gateway starts at the first batch request. */
export function rangeSince(range: BatchUsageRange, now: number): number | undefined {
  const ms = BATCH_USAGE_RANGES[range].ms;
  return ms === null ? undefined : now - ms;
}

/** A bucket width in words, for "per …" labels. */
export function bucketWords(bucketMs: number): string {
  if (bucketMs % DAY === 0) return bucketMs === DAY ? "day" : `${bucketMs / DAY} days`;
  if (bucketMs % HOUR === 0) return bucketMs === HOUR ? "hour" : `${bucketMs / HOUR} hours`;
  return `${Math.round(bucketMs / 60_000)} minutes`;
}

export function measureOf(p: Pick<UsageTimePoint, "total_tokens" | "requests" | "cost_usd">, measure: BatchUsageMeasure): number {
  return measure === "tokens" ? p.total_tokens : measure === "requests" ? p.requests : p.cost_usd ?? 0;
}

export interface RunningPoint {
  /** Start of the bucket, unix ms. */
  t: number;
  /** Used in this bucket. */
  value: number;
  /** Used from the start of the window to the end of this bucket. */
  total: number;
}

/**
 * Every bucket of the window, empty ones as 0 so the running total stays flat
 * across quiet days instead of drawing a slope over them.
 */
export function runningTotals(view: Pick<BatchUsageView, "since_ms" | "until_ms" | "bucket_ms" | "series">, measure: BatchUsageMeasure): RunningPoint[] {
  const b = view.bucket_ms;
  if (b <= 0 || view.until_ms <= view.since_ms) return [];
  const byBucket = new Map(view.series.map((p) => [p.bucket_ms, measureOf(p, measure)]));
  const out: RunningPoint[] = [];
  let total = 0;
  // Buckets are epoch-aligned, so the first one may start before the window.
  for (let t = Math.floor(view.since_ms / b) * b; t < view.until_ms; t += b) {
    const value = byBucket.get(t) ?? 0;
    total += value;
    out.push({ t, value, total });
  }
  return out;
}
