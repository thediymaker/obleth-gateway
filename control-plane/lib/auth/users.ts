import type { PoolClient } from "pg";
import { getDb } from "@/lib/db";

export interface AdminUser {
  id: string;
  email: string;
  role: "admin" | "user";
  status: "pending" | "active";
  tenantId: string | null;
  /** When the account first signed in. */
  createdAt?: string | Date;
}

/** Outcome of a role/status change guarded against removing the last active admin. */
export type UserChangeResult = "ok" | "not-found" | "last-admin";

// Transaction-scoped advisory lock serializing every change that can strip
// admin access, so two concurrent demotions cannot each see the other as the
// remaining admin. Distinct from the gateway's migration lock (…_0001).
const ADMIN_CHANGE_LOCK_KEY = 0x0b1e_7480_0101;

export async function listUsers(): Promise<AdminUser[]> {
  const { rows } = await getDb().query(
    `select id, email, role, status, "tenantId" as "tenantId", "createdAt" as "createdAt" from "user" order by "createdAt" desc`,
  );
  return rows as AdminUser[];
}

/**
 * Run `write` for user `id` under the admin-change lock. When `removesAdmin`
 * and the target is currently an active admin, refuse (without writing) if no
 * other active admin exists.
 */
async function guardedUserWrite(
  id: string,
  removesAdmin: boolean,
  write: (client: PoolClient) => Promise<unknown>,
): Promise<UserChangeResult> {
  const client = await getDb().connect();
  try {
    await client.query("begin");
    await client.query("select pg_advisory_xact_lock($1)", [ADMIN_CHANGE_LOCK_KEY]);
    const { rows } = await client.query<{ role: string; status: string }>(
      `select role, status from "user" where id = $1`,
      [id],
    );
    const target = rows[0];
    let result: UserChangeResult = "ok";
    if (!target) {
      result = "not-found";
    } else if (removesAdmin && target.role === "admin" && target.status === "active") {
      const others = await client.query<{ count: number }>(
        `select count(*)::int as count from "user" where role = 'admin' and status = 'active' and id <> $1`,
        [id],
      );
      if (Number(others.rows[0]?.count ?? 0) === 0) result = "last-admin";
    }
    if (result === "ok") await write(client);
    await client.query(result === "ok" ? "commit" : "rollback");
    return result;
  } catch (e) {
    await client.query("rollback").catch(() => {});
    throw e;
  } finally {
    client.release();
  }
}

/**
 * Give a user a role and approve them. Which tenants they are in is kept
 * apart (lib/memberships.ts): the link in "tenantId" is left as it is.
 */
export async function assignUser(id: string, role: "admin" | "user"): Promise<UserChangeResult> {
  return guardedUserWrite(id, role !== "admin", (client) =>
    client.query(`update "user" set role = $1, status = 'active', "updatedAt" = now() where id = $2`, [role, id]),
  );
}

/** One account's email and the tenant it is linked to. */
export async function getUserLink(id: string): Promise<{ id: string; email: string; tenantId: string | null } | null> {
  const { rows } = await getDb().query(`select id, email, "tenantId" as "tenantId" from "user" where id = $1`, [id]);
  return rows[0] ?? null;
}

/** The accounts linked to a tenant the old way. */
export async function linkedUsers(tenantId: string): Promise<Array<{ id: string; email: string; tenantId: string }>> {
  const { rows } = await getDb().query(
    `select id, email, "tenantId" as "tenantId" from "user" where "tenantId" = $1 order by email`,
    [tenantId],
  );
  return rows;
}

/**
 * Take away an account's link to this tenant, and only this one: a link that
 * has moved on since the caller looked is left alone. Answers whether there
 * was one.
 */
export async function clearLink(userId: string, tenantId: string): Promise<boolean> {
  const res = await getDb().query(
    `update "user" set "tenantId" = null, "updatedAt" = now() where id = $1 and "tenantId" = $2`,
    [userId, tenantId],
  );
  return (res.rowCount ?? 0) > 0;
}

export async function setUserStatus(
  id: string,
  status: "active" | "pending",
): Promise<UserChangeResult> {
  return guardedUserWrite(id, status !== "active", (client) =>
    client.query(`update "user" set status = $1, "updatedAt" = now() where id = $2`, [status, id]),
  );
}
