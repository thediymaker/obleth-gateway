import { notFound, redirect } from "next/navigation";
import { TenantPage } from "@/components/access/tenant-page";
import { tenantHref } from "@/lib/access-model";
import { requireAdmin } from "@/lib/auth/roles";
import { loadPeople } from "@/lib/people-data";
import { obleth, type ApiKey, type BudgetUsage, type ModelRoute } from "@/lib/obleth";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

export default async function TenantDetailPage({ params }: { params: Promise<{ name: string }> }) {
  await requireAdmin();
  const name = decodeURIComponent((await params).name);
  const all = await loadPeople();
  const tenants = all.tenants;
  const tenant = tenants.find((t) => t.name === name) ?? tenants.find((t) => t.id === name);
  if (!tenant) notFound();
  // An id leads to the name, so there is one address per tenant.
  if (tenant.name !== name) redirect(tenantHref(tenant));

  const people = all.byTenant[tenant.id] ?? [];
  const inTenant = new Set(people.map((p) => p.userId));
  const [keys, budgets, models] = await Promise.all([
    safe(obleth.listKeys(tenant.id), [] as ApiKey[]),
    safe(obleth.budgetUsage(tenant.id), [] as BudgetUsage[]),
    safe(obleth.listModels(), [] as ModelRoute[]),
  ]);

  return (
    <TenantPage
      key={tenant.id}
      tenant={tenant}
      tenants={tenants}
      keys={keys}
      // Only what the page shows: an identity's issuer and subject stay on the server.
      people={people.map((p) => ({ key: p.key, email: p.email, level: p.level, changeable: p.identity !== null }))}
      candidates={all.users.filter((u) => !inTenant.has(u.id)).map((u) => ({ id: u.id, email: u.email })).sort((a, b) => a.email.localeCompare(b.email))}
      peopleComplete={all.complete}
      budgets={budgets}
      models={models.map((m) => m.model_name).sort()}
    />
  );
}
