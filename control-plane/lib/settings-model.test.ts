import { describe, expect, it } from "vitest";
import { alerts, boons, model, readiness, router } from "@/components/settings/fixtures";
import { ROUTER_PROFILES, SPEC_PROFILES, boonSummary, describeEnergyTest, describeInventoryTest, describeResync, inventorySettingsFromForm, modelsAsking, needsYou, routerProfileOf, routerValues, sectionOfField, specProfileOf, specValues } from "./settings-model";

const base = { alerts: alerts(), boons: boons(), knowledge: null, models: [], readiness: readiness(), slurm: null, compressor: null, router: router() };

describe("the settings model", () => {
  it("files each field under the save call that owns it", () => {
    expect(sectionOfField("alerts.quiet_minutes")).toBe("alerts");
    expect(sectionOfField("retention.days")).toBe("retention");
    expect(sectionOfField("slurm.url")).toBeNull();
    expect(sectionOfField("id")).toBeNull();
  });

  it("names the routing profile the weights match, or custom", () => {
    expect(routerProfileOf(routerValues(router({ difficulty_enabled: false })))).toBe("balanced");
    expect(routerProfileOf(routerValues(router()))).toBe("custom");
    for (const p of ROUTER_PROFILES) expect(routerProfileOf(p.values)).toBe(p.key);
  });

  it("round-trips the speculation profiles", () => {
    for (const p of SPEC_PROFILES) expect(specProfileOf(p.values)).toBe(p.key);
    expect(specProfileOf(specValues(boons()))).toBe("custom");
  });

  it("counts a model as asking for the tool loop when it has MCP servers", () => {
    const models = [model("a", { tool_servers: ["search"] } as never), model("b", { boons: ["vision"] })];
    expect(modelsAsking("tool_loop", models)).toEqual(["a"]);
    expect(modelsAsking("vision", models)).toEqual(["b"]);
  });

  it("says what needs you, and nothing when all is well", () => {
    const models = [model("glm-5-3", { boons: ["vision", "image_generation", "speculation", "knowledge"], supports_function_calling: true })];
    const found = needsYou({ ...base, models, knowledge: { enabled: false } as never, slurm: { clusters: [{ enabled: true }], provisioner: { running: false } } as never, compressor: { configured: true, reachable: false, ready: false, url: "", model: null, revision: null, error: null } });
    expect(found.map((f) => f.key)).toEqual(["alerts", "boon-vision", "knowledge", "provisioner", "compressor"]);
    expect(found[1]).toMatchObject({ title: "glm-5-3 asks for Vision, which is off", href: "#boon-vision" });
    expect(found.find((f) => f.key === "provisioner")!.href).toBe("/deployments?slurm=1");
    expect(needsYou({ ...base, alerts: alerts({ slack_webhook_set: true }) })).toEqual([]);
  });

  it("tells a compressor without its model from one that doesn't answer", () => {
    const compressor = { configured: true, reachable: true, ready: false, url: "", model: null, revision: null, error: "model not loaded" };
    const [found] = needsYou({ ...base, alerts: alerts({ slack_webhook_set: true }), compressor });
    expect(found).toMatchObject({ key: "compressor", title: "The compressor service has no model loaded", detail: "model not loaded" });
    expect(needsYou({ ...base, alerts: alerts({ slack_webhook_set: true }), compressor: { ...compressor, ready: true } })).toEqual([]);
  });

  it("flags an on boon with no model, and router warnings", () => {
    const found = needsYou({ ...base, alerts: null, boons: boons({ speculation_draft_model: null }), readiness: readiness({ findings: [{ code: "no_tags", severity: "warn", title: "No model is tagged", detail: "Tag some." }, { code: "fyi", severity: "info", title: "FYI", detail: "" }] as never }) });
    expect(found.map((f) => f.key)).toEqual(["spec-model", "router-no_tags"]);
  });

  it("flags web search switched on with no search tool, and summarizes it once picked", () => {
    const found = needsYou({ ...base, alerts: null, boons: boons({ web_search_enabled: true, web_search_tool: null }) });
    expect(found.map((f) => f.key)).toEqual(["search-tool"]);
    expect(found[0].href).toBe("#boon-web_search");
    expect(boonSummary("web_search", boons({ web_search_tool: "searxng-search" }))).toBe("searxng-search · 5 results a search · up to 3 searches a request");
    expect(boonSummary("web_search", boons())).toBe("No search tool picked");
  });

  it("flags a model holding tool boons while Function calling is off", () => {
    const one = needsYou({ ...base, alerts: null, models: [model("nemotron-3-nano", { boons: ["image_generation"], supports_function_calling: false })] });
    expect(one).toEqual([expect.objectContaining({ key: "boons-need-function-calling", title: "nemotron-3-nano has Image generation, but Function calling is off", href: "/models/nemotron-3-nano#set-native" })]);
    const two = needsYou({ ...base, alerts: null, models: [model("a", { boons: ["web_search"] }), model("b", { boons: ["image_generation", "web_search"] }), model("c", { boons: ["web_search"], supports_function_calling: true })] }).filter((f) => f.key === "boons-need-function-calling");
    expect(two).toEqual([expect.objectContaining({ title: "2 models have tool boons, but Function calling is off", href: "/models" })]);
    expect(two[0].detail).toMatch(/^a, b\. /);
  });

  it("counts a model as asking for web search when it lists the boon", () => {
    const models = [model("glm-5-3", { boons: ["vision", "image_generation", "web_search"] }), model("b")];
    expect(modelsAsking("web_search", models)).toEqual(["glm-5-3"]);
  });

  it("describes a cache reconcile in words", () => {
    expect(describeResync({ keys: 3, models: 1, mcp_servers: 0, keys_pruned: 0, model_names_pruned: 0, mcp_servers_pruned: 0 })).toContain("3 keys");
  });

  it("says what an energy test found, per model and per node", () => {
    const both = describeEnergyTest({
      cluster_watts: 414_000,
      node_count: 165,
      models: {
        total_watts: 298_000,
        series: 8,
        matched: [{ model: "a", series: "a", watts: 70_000 }, { model: "b", series: "up-b", watts: 29_000 }],
        unmatched_series: ["c", "d", "e", "f", "g", "h"],
        requests_in_progress: 41.6,
      },
    });
    expect(both.ok).toBe(true);
    expect(both.lines).toEqual([
      "Per model: 298.0 kW across 8 series right now.",
      "2 of your models match a series, e.g. a (70.0 kW), b (29.0 kW).",
      "The servers report 42 requests in progress, from every client.",
      "No model matches c, d, e, f, g and 1 more; their power is not charged to anyone.",
      "Per node: 414.0 kW across 165 nodes right now.",
    ]);
  });

  it("flags a per-model query that matches no model", () => {
    const none = describeEnergyTest({ cluster_watts: 0, node_count: 0, models: { total_watts: 100, series: 1, matched: [], unmatched_series: ["x"] } });
    expect(none.ok).toBe(false);
    expect(none.lines[1]).toContain("None of your models match");
    expect(describeEnergyTest({ cluster_watts: 0, node_count: 0 })).toEqual({ ok: false, lines: ["The query ran but returned no data."] });
  });
});

