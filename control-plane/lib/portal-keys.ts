import type { Identity } from "@/lib/auth/personal";
import type { ApiKey } from "@/lib/obleth";
import type { Level } from "@/lib/people";

type Owned = Pick<ApiKey, "id"> & { owner_issuer: string; owner_subject: string };

/** Who made each key that a member made, by key id. */
export function ownersById(owned: Owned[]): Map<string, Identity> {
  return new Map(owned.map((k) => [k.id, { issuer: k.owner_issuer, subject: k.owner_subject }]));
}

/**
 * The keys of a tenant one person sees in the portal, which are also the keys
 * they may turn off or delete:
 *
 * - a manager, and the owner of a personal tenant: every key;
 * - a member: the keys they made;
 * - a linked account: the keys nobody is recorded as having made, which is
 *   every key the tenant had before memberships.
 */
export function visibleKeys<K extends Pick<ApiKey, "id">>(
  keys: K[],
  owners: Map<string, Identity>,
  level: Level,
  identity: Identity | null,
): K[] {
  if (level === "manager" || level === "owner") return keys;
  if (level === "linked") return keys.filter((k) => !owners.has(k.id));
  if (!identity) return [];
  return keys.filter((k) => {
    const owner = owners.get(k.id);
    return owner?.issuer === identity.issuer && owner.subject === identity.subject;
  });
}
