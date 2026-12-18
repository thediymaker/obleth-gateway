// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { AuditLog } from "./audit-log";
import { AUDIT_PAGE, filtersFromParams } from "@/lib/audit-model";
import type { AuditEntry } from "@/lib/obleth";

const replace = vi.fn();
const refresh = vi.fn();
vi.mock("next/navigation", () => ({ useRouter: () => ({ replace, push: vi.fn(), refresh }), usePathname: () => "/audit" }));

let root: Root;
let host: HTMLDivElement;
beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  replace.mockClear();
  refresh.mockClear();
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

const entries: AuditEntry[] = [
  { id: 10, ts: "2026-09-25T22:38:00Z", actor: "admin", action: "set_auto_router_settings", entity_type: "settings", entity_id: "auto_router", detail: { classifier_model: "router-classifier-v2" } },
  { id: 9, ts: "2026-09-25T22:10:00Z", actor: "admin", action: "set_auto_router_settings", entity_type: "settings", entity_id: "auto_router", detail: { classifier_model: "router-classifier-v1" } },
  { id: 8, ts: "2026-09-25T17:29:00Z", actor: "jdoe@example.edu", action: "create_key", entity_type: "api_key", entity_id: "k1", detail: { tenant_id: "t1", prefix: "sk_22e7" } },
  ...["m1", "m2", "m3", "m4"].map((m, i) => ({ id: 7 - i, ts: `2026-09-25T16:06:${String(40 - i * 5).padStart(2, "0")}Z`, actor: "admin", action: "update_model", entity_type: "model", entity_id: m, detail: {} })),
];
const names = { k1: "comfy-ui", t1: "service-accounts", m1: "qwen38-27b", m2: "qwen36-27b", m3: "flux-2", m4: "wan-2-2" };

describe("the audit log", () => {
  it("reads as sentences, folds bursts, and shows what a change changed", async () => {
    await act(async () => root.render(<AuditLog entries={entries} filters={filtersFromParams({ range: "all" })} names={names} live={{ api_key: ["k1"], tenant: ["t1"], model: ["m1", "m2", "m3", "m4"] }} total={null} />));
    const list = host.querySelector('[aria-label="Changes"]')!;
    expect(list.textContent).toContain("jdoe@example.edu made key comfy-ui in service-accounts");
    expect(list.textContent).toContain("admin token changed 4 models: qwen38-27b, qwen36-27b, flux-2 and 1 more");
    expect(list.textContent).toContain("classifier model router-classifier-v1 → router-classifier-v2");
    expect(host.querySelector<HTMLAnchorElement>('a[href="/keys?key=k1"]')).toBeTruthy();
    const burst = [...host.querySelectorAll("button")].find((b) => b.textContent === "4 changes ›")!;
    await act(async () => burst.click());
    expect(list.textContent).toContain("wan-2-2");
  });

  it("keeps its filters in the address", async () => {
    await act(async () => root.render(<AuditLog entries={entries} filters={filtersFromParams({})} names={names} live={{}} total={null} />));
    await act(async () => [...host.querySelectorAll("button")].find((b) => b.textContent === "30 days")!.click());
    expect(replace).toHaveBeenCalledWith("/audit?range=30d", { scroll: false });
  });
});

describe("deleted things", () => {
  const ev = (id: number, action: string, entity_type: string, entity_id: string): AuditEntry => ({ id, ts: `2026-09-25T12:${String(59 - id).padStart(2, "0")}:00Z`, actor: `p${id}@example.edu`, action, entity_type, entity_id, detail: {} });
  const log = [
    ev(1, "update_recipe", "recipe", "r1"),
    ev(2, "set_fairshare_group_weight", "fairshare_group", "research"),
    ev(3, "upload_knowledge_document", "knowledge_document", "d1"),
    ev(4, "delete_model", "model", "m-gone"),
    ev(5, "update_tenant", "tenant", "t1"),
  ];
  const named = { r1: "vllm-large", research: "research", d1: "handbook.pdf", "m-gone": "old-model", t1: "teaching" };

  it("marks only what a list that was read no longer has", async () => {
    // Recipes, groups and models were read; tenants couldn't be; documents have no list.
    const live = { recipe: ["r1"], fairshare_group: ["research"], model: ["m-live"] };
    await act(async () => root.render(<AuditLog entries={log} filters={filtersFromParams({ range: "all" })} names={named} live={live} total={null} />));
    const list = host.querySelector('[aria-label="Changes"]')!.textContent!;
    expect(list).toContain("old-model (deleted)");
    expect(list.match(/\(deleted\)/g)).toHaveLength(1);
    for (const name of ["vllm-large", "research", "handbook.pdf", "teaching"]) expect(list).toContain(name);
    expect(host.querySelector('a[href="/fairshare/groups"]')).toBeTruthy();
  });
});

describe("when the audit log can't be read", () => {
  const all = filtersFromParams({ range: "all" });
  const button = (text: string) => [...host.querySelectorAll("button")].find((b) => b.textContent === text);
  const settle = () => act(async () => { await new Promise((r) => setTimeout(r, 0)); });

  it("says so, instead of no changes, and tries again", async () => {
    await act(async () => root.render(<AuditLog entries={null} filters={all} names={names} live={{}} total={null} />));
    expect(host.textContent).toContain("Can't read the audit log right now.");
    expect(host.textContent).not.toContain("No changes");
    expect(host.textContent).not.toContain("That's everything.");
    await act(async () => button("Try again")!.click());
    expect(refresh).toHaveBeenCalled();
  });

  it("still says there are no changes when the log is empty", async () => {
    await act(async () => root.render(<AuditLog entries={[]} filters={all} names={names} live={{}} total={null} />));
    expect(host.textContent).toContain("No changes in view.");
    expect(host.textContent).toContain("That's everything.");
  });

  it("keeps what it has and its place when an older page fails", async () => {
    const page: AuditEntry[] = Array.from({ length: AUDIT_PAGE }, (_, i) => ({ id: 1_000 - i, ts: "2026-09-25T12:00:00Z", actor: "admin", action: "update_model", entity_type: "model", entity_id: `m${i}`, detail: {} }));
    const urls: string[] = [];
    let status = 503;
    vi.stubGlobal("fetch", vi.fn(async (url: string) => {
      urls.push(url);
      return new Response(JSON.stringify(status === 200 ? [entries[2]] : { error: "unavailable" }), { status });
    }));
    await act(async () => root.render(<AuditLog entries={page} filters={all} names={names} live={{}} total={null} />));
    await act(async () => button("Load older")!.click());
    await settle();
    expect(host.textContent).toContain(`${AUDIT_PAGE} changes shown · couldn't load older changes`);
    expect(host.textContent).not.toContain("That's everything.");
    status = 200;
    await act(async () => button("Try again")!.click());
    await settle();
    expect(urls).toHaveLength(2);
    expect(urls[1]).toBe(urls[0]);
    expect(urls[0]).toContain(`before_id=${1_000 - AUDIT_PAGE + 1}`);
    expect(host.textContent).not.toContain("couldn't load older changes");
    expect(host.textContent).toContain("That's everything.");
    expect(host.textContent).toContain(`${AUDIT_PAGE + 1}`);
  });
});
