import { TenantsList } from "@/components/access/tenants-list";
import { countKeys } from "@/lib/access-model";
import { requireAdmin } from "@/lib/auth/roles";
import { loadPeople } from "@/lib/people-data";
import { obleth, type BudgetUsage, type UsageAgg } from "@/lib/obleth";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

const DAY_MS = 86_400_000;

export default async function TenantsPage() {
  await requireAdmin();
  const now = new Date();
  const monthStart = new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), 1)).toISOString().slice(0, 10);
  const [people, keys, usage24h, budgets, month] = await Promise.all([
    loadPeople(),
    safe(obleth.listKeyFields(["tenant_id", "disabled"] as const), []),
    safe(obleth.usage({ sinceMs: now.getTime() - DAY_MS }), [] as UsageAgg[]),
    safe(obleth.budgetUsage(), [] as BudgetUsage[]),
    // Null when it can't be read, so the spend shows as unknown, not $0.
    safe(obleth.usageDaily({ startDay: monthStart, endDay: now.toISOString().slice(0, 10), groupBy: "tenant" }), null),
  ]);
  let monthSpend: Record<string, number> | null = null;
  if (month) {
    monthSpend = {};
    for (const row of month) monthSpend[row.tenant_id] = (monthSpend[row.tenant_id] ?? 0) + Number(row.cost_usd);
  }

  return (
    <TenantsList
      tenants={people.tenants}
      keyCounts={countKeys(keys)}
      users={people.users}
      // One entry per person per tenant they are in, linked or a member.
      inTenants={Object.entries(people.byTenant).flatMap(([tenantId, list]) => list.map(() => ({ tenantId })))}
      usage24h={usage24h}
      budgets={budgets}
      monthSpend={monthSpend}
    />
  );
}
