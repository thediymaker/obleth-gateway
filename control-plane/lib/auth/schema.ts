import { readFileSync } from "node:fs";
import { join } from "node:path";
import { getDb } from "@/lib/db";

let applied = false;

/**
 * Apply the idempotent auth schema once per process. When the tables belong to
 * another role, the dashboard runs on its limited login and
 * `db/setup-login.mjs` has applied the schema already: this login may use the
 * tables, not change them.
 */
export async function applyAuthSchema(): Promise<void> {
  if (applied) return;
  const db = getDb();
  const { rows } = await db.query(
    `select pg_has_role(relowner, 'USAGE') as owned from pg_class where oid = to_regclass('"user"')`,
  );
  if (rows.length === 0 || rows[0].owned) {
    const sql = readFileSync(join(process.cwd(), "db", "auth-schema.sql"), "utf8");
    await db.query(sql);
  }
  applied = true;
}
