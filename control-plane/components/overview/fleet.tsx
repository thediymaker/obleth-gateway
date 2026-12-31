"use client";

import { memo, useMemo, useState } from "react";
import Link from "next/link";
import { ChevronDown } from "lucide-react";
import { clusterAllocated, clusterUse, clusterWorking, fleetFilterLabel, modelTypeLabel, RANGE_LABEL, hardwareUnit, modelsAmongOther, tilesCapacity, type ClusterKindUse, type FleetTile, type HardwareKindBusy, type OverviewRange, type TilesCapacity } from "@/lib/overview-model";
import type { FairshareLiveView } from "@/lib/obleth";
import { clock, compact, formatMs, formatNumber, plural } from "@/lib/format";
import { cn } from "@/lib/utils";
import { BACKGROUND_TONE, HealthGlyph, Meter, Panel, PanelLink, SegmentedBar } from "./ui";
import { Pill } from "@/components/ui/pill";
import { SectionLabel } from "@/components/ui/section-label";
import { Segmented } from "@/components/ui/segmented";

const FIRST_PAGE = 24;

function tileNote(t: FleetTile): string {
  if (t.attention === "down") {
    const h = t.healthRow;
    return [h?.consecutive_failures ? `${h.consecutive_failures} failed checks` : "Failing", h?.last_http_status ? `HTTP ${h.last_http_status}` : null].filter(Boolean).join(" · ");
  }
  if (t.attention === "full") return `${t.inFlight + t.background}/${t.cap} · ${t.queued} queued`;
  if (t.health === "maintenance") {
    const until = t.healthRow?.maintenance_until ? clock(t.healthRow.maintenance_until) : null;
    return until ? `Maintenance · ${until}` : "Maintenance";
  }
  if (t.health === "unknown" && !t.requests) return "Awaiting first check";
  if (!t.requests) return "No traffic";
  return `${compact(t.requests)} req${t.p50TtftMs ? ` · ${formatMs(t.p50TtftMs)}` : ""}`;
}

/**
 * Every model in service at a glance: health as a shape, load as a bar
 * (in flight ÷ pool size), and its traffic in the selected range. `shown` is
 * `fleet` under `filter`; the filter also sets what Right now adds up.
 */
