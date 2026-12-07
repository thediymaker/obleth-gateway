import { describe, expect, it } from "vitest";
import { bucketWords, isBatchUsageRange, rangeSince, runningTotals } from "./batch-usage-model";

const DAY = 86_400_000;
const point = (bucket_ms: number, total_tokens: number, requests = 1, cost_usd = 0.5) => ({
  bucket_ms, requests, input_tokens: total_tokens, output_tokens: 0, total_tokens, cost_usd,
});

describe("runningTotals", () => {
  it("adds every bucket, quiet ones as zero", () => {
    const view = { since_ms: 10 * DAY + 5, until_ms: 14 * DAY, bucket_ms: DAY, series: [point(10 * DAY, 100), point(12 * DAY, 50)] };
    expect(runningTotals(view, "tokens")).toEqual([
      { t: 10 * DAY, value: 100, total: 100 },
      { t: 11 * DAY, value: 0, total: 100 },
      { t: 12 * DAY, value: 50, total: 150 },
      { t: 13 * DAY, value: 0, total: 150 },
    ]);
  });

  it("follows the chosen measure", () => {
    const view = { since_ms: 0, until_ms: 2 * DAY, bucket_ms: DAY, series: [point(0, 100, 3, 1.25), point(DAY, 10, 2, 0.75)] };
    expect(runningTotals(view, "requests").map((p) => p.total)).toEqual([3, 5]);
    expect(runningTotals(view, "spend").map((p) => p.total)).toEqual([1.25, 2]);
  });

  it("is empty for an empty or broken window", () => {
    expect(runningTotals({ since_ms: 5, until_ms: 5, bucket_ms: DAY, series: [] }, "tokens")).toEqual([]);
    expect(runningTotals({ since_ms: 0, until_ms: DAY, bucket_ms: 0, series: [] }, "tokens")).toEqual([]);
  });
});

describe("ranges", () => {
  it("leaves the start of all to the gateway", () => {
    expect(rangeSince("all", 1_000 * DAY)).toBeUndefined();
    expect(rangeSince("7d", 1_000 * DAY)).toBe(993 * DAY);
  });

  it("accepts only its own ranges", () => {
    expect(isBatchUsageRange("30d")).toBe(true);
    expect(isBatchUsageRange("1h")).toBe(false);
    expect(isBatchUsageRange("toString")).toBe(false);
  });

  it("names bucket widths", () => {
    expect(bucketWords(DAY)).toBe("day");
    expect(bucketWords(3_600_000 * 3)).toBe("3 hours");
    expect(bucketWords(2 * DAY)).toBe("2 days");
  });
});
