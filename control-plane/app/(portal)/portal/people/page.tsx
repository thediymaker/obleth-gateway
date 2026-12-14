import { redirect } from "next/navigation";
import { PortalPeople } from "@/components/portal/portal-people";
import { tenantPeople } from "@/lib/memberships";
import { requirePortal } from "@/lib/portal-context";

export const dynamic = "force-dynamic";

/** Who is in the tenant, for its managers. */
export default async function PortalPeoplePage() {
  const ctx = await requirePortal();
  if (ctx.current.level !== "manager" || ctx.current.kind === "personal") redirect("/portal/keys");
  const people = await tenantPeople(ctx.current.id);
  return (
    <PortalPeople
      tenantId={ctx.current.id}
      tenantName={ctx.current.name}
      me={ctx.user.email}
      // Only what the page shows: an identity's issuer and subject stay on the server.
      people={people.map((p) => ({ key: p.key, email: p.email, level: p.level, changeable: p.identity !== null }))}
    />
  );
}
