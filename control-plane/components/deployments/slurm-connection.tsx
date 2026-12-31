"use client";

import { useCallback, useState, useTransition } from "react";
import { deleteSlurmClusterAction, setSlurmClusterAction, testSlurmConnectionAction } from "@/app/actions";
import { Setting, TextField } from "@/components/models/fields";
import { Button } from "@/components/ui/button";
import { useConfirm } from "@/components/ui/confirm-dialog";
import { MINT_TOKEN, START_PROVISIONER, tokenExpiry } from "@/lib/deployments-model";
import { cn } from "@/lib/utils";
import type { NodeAlias, SlurmHealthView, SlurmClusterView, UpdateSlurmSettings } from "@/lib/obleth";
import { StatusDot } from "@/components/ui/status";
import { dateTime, plural, secsAgo } from "@/lib/format";
import { Notice } from "@/components/ui/notice";
import { Sheet } from "@/components/ui/sheet";
import { type SaveResult, SettingsForm } from "@/components/ui/settings-form";
import { Tabs } from "@/components/ui/tabs";
import { Switch } from "@/components/ui/switch";

const FIELDS = ["name", "enabled", "url", "api_version", "user", "jwt", "aliases", "cache_dir", "images_dir", "images", "log_dir", "setup", "hf_token", "hf_clear"];
const LABELS: Record<string, string> = { name: "Name", enabled: "Slurm", url: "slurmrestd URL", api_version: "API version", user: "Slurm user", jwt: "JWT", aliases: "Node addresses", cache_dir: "Weight cache", images_dir: "Images folder", images: "Image per engine", log_dir: "Job logs", setup: "Load before launch", hf_token: "Hugging Face token", hf_clear: "Hugging Face token" };
const ENGINES: { id: string; label: string; placeholder: string }[] = [
  { id: "vllm", label: "vLLM", placeholder: "vllm.sif" },
  { id: "sglang", label: "SGLang", placeholder: "sglang.sif" },
  { id: "llamacpp", label: "llama.cpp", placeholder: "empty: llama-server on the node's PATH" },
  { id: "ollama", label: "Ollama", placeholder: "ollama.sif" },
];

