import { act, useState } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { RouterWorkspace } from "./router-workspace";
import { setAutoRouterSettingsAction } from "@/app/actions";
import { ROUTER_PROMPT_MAX_LENGTH, type PlaygroundSession } from "./playground";
import type { RouteExplainView, SimulateRouteRequest } from "@/lib/obleth";

vi.mock("@/app/actions", () => ({ setAutoRouterSettingsAction: vi.fn() }));

let root: Root;
let host: HTMLDivElement;
let calls: SimulateRouteRequest[];

// Mirrors the gateway: echoes any weight overrides in the request, falling
// back to the "saved" defaults (0.6 / 0.4 / 0.5 / 8 / 0 / false) when a field
// is omitted — exactly what an unweighted baseline call gets back.
function makeExplain(body: SimulateRouteRequest): RouteExplainView {
  return {
    chosen: body.prompt ? "model-a" : null,
    difficulty: 2,
    difficulty_source: "heuristic",
    tags: [],
    tag_source: "heuristic",
    classifier_ms: 0,
    tier_domains: [],
    tier_floor: 0,
    tier_floor_clamped: false,
    weights: {
      capacity: body.capacity_weight ?? 0.6,
      cost: body.cost_weight ?? 0.4,
      tag: body.tag_weight ?? 0.5,
      soft_cap: body.default_soft_cap ?? 8,
      difficulty_enabled: body.difficulty_enabled ?? false,
      right_size: body.right_size_enabled ?? false,
    },
    temperature: body.temperature ?? 0,
    uniform: body.uniform ?? 0,
    sampled: false,
    // bias is clamped to [0.1, 3.0] by the gateway (0 is unreachable); 1.0 is
    // its neutral default.
    scored: [{ model: "model-a", level: 1, spare: 0.9, cost_score: 0.8, est_cost: 0.00025, tag_score: 0, bias: 1.0, score: 0.86, chosen: true }],
    rejected: [],
  };
}

function setNativeValue(el: HTMLInputElement | HTMLTextAreaElement, value: string) {
  const descriptor = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el), "value")!;
  descriptor.set!.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
}

const initialSession: PlaygroundSession = {
  id: "s1", title: "Untitled session", mode: "router", models: ["charo"], generation: { systemPrompt: "" },
};

// The prompt now lives on the session (so it survives a Chat<->Router mode
// toggle), so the harness needs a real, mutable session — a no-op `update`
// would leave the prompt textarea permanently uncontrolled.
function Harness() {
  const [session, setSession] = useState(initialSession);
  const update = (patch: Partial<PlaygroundSession>) => setSession((s) => ({ ...s, ...patch }));
  return <RouterWorkspace session={session} update={update} />;
}

async function flush(ms = 350) {
  await act(async () => { await new Promise((r) => setTimeout(r, ms)); });
}

beforeEach(async () => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.mocked(setAutoRouterSettingsAction).mockReset();
  vi.mocked(setAutoRouterSettingsAction).mockResolvedValue({ ok: true });
  calls = [];
  vi.stubGlobal("fetch", vi.fn(async (_url: string, init: RequestInit) => {
    const body = JSON.parse(init.body as string) as SimulateRouteRequest;
    calls.push(body);
    return new Response(JSON.stringify(makeExplain(body)), { status: 200, headers: { "Content-Type": "application/json" } });
  }));
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  await act(async () => { root.render(<Harness />); });
});

afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

