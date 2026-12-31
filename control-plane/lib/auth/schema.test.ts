import { afterEach, describe, expect, it, vi } from "vitest";

async function runTwice(rows: { owned: boolean }[]) {
  const query = vi.fn().mockResolvedValue({ rows });
  vi.doMock("@/lib/db", () => ({ getDb: () => ({ query }) }));
  const { applyAuthSchema } = await import("./schema");
  await applyAuthSchema();
  await applyAuthSchema();
  return query.mock.calls.map(([sql]) => String(sql));
}

describe("applyAuthSchema", () => {
  afterEach(() => vi.resetModules());

  it("creates the tables exactly once on a new database", async () => {
    const calls = await runTwice([]);
    expect(calls).toHaveLength(2);
    expect(calls[1]).toContain('create table if not exists "user"');
  });

  it("applies the schema when this login owns the tables", async () => {
    expect(await runTwice([{ owned: true }])).toHaveLength(2);
  });

  it("leaves tables of another owner alone", async () => {
    expect(await runTwice([{ owned: false }])).toHaveLength(1);
  });
});
