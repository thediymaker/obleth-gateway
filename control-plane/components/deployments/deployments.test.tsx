// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { launchRecipeAction, retryDeploymentAction, rollDeploymentAction, setModelStatusAction, setDeploymentEnabledAction, setDeploymentReplicasAction, setSlurmClusterAction, testSlurmConnectionAction } from "@/app/actions";
import { DeploymentsList } from "./deployments-list";
import { ManagedPage } from "./managed-page";
import { NewDeployment } from "./new-deployment";
import type { RecipeCard } from "@/components/recipes/recipe-card";
import type { DeploymentData, DeploymentsData } from "@/lib/deployments-data";
import type { ManagedModelSpec, ModelReplica, ModelRoute, SlurmClusterView } from "@/lib/obleth";

vi.mock("@/app/actions", () => ({
  launchRecipeAction: vi.fn(async () => ({ ok: true, name: "glm-own" })),
  saveRecipeFromFormAction: vi.fn(async () => ({ ok: true, id: "r1" })),
  lookupHfModelAction: vi.fn(async () => ({ ok: false, error: "offline" })),
  setDeploymentEnabledAction: vi.fn(async () => ({ ok: true })),
  setDeploymentReplicasAction: vi.fn(async () => ({ ok: true })),
  saveDeploymentSettingsAction: vi.fn(async () => ({ ok: true })),
  saveRecipeFromDeploymentAction: vi.fn(async () => ({ ok: true, id: "r1" })),
  removeDeploymentAction: vi.fn(async () => ({ ok: true })),
  restartReplicaAction: vi.fn(async () => ({ ok: true })),
  retryDeploymentAction: vi.fn(async () => ({ ok: true })),
  rollDeploymentAction: vi.fn(async () => ({ ok: true })),
  setModelStatusAction: vi.fn(async () => ({ ok: true })),
  deleteTemplateAction: vi.fn(async () => ({ ok: true })),
  saveTemplateAction: vi.fn(async () => ({ ok: true })),
  setSlurmClusterAction: vi.fn(async () => ({ ok: true })),
  deleteSlurmClusterAction: vi.fn(async () => ({ ok: true })),
  testSlurmConnectionAction: vi.fn(async () => ({ ok: true })),
}));
const push = vi.fn();
vi.mock("next/navigation", () => ({ useRouter: () => ({ refresh: vi.fn(), push, replace: vi.fn() }), usePathname: () => "/deployments" }));

const model = (over: Partial<ModelRoute>): ModelRoute => ({ id: "m1", model_name: "glm-5.2", model_type: "chat", enabled: true, capacity_source: "endpoints", max_in_flight: 8, aliases: [], ...over }) as unknown as ModelRoute;
const spec = (over: Partial<ManagedModelSpec> = {}): ManagedModelSpec => ({
  model_id: "m1", enabled: true, partition: "gh200", gres: "gpu:1", nodes: 1, constraints: null, exclude: null, account: null, qos: null,
  time_limit: "1-00:00:00", cpus_per_task: 72, mem: "560G", image: "", preamble: "", log_output_dir: "logs", launch_command: "", script_body: "llama-server",
  serving_port: 8000, health_path: "/health", min_replicas: 1, target_replicas: 2, max_job_failures: 3, launcher_spec: { name: "Deploy llama.cpp" }, created_at: "", updated_at: "", ...over,
});
const replica = (over: Partial<ModelReplica>): ModelReplica => ({ id: Math.random().toString(36).slice(2), model_id: "m1", slurm_job_id: "42", nodes: "gh-007", endpoint_id: null, state: "pending", last_message: null, created_at: new Date(Date.now() - 60_000).toISOString(), updated_at: new Date().toISOString(), ...over });

const clusterView = (over: Partial<SlurmClusterView>): SlurmClusterView => ({ name: "default", deployments: 1, enabled: true, provisioner_running: true, provisioner_last_seen_secs: 4, ...over }) as SlurmClusterView;

