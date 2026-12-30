"use client";

import { SettingsCard } from "@/components/ui/settings-card";
import { Cell, DataRow, DataTable } from "@/components/ui/data-table";
import { memo, useRef, useState, useTransition } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Plus, Trash2 } from "lucide-react";
import { createModelEndpointAction, deleteModelEndpointAction, restartReplicaAction, updateModelEndpointAction, type ActionResult } from "@/app/actions";
import { Field, TextArea } from "@/components/models/fields";
import { Button } from "@/components/ui/button";
import { useConfirm } from "@/components/ui/confirm-dialog";
import type { ModelEndpoint, ModelReplica, ModelRoute } from "@/lib/obleth";
import { cn } from "@/lib/utils";
import { formatNumber } from "@/lib/format";
import { checkStatusLabel, endpointsDescription, STATUS_LABELS } from "@/lib/models-model";
import { StatusText } from "@/components/ui/status";
import { upstreamHeadersText } from "@/lib/upstream-headers";

/**
 * The model's extra upstreams. Unlike the settings above it, every change
 * here applies at once: an endpoint is a row of its own, not a field of the
 * model.
 */
export const EndpointsSection = memo(function EndpointsSection({ model, endpoints, onChanged }: { model: ModelRoute; endpoints: ModelEndpoint[]; onChanged: () => void }) {
  const [busy, start] = useTransition();
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const addForm = useRef<HTMLFormElement>(null);
  const { confirm, confirmElement } = useConfirm();
  const queryClient = useQueryClient();

  // A Slurm-backed endpoint maps to a replica, which can be restarted: its job
  // is cancelled and the provisioner launches a fresh one.
  const { data: replicas } = useQuery({
    queryKey: ["replicas", model.id],
    refetchInterval: 5000,
    queryFn: async (): Promise<ModelReplica[]> => {
      const r = await fetch(`/api/live/models/${model.id}/replicas`);
      if (!r.ok) throw new Error("failed to load replicas");
      return r.json();
    },
  });
  const headerNames = model.upstream_header_names ?? [];
  const replicaByEndpoint = new Map((replicas ?? []).filter((r) => r.endpoint_id).map((r) => [r.endpoint_id as string, r]));

  const run = (task: () => Promise<ActionResult>) =>
    start(async () => {
      setError(null);
      const result = await task();
      if (!result.ok) setError(result.error);
      await queryClient.invalidateQueries({ queryKey: ["model-endpoints", model.id] });
      onChanged();
    });

  const add = (data: FormData) =>
    run(async () => {
      const result = await createModelEndpointAction(model.id, data);
      if (result.ok) {
        addForm.current?.reset();
        setAdding(false);
      }
      return result;
    });

  return (
    <SettingsCard id="endpoints" title="Endpoints" description={endpointsDescription(endpoints, model.api_base)}
      action={!adding && <Button type="button" size="sm" variant="outline" onClick={() => setAdding(true)}><Plus className="h-3.5 w-3.5" />Add endpoint</Button>}
    >
      {confirmElement}
      {error && <p role="alert" className="mx-[18px] my-3 rounded-lg border border-foreground/60 px-3 py-2 text-[12.5px]">{error}</p>}
      {endpoints.length > 0 && (
        <DataTable
          framed={false}
          label="Endpoints"
          minWidth="min-w-[720px]"
          columns={[{ label: "Name" }, { label: "API base" }, { label: "Priority", align: "right" }, { label: "Weight", align: "right" }, { label: <span title="Requests this endpoint takes at once (discovered capacity)">Max in flight</span>, align: "right" }, { label: "Health" }, { label: <span className="sr-only">Actions</span> }]}
        >
          {endpoints.map((ep) => (
            <DataRow key={ep.id} muted={!ep.enabled}>
              <Cell className="font-medium">
                {ep.name}
                {ep.launched && <span className="block text-[11px] font-normal text-muted-foreground">Launched replica{ep.context_window ? ` · holds ${formatNumber(ep.context_window)} tokens` : ""}</span>}
                {ep.last_message && ep.health_status !== "healthy" && <span className="block max-w-[32ch] truncate text-[11px] font-normal text-muted-foreground" title={ep.last_message}>{ep.last_message}</span>}
              </Cell>
              <Cell className="max-w-[20rem] truncate font-mono text-[11.5px] text-muted-foreground" title={ep.api_base}>{ep.api_base}</Cell>
              <Cell align="right" className="tabular-nums">{ep.priority}</Cell>
              <Cell align="right" className="tabular-nums">{ep.weight}</Cell>
              <Cell align="right" className="tabular-nums">{ep.max_in_flight ?? "—"}</Cell>
              <Cell>
                {!ep.enabled ? <StatusText glyph="off">{STATUS_LABELS.off}</StatusText> : <StatusText glyph={ep.health_status === "healthy" || ep.health_status === "degraded" ? "on" : "none"} attention={ep.health_status === "unhealthy"}>{checkStatusLabel(ep.health_status)}</StatusText>}
              </Cell>
              <Cell>
                <div className="flex items-center justify-end gap-1">
                  {replicaByEndpoint.has(ep.id) && (
                    <Button type="button" size="sm" variant="ghost" disabled={busy} title="Cancel this replica's Slurm job; the provisioner launches a fresh one" onClick={() => run(() => restartReplicaAction(replicaByEndpoint.get(ep.id)!.id))}>
                      Restart
                    </Button>
                  )}
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    disabled={busy}
                    onClick={() => run(() => updateModelEndpointAction(model.id, ep.id, { name: ep.name, api_base: ep.api_base, priority: ep.priority, weight: ep.weight, enabled: !ep.enabled }))}
                  >
                    {ep.enabled ? "Turn off" : "Turn on"}
                  </Button>
                  <Button
                    type="button"
                    size="sm"
                    variant="ghost"
                    disabled={busy}
                    aria-label={`Remove ${ep.name}`}
                    onClick={async () => {
                      const ok = await confirm({ tone: "destructive", title: "Remove endpoint", description: `Remove endpoint "${ep.name}"? Traffic shifts to the model's other endpoints.`, confirmLabel: "Remove" });
                      if (ok) run(() => deleteModelEndpointAction(model.id, ep.id));
                    }}
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </Button>
                </div>
              </Cell>
            </DataRow>
          ))}
        </DataTable>
      )}
      {adding && (
        <form ref={addForm} action={add} className={cn("px-[18px] py-4", endpoints.length > 0 && "border-t border-border")}>
          <div className="grid gap-3 md:grid-cols-2">
            <Field label="Name" name="name" placeholder="cluster-b" required />
            <Field label="API base URL" name="api_base" placeholder="http://cluster-b/v1" required className="[&_input]:font-mono" />
            <Field label="API key" name="api_key" type="password" placeholder={model.api_key_set ? "Blank uses the model's key" : "sk-…"} autoComplete="new-password" hint={model.api_key_set ? "Needed when this server is not one the model's key was entered for." : undefined} />
            <div className="grid grid-cols-3 gap-3">
              <Field label="Priority" name="priority" type="number" defaultValue="100" />
              <Field label="Weight" name="weight" type="number" defaultValue="100" />
              <Field label="Max in flight" name="max_in_flight" type="number" min={1} placeholder="model's" />
            </div>
            {headerNames.length > 0 && (
              <div className="space-y-1.5 md:col-span-2">
                <span className="text-[12.5px] font-medium text-secondary-foreground">Upstream headers</span>
                <TextArea name="upstream_headers" label="Upstream headers" rows={Math.min(4, headerNames.length)} defaultValue={upstreamHeadersText(headerNames)} />
                <p className="text-[11.5px] leading-snug text-muted-foreground">The model&apos;s headers go to this endpoint too. On a server that does not get them yet, enter their values again.</p>
              </div>
            )}
          </div>
          <div className="mt-3 flex gap-2">
            <Button type="submit" size="sm" disabled={busy}>Add endpoint</Button>
            <Button type="button" size="sm" variant="ghost" disabled={busy} onClick={() => setAdding(false)}>Cancel</Button>
          </div>
        </form>
      )}
    </SettingsCard>
  );
});
