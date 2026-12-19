"use client";

import { useState, useTransition } from "react";
import { compactUsageAction, resyncCacheAction, testEnergyQueryAction } from "@/app/actions";
import { BackupRestore } from "@/components/backup-restore";
import { SelectField, Setting, TextField } from "@/components/models/fields";
import { Button } from "@/components/ui/button";
import { useConfirm } from "@/components/ui/confirm-dialog";
import type { CharoSettingsView, CompressorStatusView, EnergySettingsView, KeyPrefixView, ModelRoute, SlurmClusters, UsageRetentionView } from "@/lib/obleth";
import { KEY_PREFIX_MAX, keyPrefixExample, keyPrefixProblem } from "@/lib/key-prefix";
import { describeEnergyTest, describeResync } from "@/lib/settings-model";
import { cn } from "@/lib/utils";
import { StatusPill } from "@/components/ui/status";
import { dateLabel, plural } from "@/lib/format";
import { Pill } from "@/components/ui/pill";
import { Notice } from "@/components/ui/notice";
import { SettingsCard } from "@/components/ui/settings-card";
import { Switch } from "@/components/ui/switch";

/** Reads power from Prometheus to put watts, cost and CO₂ on Reports and the Overview. */
export function EnergySection({ settings }: { settings: EnergySettingsView }) {
  const [on, setOn] = useState(settings.enabled);
  const [url, setUrl] = useState(settings.prometheus_url);
  const [modelQuery, setModelQuery] = useState(settings.model_power_query);
  const [label, setLabel] = useState(settings.model_power_label);
  const [requestsQuery, setRequestsQuery] = useState(settings.model_requests_query);
  const [acceleratorsQuery, setAcceleratorsQuery] = useState(settings.model_accelerators_query);
  const [query, setQuery] = useState(settings.power_query);
  const [testing, start] = useTransition();
  const [result, setResult] = useState<{ ok: boolean; lines: string[] } | null>(null);
  const hasQuery = !!(modelQuery.trim() || query.trim() || acceleratorsQuery.trim());
  function test() {
    setResult(null);
    start(async () => {
      const res = await testEnergyQueryAction({ prometheus_url: url.trim(), power_query: query.trim(), model_power_query: modelQuery.trim(), model_power_label: label.trim(), model_requests_query: requestsQuery.trim(), model_accelerators_query: acceleratorsQuery.trim() });
      if (!res.ok) return setResult({ ok: false, lines: [res.error] });
      setResult(res.data ? describeEnergyTest(res.data) : { ok: false, lines: ["The query ran but returned no data."] });
    });
  }
  const queryClass = "w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-[12.5px] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
  return (
    <SettingsCard id="energy" title="Energy" description="Reads power from Prometheus to put watts, cost and CO₂ on Reports and the Overview." action={<StatusPill glyph={settings.enabled ? "on" : "off"}>{settings.enabled ? "On" : "Off"}</StatusPill>}>
      <Setting id="set-energy" label="Energy" hint="Off, no energy numbers are shown anywhere." fields={["energy.enabled"]} was={{ field: "energy.enabled", checkbox: true }}>
        <Switch name="energy.enabled" label="Energy on" checked={on} onChange={setOn} />
      </Setting>
      <Setting label="Prometheus" hint="Where the gateway reads power from." fields={["energy.prometheus_url"]}>
        <TextField name="energy.prometheus_url" label="Prometheus URL" type="url" value={url} onChange={(e) => setUrl(e.target.value)} placeholder="http://prometheus.monitoring:9090" mono />
      </Setting>
      <Setting
        label="Power per model"
        hint="A query that returns watts for each model. A model's power is split between the requests it is serving at the time, across every gateway replica."
        help="The label names the model: its name, its capacity Service, or its upstream model. Time a model sits idle is charged to nobody."
        fields={["energy.model_power_query", "energy.model_power_label"]}
      >
        <textarea
          name="energy.model_power_query"
          aria-label="Power per model query"
          rows={3}
          value={modelQuery}
          onChange={(e) => setModelQuery(e.target.value)}
          placeholder="sum by (model) (model_power_watts)"
          spellCheck={false}
          className={queryClass}
        />
        <span className="inline-flex items-center gap-1.5"><span className="text-xs text-muted-foreground">Model label</span><TextField name="energy.model_power_label" label="Model label" value={label} onChange={(e) => setLabel(e.target.value)} placeholder="model" mono className="w-40" /></span>
      </Setting>
      <Setting
        label="Requests per model"
        hint="Optional. If other clients also send requests to your model servers, a query that returns how many requests each model's servers are handling, with the same label. Power is then split across all of them, not only this gateway's."
        fields={["energy.model_requests_query"]}
      >
        <textarea
          name="energy.model_requests_query"
          aria-label="Requests per model query"
          rows={2}
          value={requestsQuery}
          onChange={(e) => setRequestsQuery(e.target.value)}
          placeholder="sum by (model) (requests_running)"
          spellCheck={false}
          className={queryClass}
        />
      </Setting>
      <Setting
        label="Accelerators per model"
        hint="Optional. A query that returns how many accelerators each model's servers hold, with the same label. The Overview then shows how busy those accelerators are, not only how many slots are taken. Read even when Energy is off."
        fields={["energy.model_accelerators_query"]}
      >
        <textarea
          name="energy.model_accelerators_query"
          aria-label="Accelerators per model query"
          rows={2}
          value={acceleratorsQuery}
          onChange={(e) => setAcceleratorsQuery(e.target.value)}
          placeholder="sum by (model) (accelerators_requested)"
          spellCheck={false}
          className={queryClass}
        />
      </Setting>
      <Setting
        label="Power per node"
        hint="For models with no power of their own above: a query that returns watts for each node. The average node is split into each model's energy slots."
        fields={["energy.power_query"]}
      >
        <textarea
          name="energy.power_query"
          aria-label="Power per node query"
          rows={2}
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          placeholder="sum by (instance) (node_power_watts)"
          spellCheck={false}
          className={queryClass}
        />
      </Setting>
      <Setting label="Test" hint="Runs what's typed above, before you save, and shows which of your models it covers.">
        <div className="flex flex-wrap items-center gap-3">
          <Button type="button" variant="outline" size="sm" disabled={testing || !url.trim() || !hasQuery} onClick={test}>{testing ? "Testing…" : "Test the queries"}</Button>
        </div>
        {result && (
          <div role="status" className={cn("space-y-1 text-[12.5px]", !result.ok && "font-medium")}>
            {result.lines.map((line) => <p key={line}>{line}</p>)}
          </div>
        )}
      </Setting>
      <Setting label="Costs" hint="How often power is read, what a kWh costs, grams of CO₂ per kWh, and the data centre's PUE." fields={["energy.poll_interval_secs", "energy.energy_cost_per_kwh", "energy.carbon_g_per_kwh", "energy.pue"]}>
        <div className="flex flex-wrap items-center gap-3">
          <span className="inline-flex items-center gap-1.5"><TextField name="energy.poll_interval_secs" label="Poll interval" inputMode="numeric" defaultValue={settings.poll_interval_secs} mono className="w-20" /><span className="text-xs text-muted-foreground">s</span></span>
          <span className="inline-flex items-center gap-1.5"><span className="text-xs text-muted-foreground">$</span><TextField name="energy.energy_cost_per_kwh" label="Cost per kWh" inputMode="decimal" defaultValue={settings.energy_cost_per_kwh} mono className="w-24" /><span className="text-xs text-muted-foreground">a kWh</span></span>
          <span className="inline-flex items-center gap-1.5"><TextField name="energy.carbon_g_per_kwh" label="Carbon per kWh" inputMode="decimal" defaultValue={settings.carbon_g_per_kwh} mono className="w-20" /><span className="text-xs text-muted-foreground">g CO₂ a kWh</span></span>
          <span className="inline-flex items-center gap-1.5"><span className="text-xs text-muted-foreground">PUE</span><TextField name="energy.pue" label="PUE" inputMode="decimal" defaultValue={settings.pue} mono className="w-20" /></span>
        </div>
      </Setting>
    </SettingsCard>
  );
}

