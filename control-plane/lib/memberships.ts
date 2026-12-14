// Changes to who is in a tenant. A membership lives in the gateway; the link
// an account had before memberships lives in "user"."tenantId". Putting a
// person in a tenant as a member or manager replaces their link to that same
// tenant, and taking them out takes the link too, so a person is never in a
// tenant twice and never comes back through the other door.
import type { Identity } from "@/lib/auth/personal";
import { clearLink, linkedUsers } from "@/lib/auth/users";
import { memberIdentity } from "@/lib/auth/personal";
import { OblethApiError } from "@/lib/obleth";
import { accounts, type Member } from "@/lib/obleth-accounts";
import { buildPeople, type TenantPerson } from "@/lib/people";

export type AssignableRole = "member" | "manager";

export interface Who extends Identity {
  /** The dashboard account, when the person has one. */
  userId: string | null;
  email?: string | null;
}

/** Make someone a member or manager of a tenant, in place of any old link to it. */
export async function putMembership(tenantId: string, who: Who, role: AssignableRole, actor: string): Promise<void> {
  await accounts.upsertMember(
    tenantId,
    { issuer: who.issuer, subject: who.subject, email: who.email ?? undefined, role },
    { auditActor: actor },
  );
  if (who.userId) await clearLink(who.userId, tenantId);
}

/**
 * Take someone out of a tenant: their membership, which turns off the keys
 * they made there, and their old link if they had one. Answers whether they
 * were in it at all.
 */
export async function dropFromTenant(
  tenantId: string,
  who: { userId: string | null; identity: Identity | null },
  actor: string,
): Promise<boolean> {
  let removed = false;
  if (who.identity) {
    try {
      await accounts.removeMember(tenantId, who.identity.issuer, who.identity.subject, { auditActor: actor });
      removed = true;
    } catch (e) {
      // Not a member: they may still be linked.
      if (!(e instanceof OblethApiError && e.status === 404)) throw e;
    }
  }
  if (who.userId && (await clearLink(who.userId, tenantId))) removed = true;
  return removed;
}

/** The people of one tenant: its members, and the accounts linked to it. */
export async function tenantPeople(tenantId: string): Promise<TenantPerson[]> {
  const [members, linked] = await Promise.all([accounts.listMembers(tenantId), linkedUsers(tenantId)]);
  const identities = new Map<string, Identity>();
  await Promise.all(
    linked.map(async (u) => {
      const identity = await memberIdentity(u.id);
      if (identity) identities.set(u.id, identity);
    }),
  );
  return buildPeople(linked, identities, members, [{ id: tenantId, name: "", kind: "standard" }]).byTenant[tenantId] ?? [];
}

/** Whether changing or removing this person would leave the tenant with no manager. */
export function isLastManager(members: Pick<Member, "issuer" | "subject" | "role">[], who: Identity): boolean {
  const target = members.find((m) => m.issuer === who.issuer && m.subject === who.subject);
  if (target?.role !== "manager") return false;
  return members.filter((m) => m.role === "manager").length <= 1;
}
