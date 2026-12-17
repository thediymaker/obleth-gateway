"use client";

import { useMemo, useState } from "react";
import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { useQuery } from "@tanstack/react-query";
import { Plus } from "lucide-react";
import { RecipesTab } from "@/components/deployments/recipes-tab";
import { clusterReplicas, SlurmClusterPanel } from "@/components/deployments/slurm-cluster-panel";
import { SlurmConnection } from "@/components/deployments/slurm-connection";
import { ReplicaDots, StateMark } from "@/components/deployments/ui";
import { useFairshareLive } from "@/components/fairshare/hooks";
import { Meter } from "@/components/overview/ui";
import { Button } from "@/components/ui/button";
import type { RecipeCard } from "@/components/recipes/recipe-card";
import type { DeploymentRequests, DeploymentsData } from "@/lib/deployments-data";
import {
  attentionWords,
  buildDeploymentRows,
  clusterNamed,
  countReplicas,
  deploymentHref,
  deploymentsLine,
  filterDeployments,
  newCluster,
  nextClusterName,
  sortDeployments,
  type DeploymentRow,
  type DeploySort,
  type RunsFilter,
} from "@/lib/deployments-model";
import { logsHref } from "@/lib/log-links";
import { MODEL_TYPE_NAMES } from "@/lib/models-model";
import { compact, plural } from "@/lib/format";
import { poolOccupancy, poolSplit, slotsInUse } from "@/lib/occupancy";
import { getJson } from "@/lib/utils";
import { ReadNotice } from "@/components/ui/read-state";
import { StatusDot } from "@/components/ui/status";
import { Pill } from "@/components/ui/pill";
import { Segmented } from "@/components/ui/segmented";
import { Tile } from "@/components/ui/tile";
import { FilterBar, FilterSelect } from "@/components/ui/filter-bar";
import { Cell, DataRow, DataTable, RowTitle } from "@/components/ui/data-table";
import { Tabs } from "@/components/ui/tabs";


/** The 24 h request counts come from ClickHouse, so they refresh once a minute
 *  while the fleet itself refreshes every 15 seconds. */
export const REQUESTS_POLL_MS = 60_000;

/** `recipes` is passed only when the page opens on the Recipes tab; otherwise
 *  they load when that tab is first opened. */
