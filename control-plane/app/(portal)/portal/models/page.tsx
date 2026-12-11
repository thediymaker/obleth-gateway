import { PortalModels } from "@/components/portal/portal-models";
import { snippetGatewayBase } from "@/lib/public-base";
import { portalVisibleModels, toPortalModelSummary } from "@/components/portal/portal-model-summary";
import { requireUser } from "@/lib/auth/roles";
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
  const visible = portalVisibleModels(models, tenant)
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
