import { obleth } from "@/lib/obleth";
import { liveRoute } from "@/lib/auth/guard";
import { BATCH_USAGE_RANGES, isBatchUsageRange, rangeSince } from "@/lib/batch-usage-model";

// Batch usage over the Batches page's range, for its Usage tab.
export const GET = liveRoute(async (req) => {
  const raw = req.nextUrl.searchParams.get("range");
  const range = isBatchUsageRange(raw) ? raw : "30d";
  return obleth.batchUsage(rangeSince(range, Date.now()), BATCH_USAGE_RANGES[range].bucketMs);
});
