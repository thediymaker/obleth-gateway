import { PortalModels } from "@/components/portal/portal-models";
import { snippetGatewayBase } from "@/lib/public-base";
import { toPortalModelSummary } from "@/components/portal/portal-model-summary";
import { requireUser } from "@/lib/auth/roles";
import { lifecycleStatus } from "@/lib/models-model";
import { obleth, type ModelRoute, type Tenant } from "@/lib/obleth";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

export default async function PortalModelsPage() {
  const session = await requireUser();
  const [models, tenants] = await Promise.all([
    safe(obleth.listModels(), [] as ModelRoute[]),
    safe(obleth.listTenants(), [] as Tenant[]),
  ]);
  const tenant = tenants.find((row) => row.id === session.tenantId) ?? null;
  const allowed = tenant?.allowed_models?.filter(Boolean) ?? [];
  const visible = models
    .filter((model) => model.enabled)
    // Staged models are not advertised yet; retired ones no longer are.
    .filter((model) => ["active", "deprecated"].includes(lifecycleStatus(model)))
    .filter((model) => allowed.length === 0 || allowed.includes(model.model_name))
    .sort((a, b) => a.model_name.localeCompare(b.model_name))
    // Allowlisted DTO: the full route carries upstream URLs and secrets.
    .map(toPortalModelSummary);

  return (
    <PortalModels
      models={visible}
      tenant={tenant}
      gatewayBase={await snippetGatewayBase()}
    />
  );
}
