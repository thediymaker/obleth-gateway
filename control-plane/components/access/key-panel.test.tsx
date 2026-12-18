// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { KeyPanel } from "./key-panel";
import type { ApiKey } from "@/lib/obleth";
import type { KeyRow } from "@/lib/access-model";

vi.mock("@/app/actions", () => ({
  deleteKeyAction: vi.fn(),
  replaceKeyAction: vi.fn(),
  saveKeySettingsAction: vi.fn(async () => ({ ok: true })),
  setKeysDisabledAction: vi.fn(),
}));

const key: ApiKey = {
  id: "k1", tenant_id: "t1", name: "alice", description: "", key_prefix: "sk-abc", kind: "secret",
  identity_issuer: null, identity_subject: null, identity_claims: null, weight: 250, max_in_flight: 3,
  budget_tokens: null, budget_cost_usd: null, budget_period: null, budget_started_at: null,
  disabled: false, tracing_enabled: false, end_user_fairshare: false, background: false, created_at: "", updated_at: "",
};

let host: HTMLDivElement;
let root: Root;
const frame = () => act(async () => { await new Promise((r) => requestAnimationFrame(() => r(null))); });
const bar = () => document.querySelector('[aria-label="Unsaved changes"]');

beforeEach(() => {
  Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
  vi.stubGlobal("fetch", vi.fn(async () => new Response("[]", { status: 200, headers: { "content-type": "application/json" } })));
  host = document.createElement("div");
  document.body.append(host);
  root = createRoot(host);
});
afterEach(async () => {
  await act(async () => root.unmount());
  host.remove();
  vi.unstubAllGlobals();
});

async function show(k: ApiKey) {
  const row = { key: k, usage: null } as unknown as KeyRow;
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <KeyPanel row={row} tenants={[]} siblings={[]} onClose={() => {}} onMove={() => {}} onReplaced={() => {}} onNotice={() => {}} onEdited={() => {}} onChanged={() => {}} />
      </QueryClientProvider>,
    ),
  );
  await frame();
}

it("is clean after the first budget is saved, even though the gateway then stamps the budget's start", async () => {
  await show(key);
  const cap = document.querySelector<HTMLInputElement>('input[name="budget_tokens"]')!;
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(cap, "1500");
    cap.dispatchEvent(new Event("input", { bubbles: true }));
  });
  await frame();
  expect(bar()!.textContent).toContain("1 unsaved");
  await act(async () => [...document.querySelectorAll("button")].find((b) => b.textContent === "Save changes")!.click());
  await frame();
  await show({ ...key, budget_tokens: 1500, budget_period: "monthly", budget_started_at: "2026-12-01T00:00:00Z" });
  await frame();
  expect(bar()?.textContent ?? "").not.toContain("unsaved");
  expect(bar()?.textContent ?? "").not.toContain("budget_started_at");
});
