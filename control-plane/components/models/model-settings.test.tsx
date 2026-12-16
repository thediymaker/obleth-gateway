import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { saveModelSettingsAction } from "@/app/actions";
import { ModelSettings } from "./model-settings";
import type { ModelHealthSummary, ModelRoute } from "@/lib/obleth";

vi.mock("@/app/actions", () => ({
  saveModelSettingsAction: vi.fn(async () => ({ ok: true })),
  applyAutotuneCapacityAction: vi.fn(),
  autotuneModelAction: vi.fn(),
}));
const refresh = vi.fn();
vi.mock("next/navigation", () => ({ useRouter: () => ({ refresh, push: vi.fn() }) }));

const model: ModelRoute = {
  id: "u", model_name: "m", description: "old words", upstream_model: "up", api_base: "http://a",
  api_key_set: true, model_type: "chat", quantization: "unknown", aliases: [],
  input_cost_per_token: 0.0000006, cached_input_cost_per_token: null, output_cost_per_token: 0.0000025,
  cost_per_image: 0, cost_per_audio_second: 0, cost_per_character: 0, cost_per_video: 0, energy_slots_per_node: 0,
  route_bias: 1, auto_eligible: true, draft_model: "", verify_api_base: "", verify_upstream_model: "",
  context_window: 8192, admission_weight: 100, max_in_flight: 16, capacity_mode: "static",
  capacity_tuned_at: null, supports_function_calling: true, supports_system_messages: true,
  supports_response_schema: false, supports_tool_choice: true, supports_vision: false,
  enabled: true, cache_enabled: false, cache_ttl_secs: 300, request_timeout_secs: null,
  max_retries: 1, retry_backoff_ms: 200, endpoint_selection_mode: "failover", debug_diagnostics: false,
  tags: ["coding:3"], boons: [], tool_servers: [], created_at: "", updated_at: "",
};

const summary: ModelHealthSummary = {
  model_id: "u", model_name: "m", checks_enabled: true, alerts_enabled: true, check_interval_secs: 900,
  failure_threshold: 2, maintenance_until: null, maintenance_note: null, status: "healthy", consecutive_failures: 0,
  alert_state: "ok", next_check_at: "", last_checked_at: null, last_latency_ms: null, last_http_status: null,
  last_message: null, updated_at: "",
};

let root: Root;
let host: HTMLDivElement;
const frame = () => act(async () => { await new Promise((r) => requestAnimationFrame(() => r(null))); });

let states: { dirty: string[]; count: number }[] = [];

async function render(m: ModelRoute = model) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, enabled: false } } });
  await act(async () => {
    root.render(
      <QueryClientProvider client={client}>
        <ModelSettings model={m} summary={summary} checks={[]} mcpServers={[]} modelNames={["m"]} boonBlockers={{}} onStateChange={(st) => states.push(st)} />
      </QueryClientProvider>,
    );
  });
  await frame();
}

function typeInto(el: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  setter.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

function type(name: string, value: string) {
  typeInto(host.querySelector<HTMLInputElement>(`[name="${name}"]`)!, value);
}

const bar = () => host.querySelector('[aria-label="Unsaved changes"]');
const button = (label: string) => [...host.querySelectorAll("button")].find((b) => b.textContent === label)!;

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  vi.mocked(saveModelSettingsAction).mockClear();
  states = [];
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
});