describe("RouterWorkspace", () => {
  it("caps the prompt textarea at exactly the schema's routerPrompt limit", () => {
    const textarea = host.querySelector<HTMLTextAreaElement>('[aria-label="Prompt"]')!;
    // Pinned together, not just coincidentally equal: if router-workspace.tsx
    // and playground.tsx's schema ever import different constants for this,
    // this test still passes as long as *this* file's imported constant
    // matches the DOM — but session-schema.test.ts pins the schema side, so
    // between the two, a drift in either file is caught.
    expect(textarea.maxLength).toBe(ROUTER_PROMPT_MAX_LENGTH);
  });

  it('reports weights as unavailable, not "matches live", when no baseline has ever been fetched', async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response(JSON.stringify({ error: "gateway unreachable" }), { status: 502 })));
    await flush();
    expect(host.textContent).toContain("Live weights unavailable");
    expect(host.textContent).not.toContain("Matches live");
    const applyButton = [...host.querySelectorAll("button")].find((b) => b.textContent?.includes("Apply to gateway")) as HTMLButtonElement;
    expect(applyButton.disabled).toBe(true); // no baseline to be dirty against, so nothing to apply
  });

  it("pins the same uniform draw across the baseline and edited calls of one run", async () => {
    const prompt = host.querySelector<HTMLTextAreaElement>('[aria-label="Prompt"]')!;
    await act(async () => setNativeValue(prompt, "Summarize this contract"));
    await flush();

    expect(calls.length).toBe(2);
    expect(typeof calls[0].uniform).toBe("number");
    expect(calls[0].uniform).toBe(calls[1].uniform);
    // One call carries no weight overrides (the baseline); the other does.
    expect(calls.some((c) => c.capacity_weight === undefined)).toBe(true);
    expect(calls.some((c) => c.capacity_weight !== undefined)).toBe(true);
  });

  it('reports "Matches live" until a slider moves, then "Draft", and only writes settings once Apply is confirmed', async () => {
    await flush(); // let the initial (empty-prompt) seed run settle
    expect(host.textContent).toContain("Matches live");

    const applyButton = [...host.querySelectorAll("button")].find((b) => b.textContent === "Apply to gateway…") as HTMLButtonElement;
    expect(applyButton.disabled).toBe(true);
    expect(setAutoRouterSettingsAction).not.toHaveBeenCalled();

    const slider = host.querySelector<HTMLInputElement>("#router-capacity-weight")!;
    await act(async () => setNativeValue(slider, "0.95"));
    expect(host.textContent).toContain("Draft");
    expect(host.textContent).not.toContain("Matches live");
    expect(applyButton.disabled).toBe(false);

    // The first click only asks, listing what would change.
    await act(async () => { applyButton.dispatchEvent(new MouseEvent("click", { bubbles: true })); });
    expect(setAutoRouterSettingsAction).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("Capacity weight");
    expect(document.body.textContent).toContain("0.95");

    const confirm = [...document.querySelectorAll("button")].find((b) => b.textContent === "Apply to gateway") as HTMLButtonElement;
    await act(async () => {
      confirm.dispatchEvent(new MouseEvent("click", { bubbles: true }));
      await new Promise((r) => setTimeout(r, 50));
    });
    expect(setAutoRouterSettingsAction).toHaveBeenCalledTimes(1);
    expect(vi.mocked(setAutoRouterSettingsAction).mock.calls[0][0].capacity_weight).toBeCloseTo(0.95);
  });

  it("Reset to live puts the sliders back on the saved weights without writing anything", async () => {
    await flush();
    const slider = host.querySelector<HTMLInputElement>("#router-cost-weight")!;
    await act(async () => setNativeValue(slider, "0.1"));
    expect(host.textContent).toContain("Draft");
    const reset = [...host.querySelectorAll("button")].find((b) => b.textContent === "Reset to live") as HTMLButtonElement;
    await act(async () => reset.click());
    expect(host.querySelector<HTMLInputElement>("#router-cost-weight")!.value).toBe("0.4");
    expect(host.textContent).toContain("Matches live");
    expect(setAutoRouterSettingsAction).not.toHaveBeenCalled();
  });

  it("shows no pick while there is no prompt, though the gateway answers one", async () => {
    vi.stubGlobal("fetch", vi.fn(async (_url: string, init: RequestInit) => {
      const body = JSON.parse(init.body as string) as SimulateRouteRequest;
      calls.push(body);
      return new Response(JSON.stringify({ ...makeExplain(body), chosen: "model-a" }), { status: 200 });
    }));
    const prompt = host.querySelector<HTMLTextAreaElement>('[aria-label="Prompt"]')!;
    await act(async () => setNativeValue(prompt, "x"));
    await act(async () => setNativeValue(prompt, ""));
    await flush();
    expect(host.textContent).toContain("Matches live"); // the weights still load
    expect(host.textContent).not.toContain("routes this to");
    expect(host.textContent).toContain("Enter a prompt above");
    // Nothing to classify: the classifier is not asked about a blank prompt.
    expect(calls.every((c) => !c.classify)).toBe(true);
  });

  it("clears the old pick while a new prompt is routed", async () => {
    const prompt = host.querySelector<HTMLTextAreaElement>('[aria-label="Prompt"]')!;
    await act(async () => setNativeValue(prompt, "Summarize this contract"));
    await flush();
    expect(host.textContent).toContain("auto routes this to");

    // The next answers take their time, as a classifier call does.
    let release: () => void = () => {};
    const gate = new Promise<void>((r) => { release = r; });
    vi.stubGlobal("fetch", vi.fn(async (_url: string, init: RequestInit) => {
      const body = JSON.parse(init.body as string) as SimulateRouteRequest;
      await gate;
      return new Response(JSON.stringify({ ...makeExplain(body), chosen: "model-b" }), { status: 200 });
    }));
    await act(async () => setNativeValue(prompt, "Prove that there are infinitely many primes"));
    expect(host.textContent).not.toContain("model-a");
    await flush();
    expect(host.textContent).not.toContain("routes this to");
    expect(host.textContent).toContain("Routing this prompt");
    await act(async () => { release(); await new Promise((r) => setTimeout(r, 20)); });
    expect(host.textContent).toContain("auto routes this to");
    expect(host.textContent).toContain("model-b");
  });

  it("says when the classifier timed out and the keyword heuristic decided", async () => {
    vi.stubGlobal("fetch", vi.fn(async (_url: string, init: RequestInit) => {
      const body = JSON.parse(init.body as string) as SimulateRouteRequest;
      const explain: RouteExplainView = {
        ...makeExplain(body),
        classifier_ms: 601,
        classifier: { outcome: "timed_out", ms: 601, timeout_ms: 600, cached: false },
      };
      return new Response(JSON.stringify(explain), { status: 200 });
    }));
    const prompt = host.querySelector<HTMLTextAreaElement>('[aria-label="Prompt"]')!;
    await act(async () => setNativeValue(prompt, "Summarize this contract"));
    await flush();
    const status = [...host.querySelectorAll('[role="status"]')].map((n) => n.textContent).join(" ");
    expect(status).toContain("The classifier timed out after 600 ms");
    expect(status).toContain("keyword heuristic");
    expect(host.textContent).toContain("Classifier timed out");
  });

  it("debounces slider drags instead of firing a request per change", async () => {
    await flush();
    calls = [];
    const slider = host.querySelector<HTMLInputElement>("#router-cost-weight")!;
    await act(async () => {
      setNativeValue(slider, "0.1");
      setNativeValue(slider, "0.2");
      setNativeValue(slider, "0.3");
    });
    expect(calls.length).toBe(0); // nothing fired yet — still inside the debounce window
    await flush();
    expect(calls.length).toBe(2); // exactly one run (baseline + edited) for the whole drag
  });
});
