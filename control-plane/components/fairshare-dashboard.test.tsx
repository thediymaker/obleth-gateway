// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  appendHistoryTail,
  buildHistoryChart,
  ceilingNote,
  FairshareDashboard,
  fetchHistory,
  limitsNote,
  orderNote,
  slotModeBadge,
  replicaShare,
  thinHistory,
  type FairshareLiveView,
  type TenantFairshareView,
} from "./fairshare-dashboard";
import type { FairshareHistoryView, SharedOrderState } from "@/lib/obleth";

const mocks = vi.hoisted(() => ({
  view: undefined as FairshareLiveView | undefined,
  history: undefined as FairshareHistoryView | undefined,
  tail: undefined as FairshareHistoryView | undefined,
  queryKeys: [] as string[][],
  routes: [] as Array<{ id: string; model_name: string; upstream_model: string; api_base: string; enabled: boolean; max_in_flight: number | null }> | undefined,
  isError: false,
  save: vi.fn(),
  cap: vi.fn(),
  invalidate: vi.fn(),
  replace: vi.fn(),
}));
vi.mock("@/app/actions", () => ({ setWeightAction: mocks.save, setTenantMaxInFlightAction: mocks.cap }));
vi.mock("next/navigation", () => ({ useRouter: () => ({ replace: mocks.replace, refresh: vi.fn() }) }));
vi.mock("next/link", () => ({ default: ({ href, children, ...rest }: { href: string; children: React.ReactNode }) => <a href={href} {...rest}>{children}</a> }));
vi.mock("@tanstack/react-query", () => ({
  useQueryClient: () => ({ invalidateQueries: mocks.invalidate }),
  useQuery: ({ queryKey }: { queryKey: string[] }) => {
    mocks.queryKeys.push(queryKey);
    const data =
      queryKey[0] === "fairshare-live" ? mocks.view
      : queryKey[0] === "fairshare-history" ? mocks.history
      : queryKey[0] === "fairshare-history-tail" ? mocks.tail
      : queryKey[0] === "model-routes" ? mocks.routes
      : undefined;
    return { data, isError: mocks.isError, isFetching: false, isPending: data === undefined && !mocks.isError, isSuccess: data !== undefined, dataUpdatedAt: 1_700_000_000_000 };
  },
}));
vi.mock("recharts", async (original) => ({
  ...await original<typeof import("recharts")>(),
  ResponsiveContainer: () => <div />,
}));

const tenant = (id: string, overrides: Partial<TenantFairshareView> = {}): TenantFairshareView => ({
  tenant_id: id, name: id, fairshare_group: "research", weight: 100,
  in_flight: 2, expected_slots: 4, queued: 3, served_tokens: 80, share_score: 20,
  weight_share: 0.5, ...overrides,
});
const route = (name: string, max_in_flight: number | null = 16) => ({ id: name, model_name: name, upstream_model: name, api_base: "", enabled: true, max_in_flight });

