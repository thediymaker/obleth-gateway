"use client";

import { useEffect, useMemo, useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { RefreshCw } from "lucide-react";
import type { FairshareLiveView, LiveStats, ModelHealthSummary, ModelRoute } from "@/lib/obleth";
import type { OverviewContext, OverviewWindow } from "@/lib/overview-data";
import { PREVIOUS_LABEL, buildAttention, buildFleet, buildSeries, changeLabel, filterFleet, fleetFilterOrDefault, type AttentionItem, type OverviewRange } from "@/lib/overview-model";
import { nextExpiry, steadyItems, type Sighting } from "@/lib/steady";
import { clockSeconds, compact, formatMs, formatNumber, money, plural } from "@/lib/format";
import { countsScope, tenantsBelowShare } from "@/lib/fairshare";
import { logsHref } from "@/lib/log-links";
import { cn, getJson } from "@/lib/utils";
import { Fleet, RightNow, type LiveCapacity } from "@/components/overview/fleet";
import { FooterTiles, NeedsAttention, RecentChanges, TopTenants } from "@/components/overview/panels";
import { ModelPeek } from "@/components/overview/model-peek";
import { TrafficPanel } from "@/components/overview/traffic-panel";
import { HealthGlyph, Kpi } from "@/components/overview/ui";
import { capacityDiscoveryQuery, fairshareLiveQuery, modelHealthQuery, modelRoutesQuery } from "@/lib/live-queries";
import { Pill } from "@/components/ui/pill";
import { Segmented } from "@/components/ui/segmented";

const FAST_POLL_MS = 2_000;
const STATS_POLL_MS = 5_000;
const HEALTH_POLL_MS = 30_000;
const SLOW_POLL_MS = 60_000;
/** A tenant below its share stays in Needs attention until it has not been for this long, so a full pool's row does not blink with every poll. */
const BELOW_SHARE_HOLD_MS = 10_000;

/** Needs attention with its below-share rows damped (see `steadyItems`). */
function useSteadyAttention(items: AttentionItem[]): AttentionItem[] {
  const memory = useRef(new Map<string, Sighting<AttentionItem>>());
  const [tick, setTick] = useState(0);
  const shown = useMemo(
    () => steadyItems(memory.current, items, Date.now(), { keyOf: (i) => i.key, damped: (i) => i.key.startsWith("share:"), showAfterMs: 0, holdMs: BELOW_SHARE_HOLD_MS }),
    // `tick` re-reads the held rows when one runs out between polls.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [items, tick],
  );
  useEffect(() => {
    const at = nextExpiry(memory.current, BELOW_SHARE_HOLD_MS);
    if (at === null) return;
    const timer = setTimeout(() => setTick((n) => n + 1), Math.max(0, at - Date.now()));
    return () => clearTimeout(timer);
  }, [shown]);
  return shown;
}
const WINDOW_POLL_MS: Record<OverviewRange, number> = { "1h": 15_000, "24h": 30_000, "7d": 120_000 };

/**
 * Live capacity: cluster-wide with shared slots, otherwise the answering
 * gateway's own. Queues and tenants follow the fairshare view's scope, which
 * is cluster-wide too unless the other gateways could not be read.
 */
function liveCapacity(view?: FairshareLiveView, stats?: LiveStats): LiveCapacity {
  const shared = (view?.mode ?? stats?.mode) === "shared";
  const cluster = shared ? view?.cluster_in_flight ?? stats?.cluster_in_flight ?? null : null;
  const replicas = view?.replicas ?? stats?.replicas ?? 1;
  return {
    inFlight: cluster ?? view?.global_in_flight ?? stats?.in_flight ?? 0,
    slots: (shared ? view?.configured_max_in_flight : undefined) ?? view?.max_in_flight ?? stats?.max_in_flight ?? 0,
    queued: view?.global_queued ?? stats?.queued ?? 0,
    replicas,
    shared,
    queuesHere: view ? countsScope(view) === "gateway" : replicas > 1,
    activeTenants: view?.tenants.filter((t) => t.in_flight > 0 || t.queued > 0).length ?? 0,
    belowShare: tenantsBelowShare(view, { background: false }).size,
  };
}

export function OverviewDashboard({
  initialModels,
  initialWindow,
  initialContext,
  initialHealth,
  initialFairshare,
  initialStats,
}: {
  initialModels: ModelRoute[];
  initialWindow: OverviewWindow;
  initialContext: OverviewContext;
  initialHealth: ModelHealthSummary[];
  initialFairshare?: FairshareLiveView;
  initialStats?: LiveStats;
}) {
  const queryClient = useQueryClient();
  const [range, setRange] = useState<OverviewRange>(initialWindow.range);
  const [peek, setPeek] = useState<string | null>(null);

  const windowQuery = useQuery({
    queryKey: ["overview-window", range],
    queryFn: () => getJson<OverviewWindow>(`/api/live/overview?range=${range}`),
    initialData: range === initialWindow.range ? initialWindow : undefined,
    placeholderData: (previous) => previous,
    refetchInterval: WINDOW_POLL_MS[range],
  });
  const contextQuery = useQuery({ queryKey: ["overview-context"], queryFn: () => getJson<OverviewContext>("/api/live/overview/context"), initialData: initialContext, refetchInterval: SLOW_POLL_MS });
  const fairshareQuery = useQuery({ ...fairshareLiveQuery, initialData: initialFairshare, refetchInterval: FAST_POLL_MS });
  // The stats are only what liveCapacity falls back to when the fairshare view
  // cannot be read, so they are polled only then.
  const statsQuery = useQuery({ queryKey: ["gateway-stats"], queryFn: () => getJson<LiveStats>("/api/live/stats"), initialData: initialStats, refetchInterval: STATS_POLL_MS, enabled: !fairshareQuery.data || fairshareQuery.isError });
  const modelsQuery = useQuery({ ...modelRoutesQuery, initialData: initialModels, refetchInterval: SLOW_POLL_MS });
  // Pool sizes and cluster-wide counts for models the answering gateway has not served yet.
  const discoveryQuery = useQuery({ ...capacityDiscoveryQuery, refetchInterval: STATS_POLL_MS, retry: false });
  const healthQuery = useQuery({ ...modelHealthQuery, initialData: initialHealth, refetchInterval: HEALTH_POLL_MS });

  const win = windowQuery.data ?? initialWindow;
  const context = contextQuery.data ?? initialContext;
  const fairshare = fairshareQuery.data;
  const models = modelsQuery.data ?? initialModels;
  const health = healthQuery.data ?? initialHealth;

  const series = useMemo(() => buildSeries(win.series, win.range, win.now), [win]);
  const discovery = discoveryQuery.data;
  const fleet = useMemo(() => buildFleet(models, health, fairshare, win.models, Date.now(), discovery), [models, health, fairshare, win.models, discovery]);
  const [pickedFilter, setFleetFilter] = useState<string | null>(null);
  const fleetFilter = fleetFilterOrDefault(fleet, pickedFilter);
  const shown = useMemo(() => filterFleet(fleet, fleetFilter), [fleet, fleetFilter]);
  const attention = useMemo(() => buildAttention(fleet, fairshare), [fleet, fairshare]);
  const items = useSteadyAttention(attention.items);
  const { watching } = attention;
  const capacity = useMemo(() => liveCapacity(fairshare, statsQuery.data), [fairshare, statsQuery.data]);
  const liveTenants = useMemo(() => new Map((fairshare?.tenants ?? []).map((t) => [t.tenant_id, t])), [fairshare]);
  const modelNames = useMemo(() => new Map(models.map((m) => [m.id, m.model_name])), [models]);
  const tenantNames = useMemo(() => new Map(Object.entries(context.tenantNames)), [context.tenantNames]);

  const s = win.summary;
  const prev = win.previous;
  const against = PREVIOUS_LABEL[win.range];
  const hasErrors = s.detailed;
  // The headline is the platform's own failures; callers' failures (bad
  // requests, hang-ups, limits) are the line under it. A gateway that does
  // not split them shows every failure, as before.
  const split = hasErrors && s.classified;
  const failed = split ? s.platformErrors : s.errors;
  const callerErrors = Math.max(0, s.errors - s.platformErrors);
  const errorRate = s.requests ? (failed / s.requests) * 100 : 0;
  const prevFailed = split ? prev?.platformErrors ?? 0 : prev?.errors ?? 0;
  const prevErrorRate = prev?.requests ? (prevFailed / prev.requests) * 100 : 0;
  const errorDetail = !hasErrors
    ? "Needs a newer gateway"
    : split
      ? `${formatNumber(s.platformErrors)} of ${plural(s.requests, "request")} · ${callerErrors ? `${formatNumber(callerErrors)} caller failure${callerErrors === 1 ? "" : "s"}` : "no caller failures"}`
      : `${formatNumber(s.errors)} failed${prev && prevErrorRate ? ` · was ${prevErrorRate.toFixed(prevErrorRate < 1 ? 2 : 1)}%` : ""}`;
  const serving = fleet.filter((t) => t.health === "healthy" || t.health === "unknown").length;
  const pct = (v: number) => `${v.toFixed(v < 1 ? 2 : 1)}%`;
  // The server has no browser clock or time zone: the time of the last update appears once the page is in the browser.
  const [inBrowser, setInBrowser] = useState(false);
  useEffect(() => setInBrowser(true), []);
  const updatedAt = inBrowser ? Math.max(windowQuery.dataUpdatedAt, fairshareQuery.dataUpdatedAt) : 0;
  const fetching = windowQuery.isFetching || contextQuery.isFetching;

  function refreshAll() {
    for (const queryKey of [["overview-window"], ["overview-context"], fairshareLiveQuery.queryKey, ["gateway-stats"], modelRoutesQuery.queryKey, modelHealthQuery.queryKey, capacityDiscoveryQuery.queryKey]) {
      void queryClient.invalidateQueries({ queryKey });
    }
  }

  const peekTile = fleet.find((t) => t.name === peek);

  return (
    <div className="mx-auto flex max-w-[1600px] flex-col gap-5">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div className="flex min-w-0 flex-col gap-1.5">
          <h1 className="text-[26px] font-semibold tracking-tight">Gateway overview</h1>
          <div className="flex flex-wrap items-center gap-2.5 text-[13.5px] text-secondary-foreground" role="status">
            {items.length > 0
              ? <Pill inverted>{items.length} need{items.length === 1 ? "s" : ""} attention</Pill>
              : <><HealthGlyph state="healthy" className="h-[9px] w-[9px]" /><strong className="font-semibold text-foreground">All systems normal</strong></>}
            <span>
              {serving} of {fleet.length} models serving · {formatNumber(capacity.inFlight)} in flight · {capacity.queued ? <strong className="font-semibold text-foreground">{formatNumber(capacity.queued)} queued</strong> : "nothing queued"}
            </span>
          </div>
        </div>
        <div className="flex items-center gap-2.5">
          <span className="text-xs text-muted-foreground">{updatedAt ? `Updated ${clockSeconds(updatedAt)}` : ""}</span>
          <Segmented label="Time range" value={range} onChange={setRange} options={[{ value: "1h", label: "1h" }, { value: "24h", label: "24h" }, { value: "7d", label: "7d" }]} />
          <button type="button" onClick={refreshAll} aria-label="Refresh" title="Refresh" className="flex h-[34px] w-[34px] items-center justify-center rounded-lg border border-border text-muted-foreground hover:bg-accent hover:text-foreground">
            <RefreshCw className={cn("h-3.5 w-3.5", fetching && "animate-spin")} />
          </button>
        </div>
      </div>

      <NeedsAttention items={items} watching={watching} />

      <div className={cn("grid grid-cols-2 gap-3 md:grid-cols-3 xl:grid-cols-5", windowQuery.isPlaceholderData && "opacity-60")}>
        <Kpi label={`Requests · ${win.range}`} value={compact(s.requests)} detail={prev ? changeLabel(s.requests, prev.requests, against) : null} trend={series.map((p) => p.requests)} href="/reports" />
        <Kpi label={`Tokens · ${win.range}`} value={compact(s.tokens)} detail={s.inputTokens || s.outputTokens ? `${compact(s.inputTokens)} in · ${compact(s.outputTokens)} out` : prev ? changeLabel(s.tokens, prev.tokens, against) : null} trend={series.map((p) => p.tokens)} href="/reports" />
        {split ? (
          <Kpi
            label={`Platform failures · ${win.range}`}
            value={pct(errorRate)}
            valueTitle={`${formatNumber(s.platformErrors)} of ${plural(s.requests, "request")} failed on the platform's side`}
            valueHref={logsHref({ fault: "platform", window: win.range })}
            detail={errorDetail}
            trend={series.map((p) => p.platformErrors)}
            href={`/failures?range=${win.range}`}
            emphasis={errorRate >= 2 && errorRate > prevErrorRate * 2}
          />
        ) : (
          <Kpi label={`Error rate · ${win.range}`} value={hasErrors ? pct(errorRate) : "—"} detail={errorDetail} trend={series.map((p) => p.errors)} href={logsHref({ status: "error", window: win.range })} emphasis={hasErrors && errorRate >= 2 && errorRate > prevErrorRate * 2} />
        )}
        <Kpi label="First token · p50" value={formatMs(s.p50TtftMs)} detail={s.avgTtftMs ? `avg ${formatMs(s.avgTtftMs)}` : null} trend={series.map((p) => p.ttft ?? 0)} href="/reports" />
        <Kpi label={`Spend · ${win.range}`} value={s.hasPricing ? money(s.cost) : "—"} detail={s.hasPricing ? `at list price · ${s.activeTenants} tenant${s.activeTenants === 1 ? "" : "s"}` : "No prices set on models"} trend={series.map((p) => p.cost)} href="/reports" />
      </div>

      <div className="grid gap-4 xl:grid-cols-[minmax(0,1fr)_400px]">
        <TrafficPanel series={series} range={win.range} hasErrors={hasErrors} split={split} />
        <RightNow capacity={capacity} shown={shown} fleet={fleet} filter={fleetFilter} fairshare={fairshare} onOpen={setPeek} />
      </div>

      <Fleet fleet={fleet} shown={shown} filter={fleetFilter} onFilter={setFleetFilter} range={win.range} onOpen={setPeek} />

      <div className="grid gap-4 lg:grid-cols-2">
        <TopTenants window={win} live={liveTenants} />
        <RecentChanges audit={context.audit} models={modelNames} tenants={tenantNames} />
      </div>

      <FooterTiles summary={s} cache={win.cache} readiness={context.readiness} range={win.range} />

      <ModelPeek
        tile={peekTile}
        model={models.find((m) => m.model_name === peek)}
        usage={win.models.find((u) => u.model === peek)}
        audit={context.audit}
        range={win.range}
        onClose={() => setPeek(null)}
      />
    </div>
  );
}