/** The dashboard's assistant in the Playground. */
export function AssistantSection({ settings, models }: { settings: CharoSettingsView; models: ModelRoute[] }) {
  const [brain, setBrain] = useState(settings.brain_model ?? "");
  const brains = [...new Set([...(settings.brain_model ? [settings.brain_model] : []), ...models.filter((m) => m.enabled && m.supports_function_calling).map((m) => m.model_name)])].sort();
  return (
    <SettingsCard id="assistant" title="Assistant" description="The helper in the Playground that can test models, explain settings, and run benchmarks." action={<StatusPill glyph={settings.enabled ? "on" : "off"}>{settings.enabled ? "On" : "Off"}</StatusPill>}>
      <Setting id="set-assistant" label="Playground" hint="Off hides the Playground and its assistant from the dashboard." fields={["assistant.enabled"]} was={{ field: "assistant.enabled", checkbox: true }}>
        <Switch name="assistant.enabled" label="Playground on" defaultChecked={settings.enabled} />
      </Setting>
      <Setting label="Its model" hint="A model with function calling that thinks for the assistant. None makes it a plain model tester." fields={["assistant.brain_model"]} was={{ field: "assistant.brain_model" }}>
        <div className="w-72"><SelectField name="assistant.brain_model" label="Assistant model" value={brain} onChange={setBrain} options={[{ value: "", label: "None: a plain model tester" }, ...brains.map((n) => ({ value: n, label: n }))]} /></div>
      </Setting>
      <Setting label="Benchmarks" hint="Whether it may run load tests, and their limits." fields={["assistant.tool_run_benchmark", "assistant.bench_max_concurrency", "assistant.bench_max_duration_s", "assistant.bench_max_requests"]}>
        <Switch name="assistant.tool_run_benchmark" label="May run benchmarks" defaultChecked={settings.tools_enabled?.run_benchmark ?? true}>May run benchmarks</Switch>
        <div className="flex flex-wrap items-center gap-3">
          <span className="inline-flex items-center gap-1.5"><TextField name="assistant.bench_max_concurrency" label="Most at once" inputMode="numeric" defaultValue={settings.bench_max_concurrency} mono className="w-20" /><span className="text-xs text-muted-foreground">at once</span></span>
          <span className="inline-flex items-center gap-1.5"><TextField name="assistant.bench_max_duration_s" label="Longest run" inputMode="numeric" defaultValue={settings.bench_max_duration_s} mono className="w-20" /><span className="text-xs text-muted-foreground">s</span></span>
          <span className="inline-flex items-center gap-1.5"><TextField name="assistant.bench_max_requests" label="Most requests" inputMode="numeric" defaultValue={settings.bench_max_requests} mono className="w-20" /><span className="text-xs text-muted-foreground">requests</span></span>
        </div>
      </Setting>
    </SettingsCard>
  );
}

