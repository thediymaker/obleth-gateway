import { describe, expect, it } from "vitest";
import { buildPeople } from "./people";
import type { Member } from "./obleth-accounts";

const A = { issuer: "https://idp.example", subject: "a" };
const B = { issuer: "urn:obleth:dashboard", subject: "u-b" };
const member = (tenant_id: string, who: { issuer: string; subject: string }, role: Member["role"], email: string | null = null): Member => ({
  tenant_id, ...who, role, email, created_at: "2026-01-01T00:00:00Z",
});
const tenants = [
  { id: "t1", name: "lab", kind: "standard" as const },
  { id: "t2", name: "class", kind: "standard" as const },
  { id: "p1", name: "u-a", kind: "personal" as const },
];
const users = [
  { id: "u-a", email: "a@x", tenantId: "t1" },
  { id: "u-b", email: "b@x", tenantId: null },
  { id: "u-c", email: "c@x", tenantId: "t2" },
];
const identities = new Map([["u-a", A], ["u-b", B]]);

describe("buildPeople", () => {
  it("puts a person in the tenant they are linked to and in every tenant they are a member of", () => {
    const { byUser } = buildPeople(users, identities, [member("t2", A, "manager"), member("p1", A, "owner")], tenants);
    expect(byUser["u-a"]).toEqual([
      { id: "t1", name: "lab", level: "linked", personal: false },
      { id: "t2", name: "class", level: "manager", personal: false },
      { id: "p1", name: "u-a", level: "owner", personal: true },
    ]);
    expect(byUser["u-b"]).toEqual([]);
    // No identity at all: still in the tenant it is linked to.
    expect(byUser["u-c"]).toEqual([{ id: "t2", name: "class", level: "linked", personal: false }]);
  });

  it("counts a membership over the old link to the same tenant, once", () => {
    const { byUser, byTenant } = buildPeople(users, identities, [member("t1", A, "member")], tenants);
    expect(byUser["u-a"]).toEqual([{ id: "t1", name: "lab", level: "member", personal: false }]);
    expect(byTenant["t1"].map((p) => [p.email, p.level])).toEqual([["a@x", "member"]]);
  });

  it("lists a tenant's people: managers first, a password account, and an identity with no account here", () => {
    const stranger = { issuer: "https://idp.example", subject: "zed" };
    const { byTenant } = buildPeople(
      users,
      identities,
      [member("t2", B, "member"), member("t2", stranger, "manager", "zed@x"), member("t2", { ...stranger, subject: "nameless" }, "member")],
      tenants,
    );
    expect(byTenant["t2"].map((p) => [p.email, p.level, p.userId])).toEqual([
      ["zed@x", "manager", null],
      ["c@x", "linked", "u-c"],
      ["b@x", "member", "u-b"],
      ["nameless", "member", null],
    ]);
    // A linked account with no identity cannot be made a member.
    expect(byTenant["t2"].find((p) => p.email === "c@x")!.identity).toBeNull();
  });

  it("leaves out a membership in, or a link to, a tenant that is gone", () => {
    const { byUser, byTenant } = buildPeople([{ id: "u-a", email: "a@x", tenantId: "gone" }], identities, [member("also-gone", A, "member")], tenants);
    expect(byUser["u-a"]).toEqual([]);
    expect(byTenant).toEqual({});
  });
});
