"use client";

import { useMemo, useState } from "react";
import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { useQuery } from "@tanstack/react-query";
import { Area, Bar, BarChart, ComposedChart, Line, ResponsiveContainer, Tooltip, XAxis, YAxis, CartesianGrid } from "recharts";
import { TooltipRow, TooltipShell } from "@/components/chart-tooltip";
import { Panel } from "@/components/overview/ui";
import { ReadNotice } from "@/components/ui/read-state";
import { Segmented } from "@/components/ui/segmented";
import { Tile } from "@/components/ui/tile";
import { activeDot, axisTick, barCursor, chartGrid, seriesCurrent, timeCursor } from "@/lib/chart-style";
import {
  BATCH_USAGE_RANGES,
  bucketWords,
  runningTotals,
  type BatchUsageMeasure,
  type BatchUsageRange,
  type RunningPoint,
} from "@/lib/batch-usage-model";
import { tenantHref } from "@/lib/access-model";
import { modelHref } from "@/lib/model-links";
import type { BatchUsageView } from "@/lib/obleth";
import { compact, dateLabel, dateTime, formatNumber, money } from "@/lib/format";
import { cn, getJson } from "@/lib/utils";

const POLL_MS = 60_000;

const MEASURES: { value: BatchUsageMeasure; label: string }[] = [
  { value: "tokens", label: "Tokens" },
  { value: "requests", label: "Requests" },
  { value: "spend", label: "Spend" },
];

function fmt(measure: BatchUsageMeasure, v: number) {
  return measure === "spend" ? money(v) : formatNumber(v);
}

function axis(measure: BatchUsageMeasure, v: number) {
  return measure === "spend" ? money(v) : compact(v);
}

interface Row extends RunningPoint { label: string }

function UsageTooltip({ active, payload, measure, bucketMs }: { active?: boolean; payload?: { payload: Row }[]; measure: BatchUsageMeasure; bucketMs: number }) {
  const row = payload?.[0]?.payload;
  if (!active || !row) return null;
  return (
    <TooltipShell title={`${dateTime(row.t)} – ${dateTime(row.t + bucketMs)}`}>
      <TooltipRow label="Added" value={fmt(measure, row.value)} />
      <TooltipRow muted label="Running total" value={fmt(measure, row.total)} />
    </TooltipShell>
  );
}

/** The running total on top and what each bucket added underneath, sharing the time axis and the hover. */
function RunningTotalChart({ view, measure }: { view: BatchUsageView; measure: BatchUsageMeasure }) {
  const rows = useMemo<Row[]>(() => runningTotals(view, measure).map((p) => ({ ...p, label: dateLabel(p.t) })), [view, measure]);
  if (!rows.some((r) => r.value > 0)) {
    return <div className="flex h-[284px] items-center justify-center rounded-lg border border-dashed border-border text-sm text-muted-foreground">No batch requests in this range</div>;
  }
  const tooltip = <UsageTooltip measure={measure} bucketMs={view.bucket_ms} />;
  return (
    <>
      <div className="h-[200px]">
        <ResponsiveContainer width="100%" height="100%">
          <ComposedChart data={rows} syncId="batch-usage" margin={{ top: 8, right: 4, left: 0, bottom: 0 }}>
            <CartesianGrid {...chartGrid} vertical={false} />
            <XAxis dataKey="label" hide />
            <YAxis tick={axisTick} axisLine={false} tickLine={false} width={52} tickFormatter={(v: number) => axis(measure, v)} />
            <Tooltip cursor={timeCursor} content={tooltip} />
            <Area type="stepAfter" dataKey="total" stroke="none" fill={seriesCurrent} fillOpacity={0.07} isAnimationActive={false} />
            <Line type="stepAfter" dataKey="total" name="Running total" stroke={seriesCurrent} strokeWidth={2} dot={false} activeDot={activeDot} isAnimationActive={false} />
          </ComposedChart>
        </ResponsiveContainer>
      </div>
      <p className="pl-[52px] pt-1 text-xs text-secondary-foreground">Each {bucketWords(view.bucket_ms)}</p>
      <div className="h-[72px]">
        <ResponsiveContainer width="100%" height="100%">
          <BarChart data={rows} syncId="batch-usage" margin={{ top: 4, right: 4, left: 0, bottom: 0 }} barCategoryGap={1}>
            <XAxis dataKey="label" tick={axisTick} axisLine={false} tickLine={false} minTickGap={48} height={20} />
            <YAxis width={52} tick={false} axisLine={false} tickLine={false} />
            <Tooltip cursor={barCursor} content={tooltip} />
            <Bar dataKey="value" name="Added" fill={seriesCurrent} radius={[2, 2, 0, 0]} isAnimationActive={false} />
          </BarChart>
        </ResponsiveContainer>
      </div>
    </>
  );
}