let host: HTMLDivElement;
let root: Root;
beforeEach(() => {
  mocks.isError = false;
  mocks.history = undefined;
  mocks.tail = undefined;
  mocks.queryKeys = [];
  mocks.routes = [route("llama")];
  mocks.save.mockReset().mockResolvedValue({ ok: true });
  mocks.cap.mockReset().mockResolvedValue({ ok: true });
  mocks.invalidate.mockReset().mockResolvedValue(undefined);
  mocks.replace.mockReset();
  const tenants = [
    tenant("below-share", { in_flight: 1, queued: 3, expected_slots: 6, share_score: 0.1 }),
    tenant("over-share", { in_flight: 12, queued: 0, expected_slots: 6, share_score: 2 }),
    tenant("idle", { in_flight: 0, queued: 0 }),
  ];
  mocks.view = {
    algorithm: "fairshare", max_in_flight: 16, global_in_flight: 13, global_queued: 3,
    groups: [{ name: "research", weight: 1, in_flight: 13, queued: 3, expected_slots: 16, slot_cap: 16, served_tokens: 200, share_score: 50, weight_share: 1 }],
    tenants,
    keys: [
      { key_id: "k1", tenant_id: "below-share", name: "alice", weight: 100, max_in_flight: null, in_flight: 1, queued: 2, served_tokens: 30, share_score: 0.3, weight_share: 0.25, expected_slots: 2 },
      { key_id: "k2", tenant_id: "below-share", name: "bob", weight: 300, max_in_flight: 1, in_flight: 0, queued: 1, served_tokens: 50, share_score: 0.16, weight_share: 0.75, expected_slots: 4 },
    ],
    pools: [{ model: "llama", cap: 16, in_flight: 13, queued: 3, borrowed: 6, groups: [], tenants, keys: [] }],
    model_in_flight: { llama: 13 },
    model_queued: { llama: 3 },
  };
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(() => { act(() => root.unmount()); host.remove(); document.body.innerHTML = ""; });

async function render(initialPool = "all") { await act(async () => root.render(<FairshareDashboard tenantNames={{ a: "a", b: "b", c: "c" }} initialPool={initialPool} />)); }
function button(text: string, scope: ParentNode = document) {
  // Rows that open something are table rows with focus, not buttons.
  const result = [...scope.querySelectorAll<HTMLElement>("button, tr[tabindex]")].find((b) => b.textContent?.includes(text) || b.getAttribute("aria-label") === text);
  if (!result) throw new Error(`Missing button: ${text}`);
  return result;
}
async function click(text: string) { await act(async () => button(text).click()); }
const panel = () => document.querySelector('[role="dialog"]');
async function type(label: string, value: string) {
  const input = document.querySelector<HTMLInputElement>(`[aria-label="${label}"]`)!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
  return input;
}

describe("all pools", () => {
  it("says who is waiting, lists pools fullest first, and marks a full pool", async () => {
    mocks.routes = [route("quiet"), route("llama")];
    await render();
    expect(host.textContent).toContain("3 waiting");
    expect(host.textContent).toContain("1 tenant is waiting below their fair share");
    const pools = [...host.querySelectorAll('table[aria-label="Model pools"] tbody tr')].map((b) => b.textContent ?? "");
    expect(pools[0]).toContain("llama");
    expect(pools[0]).toContain("Busy");
    expect(pools[1]).toContain("quiet");
    expect(host.textContent).toContain("Tenants right now");
    expect(host.querySelector('[aria-label="Tenants right now"]')!.textContent).not.toContain("idle");
    expect(host.querySelector('[aria-label="Waiting now"]')!.textContent).toContain("below-share");
  });

  it("says no one is waiting, rather than showing an empty queue", async () => {
    mocks.view = { ...mocks.view!, global_queued: 0, tenants: mocks.view!.tenants.map((t) => ({ ...t, queued: 0 })) };
    await render();
    expect(host.textContent).toContain("No one is waiting");
    expect(host.querySelector('[aria-label="Waiting now"]')).toBeNull();
  });

  it("keeps the explanation one hover away, not on the page", async () => {
    await render();
    expect(host.textContent).not.toContain("How fairshare decides.");
    await act(async () => button("How fairshare decides", host).click());
    expect(host.querySelector('[role="tooltip"]')!.textContent).toContain("borrowing");
  });

  it("draws a model's background work beside its interactive requests and counts both as in use", async () => {
    mocks.routes = [route("llama", 32)];
    mocks.view = {
      ...mocks.view!, max_in_flight: 32,
      pools: [
        { ...mocks.view!.pools![0], cap: 32, queued: 0 },
        { model: "llama (background)", cap: 32, in_flight: 10, queued: 0, borrowed: 0, groups: [], tenants: [], keys: [] },
      ],
    };
    await render();
    // The pool list: both in the count, the background part in its own tone.
    const list = host.querySelector('[aria-label="Model pools"]')!;
    expect(list.textContent).toContain("23/32");
    expect(list.querySelector('[data-meter="background"]')).not.toBeNull();
    await act(async () => button("llama", list).click());
    expect(host.textContent).toContain("23 of 32 slots in use · 10 by background work");
    expect(host.textContent).toContain("13 interactive · 10 background · 9 free");
    expect(host.textContent).toContain("Background work");
    expect(host.textContent).toContain("gives way to waiting requests");
    expect(host.querySelectorAll('[data-meter="background"]').length).toBeGreaterThan(0);
  });

  it("draws no background part for a model with none", async () => {
    await render("llama");
    expect(host.querySelector('[data-meter="background"]')).toBeNull();
    expect(host.textContent).not.toContain("Background work");
  });

  it("opens a pool from the list and puts it in the URL", async () => {
    await render();
    await act(async () => button("llama", host.querySelector('[aria-label="Model pools"]')!).click());
    expect(mocks.replace).toHaveBeenCalledWith("/fairshare?pool=llama", { scroll: false });
    expect(host.querySelector("h1")!.textContent).toBe("llama");
  });

  it("shows loading and stale data explicitly", async () => {
    mocks.view = undefined;
    await render();
    expect(host.textContent).toContain("Loading scheduler");
    expect(host.textContent).not.toContain("No one is waiting");
    mocks.view = { algorithm: "fairshare", max_in_flight: 8, global_in_flight: 0, global_queued: 0, groups: [], tenants: [] };
    mocks.isError = true;
    await render();
    expect(host.querySelector('[role="alert"]')!.textContent).toContain("Can't refresh the scheduler state. Last updated");
  });

  it("keeps loading until the model pools are known, instead of reading zero pools", async () => {
    mocks.routes = undefined;
    await render();
    expect(host.textContent).toContain("Loading scheduler");
    expect(host.textContent).not.toContain("0 model pools");
    expect(host.querySelector('[aria-label="Model pools"]')).toBeNull();
    mocks.routes = [route("llama")];
    await render();
    expect(host.textContent).toMatch(/across 1 model pool/);
  });
});

describe("gateway modes", () => {
  it("counts cluster-wide with shared slots, and says how limits hold in a hover", async () => {
    mocks.view = { ...mocks.view!, replicas: 3, mode: "shared", shared_slots: true, replica_aware: true, configured_max_in_flight: 20, cluster_in_flight: 12, global_in_flight: 5 };
    await render();
    expect(host.querySelector('[data-testid="slot-mode"]')!.textContent).toBe("Shared slots · 3 gateways");
    expect(host.textContent).toContain("12 requests running");
    expect(host.textContent).toContain("12 of 20 slots");
    await act(async () => button("How limits hold across gateways", host).click());
    expect(host.textContent).toContain("In flight 12 of 20 (cluster-wide, 3 gateways) · this gateway 5");
  });

  it("counts queues and shares on every gateway in cluster scope, beside this gateway's own", async () => {
    mocks.view = { ...mocks.view!, replicas: 3, mode: "shared", shared_slots: true, replica_aware: true, configured_max_in_flight: 20, cluster_in_flight: 13, scope: "cluster", replicas_reporting: 3, replica_in_flight: 4, replica_queued: 1 };
    await render();
    await act(async () => button("How limits hold across gateways", host).click());
    const tip = host.querySelector('[role="tooltip"]')!.textContent ?? "";
    expect(tip).toContain("In flight 13 of 20 (cluster-wide, 3 gateways) · this gateway 4");
    expect(tip).toContain("Waiting, tenants and fair shares below count every gateway;");
    expect(limitsNote({ ...mocks.view!, replicas_reporting: 2 })).toContain("that has reported so far (2 of 3)");
  });

  it("says in one line which order waiting requests are served in", async () => {
    const line = () => host.querySelector('[data-testid="shared-order"]')?.textContent;
    const shared: FairshareLiveView = { ...mocks.view!, replicas: 3, mode: "shared", shared_slots: true, scope: "cluster", replicas_reporting: 3, cluster_in_flight: 5 };
    mocks.view = { ...shared, shared_order: { state: "on", waiting_for: 0, figures: true } };
    await render();
    expect(line()).toBe("One order for all 3 gateways decides who goes next.");
    await act(async () => button("How limits hold across gateways", host).click());
    const tip = host.querySelector('[role="tooltip"]')!.textContent ?? "";
    expect(tip).toContain("count every gateway; one order for all of them decides who goes next.");
    expect(tip).not.toContain("own queue");

    mocks.view = { ...shared, shared_order: { state: "waiting", waiting_for: 1, figures: false } };
    await render();
    expect(line()).toBe("Each gateway picks who goes next from its own queue. The shared order is switched on and starts once 1 gateway without it is gone: an earlier release, or other fairshare settings.");
    expect(limitsNote(mocks.view)).toContain("each gateway still picks who goes next from its own queue.");

    // A pool of its own says it too.
    mocks.view = { ...shared, shared_order: { state: "off", waiting_for: 0, figures: false } };
    await render("llama");
    expect(line()).toBe("Each gateway picks who goes next from its own queue. OBLETH_FAIRSHARE_SHARED_ORDER is off.");

    // A gateway of an earlier release does not say.
    mocks.view = shared;
    await render();
    expect(line()).toBeUndefined();
  });

  it("has a line for every state of the shared order in which gateways could differ", () => {
    const base = { mode: "shared" as const, replicas: 2 };
    const note = (state: SharedOrderState, waiting_for = 0) => orderNote({ ...base, shared_order: { state, waiting_for, figures: false } });
    expect(note("waiting", 2)).toContain("starts once 2 gateways without it are gone");
    expect(note("starting")).toContain("until the shared order starts");
    expect(note("failing")).toContain("the gateway's log says why");
    for (const state of ["alone", "unavailable"] as const) expect(note(state)).toBe("");
    const off = { state: "off" as const, waiting_for: 0, figures: false };
    expect(orderNote({ mode: "local", replicas: 1, shared_order: off })).toBe("");
    expect(orderNote({ mode: "split", replicas: 3, shared_order: off })).toBe("");
  });

  it("names the models that are left out of the shared order for now", () => {
    const view = (set_aside?: string[]): FairshareLiveView => ({ ...mocks.view!, mode: "shared", replicas: 3, replicas_reporting: 3, scope: "cluster", shared_order: { state: "on", waiting_for: 0, set_aside, figures: true } });
    expect(orderNote(view([]))).toBe("One order for all 3 gateways decides who goes next.");
    expect(orderNote(view())).toBe(orderNote(view([])));
    expect(orderNote(view(["embed"]))).toBe("One order for all 3 gateways decides who goes next, except for embed: with more short requests than Redis can keep in one order, each gateway serves its own queue there until there are fewer.");
    expect(limitsNote(view(["embed", "rerank"]))).toContain("one order for all of them decides who goes next, except for embed and rerank.");
    expect(orderNote(view(["a", "b", "c", "d", "e"]))).toContain("except for a, b, c and 2 other models:");
    expect(orderNote(view(["*"]))).toContain("Each gateway picks who goes next from its own queue for now, for every model");
    expect(limitsNote(view(["*"]))).toContain("each gateway still picks who goes next from its own queue.");
  });

  it("says so when the other gateways' queues could not be read", () => {
    const note = limitsNote({ ...mocks.view!, replicas: 3, mode: "shared", scope: "replica", scope_reason: "backend down" });
    expect(note).toContain("this gateway's own: the other gateways' queues could not be read");
  });

  // One tenant holding all 256 slots of a pool across three gateways, with
  // 767 waiting. Each gateway alone held about a third and read as short of
  // a 256-slot share; counted across the fleet, the pool is simply full.
  it("reads a single tenant holding a whole full pool as full, not below share", async () => {
    const acme = tenant("acme", { fairshare_group: "default", in_flight: 256, queued: 767, weight_share: 1, expected_slots: 256, share_score: 1 });
    mocks.routes = [route("chat-large", 256)];
    mocks.view = {
      ...mocks.view!, replicas: 3, mode: "shared", shared_slots: true, replica_aware: true, scope: "cluster", replicas_reporting: 3,
      configured_max_in_flight: 256, cluster_in_flight: 256, global_in_flight: 256, global_queued: 767, replica_in_flight: 92, replica_queued: 245,
      tenants: [acme], keys: [],
      groups: [{ name: "default", weight: 100, in_flight: 256, queued: 767, expected_slots: 256, slot_cap: 256, served_tokens: 0, share_score: 0, weight_share: 1 }],
      pools: [{ model: "chat-large", cap: 256, configured_cap: 256, in_flight: 256, cluster_in_flight: 256, queued: 767, replica_in_flight: 92, replica_queued: 245, borrowed: 0, groups: [], tenants: [acme], keys: [] }],
      model_in_flight: { "chat-large": 256 }, model_queued: { "chat-large": 767 },
    };
    await render();
    const status = host.querySelector('[role="status"]')!.textContent ?? "";
    expect(status).toContain("767 waiting");
    expect(status).not.toContain("below their fair share");
    expect(host.textContent).not.toContain("Below share");
    await act(async () => button("chat-large", host.querySelector('[aria-label="Model pools"]')!).click());
    expect(host.textContent).toContain("Full · 767 waiting");
    const rows = [...host.querySelectorAll('[aria-label="Who holds the slots"] li')].map((li) => li.textContent ?? "");
    expect(rows).toHaveLength(1);
    expect(rows[0]).toContain("256 running · fair share 256 · 767 waiting");
    expect(rows[0]).toContain("At share");
    expect(host.textContent).toContain("Rows count all 3 gateways.");
  });

  it("marks a tenant below share when it is short in one pool, though over its share in another", async () => {
    const plenty = tenant("lab", { in_flight: 10, queued: 0, expected_slots: 5 });
    const short = tenant("lab", { in_flight: 1, queued: 4, expected_slots: 5 });
    const borrower = tenant("ops", { in_flight: 9, queued: 0, expected_slots: 5 });
    mocks.routes = [route("a", 10), route("b", 10)];
    mocks.view = {
      ...mocks.view!, global_in_flight: 20, global_queued: 4,
      tenants: [tenant("lab", { in_flight: 11, queued: 4, expected_slots: 10 }), borrower], keys: [],
      pools: [
        { model: "a", cap: 10, in_flight: 10, queued: 0, borrowed: 0, groups: [], keys: [], tenants: [plenty] },
        { model: "b", cap: 10, in_flight: 10, queued: 4, borrowed: 0, groups: [], keys: [], tenants: [short, borrower] },
      ],
      model_in_flight: { a: 10, b: 10 }, model_queued: { b: 4 },
    };
    await render();
    expect(host.textContent).toContain("1 tenant is waiting below their fair share");
    expect(host.querySelector('[aria-label="Tenants right now"]')!.textContent).toContain("Below share");
    await click("lab");
    expect(panel()!.textContent).toContain("Below share on b");
  });

  it("flags fallback with the one inverted badge", async () => {
    mocks.view = { ...mocks.view!, replicas: 3, mode: "fallback", shared_slots: true, replica_aware: true, configured_max_in_flight: 48 };
    await render();
    const badge = host.querySelector('[data-testid="slot-mode"]')!;
    expect(badge.textContent).toBe("Fallback · split");
    expect(badge.parentElement!.className).toContain("bg-foreground");
  });

  it("describes every mode in one line", () => {
    const base = mocks.view!;
    expect(limitsNote({ ...base, mode: "split", replicas: 2 })).toContain("Shared slots are off");
    expect(limitsNote({ ...base, mode: "local", replicas: 1 })).toContain("configured size");
    expect(limitsNote({ ...base, mode: "local", replicas: 2 })).toContain("full configured limits");
    expect(limitsNote({ ...base, mode: "fallback", replica_aware: false, replicas: 2 })).toContain("full configured limits");
    expect(limitsNote(base)).toBe("");
    expect(slotModeBadge({ ...base, mode: "local", replicas: 1 })).toBe("");
    expect(slotModeBadge({ ...base, mode: "split", replicas: 4 })).toBe("Split across 4 gateways");
  });

  it("computes a replica's share the way the gateway does", () => {
    expect(replicaShare(8, 3)).toBe(3);
    expect(replicaShare(1, 4)).toBe(1);
    expect(replicaShare(32, 1)).toBe(32);
    expect(replicaShare(10, 0)).toBe(10);
  });
});

describe("one pool", () => {
  it("orders tenants by who is next in line and explains a wait behind a (?)", async () => {
    await render("llama");
    const rows = [...host.querySelectorAll('[aria-label="Who holds the slots"] li')].map((li) => li.textContent ?? "");
    expect(rows[0]).toContain("below-share");
    expect(rows[0]).toContain("Next in line");
    expect(rows[1]).toContain("over-share");
    expect(rows[1]).toContain("6 above");
    expect(rows.join()).not.toContain("idle");
    await act(async () => button("Why below-share is waiting", host).click());
    const tip = host.querySelector('[role="tooltip"]')!.textContent ?? "";
    expect(tip).toContain("over-share holds 6 above its share");
    expect(tip).toContain("number 1 in line");
  });

  it("shows, draws and counts one whole share per tenant", async () => {
    const tenants = [
      tenant("research-computing", { in_flight: 3, queued: 0, expected_slots: 2.6 }),
      tenant("lab", { fairshare_group: "teaching", in_flight: 5, queued: 2, expected_slots: 5.4 }),
    ];
    mocks.view = { ...mocks.view!, tenants, pools: [{ model: "llama", cap: 8, in_flight: 8, queued: 2, borrowed: 0, groups: [], tenants, keys: [] }] };
    await render("llama");
    const row = [...host.querySelectorAll('[aria-label="Who holds the slots"] li')].find((li) => li.textContent?.includes("research-computing"))!;
    expect(row.textContent).toContain("3 running · fair share 3");
    expect(row.textContent).toContain("Within share");
    // No hatched above-share segment on a tenant holding exactly its share.
    expect(row.querySelector('[class*="repeating-linear-gradient"]')).toBeNull();
    const tiles = host.textContent ?? "";
    expect(tiles).toContain("Above fair share0");
    expect(tiles).toContain("Below fair share0 tenants");
  });

  it("keeps the rows in place while the pointer is over them, and re-sorts when it leaves", async () => {
    await render("llama");
    const list = () => host.querySelector('[aria-label="Who holds the slots"] ul')!;
    const names = () => [...list().querySelectorAll("li")].map((li) => li.querySelector("button")?.textContent ?? "");
    expect(names()[0]).toContain("below-share");
    await act(async () => list().dispatchEvent(new MouseEvent("mouseover", { bubbles: true, relatedTarget: document.body })));
    // The next poll swaps who is short and who borrows.
    const swapped = [
      tenant("below-share", { in_flight: 12, queued: 0, expected_slots: 6, share_score: 2 }),
      tenant("over-share", { in_flight: 1, queued: 3, expected_slots: 6, share_score: 0.1 }),
    ];
    mocks.view = { ...mocks.view!, tenants: swapped, pools: [{ ...mocks.view!.pools![0], tenants: swapped }] };
    await render("llama");
    expect(names()[0]).toContain("below-share");
    expect(list().textContent).toContain("12 running");
    await act(async () => list().dispatchEvent(new MouseEvent("mouseout", { bubbles: true, relatedTarget: document.body })));
    expect(names()[0]).toContain("over-share");
  });

  it("keeps what you can do behind the Full badge's (?)", async () => {
    mocks.view!.pools![0] = { ...mocks.view!.pools![0], in_flight: 16 };
    mocks.view!.model_in_flight = { llama: 16 };
    await render("llama");
    expect(host.textContent).toContain("Full · 3 waiting");
    expect(host.textContent).not.toContain("Grow the pool.");
    await act(async () => button("What you can do about a full pool", host).click());
    expect(host.querySelector('[role="tooltip"]')!.textContent).toContain("Grow the pool.");
  });

  it("opens a pool the gateway has not served yet, saying so", async () => {
    mocks.routes = [route("llama"), route("quiet", 8)];
    await render("quiet");
    expect(host.querySelector("h1")!.textContent).toBe("quiet");
    expect(host.textContent).toContain("Nothing has run or waited in this pool");
  });

  it("opens a pool idle on every gateway, saying so", async () => {
    mocks.routes = [route("llama"), route("quiet", 8)];
    mocks.view = { ...mocks.view!, replicas: 2, mode: "shared", scope: "cluster", replicas_reporting: 2 };
    await render("quiet");
    expect(host.textContent).toContain("Nothing is running or waiting in this pool on any gateway right now");
  });

  it("asks for history scoped to the open pool", async () => {
    mocks.history = { interval_ms: 2000, retention_ms: 3_600_000, oldest_ts_ms: null, points: [] };
    await render("llama");
    expect(host.textContent).toContain("No samples yet");
    expect(mocks.queryKeys).toContainEqual(["fairshare-history", "llama"]);
    expect(mocks.queryKeys).toContainEqual(["fairshare-history-tail", "llama"]);
  });
});

describe("tenant panel", () => {
  it("previews a weight change per pool, keeps the draft after a failed save, and refreshes after retry", async () => {
    await render();
    await act(async () => button("below-share", host.querySelector('[aria-label="Tenants right now"]')!).click());
    expect(panel()!.textContent).toContain("3 waiting");
    expect(panel()!.textContent).toContain("Below share on llama");
    // Keys: least served against weight first.
    expect(panel()!.textContent!.indexOf("bob")).toBeLessThan(panel()!.textContent!.indexOf("alice"));
    const input = await type("Fairshare weight", "300");
    expect(panel()!.textContent).toContain("llama");
    expect(panel()!.textContent).toContain("over-share");
    mocks.save.mockResolvedValueOnce({ ok: false, error: "offline" });
    await click("Save weight");
    expect(mocks.save).toHaveBeenCalledWith("below-share", 300);
    expect(panel()!.textContent).toContain("Could not save weight: offline");
    expect(input.value).toBe("300");
    await click("Save weight");
    expect(mocks.invalidate).toHaveBeenCalledWith({ queryKey: ["fairshare-live"] });
    expect(panel()!.textContent).toContain("Weight saved: 300.");
  });

  it("names the weight button by its text and shows the preview under it, so typing moves no button", async () => {
    await render();
    await act(async () => button("below-share", host.querySelector('[aria-label="Tenants right now"]')!).click());
    const save = button("Save weight", panel()!);
    expect(save.hasAttribute("aria-label")).toBe(false);
    expect(panel()!.querySelector('[data-testid="weight-preview"]')).toBeNull();
    await type("Fairshare weight", "300");
    const preview = panel()!.querySelector('[data-testid="weight-preview"]')!;
    expect(save.compareDocumentPosition(preview) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  });

  it("lists only the keys with requests running or waiting, so a finished key's row does not linger", async () => {
    mocks.view = { ...mocks.view!, keys: [
      ...mocks.view!.keys!,
      // The key's whole-key row once per-user fairshare is on: its last requests have finished.
      { key_id: "k3", tenant_id: "below-share", name: "docs-search", weight: 100, max_in_flight: null, in_flight: 0, queued: 0, served_tokens: 90, share_score: 0.9, weight_share: 0, expected_slots: 0 },
    ] };
    await render();
    await act(async () => button("below-share", host.querySelector('[aria-label="Tenants right now"]')!).click());
    expect(panel()!.textContent).toContain("alice");
    expect(panel()!.textContent).not.toContain("docs-search");
    expect(panel()!.textContent).toContain("2 keys active");
  });

  it("shows a saved weight at once, before the scheduler reports it", async () => {
    await render("llama");
    await act(async () => button("below-share", host.querySelector('[aria-label="Who holds the slots"]')!).click());
    await type("Fairshare weight", "300");
    await click("Save weight");
    expect(mocks.save).toHaveBeenCalledWith("below-share", 300);
    // The next poll still has the old weight: the scheduler takes the new one
    // with the tenant's next request.
    await render("llama");
    const row = [...host.querySelectorAll('[aria-label="Who holds the slots"] li')].find((li) => li.textContent?.includes("below-share"))!;
    expect(row.textContent).toContain("weight 300");
    expect(panel()!.textContent).not.toContain("was");
    expect(button("Save weight").hasAttribute("disabled")).toBe(true);
  });

  it("sets and clears the per-model cap", async () => {
    await render();
    await act(async () => button("below-share", host.querySelector('[aria-label="Tenants right now"]')!).click());
    await type("Per-model cap", "8");
    await click("Save cap");
    expect(mocks.cap).toHaveBeenCalledWith("below-share", 8);
    expect(panel()!.textContent).toContain("Cap saved: 8 per model.");
  });
});

describe("history", () => {
  it("restores the activity chart from gateway history and says how far back it reaches", async () => {
    mocks.history = {
      interval_ms: 2000, retention_ms: 3_600_000, oldest_ts_ms: 1_700_000_000_000,
      points: [
        { ts_ms: 1_700_000_000_000, in_flight: 3, queued: 1, groups: { research: 3 } },
        { ts_ms: 1_700_000_002_000, in_flight: 5, queued: 0, groups: { research: 4, teaching: 1 } },
      ],
    };
    await render();
    expect(host.textContent).toContain("History since");
    expect(host.textContent).not.toContain("No samples yet");
  });

  it("says the history counts every gateway when each point was sampled cluster-wide", async () => {
    mocks.view = { ...mocks.view!, replicas: 3, mode: "shared", shared_slots: true, scope: "cluster", replicas_reporting: 3 };
    const point = (ts_ms: number, cluster: boolean) => ({ ts_ms, in_flight: 3, queued: 1, groups: { research: 3 }, cluster });
    mocks.history = { interval_ms: 2000, retention_ms: 3_600_000, oldest_ts_ms: 1_700_000_000_000, points: [point(1_700_000_000_000, true), point(1_700_000_002_000, true)] };
    await render();
    expect(host.textContent).toContain("all pools · all 3 gateways · History since");
    expect(host.textContent).not.toContain("this gateway only");
  });

  it("flags history points a gateway sampled alone", async () => {
    mocks.view = { ...mocks.view!, replicas: 3, mode: "shared", shared_slots: true, scope: "cluster", replicas_reporting: 3 };
    const point = (ts_ms: number, cluster: boolean) => ({ ts_ms, in_flight: 3, queued: 1, groups: { research: 3 }, cluster });
    mocks.history = { interval_ms: 2000, retention_ms: 3_600_000, oldest_ts_ms: 1_700_000_000_000, points: [point(1_700_000_000_000, false), point(1_700_000_002_000, true)] };
    await render();
    expect(host.textContent).toContain("all 3 gateways, some points this gateway only");
  });

  it("shows history is disabled instead of waiting forever", async () => {
    mocks.history = { interval_ms: 2000, retention_ms: 0, oldest_ts_ms: null, points: [] };
    await render();
    expect(host.textContent).toContain("History disabled (OBLETH_FAIRSHARE_HISTORY_SECS=0)");
  });

  it("projects history points into stacked group series", () => {
    const { history, groupKeys } = buildHistoryChart([
      { ts_ms: 1_700_000_000_000, in_flight: 3, queued: 1, groups: { research: 3 } },
      { ts_ms: 1_700_000_002_000, in_flight: 5, queued: 0, groups: { teaching: 1, research: 4 } },
    ]);
    expect(groupKeys.map((g) => g.name)).toEqual(["research", "teaching"]);
    expect(history[1]).toMatchObject({ queued: 0, "group:research": 4, "group:teaching": 1 });
    expect(history[0]["group:teaching"]).toBe(0);
    expect(typeof history[0].time).toBe("string");
  });

  it("appends only newer tail points and trims to the retention window", () => {
    const prev = [
      { ts_ms: 1_000, in_flight: 1, queued: 0, groups: {} },
      { ts_ms: 3_000, in_flight: 2, queued: 0, groups: {} },
    ];
    const next = appendHistoryTail(prev, [
      { ts_ms: 3_000, in_flight: 2, queued: 0, groups: {} },
      { ts_ms: 5_000, in_flight: 4, queued: 1, groups: {} },
    ], 3_000);
    expect(next.map((p) => p.ts_ms)).toEqual([3_000, 5_000]);
    expect(appendHistoryTail(prev, [], 10_000)).toBe(prev);
  });

  it("thins a long history to a bounded row count, keeping the last row", () => {
    const rows = Array.from({ length: 1_800 }, (_, i) => ({ i }));
    const thinned = thinHistory(rows, 600);
    expect(thinned.length).toBeLessThanOrEqual(600);
    expect(thinned[thinned.length - 1]).toBe(rows[rows.length - 1]);
  });

  it("returns the same array reference when already within budget", () => {
    const rows = Array.from({ length: 100 }, (_, i) => ({ i }));
    expect(thinHistory(rows, 600)).toBe(rows);
  });

  it("requests the history endpoint the hook actually calls", async () => {
    const originalFetch = globalThis.fetch;
    const fetchMock = vi.fn().mockResolvedValue({
      ok: true,
      json: async () => ({ interval_ms: 2000, retention_ms: 1, oldest_ts_ms: null, points: [] }),
    });
    globalThis.fetch = fetchMock as unknown as typeof fetch;
    try {
      await fetchHistory("llama", 1234);
      expect(fetchMock).toHaveBeenCalledWith("/api/live/fairshare/history?model=llama&since_ms=1234");
      await fetchHistory(undefined);
      expect(fetchMock).toHaveBeenCalledWith("/api/live/fairshare/history");
    } finally {
      globalThis.fetch = originalFetch;
    }
  });
});

describe("global ceiling", () => {
  it("says whether the ceiling was saved or comes from the environment", () => {
    expect(ceilingNote({ configured_hard_ceiling: 512, hard_ceiling_source: "saved" })).toBe(
      "Global ceiling: 512 requests in flight across every pool, saved through the API. It is used instead of OBLETH_GLOBAL_MAX_IN_FLIGHT until it is cleared.",
    );
    expect(ceilingNote({ configured_hard_ceiling: 4096, hard_ceiling_source: "environment" })).toBe(
      "Global ceiling: 4,096 requests in flight across every pool, from OBLETH_GLOBAL_MAX_IN_FLIGHT.",
    );
    expect(ceilingNote({ configured_hard_ceiling: 4096 })).toBeNull();
  });
});
