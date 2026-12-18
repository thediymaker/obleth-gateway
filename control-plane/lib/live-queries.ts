// The /api/live reads that several pages share, each under one query key so
// react-query holds one copy and sends one request for every component that
// asks for it. Spread one into useQuery and add the page's own polling.
import type { QueryClient } from "@tanstack/react-query";
import type { CapacityDiscoveryView, FairshareLiveView, ModelHealthSummary, ModelRoute } from "@/lib/obleth";
import { getJson } from "@/lib/utils";

export const fairshareLiveQuery = {
  queryKey: ["fairshare-live"],
  queryFn: () => getJson<FairshareLiveView>("/api/live/fairshare"),
} as const;

export const modelRoutesQuery = {
  queryKey: ["model-routes"],
  queryFn: () => getJson<ModelRoute[]>("/api/live/models"),
} as const;

/** Every model's health, as the Overview and Models lists show it. */
export const modelHealthQuery = {
  queryKey: ["model-health"],
  queryFn: () => getJson<ModelHealthSummary[]>("/api/live/models/health"),
} as const;

/** One model's health checks, as its page shows them. */
export const modelHealthDetailKey = (id: string) => ["model-health-detail", id] as const;

/** After health is checked by hand: the summary, and each checked model's own checks. */
export function refreshModelHealth(client: QueryClient, ids: string[] = []) {
  return Promise.all([
    client.invalidateQueries({ queryKey: modelHealthQuery.queryKey }),
    ...ids.map((id) => client.invalidateQueries({ queryKey: modelHealthDetailKey(id) })),
  ]);
}

export const capacityDiscoveryQuery = {
  queryKey: ["capacity-discovery"],
  queryFn: () => getJson<CapacityDiscoveryView>("/api/live/capacity/discovery"),
} as const;