export const Fleet = memo(function Fleet({ fleet, shown, filter, onFilter, range, onOpen }: {
  fleet: FleetTile[];
  shown: FleetTile[];
  filter: string;
  onFilter: (filter: string) => void;
  range: OverviewRange;
  onOpen: (name: string) => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const types = useMemo(() => {
    const counts = new Map<string, number>();
    for (const t of fleet) counts.set(modelTypeLabel(t.type), (counts.get(modelTypeLabel(t.type)) ?? 0) + 1);
    return [...counts.entries()].sort((a, b) => b[1] - a[1]);
  }, [fleet]);
  const attention = fleet.filter((t) => t.attention).length;
  const visible = expanded ? shown : shown.slice(0, FIRST_PAGE);

  return (
    <Panel
      title="Model fleet"
      subtitle={`Every model in service: health, load now, and traffic over the ${RANGE_LABEL[range].toLowerCase()}`}
      action={
        <Segmented
          label="Model type"
          value={filter}
          onChange={(v) => { onFilter(v); setExpanded(false); }}
          options={[
            { value: "all", label: `All ${fleet.length}` },
            ...(attention ? [{ value: "attention", label: `Needs attention ${attention}` }] : []),
            ...(types.length > 1 ? types.map(([label, n]) => ({ value: label, label: `${label} ${n}` })) : []),
          ]}
        />
      }
    >
      {fleet.length === 0 ? (
        <p className="m-[18px] rounded-lg border border-dashed border-border p-6 text-center text-sm text-muted-foreground">No enabled models yet.</p>
      ) : (
        <ul className="grid grid-cols-2 gap-2 px-[18px] pb-1 pt-3.5 sm:grid-cols-3 md:grid-cols-4 xl:grid-cols-6 2xl:grid-cols-8">
          {visible.map((t) => {
            const down = t.attention === "down";
            return (
              <li key={t.id} className="min-w-0">
                <button
                  type="button"
                  onClick={() => onOpen(t.name)}
                  aria-label={`${t.name}: ${tileNote(t)}. Open details`}
                  className={cn(
                    "flex w-full min-w-0 flex-col gap-[7px] rounded-[9px] border px-[11px] py-2.5 text-left transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
                    down ? "border-foreground bg-foreground text-background" : t.attention === "full" ? "border-muted-foreground bg-background hover:bg-accent/40" : "border-border bg-background hover:border-muted-foreground/60 hover:bg-accent/40",
                  )}
                >
                  <span className="flex min-w-0 items-center gap-1.5">
                    <span className={cn("min-w-0 flex-1 truncate text-[12.5px]", down && "font-semibold")} title={t.name}>{t.name}</span>
                    {down ? <span className="text-[10.5px] font-bold tracking-wide">DOWN</span> : t.attention === "full" ? <span className="text-[10.5px] font-bold tracking-wide">FULL</span> : <HealthGlyph state={t.health} />}
                  </span>
                  {down ? <span className="block h-1 rounded-full bg-background/40" aria-hidden="true" /> : <Meter value={t.inFlight} background={t.background} max={t.cap} className="h-1" strong={t.attention === "full"} />}
                  <span className={cn("truncate font-mono text-[11px]", down ? "text-background/70" : "text-muted-foreground")}>{tileNote(t)}</span>
                </button>
              </li>
            );
          })}
        </ul>
      )}
      <div className="flex flex-wrap items-center justify-between gap-3 px-[18px] pb-4 pt-2.5">
        {shown.length > FIRST_PAGE ? (
          <button type="button" onClick={() => setExpanded(!expanded)} className="inline-flex items-center gap-1.5 text-[12.5px] text-secondary-foreground hover:text-foreground">
            {expanded ? "Show fewer" : `Show ${shown.length - FIRST_PAGE} more`}<ChevronDown className={cn("h-3.5 w-3.5 transition-transform", expanded && "rotate-180")} aria-hidden="true" />
          </button>
        ) : <span />}
        <span className="flex flex-wrap items-center gap-3 text-[11.5px] text-muted-foreground">
          <span className="inline-flex items-center gap-1.5"><HealthGlyph state="healthy" />Healthy</span>
          <span className="inline-flex items-center gap-1.5"><HealthGlyph state="unknown" />No data</span>
          <span className="inline-flex items-center gap-1.5"><HealthGlyph state="maintenance" />Maintenance</span>
          <span className="inline-flex items-center gap-1.5"><HealthGlyph state="unhealthy" />Failing</span>
          <span>· bar = in flight ÷ pool size</span>
          <span className="inline-flex items-center gap-1.5"><span className={cn("h-1.5 w-3.5 rounded-full", BACKGROUND_TONE)} />Background work</span>
        </span>
      </div>
    </Panel>
  );
});

export interface LiveCapacity {
  inFlight: number;
  slots: number;
  queued: number;
  replicas: number;
  shared: boolean;
  /** Queued, tenants and fair shares are the answering gateway's alone, one of several. */
  queuesHere: boolean;
  activeTenants: number;
  belowShare: number;
}

/** Whose numbers the Right now panel shows, in a few words. */
export function rightNowScope(capacity: LiveCapacity): string {
  if (capacity.replicas <= 1) return "This gateway";
  if (!capacity.shared) return `This gateway, one of ${capacity.replicas} gateways`;
  return capacity.queuesHere
    ? `Cluster-wide across ${capacity.replicas} gateways · waiting is this gateway's`
    : `Cluster-wide across ${capacity.replicas} gateways`;
}

/** The cluster bar's parts, brightest first: the system's chart steps, and
 *  the empty track for what nothing holds. */
const CLUSTER_TONE = {
  working: "bg-[hsl(var(--chart-1))]",
  other: "bg-[hsl(var(--chart-2))]",
  idle: "bg-[hsl(var(--chart-4))]",
  free: "bg-muted",
} as const;

function clusterParts(u: ClusterKindUse) {
  const r = (n: number) => Math.round(n);
  return [
    { key: "working", name: "Models working", value: r(u.modelsWorking), tone: CLUSTER_TONE.working },
    ...(u.other === null ? [] : [{ key: "other", name: "Other work", value: r(u.other), tone: CLUSTER_TONE.other }]),
    { key: "idle", name: "Models idle", value: r(u.modelsIdle), tone: CLUSTER_TONE.idle },
    { key: "free", name: u.other === null ? "Not held by models" : "Free", value: r(u.free), tone: CLUSTER_TONE.free },
  ];
}

function clusterLabel(u: ClusterKindUse): string {
  const parts = clusterParts(u).map((p) => `${p.name} ${formatNumber(p.value)}`).join(", ");
  return `${clusterWorking(u)}% of ${plural(Math.round(u.whole), hardwareUnit(u.kind))} working: ${parts}`;
}

/** The whole cluster for one kind: working, allocated, and the four parts. */
function ClusterKind({ u, lead }: { u: ClusterKindUse; lead: boolean }) {
  const parts = clusterParts(u);
  return (
    <div className="flex flex-col gap-2">
      {lead ? (
        <div className="flex items-baseline gap-2.5">
          <span className="text-[40px] font-semibold leading-none tabular-nums">{clusterWorking(u)}%</span>
          <span className="text-[13px] text-muted-foreground">of {plural(Math.round(u.whole), hardwareUnit(u.kind))} working</span>
          <span className="ml-auto text-[12.5px] text-muted-foreground"><span className="font-medium tabular-nums text-foreground">{clusterAllocated(u)}%</span> allocated</span>
        </div>
      ) : (
        <div className="flex items-baseline gap-2 text-[12.5px] text-muted-foreground">
          <span><span className="font-medium tabular-nums text-foreground">{clusterWorking(u)}%</span> of {plural(Math.round(u.whole), hardwareUnit(u.kind))} working</span>
          <span className="ml-auto"><span className="font-medium tabular-nums text-foreground">{clusterAllocated(u)}%</span> allocated</span>
        </div>
      )}
      <SegmentedBar parts={parts} label={clusterLabel(u)} className={lead ? undefined : "h-1.5"} />
      {lead && (
        <p className="flex flex-wrap gap-x-3 gap-y-1 text-[11.5px] text-muted-foreground">
          {parts.map((p) => (
            <span key={p.key} className="inline-flex items-center gap-1.5"><span className={cn("h-2 w-2 rounded-sm", p.tone)} aria-hidden="true" />{p.name} <span className="tabular-nums text-foreground">{formatNumber(p.value)}</span></span>
          ))}
          {u.outOfService > 0 && <span>· {formatNumber(Math.round(u.outOfService))} out of service</span>}
        </p>
      )}
    </div>
  );
}

/**
 * Live load for the models the fleet filter shows (`shown`), so the panel and
 * the tiles below always cover the same models. Above it, when the cluster
 * inventory is set, the whole cluster: every model's hardware (`fleet`, not
 * the filter's) laid over what the cluster has.
 */
export function RightNow({ capacity, shown, fleet, filter, fairshare, onOpen }: { capacity: LiveCapacity; shown: FleetTile[]; fleet: FleetTile[]; filter: string; fairshare?: FairshareLiveView; onOpen: (name: string) => void }) {
  // Without the live view the tiles carry no load, so the gateway's own totals stand.
  const live = useMemo<LiveCapacity & Partial<TilesCapacity>>(() => (fairshare ? { ...capacity, ...tilesCapacity(shown, fairshare) } : capacity), [capacity, shown, fairshare]);
  const used = (t: FleetTile) => t.inFlight + t.background;
  const busiest = shown
    .filter((t) => used(t) > 0 && t.cap > 0)
    .sort((a, b) => used(b) / b.cap - used(a) / a.cap || used(b) - used(a))
    .slice(0, 6);
  const pct = live.slots > 0 ? Math.round((live.inFlight / live.slots) * 100) : 0;
  const [main, ...others] = live.hardware?.kinds ?? [];
  const share = (k: HardwareKindBusy) => Math.round((k.busy / k.total) * 100);
  const cluster = useMemo(() => (fairshare?.cluster_inventory?.length ? clusterUse(fleet, fairshare.cluster_inventory) : null), [fleet, fairshare]);
  const read = cluster?.filter((u) => !u.error && u.whole > 0) ?? [];
  const uncounted = modelsAmongOther(fleet, read);
  const unread = cluster?.find((u) => u.error);
  return (
    <Panel
      title="Right now"
      subtitle={fairshare ? `${fleetFilterLabel(filter)} · ${rightNowScope(capacity)}` : rightNowScope(capacity)}
      action={<Pill><HealthGlyph state="healthy" className="h-1.5 w-1.5" />Live</Pill>}
    >
      <div className="flex flex-col gap-2.5 px-[18px] pt-4">
        {read.length > 0 && (
          <>
            <SectionLabel>Whole cluster</SectionLabel>
            {read.map((u, i) => <ClusterKind key={u.kind} u={u} lead={i === 0} />)}
            {uncounted > 0 && (
              <p className="text-[12px] text-muted-foreground">
                {plural(uncounted, "model")} {uncounted === 1 ? "has" : "have"} no hardware count and may appear as other work.{" "}
                <Link href="/models" className="text-secondary-foreground underline-offset-2 hover:text-foreground hover:underline">Set it on the model ›</Link>
              </p>
            )}
            <SectionLabel className="pt-2">{fleetFilterLabel(filter)}</SectionLabel>
          </>
        )}
        {read.length > 0 && main ? (
          <>
            {[main, ...others].map((k) => (
              <div key={k.kind} className="grid grid-cols-[minmax(0,1fr)_minmax(0,7rem)] items-center gap-3">
                <span className="text-[12.5px] text-muted-foreground"><span className="font-medium tabular-nums text-foreground">{share(k)}%</span> of {plural(k.total, hardwareUnit(k.kind))} busy</span>
                <Meter value={k.busy} max={k.total} />
              </div>
            ))}
            <p className="text-[12px] text-muted-foreground">
              {formatNumber(live.inFlight)} in flight of {plural(live.slots, "slot")} · {pct}%
              {live.hardware!.uncounted > 0 && <> · {plural(live.hardware!.uncounted, "model")} not counted</>}
            </p>
          </>
        ) : main ? (
          <>
            <div className="flex items-baseline gap-2.5">
              <span className="text-[40px] font-semibold leading-none tabular-nums">{share(main)}%</span>
              <span className="text-[13px] text-muted-foreground">of {plural(main.total, hardwareUnit(main.kind))} busy</span>
            </div>
            <Meter value={main.busy} max={main.total} className="h-2" />
            {others.map((k) => (
              <div key={k.kind} className="grid grid-cols-[minmax(0,1fr)_minmax(0,7rem)] items-center gap-3">
                <span className="text-[12.5px] text-muted-foreground"><span className="font-medium tabular-nums text-foreground">{share(k)}%</span> of {plural(k.total, hardwareUnit(k.kind))} busy</span>
                <Meter value={k.busy} max={k.total} />
              </div>
            ))}
            <p className="text-[12px] text-muted-foreground">
              {formatNumber(live.inFlight)} in flight of {plural(live.slots, "slot")} · {pct}%
              {live.hardware!.uncounted > 0 && <> · {plural(live.hardware!.uncounted, "model")} not counted</>}
            </p>
          </>
        ) : (
          <>
            <div className="flex items-baseline gap-2.5">
              <span className="text-[40px] font-semibold leading-none tabular-nums">{formatNumber(live.inFlight)}</span>
              <span className="text-[13px] text-muted-foreground">in flight of {plural(live.slots, "slot")}</span>
              <span className="ml-auto font-mono text-[13px]">{pct}%</span>
            </div>
            <Meter value={live.inFlight} max={live.slots} className="h-2" />
          </>
        )}
        {fairshare && read.length === 0 && (
          <p className="text-[12px] text-muted-foreground">
            {unread
              ? <>Whole cluster unreadable: {unread.forbidden ? "the gateway isn't allowed to list nodes and pods" : unread.error}. </>
              : <>Only what models hold is shown. </>}
            <Link href="/settings?tab=inventory" className="text-secondary-foreground underline-offset-2 hover:text-foreground hover:underline">{unread ? "Cluster inventory" : "Show the whole cluster"} ›</Link>
          </p>
        )}
        <div className="grid grid-cols-3 gap-2 pt-1">
          <div><div className="text-lg font-semibold tabular-nums">{formatNumber(live.queued)}</div><div className="text-[11.5px] text-muted-foreground">queued</div></div>
          <div><div className="text-lg font-semibold tabular-nums">{formatNumber(live.activeTenants)}</div><div className="text-[11.5px] text-muted-foreground">tenants active</div></div>
          <div><div className="text-lg font-semibold tabular-nums">{formatNumber(live.belowShare)}</div><div className="text-[11.5px] text-muted-foreground">below fair share</div></div>
        </div>
      </div>
      <SectionLabel className="px-[18px] pb-2 pt-[18px]">Busiest models</SectionLabel>
      <div className="flex flex-col pb-2">
        {busiest.length === 0 && <p className="px-[18px] py-2 text-[12.5px] text-muted-foreground">Nothing in flight.</p>}
        {busiest.map((t) => (
          <button key={t.id} type="button" onClick={() => onOpen(t.name)} className="grid grid-cols-[minmax(0,9.5rem)_minmax(0,1fr)_3.5rem] items-center gap-3 px-[18px] py-[7px] text-left hover:bg-accent/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring">
            <span className="truncate text-[12.5px]" title={t.name}>{t.name}</span>
            <Meter value={t.inFlight} background={t.background} max={t.cap} strong={t.attention === "full"} />
            <span className="text-right font-mono text-xs tabular-nums">{used(t)}/{t.cap}</span>
          </button>
        ))}
      </div>
      <div className="mt-auto flex items-center justify-between border-t border-border px-[18px] pb-4 pt-3">
        <PanelLink href="/fairshare">Open Fairshare</PanelLink>
        <span className="text-xs text-muted-foreground">{capacity.shared ? "Shared slots" : capacity.replicas > 1 ? "Split per gateway" : "Single gateway"}</span>
      </div>
    </Panel>
  );
}
