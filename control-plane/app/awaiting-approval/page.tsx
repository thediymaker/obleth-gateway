import { getSession } from "@/lib/auth/session";
import { redirect } from "next/navigation";
import type { SessionUser } from "@/lib/auth/session";
import { portalAccess } from "@/lib/portal-context";
import { SignOutButton } from "./sign-out-button";

export const dynamic = "force-dynamic";

/**
 * Determines where an awaiting-approval visitor should be redirected, or null
 * if they should stay on this page.
 *
 * Cases:
 *   no session          → "/login"
 *   active + admin      → "/"
 *   active + user + tenant → "/portal/models"
 *   active + user + no tenant → null  (terminal state — stay and show message)
 *   active + user + gateway silent → null  (stay; the page says the gateway did not answer)
 *   pending             → null  (stay and show "awaiting approval" message)
 */
export function awaitingApprovalTarget(
  s: SessionUser | null,
  /** Whether the account is in any tenant: linked to one, or a member of one. */
  hasTenant: boolean = Boolean(s?.tenantId),
): "/" | "/portal/models" | "/login" | null {
  if (!s) return "/login";
  if (s.status === "active" && s.role === "admin") return "/";
  if (s.status === "active" && s.role !== "admin" && hasTenant) return "/portal/models";
  return null;
}

export default async function AwaitingApprovalPage() {
  const s = await getSession();
  const access = s ? await portalAccess(s) : "none";
  const hasTenant = access === "some";
  const target = awaitingApprovalTarget(s, hasTenant);
  if (target) redirect(target);

  // s is non-null here (null would have targeted "/login")
  const session = s!;

  const isActiveUser = session.status === "active" && session.role !== "admin";
  const isActiveMissingTenant = isActiveUser && access === "none";
  // The gateway keeps who is in which tenant. If it did not answer, nobody
  // can say this person has none.
  const gatewaySilent = isActiveUser && access === "unknown";

  return (
    <div className="flex min-h-screen items-center justify-center bg-background px-4 text-center">
      <div className="flex max-w-sm flex-col items-center space-y-3">
        {gatewaySilent ? (
          <>
            <h1 className="text-xl font-semibold">The gateway did not answer</h1>
            <p className="text-sm text-muted-foreground">
              Signed in as {session.email}. Your tenants can&apos;t be shown until the gateway
              answers. <a href="/" className="underline underline-offset-2">Try again</a> in a moment.
            </p>
          </>
        ) : isActiveMissingTenant ? (
          <>
            <h1 className="text-xl font-semibold">No tenant assigned</h1>
            <p className="text-sm text-muted-foreground">
              Signed in as {session.email}. Your account is active but hasn&apos;t been assigned to
              a tenant yet — an administrator needs to assign you one.
            </p>
          </>
        ) : (
          <>
            <h1 className="text-xl font-semibold">Account awaiting approval</h1>
            <p className="text-sm text-muted-foreground">
              Signed in as {session.email}. An administrator must assign your access before you can
              continue.
            </p>
          </>
        )}
        <SignOutButton />
      </div>
    </div>
  );
}