/** A row's share of the column's total, as a thin bar under its number. */
function Share({ value, total }: { value: number; total: number }) {
  const pct = total > 0 ? Math.max(1, (value / total) * 100) : 0;
  return (
    <span className="mt-1 block h-1 overflow-hidden rounded-full bg-muted" aria-hidden="true">
      <span className="block h-full bg-foreground/70" style={{ width: `${pct}%` }} />
    </span>
  );
}

const TABLE_HEAD = "grid items-center gap-3 px-[18px] py-2.5 text-[11px] font-semibold uppercase tracking-[0.07em] text-muted-foreground";
const TABLE_ROW = "grid min-h-[52px] items-center gap-3 border-t border-border px-[18px] py-2 text-[13px]";
const KEY_COLS = "grid-cols-[minmax(0,1.6fr)_minmax(0,0.8fr)_minmax(0,1.2fr)_minmax(0,0.8fr)]";
const MODEL_COLS = "grid-cols-[minmax(0,1.6fr)_minmax(0,0.8fr)_minmax(0,1.2fr)_minmax(0,0.6fr)]";

function ByKey({ view }: { view: BatchUsageView }) {
  const total = view.totals.total_tokens;
  return (
    <Panel title="By key" subtitle="Who submitted the batches, most tokens first">
      <div className="mt-3 overflow-x-auto">
        <div className="min-w-[520px]">
          <div className={cn(TABLE_HEAD, KEY_COLS)}><span>Key</span><span className="text-right">Requests</span><span className="text-right">Tokens</span><span className="text-right">Spend</span></div>
          {view.keys.length === 0 && <p className="border-t border-border px-[18px] py-6 text-center text-[13px] text-muted-foreground">No batch requests in this range.</p>}
          {view.keys.map((k) => (
            <div key={k.key_id} className={cn(TABLE_ROW, KEY_COLS)}>
              <span className="flex min-w-0 flex-col">
                <span className="truncate font-medium" title={k.key_id}>{k.key_name ?? "Deleted key"}</span>
                {k.tenant_name
                  ? <Link href={tenantHref({ name: k.tenant_name })} className="truncate text-[11.5px] text-muted-foreground hover:underline">{k.tenant_name}</Link>
                  : <span className="truncate text-[11.5px] text-muted-foreground">a deleted tenant</span>}
              </span>
              <span className="text-right tabular-nums">{compact(k.requests)}</span>
              <span className="text-right tabular-nums" title={`${formatNumber(k.input_tokens)} in · ${formatNumber(k.output_tokens)} out`}>
                {compact(k.total_tokens)}
                <Share value={k.total_tokens} total={total} />
              </span>
              <span className="text-right tabular-nums">{money(k.cost_usd)}</span>
            </div>
          ))}
        </div>
      </div>
    </Panel>
  );
}

