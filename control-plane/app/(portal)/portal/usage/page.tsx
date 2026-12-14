import { PortalUsage } from "@/components/portal/portal-usage";
import { snippetGatewayBase } from "@/lib/public-base";
import { obleth, type ApiKey, type KeyUsageSummary, type UsageAgg, type UsageLogEntry } from "@/lib/obleth";
import { accounts, type OwnedKey } from "@/lib/obleth-accounts";
import { requirePortal } from "@/lib/portal-context";
import { ownersById, visibleKeys } from "@/lib/portal-keys";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

export default async function PortalUsagePage() {
  const ctx = await requirePortal();
  const tenantId = ctx.current.id;
  const sinceMs = Date.now() - 24 * 60 * 60_000;
  const [usage, keyUsage, recent, keys, owned] = await Promise.all([
    safe(obleth.usage({ tenantId }), [] as UsageAgg[]),
    safe(obleth.usageKeysSummary({ tenantId, sinceMs, limit: 100 }), [] as KeyUsageSummary[]),
    safe(obleth.usageLogs({ tenantId, sinceMs, limit: 50 }), [] as UsageLogEntry[]),
    safe(obleth.listKeys(tenantId), [] as ApiKey[]),
    safe(accounts.listOwnedKeys(tenantId), null as OwnedKey[] | null),
  ]);
  // The tenant's totals are everyone's to see. What each key did, and the
  // recent requests, are shown for the keys this person sees on the Keys page.
  const everyKey = ctx.current.level === "manager" || ctx.current.level === "owner";
  const mine = new Set((owned ? visibleKeys(keys, ownersById(owned), ctx.current.level, ctx.identity) : []).map((k) => k.id));
  const seen = (keyId: string) => everyKey || mine.has(keyId);
  return (
    <PortalUsage
      usage={usage}
      keyUsage={keyUsage.filter((u) => seen(u.key_id))}
      recent={recent.filter((r) => seen(r.key_id))}
      gatewayBase={await snippetGatewayBase()}
    />
  );
}