/** What new API keys start with. */
export function KeysSection({ settings }: { settings: KeyPrefixView }) {
  const [prefix, setPrefix] = useState(settings.prefix);
  const problem = keyPrefixProblem(prefix);
  return (
    <SettingsCard id="keys" title="Keys" description="How new API keys look.">
      <Setting id="set-key-prefix" label="Key prefix" hint={`New keys start with this and an underscore. 1 to ${KEY_PREFIX_MAX} lowercase letters or digits, starting with a letter. Keys already made keep working whatever their prefix.`} fields={["keys.prefix"]} was={{ field: "keys.prefix" }}>
        <div className="flex flex-wrap items-center gap-3">
          <TextField name="keys.prefix" label="Key prefix" value={prefix} onChange={(e) => setPrefix(e.target.value.trim().toLowerCase())} maxLength={KEY_PREFIX_MAX} mono className="w-20" aria-invalid={problem ? true : undefined} />
          <span className="font-mono text-[12.5px] text-muted-foreground">{problem ? "" : keyPrefixExample(prefix)}</span>
        </div>
        {problem ? (
          <span className="text-xs font-medium">{problem}</span>
        ) : (
          prefix !== settings.prefix && <span className="text-xs text-muted-foreground">A proxy that sends keys to the gateway by their shape must also accept <span className="font-mono">{prefix}_</span> keys.</span>
        )}
        {!settings.configured && <span className="text-xs text-muted-foreground">The default, <span className="font-mono">{settings.default_prefix}</span>, until you save one.</span>}
      </Setting>
    </SettingsCard>
  );
}