/** A token pasted as `SLURM_JWT=...` or `export SLURM_JWT=...`, as `scontrol token` prints it, is just the token. */
export function cleanJwt(raw: string): string {
  return raw.trim().replace(/^export\s+/, "").replace(/^SLURM_JWT\s*=\s*/, "").replace(/^["']|["']$/g, "").trim();
}

/** The API version setting in words: what is set, what it resolved to, and what slurmrestd serves. */
export function apiVersionLine(s: Pick<SlurmClusterView, "slurmrestd_api_version"> & Partial<Pick<SlurmClusterView, "resolved_api_version" | "available_api_versions" | "slurm_release">>): string | null {
  const set = (s.slurmrestd_api_version || "auto").trim();
  const auto = set === "auto";
  const served = s.available_api_versions?.length ? `slurmrestd serves ${s.available_api_versions.join(", ")}${s.slurm_release ? ` (Slurm ${s.slurm_release})` : ""}.` : null;
  const using = s.resolved_api_version ? (auto ? `Automatic picked ${s.resolved_api_version}.` : `obleth uses ${s.resolved_api_version}.`) : auto ? "Automatic picks the newest version slurmrestd serves that obleth supports." : null;
  const mismatch = !auto && s.available_api_versions?.length && !s.available_api_versions.includes(set) ? `slurmrestd doesn't serve ${set}, so obleth uses ${s.resolved_api_version && s.resolved_api_version !== set ? s.resolved_api_version : "the newest version it does serve"}. Set it to auto.` : null;
  return [mismatch, mismatch ? null : using, served].filter(Boolean).join(" ") || null;
}

/** What the provisioner is doing, in one line, from what it last reported. */
export function provisionerLine(s: SlurmClusterView): { glyph: "on" | "half" | "off"; text: string; detail?: string } {
  if (!s.provisioner_running) {
    return {
      glyph: "off",
      text: s.provisioner_last_seen_secs == null ? "No provisioner has run yet, so nothing is launched" : `The provisioner stopped. It was last seen ${secsAgo(s.provisioner_last_seen_secs)}`,
      detail: `Saving here only stores the connection; the obleth-provisioner process launches the jobs. ${START_PROVISIONER}`,
    };
  }
  const failing = s.provisioner_tick_status === "error" && ((s.provisioner_held_secs ?? 0) > 60 || (s.provisioner_last_ok_secs ?? 0) > 60 || s.provisioner_last_ok_secs == null);
  if (failing) {
    return {
      glyph: "half",
      text: `The provisioner is running, but its passes are failing. Its last good pass was ${secsAgo(s.provisioner_last_ok_secs)}`,
      detail: `${s.provisioner_tick_detail ? `${s.provisioner_tick_detail.replace(/\.?$/, ".")} ` : ""}Replica states on Deployments are frozen until this clears. Test the connection below to see why.`,
    };
  }
  const version = s.provisioner_version ? ` · ${s.provisioner_version}${s.provisioner_git_sha ? ` ${s.provisioner_git_sha.slice(0, 7)}` : ""}` : "";
  return { glyph: "on", text: `Provisioner checked in ${secsAgo(s.provisioner_last_seen_secs)}${s.provisioner_tick_status === "idle" ? ", with nothing to do" : ""}${version}` };
}

/**
 * How obleth reaches one cluster's slurmrestd to launch models as jobs. `isNew`
 * is a cluster nobody has saved yet: the first save adds it under the name typed,
 * which none of the `taken` names may be.
 */
export function SlurmConnection({ settings, isNew = false, taken = [], replicas, onClose, onSaved }: { settings: SlurmClusterView; isNew?: boolean; taken?: string[]; replicas: number; onClose: () => void; onSaved: (name: string) => void }) {
  const { confirm, confirmElement } = useConfirm();
  const [removing, startRemove] = useTransition();
  const [removeError, setRemoveError] = useState<string | null>(null);
  // A cluster keeps its name while it's on: its jobs are tracked under it.
  const canRename = isNew || !settings.enabled;
  const [enabled, setEnabled] = useState(settings.enabled);
  const [aliases, setAliases] = useState<NodeAlias[]>(settings.node_aliases);
  const [tab, setTab] = useState<"connection" | "defaults">("connection");
  const cd = settings.cluster_defaults ?? { cache_dir: "", images_dir: "", log_dir: "", setup: "", images: {} };
  const [images, setImages] = useState<Record<string, string>>(cd.images ?? {});
  const [testing, startTest] = useTransition();
  const [health, setHealth] = useState<SlurmHealthView | null>(null);
  const [testError, setTestError] = useState<string | null>(null);
  const line = provisionerLine(settings);
  const token = tokenExpiry(settings);
  const versionLine = apiVersionLine(settings);
  const [saveWarnings, setSaveWarnings] = useState<string[]>([]);

  const save = useCallback(async (data: FormData): Promise<SaveResult> => {
    const body: UpdateSlurmSettings = {
      enabled: data.get("enabled") === "on",
      slurmrestd_url: String(data.get("url") ?? "").trim(),
      slurmrestd_api_version: String(data.get("api_version") ?? "").trim() || "auto",
      slurm_user: String(data.get("user") ?? "").trim(),
      node_aliases: (JSON.parse(String(data.get("aliases") || "[]")) as NodeAlias[]).map((a) => ({ host: a.host.trim(), ip: a.ip.trim() })).filter((a) => a.host || a.ip),
    };
    const jwt = cleanJwt(String(data.get("jwt") ?? ""));
    if (jwt) body.slurm_jwt = jwt;
    body.cluster_defaults = {
      cache_dir: String(data.get("cache_dir") ?? "").trim(),
      images_dir: String(data.get("images_dir") ?? "").trim(),
      log_dir: String(data.get("log_dir") ?? "").trim(),
      setup: String(data.get("setup") ?? ""),
      images: Object.fromEntries(Object.entries(JSON.parse(String(data.get("images") || "{}")) as Record<string, string>).map(([k, v]) => [k, v.trim()]).filter(([, v]) => v)),
    };
    const hf = String(data.get("hf_token") ?? "").trim();
    if (hf) body.hf_token = hf;
    else if (data.get("hf_clear") === "on") body.hf_token = "";
    if (body.enabled && (!body.slurmrestd_url || !body.slurm_user)) return { ok: false, error: "Slurm needs a slurmrestd URL and a user to turn on.", saved: [] };
    const name = String(data.get("name") ?? settings.name).trim().toLowerCase();
    if (!name) return { ok: false, error: "Give the cluster a name.", saved: [] };
    if (isNew && taken.includes(name)) return { ok: false, error: `There is already a cluster named ${name}.`, saved: [] };
    const res = isNew || name === settings.name ? await setSlurmClusterAction(name, body) : await setSlurmClusterAction(settings.name, body, name);
    if (!res.ok) return { ok: false, error: res.error, saved: [] };
    setHealth(null);
    setSaveWarnings(res.warnings ?? []);
    onSaved(res.name ?? name);
    return { ok: true };
  }, [isNew, onSaved, settings.name, taken]);

  const confirmSave = useCallback(async (data: FormData) => {
    if (settings.enabled && data.get("enabled") !== "on") {
      return confirm({
        title: `Turn ${settings.name} off?`,
        description: `obleth stops launching and replacing jobs on this cluster.${replicas ? ` ${replicas === 1 ? "The job running now keeps its node and keeps using the account until its walltime ends, and its state on Deployments stops updating. To release it, pause its deployment first and wait for the job to stop." : `The ${replicas} jobs running now keep their nodes and keep using the account until their walltime ends, and their state on Deployments stops updating. To release them, pause those deployments first and wait for their jobs to stop.`}` : ""}`,
        confirmLabel: "Turn off",
      });
    }
    return true;
  }, [confirm, replicas, settings.enabled, settings.name]);

  const sectionOf = useCallback((n: string) => (FIELDS.includes(n) ? "slurm" : null), []);
  const labelOf = useCallback((n: string) => LABELS[n] ?? n, []);

  async function remove() {
    const ok = await confirm({ title: `Remove ${settings.name}?`, description: "obleth forgets this cluster's address, token and defaults. No deployment uses it.", confirmLabel: "Remove" });
    if (!ok) return;
    setRemoveError(null);
    startRemove(async () => {
      const res = await deleteSlurmClusterAction(settings.name);
      if (!res.ok) return setRemoveError(res.error);
      onSaved(settings.name);
      onClose();
    });
  }

  function test() {
    setHealth(null);
    setTestError(null);
    startTest(async () => {
      const res = await testSlurmConnectionAction(settings.name);
      if (res.ok) setHealth(res.health ?? null);
      else setTestError(res.error);
    });
  }

  return (
    <>
      {confirmElement}
      <Sheet open onClose={onClose} title={isNew ? "Add a Slurm cluster" : `Slurm connection: ${settings.name}`} width="w-[min(620px,100vw)]" description="How obleth reaches slurmrestd to launch models as jobs, keep them at a replica count, and route to them once healthy.">
        <div className="flex flex-col gap-3 px-6 pb-4">
          {settings.enabled && (
            <div className="flex flex-col gap-1 rounded-lg border border-border px-3 py-2.5 text-[12.5px]">
              <span className="flex items-center gap-2 font-medium"><StatusDot glyph={line.glyph} className="h-[7px] w-[7px]" />{line.text}</span>
              {line.detail && <span className="text-secondary-foreground">{line.detail}</span>}
            </div>
          )}
          <div className="flex flex-wrap items-center gap-3">
            <Button type="button" variant="outline" size="sm" disabled={testing || !settings.slurmrestd_url} onClick={test}>{testing ? "Testing…" : "Test the connection"}</Button>
            <span className="text-xs text-muted-foreground">{settings.slurmrestd_url ? "Uses what's saved." : "Save a URL first."}</span>
            {!isNew && settings.deployments === 0 && !settings.enabled && (
              <button type="button" onClick={() => void remove()} disabled={removing} className="ml-auto text-xs text-muted-foreground underline underline-offset-[3px] hover:text-foreground">{removing ? "Removing…" : "Remove this cluster"}</button>
            )}
          </div>
          {removeError && <Notice strong onDismiss={() => setRemoveError(null)}>{removeError}</Notice>}
          {testError && <Notice strong onDismiss={() => setTestError(null)}>{testError}</Notice>}
          {health && <HealthResult health={health} />}
          {saveWarnings.map((w) => <Notice key={w} strong onDismiss={() => setSaveWarnings((x) => x.filter((y) => y !== w))}>{w}</Notice>)}
          {settings.enabled && (settings.provisioner_warnings ?? []).map((w) => (
            <p key={w} role="status" className="rounded-md border border-foreground/60 px-2.5 py-1.5 text-[12.5px] font-medium">{w}</p>
          ))}
        </div>

        <SettingsForm id="slurm" sectionOf={sectionOf} labelOf={labelOf} save={save} confirmSave={confirmSave} bar="panel" ariaLabel="Slurm connection">
          <Tabs label="Slurm settings" value={tab} onChange={setTab} className="px-6" tabs={[{ value: "connection", label: "Connection" }, { value: "defaults", label: "Cluster defaults" }]} />
          {/* Both tabs stay in the form (hidden, not unmounted) so one save covers them. */}
          <div hidden={tab !== "connection"}>
          <Setting label="Name" hint={canRename ? "What deployments call this cluster. Letters, digits, - and _." : "What deployments call this cluster. Turn the cluster off to rename it."} fields={["name"]} className="px-6">
            <TextField name="name" label="Cluster name" defaultValue={settings.name} placeholder="default" autoComplete="off" mono className="w-56" readOnly={!canRename} />
          </Setting>
          <Setting label="Slurm" hint="On, models with a deployment on this cluster are launched and kept running." fields={["enabled"]} was={{ field: "enabled", checkbox: true }} className="px-6">
            <Switch name="enabled" label="Launch models on this cluster" checked={enabled} onChange={setEnabled} />
            {!enabled && settings.enabled && <span className="text-xs font-medium">Running jobs keep their nodes; nothing new is launched or replaced.</span>}
          </Setting>
          <Setting label="slurmrestd" hint="The REST daemon's address, and the API version obleth speaks to it. Leave the version on auto unless you need a particular one; obleth supports v0.0.40 to v0.0.45." fields={["url", "api_version"]} className="px-6">
            <div className="flex flex-wrap items-center gap-2">
              <TextField name="url" label="slurmrestd URL" type="url" defaultValue={settings.slurmrestd_url} placeholder="http://slurm:6820" mono className="min-w-0 flex-1" />
              <TextField name="api_version" label="API version" defaultValue={settings.slurmrestd_api_version || "auto"} placeholder="auto" mono className="w-28" />
            </div>
            {versionLine && <span className="text-xs text-secondary-foreground">{versionLine}</span>}
          </Setting>
          <Setting label="Sign-in" hint={`${settings.jwt_set ? `A JWT ending ${settings.jwt_last4 ?? "····"} is set. Paste a new one to replace it, or when you move slurmrestd to another server; it's never shown.` : "The user jobs run as, and a slurmrestd JWT for it."} A token made with plain scontrol token expires in 30 minutes, so make one that lasts: run ${MINT_TOKEN} as the Slurm user and paste what it prints.`} fields={["user", "jwt"]} className="px-6">
            <div className="flex flex-wrap items-center gap-2">
              <TextField name="user" label="Slurm user" defaultValue={settings.slurm_user} placeholder="obleth" autoComplete="off" mono className="w-40" />
              <TextField name="jwt" label="Slurm JWT" type="password" autoComplete="new-password" defaultValue="" placeholder={settings.jwt_set ? `•••• ${settings.jwt_last4 ?? ""} (set)` : "Paste the JWT"} mono className="min-w-0 flex-1" />
            </div>
            {token && <span className={cn("text-xs", token.attention ? "font-medium text-foreground" : "text-secondary-foreground")}>{token.text}{token.attention ? ` Mint a new token with ${MINT_TOKEN} and paste it here.` : ""}</span>}
            {settings.jwt_set && settings.jwt_user && settings.slurm_user && settings.jwt_user !== settings.slurm_user && <span className="text-xs font-medium">The token is for {settings.jwt_user}, but the Slurm user here is {settings.slurm_user}. Jobs run as the token&apos;s user.</span>}
            {settings.stored_encrypted === false && <span className="text-xs text-secondary-foreground">Tokens are stored in plaintext because the gateway has no encryption key. Set OBLETH_ENCRYPTION_KEY on the gateway to store them encrypted.</span>}
          </Setting>
          <Setting label="Node addresses" hint="Only if obleth's pods can't resolve node names: map each to an IP, and replicas are reached by IP instead of DNS." fields={["aliases"]} className="px-6">
            <input type="hidden" name="aliases" value={JSON.stringify(aliases)} />
            {aliases.map((a, i) => (
              <div key={i} className="flex items-center gap-2">
                <input aria-label="Node name" value={a.host} onChange={(e) => setAliases((x) => x.map((y, j) => (j === i ? { ...y, host: e.target.value } : y)))} placeholder="node001" autoComplete="off" className="h-9 min-w-0 flex-1 rounded-md border border-input bg-background px-3 font-mono text-[12.5px]" />
                <span className="text-muted-foreground">→</span>
                <input aria-label="IP address" value={a.ip} onChange={(e) => setAliases((x) => x.map((y, j) => (j === i ? { ...y, ip: e.target.value } : y)))} placeholder="10.0.0.25" autoComplete="off" className="h-9 w-36 rounded-md border border-input bg-background px-3 font-mono text-[12.5px]" />
                <button type="button" onClick={() => setAliases((x) => x.filter((_, j) => j !== i))} aria-label={`Remove ${a.host || "this address"}`} className="text-xs text-muted-foreground underline underline-offset-[3px] hover:text-foreground">Remove</button>
              </div>
            ))}
            <button type="button" onClick={() => setAliases((x) => [...x, { host: "", ip: "" }])} className="self-start text-[12.5px] text-secondary-foreground underline underline-offset-[3px] hover:text-foreground">{aliases.length ? "Add another" : "Add a node address"}</button>
          </Setting>
          </div>
          <div hidden={tab !== "defaults"}>
          <p className="px-6 pb-2 pt-3.5 text-[12.5px] leading-relaxed text-muted-foreground">Recipes fill these in as {"{{cluster.cache}}"}, {"{{cluster.image.vllm}}"} and so on, so no recipe names a path on this cluster. Each launch copies them into its job script, so a change here affects only new launches; deployments already launched keep what they launched with until you edit their script.</p>
          <Setting label="Weight cache" hint="Where models are downloaded (HF_HOME). Shared, fast storage the nodes can all reach." fields={["cache_dir"]} className="px-6">
            <TextField name="cache_dir" label="Weight cache" defaultValue={cd.cache_dir} placeholder="/scratch/obleth/hf-cache" mono />
          </Setting>
          <Setting label="Container images" hint="The folder of .sif files, and the image each engine runs from. A name is looked up in the folder; a full path is used as is." fields={["images_dir", "images"]} className="px-6">
            <TextField name="images_dir" label="Images folder" defaultValue={cd.images_dir} placeholder="/scratch/obleth/images" mono />
            <input type="hidden" name="images" value={JSON.stringify(images)} />
            <div className="grid grid-cols-[84px_minmax(0,1fr)] items-center gap-x-3 gap-y-2 text-[12.5px]">
              {ENGINES.map((e) => (
                <label key={e.id} className="contents"><span className="text-secondary-foreground">{e.label}</span><input aria-label={`${e.label} image`} value={images[e.id] ?? ""} onChange={(ev) => setImages((x) => ({ ...x, [e.id]: ev.target.value }))} placeholder={e.placeholder} autoComplete="off" className="h-9 min-w-0 rounded-md border border-input bg-background px-3 font-mono text-[12.5px]" /></label>
              ))}
            </div>
            <span className="text-xs text-muted-foreground">An image only runs on one kind of CPU. If some partitions are Arm (Grace Hopper) and others x86, keep one image of each and put <code className="font-mono">$(uname -m)</code> in the name, such as <code className="font-mono">vllm-$(uname -m).sif</code>: each job then runs vllm-x86_64.sif or vllm-aarch64.sif to match its node. <code className="font-mono">apptainer pull --arch arm64</code> fetches the Arm image from any node. A recipe says which engine version it needs.</span>
          </Setting>
          <Setting label="Job logs" hint="The folder Slurm writes each job's output to, unless a deployment sets its own. Slurm doesn't create this folder. Create it first and make sure the Slurm user can write to it, or jobs fail before they start. Use a full path on storage the login nodes can read." fields={["log_dir"]} className="px-6">
            <TextField name="log_dir" label="Job logs" defaultValue={cd.log_dir} placeholder="Empty: the job's working folder, /tmp on the node" mono />
          </Setting>
          <Setting label="Load before launch" hint="Lines run at the top of every job, such as module loads." fields={["setup"]} className="px-6">
            <textarea name="setup" aria-label="Load before launch" defaultValue={cd.setup} rows={3} spellCheck={false} placeholder="module load apptainer" className="w-full rounded-md border border-input bg-background px-3 py-2 font-mono text-[12.5px]" />
          </Setting>
          <Setting label="Hugging Face token" hint={settings.hf_token_set ? `A token ending ${settings.hf_token_last4 ?? "····"} is set. Every job gets it as HF_TOKEN, for gated models; it's never in a script or shown. Enter it again when you move slurmrestd to another server.` : `For gated models. Every job gets it as HF_TOKEN; it's ${settings.stored_encrypted === false ? "stored in plaintext (the gateway has no encryption key)" : "stored encrypted"} and never shown.`} fields={["hf_token", "hf_clear"]} className="px-6">
            <TextField name="hf_token" label="Hugging Face token" type="password" autoComplete="new-password" defaultValue="" placeholder={settings.hf_token_set ? `•••• ${settings.hf_token_last4 ?? ""} (set)` : "hf_…"} mono />
            {settings.hf_token_set && <label className="flex items-center gap-2 text-[12.5px] text-secondary-foreground"><input type="checkbox" name="hf_clear" className="h-4 w-4 accent-foreground" />Remove the stored token</label>}
          </Setting>
          </div>
        </SettingsForm>
      </Sheet>
    </>
  );
}

/** What Test the connection found: each check, then every problem as a sentence. */
function HealthResult({ health }: { health: SlurmHealthView }) {
  const jwt = health.jwt;
  const Bad = ({ children }: { children: string }) => <span className="rounded-full bg-foreground px-1.5 text-[10.5px] font-semibold text-background">{children}</span>;
  const Ok = () => <StatusDot glyph="on" className="h-[7px] w-[7px]" />;
  const ping = health.ping;
  const pingText = ping.ok
    ? `answered in ${ping.latency_ms} ms${health.slurmctld ? `; slurmctld is ${health.slurmctld === "UP" ? "up" : "down"}` : ""}${health.slurm_release ? `; Slurm ${health.slurm_release}` : ""}`
    : ping.error ?? (ping.status_code ? `slurmrestd answered ${ping.status_code}` : "no answer");
  return (
    <div className="flex flex-col gap-1.5 rounded-lg border border-border px-3 py-2.5 text-[12.5px]">
      <span className="flex items-center gap-2">
        {ping.ok ? <Ok /> : <Bad>failed</Bad>}
        <span className="font-medium">slurmrestd</span>
        <span className="text-muted-foreground">{pingText}</span>
      </span>
      {health.api && (
        <span className="flex items-center gap-2">
          {health.api.ok ? <Ok /> : <Bad>failed</Bad>}
          <span className="font-medium">API version</span>
          <span className="text-muted-foreground">
            {health.api.error ?? `${health.api.configured === "auto" || !health.api.configured ? "auto, " : `${health.api.configured}, `}using ${health.api.resolved ?? "none"}`}
            {health.api.available.length ? `; slurmrestd serves ${health.api.available.join(", ")}` : ""}
          </span>
        </span>
      )}
      {health.auth && (
        <span className="flex items-center gap-2">
          {health.auth.ok ? <Ok /> : <Bad>rejected</Bad>}
          <span className="font-medium">Sign-in</span>
          <span className="text-muted-foreground">{health.auth.ok ? "slurmrestd accepted the token" : health.auth.error ?? "slurmrestd rejected the token"}</span>
        </span>
      )}
      <span className="flex items-center gap-2">
        {jwt && jwt.set && !jwt.expired ? <Ok /> : <Bad>{jwt?.set ? "expired" : "missing"}</Bad>}
        <span className="font-medium">JWT</span>
        <span className="text-muted-foreground">
          {!jwt?.set ? "not set" : jwt.expires_at ? `${jwt.expired ? "expired" : "expires"} ${dateTime(jwt.expires_at)}` : "valid, no expiry"}
        </span>
      </span>
      {!!health.problems?.length && (
        <ul className="mt-1 flex list-disc flex-col gap-1 pl-5 font-medium text-foreground">
          {health.problems.map((p) => <li key={p}>{p}</li>)}
        </ul>
      )}
      {health.problems && health.problems.length === 0 && <span className="text-secondary-foreground">No problems found.</span>}
    </div>
  );
}
