// @vitest-environment node
import { describe, expect, it, vi } from "vitest";
import { loginOf, passwordForSql, setUpLogin } from "./setup-login.mjs";

type Answer = { rows: Record<string, unknown>[] };

/** A connection that answers the lookups and records every statement. */
function fakeClient(answers: { owner?: string; role?: { rolsuper: boolean }; mayCreate?: boolean; refuse?: RegExp }) {
  const sent: string[] = [];
  const query = vi.fn(async (sql: string): Promise<Answer> => {
    sent.push(sql);
    if (answers.refuse?.test(sql)) throw Object.assign(new Error("permission denied to alter role"), { code: "42501" });
    if (sql.includes("pg_get_userbyid")) return { rows: answers.owner ? [{ owner: answers.owner }] : [] };
    if (sql.includes("from pg_roles")) return { rows: answers.role ? [answers.role] : [] };
    if (sql.includes("current_schema()")) return { rows: [{ name: "public" }] };
    if (sql.includes("has_schema_privilege")) return { rows: [{ make: answers.mayCreate ?? false }] };
    return { rows: [] };
  });
  return { client: { query }, sent };
}

const login = { user: "obleth_dashboard", password: "it's" };

describe("setup-login", () => {
  it("reads an escaped user and password from the URL", () => {
    expect(loginOf("postgres://a%40b:p%2Fw@db:5432/obleth")).toEqual({ user: "a@b", password: "p/w" });
  });

  it("sends the verifier Postgres stores, not the password", () => {
    expect(passwordForSql("pencil", Buffer.from("W22ZaJ0SNY7soEsUEjb6gQ==", "base64"))).toBe(
      "SCRAM-SHA-256$4096:W22ZaJ0SNY7soEsUEjb6gQ==$WG5d8oPm3OtcPnkdi4Uo7BkeZkBFzpcXkuLmtbsT4qY=:wfPLwcE6nTWhTAmQ7tl2KeoiWGPlZqQxSrmfPwDl2dU=",
    );
  });

  it("creates the role and grants the sign-in tables only", async () => {
    const { client, sent } = fakeClient({});
    expect(await setUpLogin(client, login, "schema")).toContain("nothing else");
    expect(sent.some((s) => s.startsWith('create role "obleth_dashboard" login nosuperuser'))).toBe(true);
    expect(sent.filter((s) => s.startsWith("grant"))).toEqual([
      'grant usage on schema "public" to "obleth_dashboard"',
      'grant select, insert, update, delete on "user", "session", "account", "verification" to "obleth_dashboard"',
    ]);
    expect(sent.join("\n")).not.toContain("it's");
  });

  it("goes on when an administrator made the role and the gateway may not change it", async () => {
    const { client, sent } = fakeClient({ role: { rolsuper: false }, refuse: /^alter role/ });
    expect(await setUpLogin(client, login, "schema")).toContain("nothing else");
    expect(sent).toContain("rollback to savepoint set_password");
    expect(sent.at(-1)).toBe("commit");
  });

  it("does not touch the password of a role with another name", async () => {
    const { client, sent } = fakeClient({ role: { rolsuper: false } });
    await setUpLogin(client, { user: "dash", password: "x" }, "schema");
    expect(sent.some((s) => s.startsWith("alter role"))).toBe(false);
  });

  it("changes nothing for a superuser or the tables' owner", async () => {
    for (const answers of [{ role: { rolsuper: true } }, { owner: "obleth_dashboard" }]) {
      const { client, sent } = fakeClient(answers);
      await setUpLogin(client, login, "schema");
      expect(sent.at(-1)).toBe("rollback");
      expect(sent.some((s) => /^(create|alter|grant)|^schema$/.test(s))).toBe(false);
    }
  });

  it("warns when every user may create objects in the schema", async () => {
    const { client } = fakeClient({ mayCreate: true });
    expect(await setUpLogin(client, login, "schema")).toContain('revoke create on schema "public" from public');
  });
});