describe("the model settings form", () => {
  it("says a saved Max slots is on its way until the live pool reports it", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false, enabled: false } } });
    const pool = (size: number) => ({ algorithm: "hierarchical", max_in_flight: 64, global_in_flight: 8, global_queued: 8, groups: [], tenants: [], pools: [{ model: "m", cap: size, configured_cap: size, in_flight: 8, queued: 8, borrowed: 0, groups: [], tenants: [], keys: [] }] });
    client.setQueryData(["fairshare-live"], pool(8));
    const show = (m: ModelRoute) => act(async () => {
      root.render(
        <QueryClientProvider client={client}>
          <ModelSettings model={m} summary={summary} checks={[]} mcpServers={[]} modelNames={["m"]} boonBlockers={{}} onStateChange={() => {}} />
        </QueryClientProvider>,
      );
    });
    const line = () => host.querySelector("#capacity")?.textContent ?? host.textContent ?? "";
    await show({ ...model, model_name: "m", capacity_mode: "static", max_in_flight: 8 });
    expect(line()).toContain("8 of 8 slots in use, 8 waiting right now.");
    // Saved: the page comes back with 24, the scheduler still enforces 8.
    await show({ ...model, model_name: "m", capacity_mode: "static", max_in_flight: 24 });
    expect(line()).toContain("8 of 8 slots in use, 8 waiting right now · resizing to 24 with the model's next request.");
    await act(async () => { client.setQueryData(["fairshare-live"], pool(24)); await new Promise((r) => setTimeout(r, 0)); });
    expect(line()).toContain("8 of 24 slots in use, 8 waiting right now.");
    expect(line()).not.toContain("resizing");
  });

  it("shows a model's own session affinity values only while it is on", async () => {
    await render({ ...model, session_affinity: { enabled: true, max_held_percent: 50 } });
    const held = host.querySelector<HTMLInputElement>('[name="session_affinity_max_held_percent"]');
    expect(held?.value).toBe("50");
    expect(host.querySelector<HTMLInputElement>('[name="session_affinity_hold_ms"]')?.value).toBe("");
    expect(host.querySelector<HTMLInputElement>('[name="session_affinity_mode"]')?.value).toBe("on");
    expect(bar()).toBeNull();
  });

  it("follows the gateway with no values of its own by default", async () => {
    await render();
    expect(host.querySelector('[name="session_affinity_max_held_percent"]')).toBeNull();
    expect(host.querySelector<HTMLInputElement>('[name="session_affinity_mode"]')?.value).toBe("gateway");
  });

  it("opens with nothing to save", async () => {
    await render();
    expect(bar()).toBeNull();
    expect(host.querySelector("[data-changed]")).toBeNull();
  });

  it("marks an edited setting, says what it was, and lists it in the save bar", async () => {
    await render();
    await act(async () => type("description", "new words"));
    await frame();
    expect(bar()!.textContent).toContain("1 unsaved");
    expect(bar()!.textContent).toContain("Description");
    const row = host.querySelector("#set-description")!;
    expect(row.hasAttribute("data-changed")).toBe(true);
    expect(row.textContent).toContain("was old words");
  });

  it("forgets an edit that is put back", async () => {
    await render();
    await act(async () => type("description", "new words"));
    await frame();
    await act(async () => type("description", "old words"));
    await frame();
    expect(bar()).toBeNull();
  });

  it("counts a switch turned off, which submits nothing", async () => {
    await render();
    await act(async () => host.querySelector<HTMLInputElement>('[name="auto_eligible"]')!.click());
    await frame();
    expect(bar()!.textContent).toContain("Eligible for auto");
  });

  it("saves every change at once, naming the sections it touched", async () => {
    await render();
    await act(async () => type("description", "new words"));
    await act(async () => type("max_retries", "3"));
    await act(async () => type("max_in_flight", "32"));
    await frame();
    expect(bar()!.textContent).toContain("3 unsaved");
    await act(async () => button("Save changes").click());
    await frame();
    const data = vi.mocked(saveModelSettingsAction).mock.calls[0][0] as FormData;
    expect(data.get("id")).toBe("u");
    expect(String(data.get("sections")).split(",").sort()).toEqual(["capacity", "model", "reliability"]);
    expect(data.get("description")).toBe("new words");
    expect(data.get("has_tags")).toBe("1");
    // Untouched prices go back exactly as stored, per token.
    expect(data.get("input_cost_per_token")).toBe("0.0000006");
    expect(bar()!.textContent).toContain("Saved.");
    expect(bar()!.textContent).not.toContain("unsaved");
    expect(refresh).toHaveBeenCalled();
  });

  it("puts everything back on Discard", async () => {
    await render();
    await act(async () => type("description", "new words"));
    await frame();
    await act(async () => button("Discard").click());
    await frame();
    expect(bar()).toBeNull();
    expect(host.querySelector<HTMLInputElement>('[name="description"]')!.value).toBe("old words");
  });

  it("keeps the failed part marked when a save is refused", async () => {
    vi.mocked(saveModelSettingsAction).mockResolvedValueOnce({ ok: false, error: "Delivery: max_retries must be at most 5", saved: ["model"] });
    await render();
    await act(async () => type("description", "new words"));
    await act(async () => type("max_retries", "9"));
    await frame();
    await act(async () => button("Save changes").click());
    await frame();
    expect(bar()!.textContent).toContain("max_retries must be at most 5");
    expect(bar()!.textContent).toContain("1 unsaved");
    expect(bar()!.textContent).toContain("Retries");
    expect(bar()!.textContent).not.toContain("Description");
  });

  it("tells the page which cards hold changes", async () => {
    await render();
    await act(async () => type("description", "new words"));
    await act(async () => type("max_in_flight", "32"));
    await frame();
    expect(states.at(-1)).toEqual({ dirty: ["general", "capacity"], count: 2 });
  });

  it("shows what the upstream says after a save, until dismissed", async () => {
    vi.mocked(saveModelSettingsAction).mockResolvedValueOnce({ ok: true, warnings: ["up does not list model up."] });
    await render();
    await act(async () => type("description", "new words"));
    await frame();
    await act(async () => button("Save changes").click());
    await frame();
    expect(bar()!.textContent).toContain("Saved, but the upstream disagrees: up does not list model up.");
    await act(async () => { await new Promise((r) => setTimeout(r, 2600)); });
    expect(bar()).not.toBeNull();
    await act(async () => button("Dismiss").click());
    expect(bar()).toBeNull();
  });

  it("blanks the upstream key once it saves", async () => {
    await render();
    await act(async () => type("api_key", "sk-new"));
    await frame();
    await act(async () => button("Save changes").click());
    await frame();
    expect((vi.mocked(saveModelSettingsAction).mock.calls[0][0] as FormData).get("api_key")).toBe("sk-new");
    expect(host.querySelector<HTMLInputElement>('[name="api_key"]')!.value).toBe("");
    expect(bar()!.textContent).not.toContain("unsaved");
  });

  it("keeps an edit when the page's live data refreshes", async () => {
    await render();
    await act(async () => type("description", "new words"));
    await frame();
    await render({ ...model, updated_at: "later", max_in_flight: 20 });
    expect(host.querySelector<HTMLInputElement>('[name="description"]')!.value).toBe("new words");
    expect(bar()!.textContent).toContain("1 unsaved");
  });

  it("puts a controlled setting back on Discard too", async () => {
    await render();
    await act(async () => type("route_bias", "2.5"));
    await frame();
    expect(host.textContent).toContain("×2.5");
    await act(async () => button("Discard").click());
    await frame();
    expect(host.querySelector<HTMLInputElement>('[name="route_bias"]')!.value).toBe("1");
    expect(host.textContent).toContain("×1.0");
    expect(bar()).toBeNull();
  });

  it("shows a price per million and submits it per token", async () => {
    await render();
    const price = host.querySelector<HTMLInputElement>('[aria-label="Input, per 1M tokens"]')!;
    expect(price.value).toBe("0.6");
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    await act(async () => { setter.call(price, "1.2"); price.dispatchEvent(new Event("input", { bubbles: true })); });
    await frame();
    expect(host.querySelector<HTMLInputElement>('input[type="hidden"][name="input_cost_per_token"]')!.value).toBe("0.0000012");
    expect(bar()!.textContent).toContain("Price");
  });

  it("leaves the cached input price unset until one is entered, and takes 0 as a price", async () => {
    await render();
    const cached = host.querySelector<HTMLInputElement>('[aria-label="Cached input, per 1M tokens"]')!;
    const stored = () => host.querySelector<HTMLInputElement>('input[type="hidden"][name="cached_input_cost_per_token"]')!.value;
    expect(cached.value).toBe("");
    expect(cached.placeholder).toBe("Same as input");
    expect(stored()).toBe("");
    expect(bar()).toBeNull();
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
    const type = (value: string) => act(async () => { setter.call(cached, value); cached.dispatchEvent(new Event("input", { bubbles: true })); });
    await type("0.06");
    expect(stored()).toBe("0.00000006");
    await type("0");
    expect(stored()).toBe("0");
    await type("");
    expect(stored()).toBe("");
  });
});

