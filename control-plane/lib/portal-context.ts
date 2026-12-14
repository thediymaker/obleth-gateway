import { cache } from "react";
import { cookies } from "next/headers";
import { memberIdentity, type Identity } from "@/lib/auth/personal";
import { getSession, type SessionUser } from "@/lib/auth/session";
import { obleth, OblethApiError } from "@/lib/obleth";
import { accounts, type Membership } from "@/lib/obleth-accounts";
import type { Level } from "@/lib/people";

/** Which of the person's tenants the portal shows. Only ever read against their own list. */
export const PORTAL_TENANT_COOKIE = "portal_tenant";

export interface PortalTenant {
  id: string;
  name: string;
  kind: "standard" | "personal";
  level: Level;
}

export interface PortalContext {
  user: SessionUser;
  /** Null for an account with no identity; such an account can only be linked. */
  identity: Identity | null;
  tenants: PortalTenant[];
  current: PortalTenant;
}

/**
 * The tenants a person can open in the portal: the gateway's memberships for
 * their identity, and the one tenant their account is linked to. A membership
 * counts over the link to the same tenant. Linked first, then by name, a
 * personal tenant last.
 */
export function portalTenants(
  memberships: Membership[],
  linked: { id: string; name: string; kind?: "standard" | "personal" } | null,
): PortalTenant[] {
  const out: PortalTenant[] = memberships.map((m) => ({ id: m.tenant_id, name: m.tenant_name, kind: m.kind, level: m.role }));
  if (linked && !out.some((t) => t.id === linked.id)) {
    out.push({ id: linked.id, name: linked.name, kind: linked.kind ?? "standard", level: "linked" });
  }
  return out.sort(
    (a, b) =>
      Number(a.kind === "personal") - Number(b.kind === "personal") ||
      Number(b.level === "linked") - Number(a.level === "linked") ||
      a.name.localeCompare(b.name),
  );
}

/** The tenant asked for when it is one of theirs, else the first. */
export function pickTenant(tenants: PortalTenant[], requested: string | undefined): PortalTenant | null {
  return tenants.find((t) => t.id === requested) ?? tenants[0] ?? null;
}

/** What the gateway answered, and whether it answered at all: "no such thing" is an answer. */
async function ask<T>(question: Promise<T>): Promise<{ answered: boolean; value: T | null }> {
  try {
    return { answered: true, value: await question };
  } catch (e) {
    if (e instanceof OblethApiError && e.status === 404) return { answered: true, value: null };
    console.error("portal: the gateway could not be asked for a person's tenants:", e);
    return { answered: false, value: null };
  }
}

/**
 * A person's tenants, once per request. A gateway that cannot be asked leaves
 * what it did answer, and `complete` says the list may be short.
 */
const tenantsFor = cache(async (userId: string, linkedId: string | null): Promise<{ identity: Identity | null; tenants: PortalTenant[]; complete: boolean }> => {
  const identity = await memberIdentity(userId);
  const [memberships, linked] = await Promise.all([
    identity ? ask(accounts.memberships(identity.issuer, identity.subject)) : { answered: true, value: [] as Membership[] },
    linkedId ? ask(obleth.getTenant(linkedId)) : { answered: true, value: null },
  ]);
  return { identity, tenants: portalTenants(memberships.value ?? [], linked.value), complete: memberships.answered && linked.answered };
});

/** The signed-in person's tenants, or null when they are not signed in, not approved, or in no tenant. */
export async function portalContext(): Promise<PortalContext | null> {
  const user = await getSession();
  if (!user || user.status !== "active") return null;
  const { identity, tenants } = await tenantsFor(user.id, user.tenantId);
  const current = pickTenant(tenants, (await cookies()).get(PORTAL_TENANT_COOKIE)?.value);
  return current ? { user, identity, tenants, current } : null;
}

/** `portalContext`, or an error for a caller that has no business in the portal. */
export async function requirePortal(): Promise<PortalContext> {
  const ctx = await portalContext();
  if (!ctx) throw new Error("No tenant assigned to this user");
  return ctx;
}

/**
 * The caller in one named tenant of theirs, for an action. The page says which
 * tenant it was showing, so a click acts there even if another tab has since
 * switched the portal to a different one; a tenant the caller is not in is an
 * error, whatever the page sent.
 */
export async function requirePortalIn(tenantId: string): Promise<PortalContext> {
  const ctx = await requirePortal();
  const current = ctx.tenants.find((t) => t.id === tenantId);
  if (!current) throw new Error("Tenant not found");
  return { ...ctx, current };
}

/**
 * Whether an approved account has a tenant to open: `some`, `none`, or
 * `unknown` when the gateway could not say and none was found. Unknown is not
 * none: the person may well be in a tenant, and should not be sent to ask an
 * administrator for one.
 */
export async function portalAccess(user: SessionUser): Promise<"some" | "none" | "unknown"> {
  if (user.status !== "active") return "none";
  const { tenants, complete } = await tenantsFor(user.id, user.tenantId);
  if (tenants.length > 0) return "some";
  return complete ? "none" : "unknown";
}