export function DeploymentsList({ initial, recipes: initialRecipes, tab: initialTab, slurmSheet }: { initial: DeploymentsData; recipes?: RecipeCard[]; tab: "deployments" | "recipes"; slurmSheet?: string }) {
  const router = useRouter();
  const pathname = usePathname();
  const [tab, setTab] = useState(initialTab);
  // The cluster whose connection sheet is open; `isNew` until its first save.
  const [sheet, setSheet] = useState<{ name: string; isNew: boolean } | null>(null);
  const [linked, setLinked] = useState(slurmSheet);
  const [query, setQuery] = useState("");
  const [runs, setRuns] = useState<RunsFilter>("all");
  const [sort, setSort] = useState<DeploySort>("requests");
  const live = useQuery({ queryKey: ["deployments"], queryFn: () => getJson<DeploymentsData>("/api/live/deployments"), initialData: initial, refetchInterval: 15_000 });
  const requests = useQuery({ queryKey: ["deployment-requests"], queryFn: () => getJson<DeploymentRequests>("/api/live/deployments/requests"), refetchInterval: REQUESTS_POLL_MS });
  const recipesQuery = useQuery({
    queryKey: ["deployment-recipes"],
    queryFn: () => getJson<RecipeCard[]>("/api/live/deployments/recipes"),
    initialData: initialRecipes,
    enabled: tab === "recipes",
    staleTime: Infinity,
  });
  const recipes = recipesQuery.data;
  const fairshare = useFairshareLive();
  const data = live.data ?? initial;
  const clusters = data.clusters;

  const rows = useMemo(
    () => buildDeploymentRows(data.models, data.specs, data.replicas, data.discovery?.models ?? [], requests.data ?? {}),
    [data, requests.data],
  );
  const shown = useMemo(() => sortDeployments(filterDeployments(rows, { query, runs }), sort), [rows, query, runs, sort]);
  const k8s = rows.filter((r) => r.kind === "kubernetes");
  const slurm = rows.filter((r) => r.kind === "slurm");
  const attention = rows.filter((r) => r.view.attention);
  const occupancy = new Map(rows.map((r) => [r.model.id, poolOccupancy(r.model.model_name, r.model, fairshare.data, data.discovery)]));
  const pool = (r: DeploymentRow) => occupancy.get(r.model.id)!;
  const full = rows.filter((r) => pool(r).cap > 0 && slotsInUse(pool(r)) >= pool(r).cap);
  const busiest = [...rows].filter((r) => pool(r).cap > 0).sort((a, b) => slotsInUse(pool(b)) / pool(b).cap - slotsInUse(pool(a)) / pool(a).cap)[0];
  const readyTotal = rows.reduce((n, r) => n + r.ready, 0);
  const { wanted: slurmWanted, ready: slurmReady, starting: queued } = clusterReplicas(slurm);
  const namespaces = new Map<string, number>();
  for (const r of k8s) { const ns = r.discovery?.status?.namespace; if (ns) namespaces.set(ns, (namespaces.get(ns) ?? 0) + 1); }
  const switchTab = (t: "deployments" | "recipes") => {
    setTab(t);
    // Only the address changes: a router navigation would re-render the page
    // on the server and read the fleet (and the recipes) again.
    window.history.replaceState(null, "", t === "recipes" ? `${pathname}?tab=recipes` : pathname);
  };

  const addCluster = () => setSheet({ name: nextClusterName(clusters ?? []), isNew: true });
  // A link to `?slurm=<name>` opens that cluster's connection; `?slurm=1` the
  // only cluster's, or the form that adds the first.
  const linkedTo = linked && clusters ? clusters.find((c) => c.name === linked) ?? (clusters.length <= 1 ? clusters[0] ?? null : undefined) : undefined;
  const open = sheet ?? (linkedTo !== undefined ? { name: linkedTo?.name ?? nextClusterName([]), isNew: !linkedTo } : null);
  const openCluster = open && clusters ? clusters.find((c) => c.name === open.name) ?? newCluster(open.name) : null;
  const openReplicas = open ? clusterReplicas(slurm.filter((r) => clusterNamed(clusters ?? [], r.spec?.cluster)?.name === open.name)) : null;

  function closeSlurm() {
    setSheet(null);
    setLinked(undefined);
    if (slurmSheet) window.history.replaceState(null, "", tab === "recipes" ? `${pathname}?tab=recipes` : pathname);
  }

  return (
    <div className="mx-auto flex max-w-[1600px] flex-col gap-[18px]">
      {open && openCluster && openReplicas && (
        <SlurmConnection settings={openCluster} isNew={open.isNew} taken={clusters?.map((c) => c.name)} replicas={openReplicas.starting + openReplicas.ready} onClose={closeSlurm} onSaved={(name) => { setSheet({ name, isNew: false }); void live.refetch(); router.refresh(); }} />
      )}
      <ReadNotice query={live} what="the deployments" />
      {!!data.failed?.length && (
        <p role="status" className="rounded-lg border border-foreground/60 px-3 py-2 text-[13px] text-foreground">
          obleth couldn&apos;t read {data.failed.map((f) => ({ models: "the models", specs: "the launch settings", replicas: "the replicas", slurm: "the Slurm settings" })[f] ?? f).join(", ")} just now, so some of this page may be missing. It tries again every 15 seconds.
        </p>
      )}
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div className="flex min-w-0 flex-col gap-1.5">
          <h1 className="text-[26px] font-semibold tracking-tight">Deployments</h1>
          <p className="text-[13px] text-secondary-foreground">{tab === "recipes" ? (recipes ? `${recipes.length} recipe${recipes.length === 1 ? "" : "s"}: ${recipes.filter((r) => r.source === "file").length} shipped as files, ${recipes.filter((r) => r.source === "db").length} saved here` : "Loading the recipes…") : deploymentsLine(rows)}</p>
        </div>
        <div className="flex gap-2">
          {tab === "deployments" && <Button type="button" variant="outline" size="sm" className="h-9" onClick={() => switchTab("recipes")}>Recipes</Button>}
          {tab === "deployments" && !!clusters?.length && <Button type="button" variant="outline" size="sm" className="h-9" onClick={addCluster}><Plus className="h-4 w-4" />Add Slurm cluster</Button>}
          <Button asChild size="sm" className="h-9"><Link href="/deployments/new"><Plus className="h-4 w-4" />New deployment</Link></Button>
        </div>
      </div>

      <Tabs
        label="Deployments"
        value={tab}
        onChange={switchTab}
        tabs={[{ value: "deployments", label: "Deployments", count: rows.length }, { value: "recipes", label: "Recipes", count: recipes?.length }]}
      />

      {tab === "recipes" ? (
        recipes ? (
          <RecipesTab recipes={recipes} specs={data.specs} models={data.models} onChanged={() => void recipesQuery.refetch()} />
        ) : recipesQuery.isError ? (
          <p role="status" className="text-[13px] text-foreground">obleth couldn&apos;t read the recipes just now. <button type="button" className="underline underline-offset-2" onClick={() => void recipesQuery.refetch()}>Try again</button></p>
        ) : (
          <p role="status" className="text-[13px] text-muted-foreground">Loading the recipes…</p>
        )
      ) : (
        <>
          <div className="grid gap-3 lg:grid-cols-2">
            <section aria-label="Kubernetes" className="flex flex-col gap-2.5 rounded-xl border border-border bg-card px-4 py-3.5">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="flex items-center gap-2.5"><span className="text-sm font-semibold">Kubernetes</span><Pill>watched</Pill></span>
                <span className="inline-flex items-center gap-2 text-xs text-secondary-foreground">
                  <StatusDot glyph={data.discovery?.enabled ? "on" : "off"} className="h-[7px] w-[7px]" />
                  {data.discovery?.enabled ? `Discovery every ${data.discovery.interval_secs} s` : "Discovery is off"}
                </span>
              </div>
              <p className="text-[12.5px] text-secondary-foreground">The cluster starts and scales these. obleth reads each model&apos;s Service and sizes its pool from the ready replicas.</p>
              <div className="flex flex-wrap gap-x-5 gap-y-1 text-xs text-muted-foreground">
                {[...namespaces.entries()].map(([ns, n]) => <span key={ns}><span className="font-mono text-foreground">{ns}</span> · {n} model{n === 1 ? "" : "s"}</span>)}
                {namespaces.size === 0 && <span>{data.discovery?.enabled ? "No model uses Kubernetes discovery yet." : "Turn it on with OBLETH_CAPACITY_DISCOVERY_ENABLED."}</span>}
              </div>
            </section>
            {clusters?.map((c) => (
              <SlurmClusterPanel key={c.name} cluster={c} rows={slurm.filter((r) => clusterNamed(clusters, r.spec?.cluster)?.name === c.name)} named={clusters.length > 1} onOpen={() => setSheet({ name: c.name, isNew: false })} />
            ))}
            {!clusters?.length && (
              <section aria-label="Slurm" className="flex flex-col gap-2.5 rounded-xl border border-border bg-card px-4 py-3.5">
                <span className="flex items-center gap-2.5"><span className="text-sm font-semibold">Slurm</span><Pill>launched by obleth</Pill></span>
                <p className="text-[12.5px] text-secondary-foreground">
                  obleth can launch models as jobs on Slurm clusters, keep them at a replica count, and route to them once healthy.{" "}
                  <button type="button" onClick={addCluster} disabled={!clusters} className="text-foreground underline underline-offset-2 disabled:no-underline disabled:text-muted-foreground">{clusters ? "Set up Slurm ›" : "obleth couldn't read the Slurm settings just now"}</button>
                </p>
              </section>
            )}
          </div>

          <div className="grid grid-cols-2 gap-3 xl:grid-cols-4">
            <Tile label="Deployments" value={rows.length} detail={`${k8s.length} Kubernetes · ${slurm.length} Slurm`} />
            <Tile label="Replicas ready" value={compact(readyTotal)} detail={slurm.length ? `${slurmReady} of ${slurmWanted} on Slurm${queued ? ` · ${queued} starting` : ""}` : `across ${k8s.length} Services`} />
            <Tile
              label="Needs you"
              value={attention.length}
              emphasis={attention.length > 0}
              pressed={runs === "attention"}
              onClick={attention.length ? () => setRuns(runs === "attention" ? "all" : "attention") : undefined}
              detail={attention.length ? attention.map((r) => `${r.model.model_name} ${attentionWords(r.view.state)}`).join(", ") : "Nothing stopped or empty"}
            />
            <Tile
              label="Pools full now"
              value={full.length}
              emphasis={full.length > 0}
              detail={full.length ? full.map((r) => r.model.model_name).join(" · ") : busiest ? `${busiest.model.model_name} busiest, ${slotsInUse(pool(busiest))} of ${pool(busiest).cap}` : null}
            />
          </div>

          <FilterBar search={{ value: query, onChange: setQuery, label: "Search deployments", placeholder: "Model, Service, partition or job" }}>
            <Segmented
              label="Runs on"
              value={runs}
              onChange={setRuns}
              options={[
                { value: "all", label: `All ${rows.length}` },
                { value: "kubernetes", label: `Kubernetes ${k8s.length}` },
                { value: "slurm", label: `Slurm ${slurm.length}` },
                { value: "attention", label: `Needs you ${attention.length}` },
              ]}
            />
            <FilterSelect label="Sort" value={sort} onChange={setSort} options={[{ value: "requests", label: "Sort: most requests" }, { value: "attention", label: "Sort: problems first" }, { value: "replicas", label: "Sort: most replicas" }, { value: "name", label: "Sort: name" }]} />
          </FilterBar>

          <DataTable
            label="Deployments"
            minWidth="min-w-[1000px]"
            columns={[{ label: "Model" }, { label: "Status" }, { label: "Replicas" }, { label: "Runs on" }, { label: "Pool now" }, { label: "Req · 24h", align: "right" }, { label: "Per replica", align: "right" }]}
            empty={rows.length ? "Nothing matches these filters." : <>Nothing deployed yet. <Link href="/deployments/new" className="text-foreground underline underline-offset-2">Launch a recipe</Link>{" "}or point a model&apos;s capacity at a Kubernetes Service.</>}
            footer={
              <>
                <span>{shown.length === rows.length ? plural(rows.length, "deployment") : `${shown.length} of ${plural(rows.length, "deployment")}`} · click one for its page</span>
                <span>Filled dot serving · half dot starting · ring not seen lately · dashed ring off or not running · white pill needs you</span>
              </>
            }
          >
            {shown.map((r) => {
              const c = countReplicas(r.replicas);
              const { inFlight, background, cap } = pool(r);
              const used = inFlight + background;
              const href = deploymentHref(r.model.model_name);
              return (
                <DataRow key={r.model.id} href={href} label={`Open ${r.model.model_name}`}>
                  <Cell className="max-w-[20rem]"><RowTitle href={href} sub={[r.engine, MODEL_TYPE_NAMES[r.model.model_type]?.toLowerCase() ?? r.model.model_type].filter(Boolean).join(" · ")}>{r.model.model_name}</RowTitle></Cell>
                  <Cell className="max-w-[14rem]">
                    <span className="flex min-w-0 flex-col items-start gap-0.5">
                      <StateMark state={r.view.state} />
                      {r.view.why && <span className="max-w-full truncate text-[11.5px] text-muted-foreground" title={r.view.why}>{r.view.why}</span>}
                    </span>
                  </Cell>
                  <Cell>
                    <span className="flex items-center gap-2">
                      <ReplicaDots ready={r.ready} starting={c.queued + c.running} wanted={r.wanted} />
                      <span className="font-mono text-[12px] text-secondary-foreground">{r.kind === "slurm" ? `${r.ready} / ${r.wanted}` : r.ready}</span>
                    </span>
                  </Cell>
                  <Cell className="max-w-[16rem]"><RowTitle sub={<span title={r.where}>{r.where}</span>}>{r.kind === "slurm" ? ((clusters?.length ?? 0) > 1 && r.spec?.cluster ? `Slurm · ${r.spec.cluster}` : "Slurm") : "Kubernetes"}</RowTitle></Cell>
                  <Cell className="w-[130px]">
                    <span className="flex flex-col gap-1">
                      <span className="font-mono text-[12px]" title={background ? poolSplit(inFlight, background) : undefined}>{cap ? `${used} of ${cap}` : "—"}</span>
                      <Meter value={inFlight} background={background} max={cap} strong={cap > 0 && used >= cap} />
                    </span>
                  </Cell>
                  <Cell align="right" mono>{!requests.data ? (
                    <span className="text-muted-foreground">—</span>
                  ) : r.requests24h ? (
                    <Link href={logsHref({ model: r.model.model_name, window: "24h" })} title="See these requests" className="underline decoration-muted-foreground/40 underline-offset-[3px] hover:decoration-foreground">{compact(r.requests24h)}</Link>
                  ) : (
                    <span className="text-muted-foreground">0</span>
                  )}</Cell>
                  <Cell align="right" mono className="text-secondary-foreground">{r.perReplica ?? (r.kind === "slurm" && r.wanted ? Math.round(cap / Math.max(1, r.wanted)) || "—" : "—")}</Cell>
                </DataRow>
              );
            })}
          </DataTable>
        </>
      )}
    </div>
  );
}
