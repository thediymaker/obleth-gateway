import { PortalModels } from "@/components/portal/portal-models";
import { snippetGatewayBase } from "@/lib/public-base";
import { portalVisibleModels, toPortalModelSummary } from "@/components/portal/portal-model-summary";
import { requirePortal } from "@/lib/portal-context";
import { obleth, type ModelRoute, type Tenant } from "@/lib/obleth";
import { safe } from "@/lib/safe";

export const dynamic = "force-dynamic";

export default async function PortalModelsPage() {
  const ctx = await requirePortal();
  const [models, tenant] = await Promise.all([
    safe(obleth.listModels(), [] as ModelRoute[]),
    safe(obleth.getTenant(ctx.current.id), null as Tenant | null),
  ]);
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
