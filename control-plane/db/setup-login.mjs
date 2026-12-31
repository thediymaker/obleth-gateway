// Gives the dashboard a database login of its own, limited to its sign-in
// tables. Runs once before the dashboard starts (an init container in the
// chart, `control-plane-db` in Compose) and is the only part that is given the
// gateway's login, OBLETH_DATABASE_URL. The dashboard process gets
// DATABASE_URL alone, so whoever breaks into it cannot read the gateway's
// tables: provider keys, API key hashes, settings.
//
// Does nothing when both URLs name the same user (one shared login) or when
// the dashboard's user already owns its tables. Safe to run on every start.
import { createHash, createHmac, pbkdf2Sync, randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import pg from "pg";

/** The role this script creates and whose password it keeps in step with DATABASE_URL. */
export const DASHBOARD_ROLE = "obleth_dashboard";
/** Everything the dashboard reads or writes in Postgres. */
export const DASHBOARD_TABLES = ["user", "session", "account", "verification"];

const WAIT_MS = 5 * 60_000;
const LOCK_KEY = 7_042_318_551;

/** The user and password of a Postgres URL. */
export function loginOf(url) {
  const u = new URL(url);
  return { user: decodeURIComponent(u.username), password: decodeURIComponent(u.password) };
}

const quoteIdent = (name) => `"${name.replaceAll('"', '""')}"`;
const quoteLiteral = (text) => `'${text.replaceAll("'", "''")}'`;

/**
 * The SCRAM-SHA-256 verifier Postgres would store for `password`, so the
 * password itself is never part of a statement the server may log. Postgres
 * normalizes non-ASCII passwords first (SASLprep); those are sent as they are.
 */
export function passwordForSql(password, salt = randomBytes(16)) {
  if (!/^[\x20-\x7e]+$/.test(password)) return password;
  const iterations = 4096;
  const salted = pbkdf2Sync(password, salt, iterations, 32, "sha256");
  const hmac = (key, text) => createHmac("sha256", key).update(text).digest();
  const storedKey = createHash("sha256").update(hmac(salted, "Client Key")).digest("base64");
  const serverKey = hmac(salted, "Server Key").toString("base64");
  return `SCRAM-SHA-256$${iterations}:${salt.toString("base64")}$${storedKey}:${serverKey}`;
}

/** Connect once Postgres answers and the gateway has made its tables, which the sign-in tables refer to. */
async function connectWhenReady(url, log) {
  const deadline = Date.now() + WAIT_MS;
  let said = false;
  for (;;) {
    const client = new pg.Client({ connectionString: url, connectionTimeoutMillis: 5_000 });
    let reason;
    try {
      await client.connect();
      const { rows } = await client.query("select to_regclass('tenants') is not null as ready");
      if (rows[0].ready) return client;
      reason = "the gateway has not created its tables yet";
    } catch (e) {
      // A refused login does not get better by waiting.
      if (e?.code === "28P01" || e?.code === "28000") throw e;
      reason = e?.message ?? String(e);
    }
    await client.end().catch(() => {});
    if (Date.now() > deadline) throw new Error(`gave up waiting for Postgres: ${reason}`);
    if (!said) log(`waiting for Postgres: ${reason}`);
    said = true;
    await new Promise((r) => setTimeout(r, 2_000));
  }
}

/**
 * Create or update the dashboard's role over `client`, a connection of the
 * gateway's user. Returns a sentence saying what was done.
 */
export async function setUpLogin(client, { user, password }, schemaSql) {
  await client.query("begin");
  try {
    // Two dashboard replicas may start together.
    await client.query("select pg_advisory_xact_lock($1)", [LOCK_KEY]);
    const { rows: owners } = await client.query(
      `select pg_get_userbyid(relowner) as owner from pg_class where oid = to_regclass('"user"')`,
    );
    if (owners[0]?.owner === user) {
      await client.query("rollback");
      return `${user} already owns the sign-in tables; left as they are`;
    }
    const { rows: roles } = await client.query("select rolsuper from pg_roles where rolname = $1", [user]);
    if (roles[0]?.rolsuper) {
      await client.query("rollback");
      return `WARNING: DATABASE_URL signs in as ${user}, a superuser that can read every table. Give the dashboard a role of its own, such as ${DASHBOARD_ROLE}`;
    }
    const role = quoteIdent(user);
    if (!roles[0]) {
      await client.query(
        `create role ${role} login nosuperuser nocreatedb nocreaterole noinherit noreplication password ${quoteLiteral(passwordForSql(password))}`,
      );
    } else if (user === DASHBOARD_ROLE) {
      // Only the role made here: another one's password is its operator's. So
      // is this one's where an administrator made it for a gateway user that
      // may not manage roles.
      await client.query("savepoint set_password");
      try {
        await client.query(`alter role ${role} password ${quoteLiteral(passwordForSql(password))}`);
      } catch (e) {
        if (e?.code !== "42501") throw e;
        await client.query("rollback to savepoint set_password");
      }
    }
    await client.query(schemaSql);
    const { rows: schema } = await client.query("select current_schema() as name");
    await client.query(`grant usage on schema ${quoteIdent(schema[0].name)} to ${role}`);
    await client.query(
      `grant select, insert, update, delete on ${DASHBOARD_TABLES.map(quoteIdent).join(", ")} to ${role}`,
    );
    // Up to Postgres 14 everyone may create objects in "public", and a database
    // that was upgraded keeps that grant.
    const { rows: may } = await client.query("select has_schema_privilege($1, $2, 'CREATE') as make", [user, schema[0].name]);
    await client.query("commit");
    if (may[0].make) {
      return (
        `${user} can use the sign-in tables. WARNING: it can also create objects in schema ${schema[0].name}, as every user can. ` +
        `As the schema's owner, run: revoke create on schema ${quoteIdent(schema[0].name)} from public`
      );
    }
    return `${user} can use the sign-in tables and nothing else`;
  } catch (e) {
    await client.query("rollback").catch(() => {});
    if (e?.code === "42501" && /role/i.test(e.message)) {
      throw new Error(
        `the gateway's database user may not manage roles (${e.message}). As a Postgres administrator, run:\n` +
          `  create role ${quoteIdent(user)} login password '<the password in DATABASE_URL>';\n` +
          "and start the dashboard again",
      );
    }
    throw e;
  }
}

async function main() {
  const log = (text) => console.log(`[dashboard database] ${text}`);
  const ownerUrl = process.env.OBLETH_DATABASE_URL;
  const dashboardUrl = process.env.DATABASE_URL;
  if (!ownerUrl || !dashboardUrl) return log("OBLETH_DATABASE_URL or DATABASE_URL is not set; nothing to set up");
  const login = loginOf(dashboardUrl);
  if (login.user === loginOf(ownerUrl).user) {
    return log(
      `WARNING: the dashboard shares the gateway's database login (${login.user}) and can read all of its tables. ` +
        `Point DATABASE_URL at a user of its own, such as ${DASHBOARD_ROLE}; it is created on the next start`,
    );
  }
  const schemaSql = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "auth-schema.sql"), "utf8");
  const client = await connectWhenReady(ownerUrl, log);
  try {
    log(await setUpLogin(client, login, schemaSql));
  } finally {
    await client.end().catch(() => {});
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => {
    console.error(`[dashboard database] ${e?.message ?? e}`);
    process.exit(1);
  });
}
