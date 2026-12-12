"use client";

import { countReplicas, DEFAULT_CLUSTER, MINT_TOKEN, nodeState, provisionerHealth, START_PROVISIONER, tokenExpiry, type DeploymentRow } from "@/lib/deployments-model";
import { plural, secsAgo } from "@/lib/format";
import type { SlurmClusterView } from "@/lib/obleth";
import { useClusterResources } from "@/lib/use-cluster-resources";
import { Pill } from "@/components/ui/pill";
import { StatusDot } from "@/components/ui/status";

/** A cluster's serving and starting replicas, from the deployments that run on it. */
export function clusterReplicas(rows: DeploymentRow[]): { wanted: number; ready: number; starting: number } {
  return rows.reduce(
    (n, r) => { const c = countReplicas(r.replicas); return { wanted: n.wanted + (r.wanted ?? 0), ready: n.ready + r.ready, starting: n.starting + c.queued + c.running }; },
    { wanted: 0, ready: 0, starting: 0 },
  );
}

/**
 * One Slurm cluster on Deployments: whether the provisioner is keeping up with
 * it, what needs someone, its nodes, and how many replicas it serves. `named`
 * shows the cluster's name, for a gateway with more than one.
 */
export function SlurmClusterPanel({ cluster, rows, named, onOpen, onAdd }: { cluster: SlurmClusterView; rows: DeploymentRow[]; named: boolean; onOpen: () => void; onAdd?: () => void }) {
  const resources = useClusterResources(cluster.name);
  const { wanted, ready, starting } = clusterReplicas(rows);
  const counts = { idle: 0, busy: 0, asleep: 0, down: 0 };
  for (const n of resources.nodes) counts[nodeState(n.state)] += 1;
  const total = resources.nodes.length;
  const prov = provisionerHealth(cluster);
  const token = tokenExpiry(cluster);
  const apiVersion = cluster.resolved_api_version ?? cluster.slurmrestd_api_version;
  const failed = cluster.provisioner_tick_status === "error";
  const problems = [
    prov.kind === "never" && rows.length ? `No provisioner has run yet, so nothing is launched. ${START_PROVISIONER}` : null,
    prov.kind === "failing" ? `The provisioner's passes are failing, so replica states below may be out of date${prov.detail ? `: ${prov.detail}` : "."}` : null,
    token?.attention ? `${token.text} Mint a new token with ${MINT_TOKEN} and paste it on the Slurm connection.` : null,
    ...(cluster.provisioner_warnings ?? []),
  ].filter((x): x is string => !!x);
  const link = "text-secondary-foreground underline underline-offset-2 hover:text-foreground";

  return (
    <section aria-label={named ? `Slurm cluster ${cluster.name}` : "Slurm"} className="flex flex-col gap-2.5 rounded-xl border border-border bg-card px-4 py-3.5">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <span className="flex items-center gap-2.5">
          <span className="text-sm font-semibold">Slurm</span>
          {(named || cluster.name !== DEFAULT_CLUSTER) && <span className="font-mono text-[12.5px] text-secondary-foreground">{cluster.name}</span>}
          <Pill>launched by obleth</Pill>
        </span>
        {cluster.enabled && (
          <span className="inline-flex items-center gap-2 text-xs text-secondary-foreground">
            <StatusDot glyph={cluster.provisioner_running ? (failed ? "half" : "on") : "off"} className="h-[7px] w-[7px]" />
            {cluster.provisioner_running ? `Provisioner checked in ${secsAgo(cluster.provisioner_last_seen_secs)}${failed ? ", and its last pass failed" : ""}` : prov.kind === "never" ? "No provisioner has run yet" : `Provisioner stopped, last seen ${secsAgo(cluster.provisioner_last_seen_secs)}`}
          </span>
        )}
      </div>
      {cluster.enabled ? (
        <>
          {problems.map((p) => (
            <p key={p} role="status" className="rounded-md border border-foreground/60 px-2.5 py-1.5 text-[12.5px] font-medium text-foreground">{p}</p>
          ))}
          {resources.error && <p className="text-[12.5px] text-secondary-foreground">{resources.error}</p>}
          {total > 0 ? (
            <div className="flex flex-col gap-1.5">
              <div className="flex h-2 gap-0.5 overflow-hidden rounded-[3px] bg-muted" aria-hidden="true">
                <span className="bg-foreground" style={{ width: `${(counts.idle / total) * 100}%` }} />
                <span className="bg-muted-foreground/60" style={{ width: `${(counts.busy / total) * 100}%` }} />
                <span className="bg-muted-foreground/25" style={{ width: `${(counts.asleep / total) * 100}%` }} />
                <span className="border border-border" style={{ width: `${(counts.down / total) * 100}%` }} />
              </div>
              <span className="text-xs text-muted-foreground">
                {total} nodes in {resources.partitions.length} partitions: {counts.idle} idle, {counts.busy} busy{counts.asleep ? `, ${counts.asleep} asleep (Slurm starts them when a job needs them, in a few minutes)` : ""}{counts.down ? `, ${counts.down} down or draining` : ""}.{apiVersion ? ` API ${apiVersion}.` : ""}
              </span>
            </div>
          ) : (
            <p className="text-[12.5px] text-secondary-foreground">{resources.error ? "No nodes could be read, so none are shown." : `Slurm is set up to use ${cluster.slurmrestd_url || "slurmrestd"}, but it hasn't listed any nodes yet. Test the connection to see why.`}</p>
          )}
          <p className="flex flex-wrap gap-x-3 text-xs text-muted-foreground">
            <span>{rows.length ? `${ready} of ${plural(wanted, "replica")} serving${starting ? ` · ${starting} starting` : ""}` : "Nothing launched yet."}</span>
            <button type="button" onClick={onOpen} className={link}>Slurm connection</button>
            {onAdd && <button type="button" onClick={onAdd} className={link}>Add a cluster</button>}
          </p>
        </>
      ) : (
        <p className="flex flex-wrap gap-x-3 text-[12.5px] text-secondary-foreground">
          <span>This cluster is turned off, so nothing is launched or replaced on it.</span>
          <button type="button" onClick={onOpen} className="text-foreground underline underline-offset-2">Slurm connection</button>
          {onAdd && <button type="button" onClick={onAdd} className={link}>Add a cluster</button>}
        </p>
      )}
    </section>
  );
}