describe("a model's variants", () => {
  const withVariant: ModelRoute = { ...model, variants: [{ name: "m-spec", description: "Faster answers", boons: ["speculation"] }] };
  const variantsField = () => JSON.parse(host.querySelector<HTMLInputElement>('input[type="hidden"][name="variants"]')!.value);
  const nameInputs = () => [...host.querySelectorAll<HTMLInputElement>('[aria-label="Variant name"]')];
  const chip = (variant: string, boon: string) =>
    [...host.querySelectorAll(`[aria-label="Boons ${variant} adds"] label`)].find((l) => l.textContent === boon)!.querySelector("input")!;

  it("shows each stored variant, says what it adds, and opens with nothing to save", async () => {
    await render(withVariant);
    expect(bar()).toBeNull();
    expect(nameInputs().map((i) => i.value)).toEqual(["m-spec"]);
    expect(chip("m-spec", "Speculation").checked).toBe(true);
    expect(host.querySelector("#set-variants")!.textContent).toContain("m-spec reaches m with Speculation turned on as well.");
    expect(variantsField()).toEqual([{ name: "m-spec", description: "Faster answers", boons: ["speculation"] }]);
  });

  it("adds a variant and saves it in the same model save", async () => {
    await render();
    await act(async () => button("Add a variant").click());
    await act(async () => typeInto(nameInputs()[0], "m-spec"));
    await act(async () => chip("m-spec", "Speculation").click());
    await frame();
    expect(bar()!.textContent).toContain("Variants");
    expect(host.querySelector("#set-variants")!.hasAttribute("data-changed")).toBe(true);
    await act(async () => button("Save changes").click());
    await frame();
    const data = vi.mocked(saveModelSettingsAction).mock.calls[0][0] as FormData;
    expect(data.get("sections")).toBe("model");
    expect(JSON.parse(String(data.get("variants")))).toEqual([{ name: "m-spec", description: "", boons: ["speculation"] }]);
    expect(bar()!.textContent).toContain("Saved.");
  });

  it("counts a removed variant as a change, and Discard brings it back", async () => {
    await render(withVariant);
    await act(async () => button("Remove").click());
    await frame();
    expect(variantsField()).toEqual([]);
    expect(bar()!.textContent).toContain("Variants");
    await act(async () => button("Discard").click());
    await frame();
    expect(bar()).toBeNull();
    expect(nameInputs().map((i) => i.value)).toEqual(["m-spec"]);
  });

  it("says why a name is taken and won't save it", async () => {
    await render();
    await act(async () => button("Add a variant").click());
    await act(async () => typeInto(nameInputs()[0], "m"));
    await frame();
    expect(host.querySelector("#set-variants")!.textContent).toContain("That is this model's own name.");
    expect(nameInputs()[0].validity.valid).toBe(false);
    await act(async () => button("Save changes").click());
    await frame();
    expect(saveModelSettingsAction).not.toHaveBeenCalled();
  });
});