function data(over: Partial<DeploymentsData> = {}): DeploymentsData {
  return {
    models: [model({}), model({ id: "m2", model_name: "glm-5-3-flash", capacity_source: "kubernetes" }), model({ id: "m3", model_name: "static-proxy" })],
    specs: [spec()],
    replicas: [replica({ state: "healthy" }), replica({ last_message: "PENDING — Resources" })],
    discovery: { enabled: true, interval_secs: 15, namespaces: ["aibrix-system-llm"], default_service: "", replicas: 3, models: [{ model_id: "m2", model_name: "glm-5-3-flash", enabled: true, static_max_in_flight: null, enforced_max_in_flight: 160, cluster_in_flight: 38, in_flight: 38, status: { model_name: "glm-5-3-flash", source: "kubernetes", namespaces: [], namespace: "aibrix-system-llm", service: "glm-5-3-flash", ready_replicas: 0, per_replica_max_in_flight: 16, per_replica_source: "configured", headroom: 1, derived_max_in_flight: 0, effective_max_in_flight: 0, state: "discovered", last_refresh: null, last_success: null, reason: null } }] },
    clusters: [clusterView({})],
    ...over,
  };
}

/** One deployment's page data, from the same fixtures as the fleet. */
function one(over: Partial<DeploymentsData> = {}, id = "m1"): DeploymentData {
  const d = data(over);
  return { model: d.models.find((m) => m.id === id)!, spec: d.specs.find((s) => s.model_id === id) ?? null, replicas: d.replicas.filter((r) => r.model_id === id), discovery: d.discovery, slurm: d.clusters?.[0] ?? null, failed: d.failed };
}

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
  Object.assign(globalThis, {
    IS_REACT_ACT_ENVIRONMENT: true,
    // jsdom has no IntersectionObserver; the section list only uses it to highlight.
    IntersectionObserver: class { observe() {} unobserve() {} disconnect() {} },
  });
  vi.mocked(launchRecipeAction).mockClear();
  vi.mocked(setDeploymentEnabledAction).mockClear();
  vi.mocked(setDeploymentReplicasAction).mockClear();
  vi.mocked(setSlurmClusterAction).mockClear();
  push.mockClear();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

