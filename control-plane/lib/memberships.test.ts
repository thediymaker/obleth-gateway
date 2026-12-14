import { afterEach, describe, expect, it, vi } from "vitest";

afterEach(() => vi.resetModules());

// The modules are loaded anew for each test, so the error class has to come
// from the same load as the code that checks for it.
const apiError = async (status: number, message: string) =>
  new (await import("@/lib/obleth")).OblethApiError(status, message, "/members");

const WHO = { issuer: "https://idp.example", subject: "s1" };

function setup(over: { removeMember?: () => Promise<void>; linked?: Array<{ id: string; email: string; tenantId: string }>; members?: unknown[] } = {}) {
  const upsertMember = vi.fn(async () => ({}));
  const removeMember = vi.fn(over.removeMember ?? (async () => undefined));
  const clearLink = vi.fn(async () => true);
  vi.doMock("@/lib/obleth-accounts", () => ({ accounts: { upsertMember, removeMember, listMembers: async () => over.members ?? [] } }));
  vi.doMock("@/lib/auth/users", () => ({ clearLink, linkedUsers: async () => over.linked ?? [] }));
  vi.doMock("@/lib/auth/personal", () => ({ memberIdentity: async (id: string) => (id === "u1" ? WHO : null) }));
  return { upsertMember, removeMember, clearLink };
}

describe("putMembership", () => {
  it("makes the membership, then drops the old link to that same tenant", async () => {
    const { upsertMember, clearLink } = setup();
    const { putMembership } = await import("./memberships");
    await putMembership("t1", { ...WHO, userId: "u1", email: "a@x" }, "manager", "admin@x");
    expect(upsertMember).toHaveBeenCalledWith("t1", { ...WHO, email: "a@x", role: "manager" }, { auditActor: "admin@x" });
    expect(clearLink).toHaveBeenCalledWith("u1", "t1");
  });

  it("leaves the link alone when the gateway refuses the membership", async () => {
    const { clearLink } = setup();
    const accounts = (await import("@/lib/obleth-accounts")).accounts as unknown as { upsertMember: ReturnType<typeof vi.fn> };
    accounts.upsertMember.mockRejectedValueOnce(await apiError(403, "personal tenants have no members"));
    const { putMembership } = await import("./memberships");
    await expect(putMembership("t1", { ...WHO, userId: "u1" }, "member", "admin@x")).rejects.toThrow(/personal/);
    expect(clearLink).not.toHaveBeenCalled();
  });
});

describe("dropFromTenant", () => {
  it("removes the membership and the link", async () => {
    const { removeMember, clearLink } = setup();
    const { dropFromTenant } = await import("./memberships");
    expect(await dropFromTenant("t1", { userId: "u1", identity: WHO }, "admin@x")).toBe(true);
    expect(removeMember).toHaveBeenCalledWith("t1", WHO.issuer, WHO.subject, { auditActor: "admin@x" });
    expect(clearLink).toHaveBeenCalledWith("u1", "t1");
  });

  it("still drops the link of someone who was never a member", async () => {
    const { clearLink } = setup({ removeMember: async () => { throw await apiError(404, "not found"); } });
    const { dropFromTenant } = await import("./memberships");
    expect(await dropFromTenant("t1", { userId: "u1", identity: WHO }, "admin@x")).toBe(true);
    expect(clearLink).toHaveBeenCalledWith("u1", "t1");
  });

  it("stops at a gateway failure, leaving the link for the next try", async () => {
    const { clearLink } = setup({ removeMember: async () => { throw await apiError(502, "cache"); } });
    const { dropFromTenant } = await import("./memberships");
    await expect(dropFromTenant("t1", { userId: "u1", identity: WHO }, "admin@x")).rejects.toThrow();
    expect(clearLink).not.toHaveBeenCalled();
  });
});

describe("tenantPeople and isLastManager", () => {
  it("lists members and linked accounts of the one tenant", async () => {
    setup({
      linked: [{ id: "u2", email: "old@x", tenantId: "t1" }],
      members: [{ tenant_id: "t1", ...WHO, email: "a@x", role: "manager", created_at: "" }],
    });
    const { tenantPeople } = await import("./memberships");
    expect((await tenantPeople("t1")).map((p) => [p.email, p.level, p.userId])).toEqual([["a@x", "manager", null], ["old@x", "linked", "u2"]]);
  });

  it("knows the last manager", async () => {
    setup();
    const { isLastManager } = await import("./memberships");
    const one = [{ ...WHO, role: "manager" as const }, { issuer: "i", subject: "m", role: "member" as const }];
    expect(isLastManager(one, WHO)).toBe(true);
    expect(isLastManager(one, { issuer: "i", subject: "m" })).toBe(false);
    expect(isLastManager([...one, { issuer: "i", subject: "m2", role: "manager" as const }], WHO)).toBe(false);
  });
});