function ByModel({ view }: { view: BatchUsageView }) {
  const total = view.totals.total_tokens;
  return (
    <Panel title="By model" subtitle="Where the batches ran, most tokens first">
      <div className="mt-3 overflow-x-auto">
        <div className="min-w-[520px]">
          <div className={cn(TABLE_HEAD, MODEL_COLS)}><span>Model</span><span className="text-right">Requests</span><span className="text-right">Tokens</span><span className="text-right">Keys</span></div>
          {view.models.length === 0 && <p className="border-t border-border px-[18px] py-6 text-center text-[13px] text-muted-foreground">No batch requests in this range.</p>}
          {view.models.map((m) => (
            <div key={m.model} className={cn(TABLE_ROW, MODEL_COLS)}>
              <Link href={modelHref(m.model)} className="truncate font-mono text-[12.5px] hover:underline">{m.model}</Link>
              <span className="text-right tabular-nums">{compact(m.requests)}</span>
              <span className="text-right tabular-nums" title={`${formatNumber(m.input_tokens)} in · ${formatNumber(m.output_tokens)} out`}>
                {compact(m.total_tokens)}
                <Share value={m.total_tokens} total={total} />
              </span>
              <span className="text-right tabular-nums">{formatNumber(m.users)}</span>
            </div>
          ))}
        </div>
      </div>
    </Panel>
  );
}

/** What batches have used over time: totals, a running total, and who and which models used it. */
export function BatchUsagePanel({ initial, initialRange }: { initial: BatchUsageView | null; initialRange: BatchUsageRange }) {
  const router = useRouter();
  const pathname = usePathname();
  const [range, setRange] = useState<BatchUsageRange>(initialRange);
  const [measure, setMeasure] = useState<BatchUsageMeasure>("tokens");
  const usage = useQuery({
    queryKey: ["batch-usage", range],
    queryFn: () => getJson<BatchUsageView>(`/api/live/batches/usage?range=${range}`),
    initialData: range === initialRange && initial ? initial : undefined,
    placeholderData: (previous) => previous,
    refetchInterval: POLL_MS,
  });
  const view = usage.data ?? null;

  const choose = (r: BatchUsageRange) => {
    setRange(r);
    router.replace(`${pathname}?tab=usage${r === "30d" ? "" : `&range=${r}`}`, { scroll: false });
  };

  const t = view?.totals;
  const keys = view?.keys.length ?? 0;
  const tenants = new Set(view?.keys.map((k) => k.tenant_id)).size;
  const span = !view
    ? null
    : range === "all"
      ? view.first_ms
        ? `Since the first batch request still kept, ${dateLabel(view.first_ms, { year: true })}`
        : "No batch requests are kept yet"
      : `Last ${range.replace("d", " days")}`;

  return (
    <div className="flex flex-col gap-[18px]">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <p className="text-[13px] text-secondary-foreground">{span}</p>
        <Segmented
          label="Range"
          value={range}
          onChange={choose}
          options={(Object.keys(BATCH_USAGE_RANGES) as BatchUsageRange[]).map((r) => ({ value: r, label: BATCH_USAGE_RANGES[r].label }))}
        />
      </div>

      <ReadNotice query={usage} what="batch usage" />

      <div className={cn("grid grid-cols-2 gap-3 xl:grid-cols-4", usage.isPlaceholderData && "opacity-60")}>
        <Tile label="Requests" value={t ? compact(t.requests) : "—"} detail={t?.errors ? `${formatNumber(t.errors)} failed` : t ? "None failed" : null} />
        <Tile label="Tokens" value={t ? compact(t.total_tokens) : "—"} detail={t ? `${compact(t.input_tokens)} in · ${compact(t.output_tokens)} out` : null} />
        <Tile label="Spend" value={t ? money(t.cost_usd) : "—"} detail={t ? "at each model's list price" : null} />
        <Tile label="Keys" value={view ? keys : "—"} detail={view ? `in ${tenants} tenant${tenants === 1 ? "" : "s"}` : null} />
      </div>

      {view && (
        <Panel
          title="Running total"
          subtitle={`${MEASURES.find((m) => m.value === measure)?.label} used by batches, added up over the range`}
          action={<Segmented label="Measure" value={measure} onChange={setMeasure} options={MEASURES} />}
          className={cn(usage.isPlaceholderData && "opacity-60")}
        >
          <div className="flex flex-col gap-1 px-[18px] pb-4 pt-3">
            <RunningTotalChart view={view} measure={measure} />
          </div>
        </Panel>
      )}

      {view && (
        <div className="grid gap-4 lg:grid-cols-2">
          <ByKey view={view} />
          <ByModel view={view} />
        </div>
      )}
    </div>
  );
}
