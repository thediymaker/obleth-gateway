"use client";

import { useState, useTransition } from "react";
import { testInventoryAction } from "@/app/actions";
import { SelectField, Setting, TextField } from "@/components/models/fields";
import { Button } from "@/components/ui/button";
import { Notice } from "@/components/ui/notice";
import { SettingsCard } from "@/components/ui/settings-card";
import { StatusPill } from "@/components/ui/status";
import type { ClusterInventorySettings, FoundResource, HardwareKind, InventorySource, InventorySourceKind } from "@/lib/obleth";
import { describeInventoryTest, INVENTORY_HELM_SNIPPET, INVENTORY_KINDS, inventoryRbacYaml } from "@/lib/settings-model";
import { formatNumber, plural } from "@/lib/format";
import { cn } from "@/lib/utils";

const SOURCES: { value: InventorySourceKind; label: string }[] = [
  { value: "off", label: "Off" },
  { value: "kubernetes", label: "Kubernetes" },
  { value: "fixed", label: "Fixed total" },
];

/** One kind's source and what it needs. Every field stays in the form, hidden
 *  when its source does not use it, so switching sources loses nothing typed. */
function KindRow({ kind, label, value, onChange, resources }: { kind: HardwareKind; label: string; value: InventorySource; onChange: (next: InventorySource) => void; resources: FoundResource[] }) {
  const set = (patch: Partial<InventorySource>) => onChange({ ...value, ...patch });
  const listId = `inventory-${kind}-resources`;
  const suggested = resources.filter((r) => r.kind === kind || !r.kind);
  return (
    <Setting
      id={`set-inventory-${kind}`}
      label={label}
      hint={value.source === "kubernetes" ? "The node resource that counts them, and which nodes to count." : value.source === "fixed" ? "How many the cluster has." : "Not counted: the Overview shows only what models hold."}
      fields={[`inventory.${kind}_source`, `inventory.${kind}_resource`, `inventory.${kind}_selector`, `inventory.${kind}_total`]}
    >
      <div className="flex flex-wrap items-center gap-3">
        <div className="w-40"><SelectField name={`inventory.${kind}_source`} label={`${label} source`} value={value.source} onChange={(v) => set({ source: v as InventorySourceKind })} options={SOURCES} /></div>
        {value.source === "kubernetes" && (
          <>
            <TextField name={`inventory.${kind}_resource`} label={`${label} resource`} value={value.resource} onChange={(e) => set({ resource: e.target.value })} placeholder={kind === "gpu" ? "nvidia.com/gpu" : kind === "cpu" ? "cpu" : "habana.ai/gaudi"} list={listId} mono className="w-48" />
            <datalist id={listId}>{suggested.map((r) => <option key={r.name} value={r.name}>{`${formatNumber(Math.round(r.total))} on ${plural(r.nodes, "node")}`}</option>)}</datalist>
            <TextField name={`inventory.${kind}_selector`} label={`${label} node selector`} value={value.node_selector} onChange={(e) => set({ node_selector: e.target.value })} placeholder="all nodes, or e.g. pool!=user" mono className="w-56" />
          </>
        )}
        {value.source === "fixed" && (
          <TextField name={`inventory.${kind}_total`} label={`${label} total`} inputMode="numeric" value={value.total ? String(value.total) : ""} onChange={(e) => set({ total: Number(e.target.value.replace(/\D/g, "")) || 0 })} placeholder="512" mono className="w-28" />
        )}
      </div>
      {value.source !== "kubernetes" && (
        <>
          <input type="hidden" name={`inventory.${kind}_resource`} value={value.resource} />
          <input type="hidden" name={`inventory.${kind}_selector`} value={value.node_selector} />
        </>
      )}
      {value.source !== "fixed" && <input type="hidden" name={`inventory.${kind}_total`} value={value.total ? String(value.total) : ""} />}
    </Setting>
  );
}

function CopyBlock({ label, text }: { label: string; text: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex items-center justify-between gap-3">
        <span className="text-xs text-muted-foreground">{label}</span>
        <Button type="button" variant="outline" size="sm" className="h-7 text-xs" onClick={() => { void navigator.clipboard?.writeText(text).then(() => setCopied(true)).catch(() => {}); }}>{copied ? "Copied" : "Copy"}</Button>
      </div>
      <pre className="overflow-x-auto rounded-md border border-border bg-background px-3 py-2 font-mono text-[12px] leading-relaxed">{text}</pre>
    </div>
  );
}

/** How big the cluster is, so the Overview can show how much of it is working, held, used by other work, or free. */
export function InventorySection({ settings }: { settings: ClusterInventorySettings }) {
  const [value, setValue] = useState<ClusterInventorySettings>(settings);
  const [resources, setResources] = useState<FoundResource[]>([]);
  const [testing, start] = useTransition();
  const [result, setResult] = useState<{ ok: boolean; lines: string[]; needsAccess: boolean } | null>(null);
  const on = INVENTORY_KINDS.filter((k) => settings[k.kind].source !== "off");
  function test() {
    setResult(null);
    start(async () => {
      const res = await testInventoryAction(value);
      if (!res.ok) return setResult({ ok: false, lines: [res.error], needsAccess: false });
      if (!res.data) return setResult({ ok: false, lines: ["The gateway gave no answer."], needsAccess: false });
      setResources(res.data.resources);
      setResult(describeInventoryTest(res.data));
    });
  }
  return (
    <SettingsCard
      id="inventory"
      title="Cluster inventory"
      description="How big the cluster is, so the Overview can show how much of all of it is working, held by models, used by other work, or free."
      action={<StatusPill glyph={on.length ? "on" : "off"}>{on.length ? on.map((k) => k.label).join(", ") : "Off"}</StatusPill>}
    >
      {INVENTORY_KINDS.map(({ kind, label }) => (
        <KindRow key={kind} kind={kind} label={label} value={value[kind]} onChange={(next) => setValue({ ...value, [kind]: next })} resources={resources} />
      ))}
      <Setting label="Test" hint="Reads the cluster with what's set above, before you save: what the gateway may read, the resources its nodes offer, and what each kind adds up to.">
        <div className="flex flex-wrap items-center gap-3">
          <Button type="button" variant="outline" size="sm" disabled={testing} onClick={test}>{testing ? "Testing…" : "Test"}</Button>
        </div>
        {result && (
          <div role="status" className={cn("space-y-1 text-[12.5px]", !result.ok && "font-medium")}>
            {result.lines.map((line) => <p key={line}>{line}</p>)}
          </div>
        )}
        {result?.needsAccess && (
          <Notice>
            <div className="flex flex-col gap-3">
              <p>The Kubernetes source needs <span className="font-mono text-[12px]">list</span> on nodes and pods, cluster-wide. The gateway reads only each node&apos;s readiness and resources, and each pod&apos;s node and resource requests. The permission itself is wider: whoever holds the gateway&apos;s token can read every pod&apos;s spec in every namespace, including environment values written into it.</p>
              <CopyBlock label="With the Helm chart, add to your values and upgrade:" text={INVENTORY_HELM_SNIPPET} />
              <CopyBlock label="Otherwise, apply this with the gateway's namespace and ServiceAccount filled in:" text={inventoryRbacYaml("<gateway namespace>", "<gateway service account>")} />
            </div>
          </Notice>
        )}
      </Setting>
    </SettingsCard>
  );
}
