import { snippetGatewayBase } from "@/lib/public-base";
import { obleth, type ApiKey, type KeyUsageSummary, type ModelRoute } from "@/lib/obleth";
import { accounts, type Member, type OwnedKey } from "@/lib/obleth-accounts";
import { identityKey } from "@/lib/people";
import { requirePortal } from "@/lib/portal-context";
import { ownersById, visibleKeys } from "@/lib/portal-keys";
import { safe } from "@/lib/safe";
import { PortalKeys } from "@/components/portal/portal-keys";
import { portalVisibleModels } from "@/components/portal/portal-model-summary";

export const dynamic = "force-dynamic";

export default async function PortalKeysPage() {
  const ctx = await requirePortal();
  const tenantId = ctx.current.id;
  const everyKey = ctx.current.level === "manager" || ctx.current.level === "owner";
  const sinceMs = Date.now() - 24 * 60 * 60_000;
  // Without the list of who made which key nobody's keys can be told apart,
  // so a failure to read it shows no keys rather than everyone's.
  const [keys, owned, keyUsage, models, tenant, members] = await Promise.all([
    safe(obleth.listKeys(tenantId), [] as ApiKey[]),
    safe(accounts.listOwnedKeys(tenantId), null as OwnedKey[] | null),
    safe(obleth.usageKeysSummary({ tenantId, sinceMs, limit: 500 }), [] as KeyUsageSummary[]),
    safe(obleth.listModels(), [] as ModelRoute[]),
    safe(obleth.getTenant(tenantId), null),
    everyKey ? safe(accounts.listMembers(tenantId), [] as Member[]) : ([] as Member[]),
  ]);
  const owners = ownersById(owned ?? []);
  const shown = owned ? visibleKeys(keys, owners, ctx.current.level, ctx.identity) : [];
  const ids = new Set(shown.map((k) => k.id));
  const defaultModel = portalVisibleModels(models, tenant)[0]?.model_name ?? "model-name";

  // Who made each key, for someone who sees other people's.
  const emails = new Map(members.map((m) => [identityKey(m), m.email ?? m.subject]));
  const madeBy: Record<string, string> = {};
  if (everyKey) {
    for (const k of shown) {
      const owner = owners.get(k.id);
      if (!owner) continue;
      const mine = ctx.identity !== null && identityKey(owner) === identityKey(ctx.identity);
      madeBy[k.id] = mine ? "you" : (emails.get(identityKey(owner)) ?? "someone no longer in this tenant");
    }
  }

  return (
    <PortalKeys
      tenantId={tenantId}
      keys={shown}
      keyUsage={keyUsage.filter((u) => ids.has(u.key_id))}
      gatewayBase={await snippetGatewayBase()}
      defaultModel={defaultModel}
      level={ctx.current.level}
      madeBy={madeBy}
      unreadable={owned === null}
    />
  );
}
