import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { RequestLogs } from "./request-logs";
import type { KeyOption } from "@/lib/logs-model";
import type { UsageLogEntry } from "@/lib/obleth";

vi.mock("next/link", () => ({ default: ({ href, children, ...rest }: { href: string; children: React.ReactNode }) => <a href={href} {...rest}>{children}</a> }));

const now = Date.now();
const entry = (over: Partial<UsageLogEntry> = {}): UsageLogEntry => ({
  request_id: "7c1e40a2-1111-2222-3333-444455556666", ts_ms: now - 12_000, tenant_id: "t-cs", key_id: "k-1", model: "glm-5-3",
  request_type: "chat", session_id: "sess_8f2c", session_id_source: "client", device_id: "", admission: "fast", status_code: 200,
  input_tokens: 1200, output_tokens: 300, total_tokens: 1500, queue_wait_ms: 0, ttft_ms: 400, total_ms: 2400,
  cache_status: "off", cost_usd: 0.002, energy_wh: 0, energy_cost_usd: 0, co2_g: 0,
  tenant_name: "cs-teaching", key_name: "canvas-tutor", key_prefix: "sk-ct9", has_trace: false, ...over,
});

const calls: string[] = [];
let root: Root;
let host: HTMLDivElement;

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  calls.length = 0;
  vi.stubGlobal("fetch", vi.fn(async (url: string) => {
    calls.push(url);
    const body = url.includes("/facets")
      ? {
          status_codes: [{ value: "200", label: "", requests: 38, errors: 0 }, { value: "502", label: "", requests: 2, errors: 2 }],
          models: [{ value: "glm-5-3", label: "", requests: 30, errors: 2 }],
          tenants: [{ value: "t-cs", label: "cs-teaching", requests: 40, errors: 2 }],
          keys: [{ value: "k-1", label: "canvas-tutor · sk-ct9", requests: 40, errors: 2 }],
          request_types: [{ value: "chat", label: "", requests: 40, errors: 2 }],
          error_classes: [{ value: "", label: "", requests: 38, errors: 0 }, { value: "upstream_error", label: "", requests: 1, errors: 1 }, { value: "limit", label: "", requests: 1, errors: 1 }],
          failures: [{ status_code: 502, model: "granite41-30b", requests: 2 }],
        }
      : url.includes("/histogram")
      ? { bucket_ms: 60_000, buckets: [{ bucket_ms: Math.floor((now - 60_000) / 60_000) * 60_000, requests: 40, errors: 2, platform_errors: 1 }] }
      : url.includes("status=error")
        ? [entry({ request_id: "bad00000-0000-0000-0000-000000000000", status_code: 502, cost_usd: 0, output_tokens: 0, ttft_ms: 0 })]
        : [entry({ error_class: "", error_reason: "" }), entry({ request_id: "abcd0000-0000-0000-0000-000000000000", model: "kimi-k2-7-code", status_code: 429, cost_usd: 0, total_ms: 3, error_class: "limit", error_reason: "Rate limit of 60 requests a minute reached for key canvas-tutor" })];
    return { ok: true, json: async () => body } as Response;
  }));
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
  localStorage.clear();
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

const KEYS: KeyOption[] = [{ id: "k-1", name: "canvas-tutor", prefix: "sk-ct9", tenantId: "t-cs" }];

async function render(keys: KeyOption[] = KEYS, settle: () => Promise<unknown> = () => new Promise((r) => setTimeout(r, 0))) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () => {
    root.render(
      <QueryClientProvider client={client}>
        <RequestLogs
          tenants={[{ id: "t-cs", name: "cs-teaching" }]}
          models={["glm-5-3", "kimi-k2-7-code"]}
          keys={keys}
        />
      </QueryClientProvider>,
    );
  });
  await act(async () => { await settle(); });
}

const type = (el: HTMLInputElement, value: string) => {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
};