async function render(node: React.ReactNode) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, enabled: false } } });
  await act(async () => root.render(<QueryClientProvider client={client}>{node}</QueryClientProvider>));
  return client;
}
const button = (text: string) => {
  const b = [...document.querySelectorAll<HTMLButtonElement>("button")].find((x) => x.textContent?.trim() === text || x.getAttribute("aria-label") === text);
  if (!b) throw new Error(`Missing button: ${text}`);
  return b;
};
async function type(el: HTMLInputElement, value: string) {
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

describe("the Deployments list", () => {
  it("lists launched and watched models, and filters to the ones that need you", async () => {
    await render(<DeploymentsList initial={data()} recipes={[]} tab="deployments" />);
    const table = host.querySelector('table[aria-label="Deployments"]')!;
    expect(table.textContent).toContain("glm-5.2");
    expect(table.textContent).toContain("glm-5-3-flash");
    expect(table.textContent).not.toContain("static-proxy");
    expect(table.textContent).toContain("1 queued: Resources");
    expect(host.textContent).toContain("1 on Kubernetes, 0 replicas ready · 1 on Slurm · 1 needs you");
    await act(async () => button("Needs you 1").click());
    expect(table.textContent).not.toContain("glm-5.2");
    expect(table.textContent).toContain("No replicas ready");
  });

  it("polls the 24 h request counts on their own, once a minute", async () => {
    const client = await render(<DeploymentsList initial={data()} tab="deployments" />);
    const fleet = client.getQueryCache().find({ queryKey: ["deployments"] })!;
    const requests = client.getQueryCache().find({ queryKey: ["deployment-requests"] })!;
    expect((fleet.options as { refetchInterval?: number }).refetchInterval).toBe(15_000);
    expect((requests.options as { refetchInterval?: number }).refetchInterval).toBe(60_000);
    // Until the counts arrive the column says so rather than showing 0.
    const table = host.querySelector('table[aria-label="Deployments"]')!;
    expect(table.textContent).toContain("—");
    await act(async () => {
      client.setQueryData(["deployment-requests"], { "glm-5-3-flash": 16039 });
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(table.textContent).toContain("16K");
  });

  it("loads the recipes only when the Recipes tab is opened", async () => {
    const card: RecipeCard = { id: "glm", valid: true, name: "GLM on llama.cpp", warnings: [], source: "file" };
    const fetch = vi.fn(async () => new Response(JSON.stringify([card]), { status: 200, headers: { "content-type": "application/json" } }));
    vi.stubGlobal("fetch", fetch);
    try {
      await render(<DeploymentsList initial={data()} tab="deployments" />);
      expect(fetch).not.toHaveBeenCalled();
      await act(async () => {
        button("Recipes").click();
        for (let i = 0; i < 5; i++) await new Promise((r) => setTimeout(r, 0));
      });
      expect(fetch).toHaveBeenCalledWith("/api/live/deployments/recipes", undefined);
      expect(host.textContent).toContain("GLM on llama.cpp");
      expect(host.textContent).toContain("Recipes · 1");
    } finally {
      vi.unstubAllGlobals();
    }
  });
});

describe("the Slurm connection", () => {
  const slurm = {
    name: "default", deployments: 1, enabled: true, slurmrestd_url: "http://slurm:6820", slurmrestd_api_version: "v0.0.40", slurm_user: "obleth", jwt_set: true, jwt_last4: "a1b2",
    node_aliases: [{ host: "gh-007", ip: "10.0.0.7" }], provisioner_running: true, provisioner_last_seen_secs: 4, provisioner_tick_status: "ok",
  } as SlurmClusterView;

  it("keeps the stored JWT unless a new one is typed, and sends the whole connection", async () => {
    await render(<DeploymentsList initial={data({ clusters: [slurm] })} recipes={[]} tab="deployments" slurmSheet="1" />);
    const sheet = document.querySelector('[role="dialog"][aria-label="Slurm connection: default"]')!;
    expect(sheet.textContent).toContain("A JWT ending a1b2 is set");
    expect(sheet.textContent).toContain("Provisioner checked in just now");
    await type(sheet.querySelector<HTMLInputElement>('input[name="user"]')!, "svc-obleth");
    await act(async () => { await new Promise((r) => requestAnimationFrame(r)); });
    await act(async () => button("Save changes").click());
    expect(setSlurmClusterAction).toHaveBeenCalledWith("default", { enabled: true, slurmrestd_url: "http://slurm:6820", slurmrestd_api_version: "v0.0.40", slurm_user: "svc-obleth", node_aliases: [{ host: "gh-007", ip: "10.0.0.7" }], cluster_defaults: { cache_dir: "", images_dir: "", log_dir: "", setup: "", images: {} } });
  });

  it("saves cluster defaults with the connection, and never sends an untouched token", async () => {
    const withDefaults = { ...slurm, cluster_defaults: { cache_dir: "/scratch/hf", images_dir: "/scratch/images", log_dir: "", setup: "", images: { vllm: "vllm.sif" } }, hf_token_set: true, hf_token_last4: "9f3c" } as SlurmClusterView;
    await render(<DeploymentsList initial={data({ clusters: [withDefaults] })} recipes={[]} tab="deployments" slurmSheet="1" />);
    await act(async () => button("Cluster defaults").click());
    const sheet = document.querySelector('[role="dialog"][aria-label="Slurm connection: default"]')!;
    expect(sheet.textContent).toContain("A token ending 9f3c is set");
    await type(sheet.querySelector<HTMLInputElement>('input[aria-label="Ollama image"]')!, "ollama.sif");
    await act(async () => { await new Promise((r) => requestAnimationFrame(r)); });
    await act(async () => button("Save changes").click());
    const body = vi.mocked(setSlurmClusterAction).mock.calls[0][1];
    expect(body.cluster_defaults).toEqual({ cache_dir: "/scratch/hf", images_dir: "/scratch/images", log_dir: "", setup: "", images: { vllm: "vllm.sif", ollama: "ollama.sif" } });
    expect(body).not.toHaveProperty("hf_token");
  });

  it("asks before turning Slurm off while jobs run", async () => {
    await render(<DeploymentsList initial={data({ clusters: [slurm] })} recipes={[]} tab="deployments" slurmSheet="1" />);
    const off = document.querySelector<HTMLInputElement>('[role="dialog"] input[name="enabled"]')!;
    await act(async () => off.click());
    await act(async () => { await new Promise((r) => requestAnimationFrame(r)); });
    await act(async () => button("Save changes").click());
    expect(document.body.textContent).toContain("Turn default off?");
    expect(setSlurmClusterAction).not.toHaveBeenCalled();
    await act(async () => button("Turn off").click());
    expect(setSlurmClusterAction).toHaveBeenCalledWith("default", expect.objectContaining({ enabled: false }));
  });
});

describe("several Slurm clusters", () => {
  const two = () => data({
    clusters: [clusterView({}), clusterView({ name: "spare", deployments: 0, enabled: false, slurmrestd_url: "http://spare:6820", node_aliases: [] })],
    specs: [spec({ cluster: "default" })],
  });

  it("shows each cluster with its own replicas and connection", async () => {
    await render(<DeploymentsList initial={two()} recipes={[]} tab="deployments" />);
    const main = document.querySelector('section[aria-label="Slurm cluster default"]')!;
    const spare = document.querySelector('section[aria-label="Slurm cluster spare"]')!;
    expect(main.textContent).toContain("1 of 2 replicas serving");
    expect(spare.textContent).toContain("This cluster is turned off");
    await act(async () => [...spare.querySelectorAll("button")].find((b) => b.textContent === "Slurm connection")!.click());
    expect(document.querySelector('[role="dialog"][aria-label="Slurm connection: spare"]')).not.toBeNull();
    // Off and unused, so it can be renamed or removed.
    expect(document.querySelector<HTMLInputElement>('[role="dialog"] input[name="name"]')!.readOnly).toBe(false);
    expect(document.querySelector('[role="dialog"]')!.textContent).toContain("Remove this cluster");
  });

  it("renames a cluster that is off", async () => {
    await render(<DeploymentsList initial={two()} recipes={[]} tab="deployments" slurmSheet="spare" />);
    const sheet = document.querySelector('[role="dialog"][aria-label="Slurm connection: spare"]')!;
    await type(sheet.querySelector<HTMLInputElement>('input[name="name"]')!, "Burst");
    await act(async () => { await new Promise((r) => requestAnimationFrame(r)); });
    await act(async () => button("Save changes").click());
    expect(setSlurmClusterAction).toHaveBeenCalledWith("spare", expect.objectContaining({ slurmrestd_url: "http://spare:6820" }), "burst");
  });

  it("won't add a cluster under a name another has", async () => {
    await render(<DeploymentsList initial={two()} recipes={[]} tab="deployments" />);
    await act(async () => button("Add Slurm cluster").click());
    const sheet = document.querySelector('[role="dialog"][aria-label="Add a Slurm cluster"]')!;
    expect(sheet.querySelector<HTMLInputElement>('input[name="name"]')!.value).toBe("cluster-2");
    await type(sheet.querySelector<HTMLInputElement>('input[name="name"]')!, "spare");
    await act(async () => { await new Promise((r) => requestAnimationFrame(r)); });
    await act(async () => button("Save changes").click());
    expect(document.body.textContent).toContain("There is already a cluster named spare.");
    expect(setSlurmClusterAction).not.toHaveBeenCalled();
  });
});

describe("what the Slurm connection reports", () => {
  it("shows the API version, the token's user and expiry, plaintext storage, and test problems as sentences", async () => {
    const slurm = {
      name: "default", deployments: 1, enabled: true, slurmrestd_url: "http://slurm:6820", slurmrestd_api_version: "auto", slurm_user: "obleth", jwt_set: true, jwt_last4: "a1b2", node_aliases: [],
      provisioner_running: true, provisioner_last_seen_secs: 4, provisioner_tick_status: "ok", resolved_api_version: "v0.0.44", available_api_versions: ["v0.0.42", "v0.0.43", "v0.0.44"],
      jwt_user: "obleth", jwt_expires_in_secs: 1200, stored_encrypted: false, provisioner_warnings: ["2 cancels failed: timeout"],
    } as unknown as SlurmClusterView;
    vi.mocked(testSlurmConnectionAction).mockResolvedValueOnce({ ok: true, health: { jwt: { set: true, expired: false, expires_at: null }, ping: { ok: false, status_code: 404, latency_ms: 3, error: null }, problems: ["slurmrestd doesn't serve v0.0.40. Set API version to auto."] } } as never);
    await render(<DeploymentsList initial={data({ clusters: [slurm] })} recipes={[]} tab="deployments" slurmSheet="1" />);
    const sheet = document.querySelector('[role="dialog"][aria-label="Slurm connection: default"]')!;
    expect(sheet.textContent).toContain("Automatic picked v0.0.44. slurmrestd serves v0.0.42, v0.0.43, v0.0.44.");
    expect(sheet.textContent).toContain("The Slurm token for obleth expires in 20 minutes");
    expect(sheet.textContent).toContain("Mint a new token with scontrol token lifespan=2592000 and paste it here.");
    expect(sheet.textContent).toContain("stored in plaintext");
    expect(sheet.textContent).toContain("2 cancels failed: timeout");
    await act(async () => button("Test the connection").click());
    expect(sheet.textContent).toContain("slurmrestd answered 404");
    expect(sheet.textContent).toContain("slurmrestd doesn't serve v0.0.40. Set API version to auto.");
  });
});

describe("a Slurm deployment's page", () => {
  it("keeps an unsaved edit across its polls, and shows the live load", async () => {
    const client = await render(<ManagedPage modelId="m1" initial={one()} changes={[]} />);
    const port = () => host.querySelector<HTMLInputElement>('input[name="slurm_serving_port"]')!;
    await type(port(), "9000");
    await act(async () => {
      await new Promise((r) => requestAnimationFrame(() => r(null)));
      client.setQueryData(["deployment", "m1"], one({ replicas: [replica({ state: "healthy", last_message: "RUNNING" })] }));
      client.setQueryData(["fairshare-live"], { model_in_flight: { "glm-5.2": 6 }, model_queued: {}, pools: [] });
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(port().value).toBe("9000");
    expect(host.querySelector('[aria-label="Unsaved changes"]')).not.toBeNull();
    expect(host.textContent).toContain("6 of 8");
  });

  it("polls its own deployment, not the fleet", async () => {
    const client = await render(<ManagedPage modelId="m1" initial={one()} changes={[]} />);
    expect(client.getQueryCache().find({ queryKey: ["deployments"] })).toBeUndefined();
    const own = client.getQueryCache().find({ queryKey: ["deployment", "m1"] })!;
    expect((own.options as { refetchInterval?: number }).refetchInterval).toBe(10_000);
  });

  it("scales and pauses through the spec", async () => {
    await render(<ManagedPage modelId="m1" initial={one()} changes={[]} />);
    expect(host.textContent).toContain("Slurm says Resources");
    await act(async () => button("One more replica").click());
    expect(setDeploymentReplicasAction).toHaveBeenCalledWith("m1", 3);
  });

  it("moves #SBATCH lines from the script into Placement, where Slurm reads them", async () => {
    const script = ["#!/bin/bash -l", "#SBATCH --gres=gpu:1", "#SBATCH --cpus-per-task=72", "#SBATCH --mem=500G", "#SBATCH --exclusive", "set -euo pipefail", "vllm serve m"].join("\n");
    await render(<ManagedPage modelId="m1" initial={one({ specs: [spec({ script_body: script })] })} changes={[]} />);
    const notice = () => [...host.querySelectorAll('[role="status"]')].find((x) => x.textContent?.includes("#SBATCH"));
    expect(notice()?.textContent).toContain("Slurm doesn't read these 4 #SBATCH lines");
    expect(notice()?.textContent).toContain("Placement's memory is 560G; this would make it 500G.");
    expect(notice()?.textContent).toContain("Placement's GPUs is the same.");
    expect(host.textContent).toContain("Each replica asks Slurm for 1 node with 1 GPU, 72 CPUs and 560 GB of memory.");
    await act(async () => button("Move them to Placement").click());
    expect(host.querySelector<HTMLTextAreaElement>('textarea[name="slurm_script_body"]')!.value).toBe(["#!/bin/bash -l", "set -euo pipefail", "vllm serve m"].join("\n"));
    expect(host.querySelector<HTMLInputElement>('input[name="slurm_mem"]')!.value).toBe("500G");
    expect(notice()).toBeUndefined();
    expect(host.textContent).toContain("Each replica asks Slurm for 1 node with 1 GPU, 72 CPUs and 500 GB of memory.");
  });

  it("labels what each node gets", async () => {
    await render(<ManagedPage modelId="m1" initial={one()} changes={[]} />);
    const row = host.querySelector("#set-resources")!;
    expect(row.textContent).toContain("On its node");
    for (const label of ["GPUs", "CPUs", "Memory"]) expect([...row.querySelectorAll("label")].some((l) => l.textContent?.startsWith(label))).toBe(true);
    expect(host.querySelector("#set-nodes")?.textContent).toContain("Nodes per replica");
  });

  it("says why it stopped after failed launches", async () => {
    const lost = [1, 2, 3].map(() => replica({ state: "lost", last_message: "FAILED — NonZeroExitCode" }));
    await render(<ManagedPage modelId="m1" initial={one({ replicas: lost })} changes={[]} />);
    const why = host.querySelector('[aria-label="Why it stopped"]')!;
    expect(why.textContent).toContain("3 jobs ended in the last 15 minutes, which reached the limit of 3");
    expect(why.textContent).toContain("FAILED — NonZeroExitCode");
    expect(why.textContent).toContain("Job 42's output is in logs, in the file ending -42.out");
  });

  it("says a job's output stayed on its node when Job logs isn't set", async () => {
    const lost = [1, 2, 3].map(() => replica({ state: "lost", last_message: "FAILED — NonZeroExitCode" }));
    await render(<ManagedPage modelId="m1" initial={one({ specs: [spec({ log_output_dir: "" })], replicas: lost })} changes={[]} />);
    expect(host.querySelector('[aria-label="Why it stopped"]')!.textContent).toContain("Job logs isn't set, so job 42's output went to /tmp on gh-007.");
    expect(host.querySelector<HTMLInputElement>('input[name="slurm_log_output_dir"]')!.value).toBe("");
  });
});

describe("what a deployment's page reports from a newer gateway", () => {
  const newer = (over: Partial<ManagedModelSpec> = {}) => spec({ startup_timeout_mins: 60, handoff_mins: 15, paused_reason: null, paused_until: null, ...over });

  it("says when launches are paused and offers Try again", async () => {
    const until = new Date(Date.now() + 30 * 60_000).toISOString();
    await render(<ManagedPage modelId="m1" initial={one({ specs: [newer({ paused_reason: "3 launches in a row failed", paused_until: until })], replicas: [] })} changes={[]} />);
    const why = host.querySelector('[aria-label="Why it stopped"]')!;
    expect(why.textContent).toContain("3 launches in a row failed. obleth tries again at");
    await act(async () => button("Try again").click());
    expect(retryDeploymentAction).toHaveBeenCalledWith("m1");
  });

  it.each([
    ["an older gateway", undefined, null],
    ["the setting off", false, false],
    ["the setting on", true, true],
  ])("offers an API key per replica only when the gateway has the setting: %s", async (_case, stored, shown) => {
    await render(<ManagedPage modelId="m1" initial={one({ specs: [newer(stored === undefined ? {} : { replica_api_key: stored })], replicas: [] })} changes={[]} />);
    const key = host.querySelector<HTMLInputElement>('input[name="slurm_replica_api_key"]');
    expect(key ? key.checked : null).toBe(shown);
    // A switch that is off sends nothing, so the form says when it carries one.
    expect(host.querySelector('input[name="slurm_has_replica_api_key"]') !== null).toBe(shown !== null);
  });

  it("puts a refused submit in a sentence with what to change, never the raw body alone", async () => {
    await render(<ManagedPage modelId="m1" initial={one({ specs: [newer({ last_provision_error: "Slurm rejected the job: Requested node configuration is not available." })], replicas: [] })} changes={[]} />);
    const why = host.querySelector('[aria-label="Why it stopped"]')!;
    expect(why.textContent).toContain("No node in the partition has what one job asks for");
    expect(host.textContent).not.toContain("No jobs yet");
  });

  it("shows a replica's detail, port, log and time limit, and a requeued job as queued", async () => {
    const ends = new Date(Date.now() + 3 * 3_600_000).toISOString();
    const replicas = [
      replica({ state: "healthy", last_message: "RUNNING", port: 8003, log_path: "/shared/logs/obleth-glm-42.out", job_ends_at: ends, job_started_at: new Date(Date.now() - 600_000).toISOString() }),
      replica({ state: "pending", slurm_job_id: "43", last_message: "PENDING — BeginTime", job_started_at: new Date().toISOString() }),
    ];
    await render(<ManagedPage modelId="m1" initial={one({ specs: [newer()], replicas })} changes={[]} />);
    const a = host.querySelector('[aria-label="Replica A"]')!;
    expect(a.textContent).toContain("port 8003");
    expect(a.textContent).toContain("Job 42's output is going to /shared/logs/obleth-glm-42.out.");
    expect(a.textContent).toMatch(/Time limit at .*; a replacement starts at /);
    expect(host.querySelector('[aria-label="Replica B"]')!.textContent).toContain("Slurm put the job back in the queue");
  });

  it("asks before a scale-down cancels a serving job, and before a restart", async () => {
    await render(<ManagedPage modelId="m1" initial={one({ specs: [newer()], replicas: [replica({ state: "healthy", last_message: "RUNNING" }), replica({ state: "healthy", last_message: "RUNNING" })] })} changes={[]} />);
    await act(async () => button("One fewer replica").click());
    expect(document.body.textContent).toContain("which is serving now. Requests move to the others.");
    expect(setDeploymentReplicasAction).not.toHaveBeenCalled();
    await act(async () => button("Cancel the job").click());
    expect(setDeploymentReplicasAction).toHaveBeenCalledWith("m1", 1);
  });

  it("offers Make it live for a staged model that serves", async () => {
    const staged = model({ effective_status: "staged" } as Partial<ModelRoute>);
    await render(<ManagedPage modelId="m1" initial={one({ models: [staged], specs: [newer()], replicas: [replica({ state: "healthy", last_message: "RUNNING" })] })} changes={[]} />);
    expect(host.textContent).toContain("Serving, but not listed yet.");
    await act(async () => button("Make it live").click());
    expect(setModelStatusAction).toHaveBeenCalledWith("m1", { status: "active" });
  });

  it("says no provisioner has run yet, and how to start one", async () => {
    await render(<ManagedPage modelId="m1" initial={one({ clusters: [clusterView({ enabled: true, provisioner_running: false, provisioner_last_seen_secs: null })], replicas: [] })} changes={[]} />);
    expect(host.textContent).toContain("No provisioner has run yet, so nothing will be launched.");
    expect(host.textContent).toContain("obleth-provisioner.service");
    expect(host.textContent).not.toContain("next pass");
  });
});

describe("a new deployment", () => {
  const preview = {
    apiModelName: "glm-5.2", modelType: "chat", engine: "llamacpp", port: 8000, healthPath: "/health", targetReplicas: 2, maxJobFailures: 3, partition: "gh200", gres: "gpu:1", cpusPerTask: 72, mem: "560G", timeLimit: "1-00:00:00",
    rawBody: "export LLAMA_CACHE={{cache}}\nllama-server --ctx-size {{context}} {{fa}}", warnings: [], kind: "model" as const,
    inputs: [
      { name: "cache", label: "Weight cache", type: "path" as const, default: "{{cluster.cache}}", required: true },
      { name: "context", label: "Context length", type: "choice" as const, options: ["131072", "1048576"], default: "131072", required: false },
      { name: "fa", label: "Flash attention", type: "flag" as const, default: "true", adds: "--flash-attn on", required: false },
    ],
  };
  const recipe: RecipeCard = { id: "glm-5.2-multiuser", valid: true, name: "GLM-5.2", engine: "llamacpp", modelType: "chat", apiModelName: "glm-5.2", warnings: [], source: "file", preview };
  const cluster = { cache: "/scratch/hf", images: "", logs: "", setup: "", image: {} };
  const launch = (over: Record<string, unknown>) => ({ id: Math.random().toString(36), model_name: "glm-a", recipe_id: "glm-5.2-multiuser", partition: "gh200", account: "ai-research", qos: null, time_limit: "1-00:00:00", nodes_requested: 1, nodes: "gh-007", submitted_at: new Date(Date.now() - 3_600_000).toISOString(), started_at: null, healthy_at: null, ended_at: null, end_state: null, queued_secs: 120, load_secs: 900, ...over });

  it("starts from the recipe and cluster defaults, then launches under the name you give it", async () => {
    await render(<NewDeployment recipes={[recipe]} takenNames={["glm-5.2"]} slurmOn initialRecipe="glm-5.2-multiuser" cluster={cluster} />);
    await act(async () => button("Choose where it runs →").click());
    // The taken name gets a free variant, and the cache comes from the cluster default.
    expect(host.querySelector<HTMLInputElement>('input[aria-label="API model name"]')!.value).toBe("glm-5.2-2");
    expect(host.querySelector<HTMLInputElement>('input[aria-label="Weight cache"]')!.value).toBe("/scratch/hf");
    expect(host.textContent).toContain("Cluster default");
    await type(host.querySelector<HTMLInputElement>('input[aria-label="API model name"]')!, "glm-own");
    await act(async () => button("1M").click());
    await act(async () => button("Review the script →").click());
    expect(host.textContent).toContain("export LLAMA_CACHE=/scratch/hf");
    expect(host.textContent).toContain("--ctx-size 1048576 --flash-attn on");
    await act(async () => button("Launch 2 replicas").click());
    expect(launchRecipeAction).toHaveBeenCalledWith("glm-5.2-multiuser", expect.objectContaining({ api_model_name: "glm-own", partition: "gh200", inputs: { cache: "/scratch/hf", context: "1048576", fa: "true" }, target_replicas: 2 }));
    expect(push).toHaveBeenCalledWith("/deployments/glm-own");
  });

  it("launches on the cluster it was opened for", async () => {
    await render(<NewDeployment recipes={[recipe]} takenNames={[]} slurmOn slurm={clusterView({ name: "spare" })} clusters={["default", "spare"]} initialRecipe="glm-5.2-multiuser" cluster={cluster} />);
    expect(host.querySelector('[role="group"][aria-label="Cluster"] button[aria-pressed="true"]')!.textContent).toBe("spare");
    await act(async () => button("Choose where it runs →").click());
    await act(async () => button("Review the script →").click());
    await act(async () => button("Launch 2 replicas").click());
    expect(launchRecipeAction).toHaveBeenCalledWith("glm-5.2-multiuser", expect.objectContaining({ cluster: "spare" }));
  });

  it("says when the QoS picked can be preempted", async () => {
    const client = await render(<NewDeployment recipes={[recipe]} takenNames={[]} slurmOn initialRecipe="glm-5.2-multiuser" cluster={cluster} />);
    await act(async () => {
      client.setQueryData(["slurm", "resources", ""], { partitions: [], nodes: [], accounts: [], qos: ["public", "private"], qos_info: [{ name: "public", preempted_by: [] }, { name: "private", preempted_by: ["lab"], grace_secs: 30 }] });
    });
    await act(async () => button("Choose where it runs →").click());
    expect(host.textContent).not.toContain("Slurm can stop jobs");
    await act(async () => button("private · preemptible").click());
    expect(host.textContent).toContain("Slurm can stop jobs in private to make room for lab. A job gets 30 seconds of warning.");
  });

  it("won't go on while a required value has no cluster default", async () => {
    await render(<NewDeployment recipes={[recipe]} takenNames={[]} slurmOn initialRecipe="glm-5.2-multiuser" />);
    await act(async () => button("Choose where it runs →").click());
    expect(host.textContent).toContain("Weight cache comes from Cluster defaults › Weight cache, which isn't set");
    expect(button("Review the script →").disabled).toBe(true);
    await type(host.querySelector<HTMLInputElement>('input[aria-label="Weight cache"]')!, "/scratch/me");
    expect(button("Review the script →").disabled).toBe(false);
  });

  it("fills in what recent launches agreed on, and says so", async () => {
    await render(<NewDeployment recipes={[recipe]} takenNames={[]} slurmOn initialRecipe="glm-5.2-multiuser" cluster={cluster} launches={[launch({}), launch({})]} />);
    await act(async () => button("Choose where it runs →").click());
    expect(host.querySelector<HTMLInputElement>('input[aria-label="Account"]')!.value).toBe("ai-research");
    expect(host.textContent).toContain("The last 2 launches of this recipe used ai-research.");
    expect(host.textContent).toContain("Learned");
  });

  it("moves a per-node value with Runs on, and offers the recipe's value back after an edit", async () => {
    const multi: RecipeCard = { ...recipe, preview: { ...preview, nodes: 1, nodeOptions: [1, 4], inputs: [...preview.inputs, { name: "offload_gb", label: "Weights in Grace memory", type: "number" as const, unit: "GiB per node", default: "270", by_nodes: { "1": "270", "4": "10" }, required: false }] } };
    await render(<NewDeployment recipes={[multi]} takenNames={[]} slurmOn initialRecipe="glm-5.2-multiuser" cluster={cluster} />);
    await act(async () => button("Choose where it runs →").click());
    const box = () => host.querySelector<HTMLInputElement>('input[aria-label="Weights in Grace memory"]')!;
    expect(host.textContent).toContain("The recipe's value for 1 node; it updates when you change Runs on.");
    await act(async () => button("4 nodes").click());
    expect(box().value).toBe("10");
    await type(box(), "20");
    expect(host.textContent).toContain("The recipe suggests 10 for 4 nodes.");
    await act(async () => button("Use 10").click());
    expect(box().value).toBe("10");
  });

  it("edits the same deployment as YAML", async () => {
    await render(<NewDeployment recipes={[recipe]} takenNames={[]} slurmOn initialRecipe="glm-5.2-multiuser" cluster={cluster} />);
    await act(async () => button("Choose where it runs →").click());
    await act(async () => button("YAML").click());
    const area = host.querySelector<HTMLTextAreaElement>('textarea[aria-label="Deployment YAML"]')!;
    expect(area.value).toContain("recipe: glm-5.2-multiuser");
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(area, "recipe: glm-5.2-multiuser\nname: from-yaml\nslurm:\n  qos: long\n  reservation: x\n");
      area.dispatchEvent(new Event("input", { bubbles: true }));
    });
    expect(host.textContent).toContain("reservation isn't a slurm setting");
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(area, "recipe: glm-5.2-multiuser\nname: from-yaml\nslurm:\n  qos: long\n");
      area.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => button("Form").click());
    expect(host.querySelector<HTMLInputElement>('input[aria-label="API model name"]')!.value).toBe("from-yaml");
    expect(host.querySelector<HTMLInputElement>('input[aria-label="QoS"]')!.value).toBe("long");
  });
});