const PRESETS = [7, 30, 90, 180, 365];

/** How long request history is kept, a copy of every setting, and the data-plane cache. */
export function DataSection({ retention }: { retention: UsageRetentionView | null }) {
  const { confirm, confirmElement } = useConfirm();
  const [days, setDays] = useState(retention?.days ?? 180);
  const [pending, start] = useTransition();
  const [notice, setNotice] = useState<{ text: string; strong?: boolean } | null>(null);
  const choices = [...new Set([...PRESETS, retention?.days ?? 180])].sort((a, b) => a - b);

  function dropOld() {
    start(async () => {
      const ok = await confirm({ tone: "destructive", title: `Drop history older than ${plural(retention?.days ?? days, "day")}?`, description: "Request logs, reports and traces for those days are deleted now. This cannot be undone.", confirmLabel: "Drop it" });
      if (!ok) return;
      const res = await compactUsageAction();
      setNotice(res.ok ? { text: `Dropped ${res.partitionsDropped ?? 0} day${res.partitionsDropped === 1 ? "" : "s"} of history.` } : { text: res.error, strong: true });
    });
  }

  function reconcile() {
    start(async () => {
      const ok = await confirm({ title: "Reconcile the data-plane cache?", description: "Every key, model and MCP server is republished to the gateways, and entries with nothing behind them are removed. Requests keep flowing while it runs.", confirmLabel: "Reconcile" });
      if (!ok) return;
      const res = await resyncCacheAction();
      setNotice(res.ok && res.report ? { text: describeResync(res.report) } : { text: res.ok ? "It ran, but returned no report." : res.error, strong: true });
    });
  }

  return (
    <SettingsCard id="data" title="Data and backups" description="How long request history is kept, and a copy of every setting.">
      {confirmElement}
      {notice && <div className="px-[18px] pb-3"><Notice strong={notice.strong} onDismiss={() => setNotice(null)}>{notice.text}</Notice></div>}
      {retention ? (
        <Setting id="set-retention" label="Keep request history for" hint="Request logs, reports and traces older than this are dropped by day." fields={["retention.days"]} was={{ field: "retention.days" }}>
          <input type="hidden" name="retention.days" value={String(days)} />
          <div className="flex flex-wrap gap-1.5">
            {choices.map((d) => (
              <button key={d} type="button" aria-pressed={days === d} onClick={() => setDays(d)} className={cn("inline-flex h-8 items-center rounded-full border px-3 text-[12.5px]", days === d ? "border-foreground bg-secondary text-foreground" : "border-border text-muted-foreground hover:text-foreground")}>
                {plural(d, "day")}{d === retention.days ? " · now" : ""}
              </button>
            ))}
          </div>
          {days < retention.days && <span className="text-xs font-medium">Saving asks first: history older than {plural(days, "day")} is dropped.</span>}
        </Setting>
      ) : (
        <p className="px-[18px] py-3 text-[12.5px] text-muted-foreground">The retention setting couldn&apos;t be read.</p>
      )}
      <Setting label="Drop old history now" hint="Drops the days past the window straight away. Asks first.">
        <Button type="button" variant="outline" size="sm" className="self-start" disabled={pending || !retention} onClick={dropOld}>Drop what&apos;s past {plural(retention?.days ?? days, "day")}…</Button>
      </Setting>
      <Setting label="Backup" hint="Your models, tenants, keys, MCP servers and settings as one file. Provider secrets stay encrypted, so restoring needs the same OBLETH_ENCRYPTION_KEY; alert credentials are included as stored.">
        <BackupRestore />
      </Setting>
      <Setting label="Data-plane cache" hint="Republishes every key, model and MCP server to the gateways and removes what's stale. For after a restore, or when a delete says the cache couldn't be updated.">
        <Button type="button" variant="outline" size="sm" className="self-start" disabled={pending} onClick={reconcile}>Reconcile cache…</Button>
      </Setting>
    </SettingsCard>
  );
}

