import { redirect } from "next/navigation";
import { PortalShell } from "@/components/portal/portal-shell";
import { getSession } from "@/lib/auth/session";
import { portalContext } from "@/lib/portal-context";
import { CONTROL_PLANE_VERSION } from "@/lib/version";

// Force-dynamic: this is a session-gated page. Avoids build-time prerender
// that would call getDb (via better-auth) without DATABASE_URL.
export const dynamic = "force-dynamic";

export default async function PortalLayout({
  children,
}: {
  children: React.ReactNode;
}) {
  const session = await getSession();
  if (!session) redirect("/login");
  if (session.status !== "active") redirect("/awaiting-approval");
  const ctx = await portalContext();
  if (!ctx) redirect("/awaiting-approval");

  return (
    <PortalShell
      username={session.email}
      tenant={{ id: ctx.current.id, name: ctx.current.name, level: ctx.current.level, personal: ctx.current.kind === "personal" }}
      tenants={ctx.tenants.map((t) => ({ id: t.id, name: t.name, level: t.level, personal: t.kind === "personal" }))}
      role={session.role}
      version={CONTROL_PLANE_VERSION}
    >
      {children}
    </PortalShell>
  );
}
