import { getDb } from "@/lib/db";
import { accounts } from "@/lib/obleth-accounts";
import { OblethApiError } from "@/lib/obleth";
import { oidcProviders } from "@/lib/auth/providers";

const DISCOVERY_SUFFIX = "/.well-known/openid-configuration";

/**
 * The issuer a password account's memberships are filed under. Not a web
 * address, so it can never equal a single sign-on provider's issuer; the
 * subject is the account's id here.
 */
export const DASHBOARD_ISSUER = "urn:obleth:dashboard";

/** Who a person is to the gateway: the pair its memberships and owned keys carry. */
export interface Identity {
  issuer: string;
  subject: string;
}

type AccountRow = { userId?: string; providerId: string; accountId: string };

export interface PersonalDeps {
  query: (sql: string, params?: unknown[]) => Promise<{ rows: any[] }>;
  provisionIdentity: typeof accounts.provisionIdentity;
  providers: Array<{ providerId: string; discoveryUrl: string }>;
}

function defaultDeps(): PersonalDeps {
  return {
    query: (sql, params) => getDb().query(sql, params),
    provisionIdentity: (body, opts) => accounts.provisionIdentity(body, opts),
    providers: oidcProviders(),
  };
}

function hasPassword(rows: AccountRow[]): boolean {
  return rows.some((r) => r.providerId === "credential");
}

/** The first account from a configured provider, as that provider's issuer and the subject. */
function providerIdentity(rows: AccountRow[], providers: PersonalDeps["providers"]): Identity | null {
  for (const row of rows) {
    const provider = providers.find((p) => p.providerId === row.providerId);
    if (!provider || !provider.discoveryUrl.endsWith(DISCOVERY_SUFFIX)) continue;
    return { issuer: provider.discoveryUrl.slice(0, -DISCOVERY_SUFFIX.length), subject: row.accountId };
  }
  return null;
}

/** A password account is filed under the dashboard itself; any other under its provider. */
function identityOf(userId: string, rows: AccountRow[], providers: PersonalDeps["providers"]): Identity | null {
  if (hasPassword(rows)) return { issuer: DASHBOARD_ISSUER, subject: userId };
  return providerIdentity(rows, providers);
}

async function accountsOf(userId: string, deps: PersonalDeps): Promise<AccountRow[]> {
  const { rows } = await deps.query(
    'select "providerId", "accountId" from "account" where "userId" = $1 order by "createdAt" asc',
    [userId],
  );
  return rows as AccountRow[];
}

/**
 * The single sign-on identity of a user, or null for an account that signs in
 * with a password (the break-glass admin among them): a personal tenant is
 * named from a provider's identity, so those accounts never get one.
 */
export async function userIdentity(userId: string, deps: PersonalDeps = defaultDeps()): Promise<Identity | null> {
  const rows = await accountsOf(userId, deps);
  if (hasPassword(rows)) return null;
  return providerIdentity(rows, deps.providers);
}

/**
 * The identity a user's memberships and keys are filed under: the single
 * sign-on identity, or the dashboard's own for a password account. Null for an
 * account whose provider is no longer configured.
 */
export async function memberIdentity(userId: string, deps: PersonalDeps = defaultDeps()): Promise<Identity | null> {
  return identityOf(userId, await accountsOf(userId, deps), deps.providers);
}

/** `memberIdentity` for every account at once, by user id. */
export async function memberIdentities(deps: PersonalDeps = defaultDeps()): Promise<Map<string, Identity>> {
  const { rows } = await deps.query(
    'select "userId", "providerId", "accountId" from "account" order by "createdAt" asc',
  );
  const byUser = new Map<string, AccountRow[]>();
  for (const row of rows as Required<AccountRow>[]) {
    const list = byUser.get(row.userId);
    if (list) list.push(row);
    else byUser.set(row.userId, [row]);
  }
  const out = new Map<string, Identity>();
  for (const [userId, list] of byUser) {
    const identity = identityOf(userId, list, deps.providers);
    if (identity) out.set(userId, identity);
  }
  return out;
}

/** The gateway has nothing to do for this identity: its issuer is unknown there, or shares one tenant. */
function nothingToDo(err: unknown): boolean {
  return err instanceof OblethApiError && (err.status === 400 || err.status === 409);
}

/**
 * Ask the gateway for the personal tenant of an approved user who signs in
 * through a provider. The gateway makes one only when it trusts that
 * provider's tokens and its tenant template names a tenant per person;
 * otherwise this does nothing. An account still waiting for approval gets
 * nothing: the tenant comes with a gateway identity, and being able to sign
 * in at the provider is not approval. The user's row is never written: the
 * tenant they were linked to stays theirs. Never throws; answers whether a
 * personal tenant exists.
 *
 * `actor` is who the audit log names when a tenant is made: the administrator
 * who approved the account, or the person themself when they sign in.
 */
export async function ensurePersonalTenant(userId: string, deps?: PersonalDeps, actor?: string): Promise<boolean> {
  try {
    const d = deps ?? defaultDeps();
    const identity = await userIdentity(userId, d);
    if (!identity) return false;
    const { rows } = await d.query('select email, status from "user" where id = $1', [userId]);
    const email = rows[0]?.email;
    if (!email || rows[0]?.status !== "active") return false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    await Promise.race([
      d.provisionIdentity({ ...identity, email, personal_only: true }, { auditActor: actor ?? email }),
      new Promise<never>((_, rej) => {
        timer = setTimeout(() => rej(new Error("provisionIdentity timed out")), 5000);
      }),
    ]).finally(() => clearTimeout(timer));
    return true;
  } catch (err) {
    if (!nothingToDo(err)) console.error("ensurePersonalTenant failed", err);
    return false;
  }
}
