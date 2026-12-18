import { AuditLog } from "@/components/audit/audit-log";
import { AUDIT_PAGE, buildNames, filtersFromParams, queryFor, type LiveThings } from "@/lib/audit-model";
import { requireAdmin } from "@/lib/auth/roles";
import { obleth, type AuditEntry } from "@/lib/obleth";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

export default async function AuditPage({ searchParams }: { searchParams: Promise<Record<string, string | undefined>> }) {
  await requireAdmin();
  const filters = filtersFromParams(await searchParams);
  // A list that can't be read is null, so its things show as unknown, not deleted.
  const [entries, models, tenants, keys, mcp, collections, deployments, recipes, groups] = await Promise.all([
    // Null when the log can't be read, so an outage doesn't read as no changes.
    safe(obleth.auditQuery({ ...queryFor(filters), limit: AUDIT_PAGE }), null),
    safe(obleth.listModels(), null),
    safe(obleth.listTenants(), null),
    safe(obleth.listKeyFields(["id", "name", "key_prefix"] as const), null),
    safe(obleth.listMcpServers(), null),
    safe(obleth.listCollections(), null),
    safe(obleth.listManagedModels(), null),
    safe(obleth.listRecipes(), null),
    safe(obleth.listFairshareGroups(), null),
  ]);
  // Names of deleted things come from the log itself, so they're looked up over a wider window.
  const history = await safe(obleth.auditQuery({ limit: 1000, action: "create_model,create_tenant,create_key,create_mcp_server,create_knowledge_collection,upload_knowledge_document,create_recipe" }), [] as AuditEntry[]);
  const live: LiveThings = {};
  const current: Record<string, string> = {};
  const add = <T,>(type: string, list: T[] | null, id: (t: T) => string, name?: (t: T) => string) => {
    if (!list) return;
    live[type] = list.map(id);
    if (name) for (const t of list) current[id(t)] = name(t);
  };
  add("model", models, (m) => m.id, (m) => m.model_name);
  add("tenant", tenants, (t) => t.id, (t) => t.name);
  add("api_key", keys, (k) => k.id, (k) => k.name || k.key_prefix);
  add("mcp_server", mcp, (s) => s.id, (s) => s.name);
  add("knowledge_collection", collections, (c) => c.id, (c) => c.name);
  // A deployment is its model's: the same id, named with it.
  add("managed_model", deployments, (d) => d.model_id);
  add("recipe", recipes, (r) => r.id, (r) => r.name);
  // Groups are recorded by name.
  add("fairshare_group", groups, (g) => g.name, (g) => g.name);
  const names = buildNames(current, [...(entries ?? []), ...history]);
  return <AuditLog key={JSON.stringify(filters)} entries={entries} filters={filters} names={names} live={live} total={null} />;
}
