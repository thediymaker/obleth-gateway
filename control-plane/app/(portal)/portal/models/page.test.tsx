import { expect, it, vi } from "vitest";
import type { ReactElement } from "react";
import type { ModelRoute } from "@/lib/obleth";

const route = (model_name: string, over: Partial<ModelRoute> = {}) => ({ id: model_name, model_name, model_type: "chat", enabled: true, ...over }) as ModelRoute;
// What /v1/models answers a key of tenant t1: alpha and delta only.
const models = [
  route("delta"),
  route("alpha", { listed: true }),
  route("a-bench", { listed: false }),
  route("web", { model_type: "search" }),
  route("staged", { lifecycle: { status: "staged" } } as Partial<ModelRoute>),
  route("off", { enabled: false }),
  route("other"),
];
vi.mock("next/headers", () => ({ headers: async () => new Headers({ host: "ai.example.edu" }) }));
vi.mock("@/lib/portal-context", () => ({
  requirePortal: async () => ({ current: { id: "t1", name: "lab", kind: "standard", level: "linked" }, identity: null }),
}));
vi.mock("@/lib/obleth-accounts", () => ({ accounts: { listOwnedKeys: async () => [], listMembers: async () => [] } }));
vi.mock("@/lib/obleth", () => ({
  obleth: {
    listModels: async () => models,
    getTenant: async () => ({ id: "t1", allowed_models: ["alpha", "a-bench", "web", "staged", "off", "delta"] }),
    listKeys: async () => [],
    usageKeysSummary: async () => [],
  },
}));
import PortalModelsPage from "./page";
import PortalKeysPage from "../keys/page";

it("lists the models /v1/models lists for the tenant's keys", async () => {
  const page = (await PortalModelsPage()) as ReactElement<{ models: { model_name: string }[] }>;
  expect(page.props.models.map((m) => m.model_name)).toEqual(["alpha", "delta"]);
});

it("writes the Keys page's snippets for the first of those models", async () => {
  const keys = (await PortalKeysPage()) as ReactElement<{ defaultModel: string }>;
  expect(keys.props.defaultModel).toBe("alpha");
});