describe("the request log", () => {
  it("counts the window from the histogram and lists the requests", async () => {
    await render();
    expect(host.textContent).toContain("40 requests in the last hour · 5.0% failed");
    const rows = host.querySelectorAll("tbody tr");
    expect(rows).toHaveLength(2);
    expect(rows[1].textContent).toContain("429");
    // A failed row says why, in plain words, with the reason as recorded.
    expect(rows[1].textContent).toContain("Over limit or budget");
    expect(rows[1].textContent).toContain("Rate limit of 60 requests a minute reached");
    expect(rows[0].textContent).not.toContain("HTTP");
    // The header and the strip split the failures by side.
    expect(host.textContent).toContain("5.0% failed, 2.5% on the platform's side");
    expect(host.querySelector('[aria-label="Requests over time"]')!.textContent).toContain("Failed on the platform");
    expect(calls.some((c) => c.startsWith("/api/live/usage/logs/histogram?"))).toBe(true);
  });

  it("applies what is typed in the search box as filters to both reads", async () => {
    await render();
    const box = host.querySelector<HTMLInputElement>('input[aria-label="Search requests"]')!;
    await act(async () => type(box, "status:error model:glm-5-3"));
    await act(async () => box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    const last = calls.filter((c) => c.includes("status=error"));
    expect(last.some((c) => c.startsWith("/api/live/usage/logs?") && c.includes("model=glm-5-3"))).toBe(true);
    expect(last.some((c) => c.startsWith("/api/live/usage/logs/histogram?"))).toBe(true);
    expect(host.querySelectorAll("tbody tr")).toHaveLength(1);
    expect(box.value).toBe("");
  });

  it("filters to one side's failures, and one kind, from the search box", async () => {
    await render();
    const box = host.querySelector<HTMLInputElement>('input[aria-label="Search requests"]')!;
    await act(async () => type(box, "fault:platform class:capacity,network"));
    await act(async () => box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    const sent = calls.filter((c) => c.includes("fault=platform") && c.includes("error_class=capacity%2Cnetwork"));
    expect(sent.some((c) => c.startsWith("/api/live/usage/logs?"))).toBe(true);
    expect(sent.some((c) => c.startsWith("/api/live/usage/logs/histogram?"))).toBe(true);
    expect(sent.some((c) => c.startsWith("/api/live/usage/logs/facets?"))).toBe(true);
    expect(host.textContent).toContain("Failed on the platform's side");
    expect(host.textContent).toContain("Why: No capacity, Couldn't reach the model");
    expect(host.querySelector('[aria-label="Failures by"]')).not.toBeNull();
  });

  it("says when a search token matches nothing", async () => {
    await render();
    const box = host.querySelector<HTMLInputElement>('input[aria-label="Search requests"]')!;
    await act(async () => type(box, "team:nobody"));
    await act(async () => box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    expect(host.textContent).toContain("Didn't recognise team:nobody");
  });

  it("opens a request in the side panel with its account and numbers", async () => {
    await render();
    await act(async () => (host.querySelectorAll("tbody tr")[0] as HTMLElement).click());
    const panel = document.querySelector('[role="dialog"]')!;
    expect(panel.textContent).toContain("Answered in 2.4 s");
    expect(panel.textContent).toContain("First token after 400 ms, finished at 2.4 s.");
    expect(panel.textContent).toContain("canvas-tutor");
    // ↓ moves to the next request in the list.
    await act(async () => document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown" })));
    expect(document.querySelector('[role="dialog"]')!.textContent).toContain("Too many requests");
  });

  it("keeps a request open when the list moves on without it", async () => {
    await render();
    await act(async () => (host.querySelectorAll("tbody tr")[0] as HTMLElement).click());
    expect(document.querySelector('[role="dialog"]')!.textContent).toContain("Answered in 2.4 s");
    // The next read of the list (here, for a filter) no longer has the row.
    const box = host.querySelector<HTMLInputElement>('input[aria-label="Search requests"]')!;
    await act(async () => type(box, "status:error"));
    await act(async () => box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(host.querySelectorAll("tbody tr")).toHaveLength(1);
    expect(host.querySelector("tbody")!.textContent).toContain("502");
    const panel = document.querySelector('[role="dialog"]')!;
    expect(panel.textContent).toContain("Answered in 2.4 s");
    // Off the list, it has no neighbours to step to.
    expect(panel.querySelector<HTMLButtonElement>('button[aria-label="Newer request"]')!.disabled).toBe(true);
    expect(panel.querySelector<HTMLButtonElement>('button[aria-label="Older request"]')!.disabled).toBe(true);
    await act(async () => document.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown" })));
    expect(document.querySelector('[role="dialog"]')!.textContent).toContain("Answered in 2.4 s");
  });

  it("holds the live list still while a request is open, and resumes when it closes", async () => {
    vi.useFakeTimers();
    try {
      const reads = () => calls.filter((c) => c.startsWith("/api/live/usage/logs?")).length;
      await render(KEYS, () => vi.advanceTimersByTimeAsync(0));
      const before = reads();
      await act(async () => { await vi.advanceTimersByTimeAsync(5_100); });
      expect(reads()).toBeGreaterThan(before);

      await act(async () => (host.querySelectorAll("tbody tr")[0] as HTMLElement).click());
      const held = reads();
      await act(async () => { await vi.advanceTimersByTimeAsync(16_000); });
      expect(reads()).toBe(held);
      expect(document.querySelector('[role="dialog"]')!.textContent).toContain("Answered in 2.4 s");

      await act(async () => document.querySelector<HTMLButtonElement>('[role="dialog"] button[aria-label="Close"]')!.click());
      await act(async () => { await vi.advanceTimersByTimeAsync(5_100); });
      expect(reads()).toBeGreaterThan(held);
    } finally {
      vi.useRealTimers();
    }
  });

  it("finds any key in the Key menu, however many there are", async () => {
    const many: KeyOption[] = Array.from({ length: 1200 }, (_, i) => ({ id: `k-${i}`, name: `class-${String(i).padStart(4, "0")}`, prefix: `sk-${i}`, tenantId: "t-cs" }));
    await render([...many, { id: "k-late", name: "zlee379-opencode-testing", prefix: "sk_b1b5", tenantId: "t-cs" }]);
    await act(async () => host.querySelector('button[aria-label="Key"]')!.dispatchEvent(new MouseEvent("pointerdown", { bubbles: true, button: 0 })));
    const menu = document.querySelector('[role="menu"]')!;
    // The menu draws the first hundred (after "Any key") and says so.
    expect(menu.querySelectorAll('[role="menuitem"]')).toHaveLength(100);
    expect(menu.textContent).toContain("First 100 of 1,202. Type to find the rest.");
    await act(async () => type(menu.querySelector<HTMLInputElement>('input[aria-label="Find a key"]')!, "zlee"));
    const found = [...menu.querySelectorAll<HTMLElement>('[role="menuitem"]')];
    expect(found.map((o) => o.textContent)).toEqual(["zlee379-opencode-testingsk_b1b5 · cs-teaching"]);
    await act(async () => found[0].click());
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(calls.some((c) => c.startsWith("/api/live/usage/logs?") && c.includes("key_id=k-late"))).toBe(true);
  });

  it("filters to a request's session from the panel", async () => {
    await render();
    await act(async () => (host.querySelectorAll("tbody tr")[0] as HTMLElement).click());
    const button = [...document.querySelectorAll('[role="dialog"] button')].find((b) => b.textContent === "This session") as HTMLButtonElement;
    await act(async () => button.click());
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(calls.some((c) => c.includes("session_id=sess_8f2c"))).toBe(true);
    expect(host.textContent).toContain("sess_8f2c");
  });

  it("breaks the window down, and narrows the list to what is clicked", async () => {
    await render();
    const panel = host.querySelector('[aria-label="What\'s in this window"]')!;
    expect(panel.textContent).toContain("502 Bad gateway");
    expect(panel.textContent).toContain("canvas-tutor · sk-ct9");
    // Why the failures failed, with each side named and successes left out.
    expect(panel.textContent).toContain("Why it failed");
    expect(panel.textContent).toContain("Model server error · Platform");
    expect(panel.textContent).toContain("Over limit or budget · Caller");
    const why = [...panel.querySelectorAll("button")].find((b) => b.textContent?.startsWith("Model server error"))!;
    await act(async () => why.click());
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(calls.some((c) => c.startsWith("/api/live/usage/logs?") && c.includes("error_class=upstream_error"))).toBe(true);
    const pair = [...panel.querySelectorAll("button")].find((b) => b.textContent?.includes("granite41-30b"))!;
    await act(async () => pair.click());
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    expect(calls.some((c) => c.startsWith("/api/live/usage/logs?") && c.includes("status_code=502") && c.includes("model=granite41-30b"))).toBe(true);
    expect(host.textContent).toContain("HTTP 502");
    // Looking at failures, the panel says so.
    expect(host.querySelector('[aria-label="Failures by"]')).not.toBeNull();
  });

  it("pauses to page back through history", async () => {
    await render();
    const older = [...host.querySelectorAll("button")].find((b) => b.textContent === "That's all" || b.textContent === "Load older")!;
    // Two rows is under a page, so there is nothing older.
    expect(older.textContent).toBe("That's all");
    const live = [...host.querySelectorAll("button")].find((b) => b.textContent === "Live")!;
    await act(async () => live.click());
    expect([...host.querySelectorAll("button")].some((b) => b.textContent === "Paused")).toBe(true);
  });
});

describe("paging back through a busy log", () => {
  // A feed of numbered requests, newest first, read the way the gateway reads
  // it: within the window, strictly older than the (time, id) cursor.
  let feed: UsageLogEntry[];
  let failNext = false;
  const id = (n: number) => `r${String(n).padStart(4, "0")}`;
  const add = (from: number, to: number, ts: (n: number) => number) => {
    for (let n = from; n <= to; n++) feed.push(entry({ request_id: id(n), model: id(n), ts_ms: ts(n) }));
  };
  const pages = () => calls.filter((c) => c.startsWith("/api/live/usage/logs?") && c.includes("before_ms="));
  const shown = () => [...host.querySelectorAll("tbody tr")].map((tr) => tr.textContent);
  const button = (label: string) => [...host.querySelectorAll("button")].find((b) => b.textContent === label);
  const click = async (label: string) => {
    await act(async () => button(label)!.click());
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  };

  beforeEach(() => {
    feed = [];
    failNext = false;
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      calls.push(url);
      const q = new URL(url, "http://x").searchParams;
      if (url.includes("/histogram")) return { ok: true, json: async () => ({ bucket_ms: 60_000, buckets: [] }) } as unknown as Response;
      if (url.includes("/facets")) return { ok: true, json: async () => ({ status_codes: [], models: [], tenants: [], keys: [], request_types: [], error_classes: [], failures: [] }) } as unknown as Response;
      if (q.has("before_ms") && failNext) {
        failNext = false;
        return { ok: false, status: 503, json: async () => ({}) } as unknown as Response;
      }
      const until = Number(q.get("until_ms") ?? Infinity);
      const before = q.has("before_ms") ? [Number(q.get("before_ms")), q.get("before_request_id")!] as const : null;
      const page = feed
        .filter((r) => r.ts_ms <= until && (!before || r.ts_ms < before[0] || (r.ts_ms === before[0] && r.request_id < before[1])))
        .sort((a, b) => b.ts_ms - a.ts_ms || (a.request_id < b.request_id ? 1 : -1))
        .slice(0, Number(q.get("limit") ?? 50));
      return { ok: true, json: async () => page } as unknown as Response;
    }));
  });

  // Each row's model names its request, so the list can be read back in order.
  const ids = () => [...host.querySelectorAll("tbody tr td:nth-child(3) span:first-child")].map((s) => s.textContent);

  it("continues from the rows on screen when newer requests arrive before paging", async () => {
    const base = Date.now() - 600_000;
    add(0, 119, (n) => base + n * 1_000);
    await render();
    expect(shown()).toHaveLength(50);
    // Three requests arrive after the last poll, then the list pages back.
    add(120, 122, (n) => Date.now() - 1_000 + n - 120);
    await click("Load older");
    expect(button("Paused")).toBeDefined();
    const got = ids();
    expect(got).toEqual(Array.from({ length: 100 }, (_, i) => id(119 - i)));
    expect(new Set(got).size).toBe(100);
  });

  it("keeps its place after a failed page and tries again from it", async () => {
    const base = Date.now() - 600_000;
    add(0, 119, (n) => base + n * 1_000);
    await render();
    failNext = true;
    await click("Load older");
    expect(host.textContent).toContain("Couldn't load older requests.");
    expect(shown()).toHaveLength(50);
    await click("Try again");
    expect(host.textContent).not.toContain("Couldn't load older requests.");
    expect(ids()).toEqual(Array.from({ length: 100 }, (_, i) => id(119 - i)));
    const [failed, retried] = pages();
    expect(retried).toBe(failed);
  });

  it("does not page back from the last filter's rows while the new filter's are read", async () => {
    const base = Date.now() - 600_000;
    add(0, 119, (n) => base + n * 1_000);
    await render();
    const answer = globalThis.fetch;
    let release = () => {};
    const held = new Promise<void>((r) => { release = r; });
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      if (url.startsWith("/api/live/usage/logs?") && url.includes("model=glm-5-3")) await held;
      return answer(url);
    }));
    const box = host.querySelector<HTMLInputElement>('input[aria-label="Search requests"]')!;
    await act(async () => type(box, "model:glm-5-3"));
    await act(async () => box.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true })));
    // The rows shown are still the ones read without the filter.
    expect(shown()).toHaveLength(50);
    expect(button("Load older")!.disabled).toBe(true);
    await click("Load older");
    expect(pages()).toHaveLength(0);
    release();
    await vi.waitFor(async () => {
      await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
      expect(button("Load older")!.disabled).toBe(false);
    });
    await click("Load older");
    expect(pages()).toHaveLength(1);
    expect(pages()[0]).toContain("model=glm-5-3");
  });

  it("stops at an empty page", async () => {
    const base = Date.now() - 600_000;
    add(0, 99, (n) => base + n * 1_000);
    await render();
    await click("Load older");
    expect(shown()).toHaveLength(100);
    expect(button("Load older")).toBeDefined();
    await click("Load older");
    expect(shown()).toHaveLength(100);
    expect(button("That's all")!.disabled).toBe(true);
  });
});

describe("when the gateway can't be read", () => {
  it("says so in the header, the breakdown and the list, instead of 0 requests", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => ({ ok: false, status: 502, json: async () => ({}) }) as Response));
    await render();
    expect(host.textContent).toContain("Can't read the request count right now");
    expect(host.textContent).toContain("Can't read the breakdown right now");
    expect(host.textContent).toContain("Can't read the request log right now");
    expect(host.textContent).not.toContain("0 requests");
    expect(host.textContent).not.toContain("No requests match");
  });
});
