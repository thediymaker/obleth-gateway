import { getDb } from "@/lib/db";
import { memberIdentity, type Identity } from "@/lib/auth/personal";

export const UNKNOWN_EMAIL = "Nobody with that email has signed in here yet. They need to sign in once first.";
export const MULTIPLE_ACCOUNTS = "More than one account has that email. Add the person from the Users page.";
export const NO_IDENTITY = "That account's sign-in provider is no longer set up here.";

export type ResolvedIdentity = Identity & { userId: string; email: string };
export type IdentityResult = { ok: true; identity: ResolvedIdentity } | { ok: false; error: string };

export interface IdentityLookupDeps {
  usersByEmail: (email: string) => Promise<Array<{ id: string; email: string }>>;
  memberIdentity: (userId: string) => Promise<Identity | null>;
}

const defaultDeps: IdentityLookupDeps = {
  usersByEmail: async (email) => {
    const { rows } = await getDb().query('select id, email from "user" where lower(email) = $1 limit 2', [email.toLowerCase()]);
    return rows;
  },
  memberIdentity: (userId) => memberIdentity(userId),
};

/**
 * The identity of the one account here with this email. Accounts are the
 * dashboard's own, so this needs nothing from the gateway and finds a person
 * however they sign in. Two accounts can share an address (sign-ins are never
 * joined by email); then the caller has to say which, by account.
 */
export async function resolveIdentityByEmail(email: string, deps: IdentityLookupDeps = defaultDeps): Promise<IdentityResult> {
  const users = await deps.usersByEmail(email.trim());
  if (users.length === 0) return { ok: false, error: UNKNOWN_EMAIL };
  if (users.length > 1) return { ok: false, error: MULTIPLE_ACCOUNTS };
  return resolveIdentityOfUser(users[0], deps);
}

export async function resolveIdentityOfUser(
  user: { id: string; email: string },
  deps: Pick<IdentityLookupDeps, "memberIdentity"> = defaultDeps,
): Promise<IdentityResult> {
  const identity = await deps.memberIdentity(user.id);
  if (!identity) return { ok: false, error: NO_IDENTITY };
  return { ok: true, identity: { ...identity, userId: user.id, email: user.email } };
}