describe("cluster inventory settings", () => {
  const form = (fields: Record<string, string>) => (name: string) => fields[name] ?? null;

  it("reads each kind's source from the form, off when unset", () => {
    const parsed = inventorySettingsFromForm(form({
      "inventory.accelerator_source": "kubernetes",
      "inventory.accelerator_resource": " habana.ai/gaudi ",
      "inventory.accelerator_selector": "pool!=user",
      "inventory.cpu_source": "fixed",
      "inventory.cpu_total": "512",
    }));
    expect(parsed).toEqual({
      ok: true,
      body: {
        gpu: { source: "off", resource: "", node_selector: "", total: 0 },
        accelerator: { source: "kubernetes", resource: "habana.ai/gaudi", node_selector: "pool!=user", total: 0 },
        cpu: { source: "fixed", resource: "", node_selector: "", total: 512 },
      },
    });
    expect(sectionOfField("inventory.cpu_total")).toBe("inventory");
  });

  it("refuses a source it could not read", () => {
    expect(inventorySettingsFromForm(form({ "inventory.gpu_source": "kubernetes" }))).toMatchObject({ ok: false, error: expect.stringContaining("GPUs") });
    expect(inventorySettingsFromForm(form({ "inventory.cpu_source": "fixed", "inventory.cpu_total": "0" }))).toMatchObject({ ok: false });
    expect(inventorySettingsFromForm(form({ "inventory.cpu_source": "fixed", "inventory.cpu_total": "2.5" }))).toMatchObject({ ok: false });
    expect(inventorySettingsFromForm(form({ "inventory.cpu_source": "slurm" }))).toMatchObject({ ok: false });
  });

  it("says what a test found, and when the gateway needs read access", () => {
    const read = describeInventoryTest({
      can_read_nodes: true,
      can_read_pods: true,
      resources: [{ name: "habana.ai/gaudi", nodes: 181, total: 1444, kind: "accelerator" }, { name: "cpu", nodes: 190, total: 30400, kind: "cpu" }],
      kinds: [{ kind: "accelerator", source: "kubernetes", total: 1444, out_of_service: 68, requested: 1185, nodes: 181, forbidden: false }],
    });
    expect(read.ok).toBe(true);
    expect(read.needsAccess).toBe(false);
    expect(read.lines).toEqual([
      "The nodes offer habana.ai/gaudi (1,444 on 181 nodes), cpu (30,400 on 190 nodes).",
      "Accelerator cards: 1,444 on 181 nodes · 68 out of service (cordoned or down) · 1,185 requested by running pods · 191 free.",
    ]);

    const refused = describeInventoryTest({
      can_read_nodes: false,
      can_read_pods: false,
      access_error: "listing the nodes failed: HTTP 403 (the gateway's ServiceAccount needs list on nodes, cluster-wide)",
      resources: [],
      kinds: [
        { kind: "accelerator", source: "kubernetes", total: 0, out_of_service: 0, error: "listing the nodes failed: HTTP 403", forbidden: true },
        { kind: "cpu", source: "fixed", total: 512, out_of_service: 0, forbidden: false },
      ],
    });
    expect(refused).toMatchObject({ ok: false, needsAccess: true });
    expect(refused.lines).toEqual(["The gateway isn't allowed to list nodes and pods yet. Grant it read access, then test again.", "CPU cores: 512 cores, as typed in."]);

    const outside = describeInventoryTest({ kubernetes_unavailable: "not running in a Kubernetes pod", can_read_nodes: false, can_read_pods: false, resources: [], kinds: [{ kind: "gpu", source: "fixed", total: 64, out_of_service: 0, forbidden: false }] });
    expect(outside).toMatchObject({ ok: true, needsAccess: false, lines: ["GPUs: 64 GPUs, as typed in."] });
  });
});