export interface VersionInfo {
  gateway: { version: string; git_sha: string | null; built_at: string | null } | null;
  controlPlane: { version: string; sha: string | null };
  latest: string | null;
  updateAvailable: boolean;
}

function Row({ label, children, mark }: { label: string; children: React.ReactNode; mark: React.ReactNode }) {
  return (
    <div className="grid grid-cols-[150px_minmax(0,1fr)_auto] items-center gap-3 border-t border-border px-[18px] py-2.5 text-[13px] first:border-t-0">
      <span className="text-muted-foreground">{label}</span>
      <span className="min-w-0">{children}</span>
      {mark}
    </div>
  );
}

/** What's running: the gateway, the control plane, the provisioner and the compressor. */
export function AboutSection({ version, slurm, compressor }: { version: VersionInfo; slurm: SlurmClusters | null; compressor: CompressorStatusView | null }) {
  const prov = slurm?.provisioner;
  // Clusters that are on and whose last pass failed.
  const failing = slurm?.clusters.filter((c) => c.enabled && c.provisioner_tick_status === "error") ?? [];
  const many = (slurm?.clusters.length ?? 0) > 1;
  const g = version.gateway;
  const mismatch = g && g.version !== version.controlPlane.version;
  const sha = (s: string | null | undefined) => (s ? ` · ${s.slice(0, 7)}` : "");
  return (
    <SettingsCard id="about" title="About">
      <Row label="Gateway" mark={version.updateAvailable ? <Pill inverted>{version.latest} is out</Pill> : <StatusPill glyph="on">{version.latest ? "Latest" : "Running"}</StatusPill>}>
        {g ? <><span className="font-mono text-[12px]">{g.version}{sha(g.git_sha)}</span>{g.built_at && <span className="text-muted-foreground"> · built {dateLabel(g.built_at)}</span>}</> : <span className="text-muted-foreground">Couldn&apos;t be reached</span>}
      </Row>
      <Row label="Control plane" mark={mismatch ? <Pill inverted>Differs from the gateway</Pill> : <StatusPill glyph="on">Matches</StatusPill>}>
        <span className="font-mono text-[12px]">{version.controlPlane.version}{sha(version.controlPlane.sha)}</span>
      </Row>
      <Row label="Provisioner" mark={prov?.running ? <StatusPill glyph={failing.length ? "half" : "on"}>Running</StatusPill> : <StatusPill glyph="off">Not seen</StatusPill>}>
        {prov?.running ? (
          <><span className="font-mono text-[12px]">{prov.version ?? "?"}{sha(prov.git_sha)}</span><span className="text-muted-foreground"> · checked in {prov.last_seen_secs ?? "?"} s ago{failing.map((c) => ` · ${many ? `${c.name}: ` : ""}${c.provisioner_tick_detail ?? "its last pass failed"}`).join("")}</span></>
        ) : (
          <span className="text-muted-foreground">Only needed to launch models on Slurm.</span>
        )}
      </Row>
      <Row label="Compressor" mark={compressor?.configured ? (compressor.ready ? <StatusPill glyph="on">Answering</StatusPill> : <Pill inverted>{compressor.reachable ? "Not ready" : "Not answering"}</Pill>) : <StatusPill glyph="off">None</StatusPill>}>
        {compressor?.configured ? (
          <span className={cn(!compressor.ready && "font-medium")}>{compressor.ready ? <><span className="font-mono text-[12px]">{compressor.model ?? "model"}{compressor.revision ? ` · ${compressor.revision.slice(0, 7)}` : ""}</span><span className="text-muted-foreground"> · {compressor.url}</span></> : compressor.error ?? `${compressor.url} doesn't answer`}</span>
        ) : (
          <span className="text-muted-foreground">Not set up. Lossy compression needs it (OBLETH_COMPRESSOR_URL).</span>
        )}
      </Row>
    </SettingsCard>
  );
}
