// Who is in which tenant, put together from the two places it is kept: the
// single link an account has had since before memberships (`user.tenantId`),
// and the gateway's memberships, which let one person be in several tenants.
import type { AdminUser } from "@/lib/auth/users";
import type { Identity } from "@/lib/auth/personal";
import type { Tenant } from "@/lib/obleth";
import type { Member, MemberRole } from "@/lib/obleth-accounts";

/**
 * How a person stands in a tenant.
 *
 * - `linked`: the single link from before memberships. They see and manage
 *   every key nobody is recorded as having made, as they always have.
 * - `member`: they see and manage the keys they made.
 * - `manager`: every key in the tenant, and who is in it.
 * - `owner`: the one person a personal tenant is for.
 */
export type Level = "linked" | MemberRole;

export interface PersonTenant {
  id: string;
  name: string;
  level: Level;
  personal: boolean;
}

export interface TenantPerson {
  /** Stable within one tenant. */
  key: string;
  /** The dashboard account, or null for an identity known only to the gateway. */
  userId: string | null;
  email: string;
  level: Level;
  /** Null for a linked account that has no identity (its provider is gone). */
  identity: Identity | null;
}

export interface People {
  byUser: Record<string, PersonTenant[]>;
  byTenant: Record<string, TenantPerson[]>;
}

export const LEVEL_LABEL: Record<Level, string> = {
  linked: "Linked",
  member: "Member",
  manager: "Manager",
  owner: "Owner",
};

/** What each level lets a person do with keys, in one line. */
export const LEVEL_MEANS: Record<Level, string> = {
  linked: "sees and manages every key nobody is recorded as having made",
  member: "sees and manages the keys they make",
  manager: "sees and manages every key, and adds and removes people",
  owner: "their own tenant",
};

export const identityKey = (i: Identity) => `${i.issuer}\n${i.subject}`;

const LEVEL_ORDER: Record<Level, number> = { owner: 0, manager: 1, linked: 2, member: 3 };

/**
 * Every person's tenants and every tenant's people. A membership counts over
 * the old link to the same tenant. A membership in a tenant that is gone, or
 * a link to one, is left out.
 */
export function buildPeople(
  users: Pick<AdminUser, "id" | "email" | "tenantId">[],
  identities: Map<string, Identity>,
  members: Member[],
  tenants: Pick<Tenant, "id" | "name" | "kind">[],
): People {
  const tenantById = new Map(tenants.map((t) => [t.id, t]));
  const userByIdentity = new Map<string, Pick<AdminUser, "id" | "email">>();
  for (const u of users) {
    const identity = identities.get(u.id);
    if (identity) userByIdentity.set(identityKey(identity), u);
  }

  const byUser: Record<string, PersonTenant[]> = Object.fromEntries(users.map((u) => [u.id, []]));
  const byTenant: Record<string, TenantPerson[]> = {};
  const memberOf = new Set<string>();

  for (const m of members) {
    const tenant = tenantById.get(m.tenant_id);
    if (!tenant) continue;
    const identity = { issuer: m.issuer, subject: m.subject };
    const user = userByIdentity.get(identityKey(identity));
    (byTenant[tenant.id] ??= []).push({
      key: identityKey(identity),
      userId: user?.id ?? null,
      email: user?.email ?? m.email ?? m.subject,
      level: m.role,
      identity,
    });
    if (user) {
      memberOf.add(`${user.id}\n${tenant.id}`);
      byUser[user.id].push({ id: tenant.id, name: tenant.name, level: m.role, personal: tenant.kind === "personal" });
    }
  }

  for (const u of users) {
    if (!u.tenantId || memberOf.has(`${u.id}\n${u.tenantId}`)) continue;
    const tenant = tenantById.get(u.tenantId);
    if (!tenant) continue;
    byUser[u.id].push({ id: tenant.id, name: tenant.name, level: "linked", personal: tenant.kind === "personal" });
    (byTenant[tenant.id] ??= []).push({
      key: `user\n${u.id}`,
      userId: u.id,
      email: u.email,
      level: "linked",
      identity: identities.get(u.id) ?? null,
    });
  }

  for (const list of Object.values(byUser)) {
    list.sort((a, b) => Number(a.personal) - Number(b.personal) || Number(b.level === "linked") - Number(a.level === "linked") || a.name.localeCompare(b.name));
  }
  for (const list of Object.values(byTenant)) {
    list.sort((a, b) => LEVEL_ORDER[a.level] - LEVEL_ORDER[b.level] || a.email.localeCompare(b.email));
  }
  return { byUser, byTenant };
}
