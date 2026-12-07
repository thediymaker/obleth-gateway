import { requireAdmin } from "@/lib/auth/roles";
import { BatchesView } from "@/components/batches/batches-view";
import { BatchUsagePanel } from "@/components/batches/batch-usage";
import { BatchesTabs } from "@/components/batches/batches-tabs";
import { BATCH_FILTERS, isBatchFilter, type BatchFilter } from "@/lib/batches-model";
import { BATCH_USAGE_RANGES, isBatchUsageRange, rangeSince, type BatchUsageRange } from "@/lib/batch-usage-model";
import { obleth, type AdminBatchList, type BatchUsageView } from "@/lib/obleth";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

export default async function BatchesPage({ searchParams }: { searchParams: Promise<{ show?: string; tab?: string; range?: string }> }) {
  await requireAdmin();
  const q = await searchParams;
  const tab = q.tab === "usage" ? "usage" : "batches";
  return (
    <div className="mx-auto flex max-w-[1600px] flex-col gap-[18px]">
      <div className="flex min-w-0 flex-col gap-1.5">
        <h1 className="text-[26px] font-semibold tracking-tight">Batches</h1>
        <p className="text-[13px] text-secondary-foreground">
          Files of requests that run in the background, only while no one is waiting for the model. Callers submit them through <span className="font-mono text-[12px]">/v1/batches</span>.
        </p>
      </div>
      <BatchesTabs active={tab} />
      {tab === "usage" ? await usageTab(q.range) : await batchesTab(q.show)}
    </div>
  );
}

async function batchesTab(show: string | undefined) {
  const filter: BatchFilter = isBatchFilter(show) ? show : "active";
  const initial = await safe(
    obleth.listBatches({ status: BATCH_FILTERS[filter].status, limit: 100 }).then((d) => d as AdminBatchList | null),
    null,
  );
  return <BatchesView key={filter} initialFilter={filter} initial={initial} />;
}

async function usageTab(raw: string | undefined) {
  const range: BatchUsageRange = isBatchUsageRange(raw) ? raw : "30d";
  const initial = await safe(
    obleth.batchUsage(rangeSince(range, Date.now()), BATCH_USAGE_RANGES[range].bucketMs).then((d) => d as BatchUsageView | null),
    null,
  );
  return <BatchUsagePanel initialRange={range} initial={initial} />;
}
