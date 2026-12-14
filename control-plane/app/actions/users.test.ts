import { afterEach, describe, expect, it, vi } from "vitest";
afterEach(() => vi.resetModules());

const ADMIN_ID = "admin-1";
const OTHER_ID = "admin-2";

// The last-admin decision itself is made atomically in lib/auth/users.ts (see
// users.test.ts); here `result` is what that layer reports back.
function setup(result: "ok" | "not-found" | "last-admin" = "ok") {
  const assignUser = vi.fn().mockResolvedValue(result);
  const setUserStatus = vi.fn().mockResolvedValue(result);
  const revalidatePath = vi.fn();
  vi.doMock("@/lib/auth/roles", () => ({
    requireAdmin: async () => ({
      id: ADMIN_ID,
      email: "admin@example.com",
      role: "admin",
      status: "active",
      tenantId: null,
    }),
  }));
  const clearLink = vi.fn().mockResolvedValue(true);
  const putMembership = vi.fn().mockResolvedValue(undefined);
  const dropFromTenant = vi.fn().mockResolvedValue(true);
  vi.doMock("@/lib/auth/users", () => ({
    assignUser,
    setUserStatus,
    clearLink,
    getUserLink: async (id: string) => ({ id, email: "p@example.com", tenantId: state.linked }),
  }));
  const ensurePersonalTenant = vi.fn().mockResolvedValue(false);
  vi.doMock("@/lib/auth/personal", () => ({ memberIdentity: async () => state.identity, ensurePersonalTenant }));
  vi.doMock("@/lib/memberships", () => ({ putMembership, dropFromTenant }));
  vi.doMock("@/lib/identity-lookup", () => ({ NO_IDENTITY: "no identity" }));
  vi.doMock("@/lib/obleth-accounts", () => ({ accounts: { memberships: async () => state.memberships } }));
  vi.doMock("next/cache", () => ({ revalidatePath }));
  return { assignUser, setUserStatus, revalidatePath, clearLink, putMembership, dropFromTenant, ensurePersonalTenant };
}

const T1 = "11111111-1111-4111-8111-111111111111";
const T2 = "22222222-2222-4222-8222-222222222222";
const T3 = "33333333-3333-4333-8333-333333333333";
const WHO = { issuer: "https://idp.example", subject: "s1" };
/** What the person is in before the action: reset by each test that cares. */
const state: { linked: string | null; identity: typeof WHO | null; memberships: Array<{ tenant_id: string; tenant_name: string; kind: string; role: string }> } = {
  linked: null,
  identity: WHO,
  memberships: [],
};

describe("the personal tenant of an approved account", () => {
  it("is asked for when an account is approved, by either action", async () => {
    const { ensurePersonalTenant } = setup();
    const { setUserStatusAction, assignUserAction } = await import("./users");
    await setUserStatusAction("u9", "active");
    await assignUserAction({ id: "u9", role: "user" });
    expect(ensurePersonalTenant.mock.calls).toEqual([["u9", undefined, "admin@example.com"], ["u9", undefined, "admin@example.com"]]);
  });

  it("is not asked for when access is taken away or the change is refused", async () => {
    const { ensurePersonalTenant } = setup();
    const { setUserStatusAction } = await import("./users");
    await setUserStatusAction("u9", "pending");
    expect(ensurePersonalTenant).not.toHaveBeenCalled();
    vi.resetModules();
    const refused = setup("not-found");
    const again = await import("./users");
    await again.setUserStatusAction("u9", "active");
    await again.assignUserAction({ id: "u9", role: "user" });
    expect(refused.ensurePersonalTenant).not.toHaveBeenCalled();
  });
});

describe("setUserStatusAction", () => {
  it("refuses to deactivate the caller's own account", async () => {
    const { setUserStatus } = setup();
    const { setUserStatusAction } = await import("./users");
    const res = await setUserStatusAction(ADMIN_ID, "pending");
    expect(res).toEqual({ ok: false, error: "You cannot remove admin access from your own account" });
    expect(setUserStatus).not.toHaveBeenCalled();
  });

  it("reports the last-admin refusal and does not revalidate", async () => {
    const { setUserStatus, revalidatePath } = setup("last-admin");
    const { setUserStatusAction } = await import("./users");
    const res = await setUserStatusAction(OTHER_ID, "pending");
    expect(res).toEqual({ ok: false, error: "Cannot remove the last active admin" });
    expect(setUserStatus).toHaveBeenCalledWith(OTHER_ID, "pending");
    expect(revalidatePath).not.toHaveBeenCalled();
  });

  it("deactivates another user", async () => {
    const { setUserStatus, revalidatePath } = setup("ok");
    const { setUserStatusAction } = await import("./users");
    const res = await setUserStatusAction(OTHER_ID, "pending");
    expect(res.ok).toBe(true);
    expect(setUserStatus).toHaveBeenCalledWith(OTHER_ID, "pending");
    expect(revalidatePath).toHaveBeenCalledWith("/users");
  });
});

describe("assignUserAction", () => {
  it("refuses to demote the caller's own account", async () => {
    const { assignUser } = setup();
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: ADMIN_ID, role: "user" });
    expect(res.ok).toBe(false);
    expect(assignUser).not.toHaveBeenCalled();
  });

  it("reports the last-admin refusal", async () => {
    setup("last-admin");
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: OTHER_ID, role: "user" });
    expect(res).toEqual({ ok: false, error: "Cannot remove the last active admin" });
  });

  it("lets an admin reassign their own tenant while staying admin", async () => {
    const { assignUser } = setup("ok");
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: ADMIN_ID, role: "admin" });
    expect(res.ok).toBe(true);
    expect(assignUser).toHaveBeenCalledWith(ADMIN_ID, "admin");
  });

  it("reports an unknown user", async () => {
    setup("not-found");
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: OTHER_ID, role: "user" });
    expect(res).toEqual({ ok: false, error: "User not found" });
  });
});

describe("assignUserAction and a person's tenants", () => {
  const membership = (tenant_id: string, role: string, kind = "standard") => ({ tenant_id, tenant_name: tenant_id, kind, role });

  it("leaves tenants alone when none are given", async () => {
    Object.assign(state, { linked: T1, identity: WHO, memberships: [membership(T2, "member")] });
    const { putMembership, dropFromTenant, clearLink } = setup("ok");
    const { assignUserAction } = await import("./users");
    expect((await assignUserAction({ id: OTHER_ID, role: "user" })).ok).toBe(true);
    expect(putMembership).not.toHaveBeenCalled();
    expect(dropFromTenant).not.toHaveBeenCalled();
    expect(clearLink).not.toHaveBeenCalled();
  });

  it("adds the person to another tenant and keeps the link they had", async () => {
    Object.assign(state, { linked: T1, identity: WHO, memberships: [] });
    const { putMembership, dropFromTenant, clearLink } = setup("ok");
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: T1, level: "linked" }, { id: T2, level: "member" }], known: [T1] });
    expect(res.ok).toBe(true);
    expect(putMembership).toHaveBeenCalledTimes(1);
    expect(putMembership).toHaveBeenCalledWith(T2, { ...WHO, userId: OTHER_ID, email: "p@example.com" }, "member", "admin@example.com");
    expect(dropFromTenant).not.toHaveBeenCalled();
    expect(clearLink).not.toHaveBeenCalled();
  });

  it("turns a link into a membership only when asked to", async () => {
    Object.assign(state, { linked: T1, identity: WHO, memberships: [] });
    const { putMembership } = setup("ok");
    const { assignUserAction } = await import("./users");
    await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: T1, level: "manager" }], known: [T1] });
    expect(putMembership).toHaveBeenCalledWith(T1, expect.objectContaining(WHO), "manager", "admin@example.com");
  });

  it("never makes a new link", async () => {
    Object.assign(state, { linked: null, identity: WHO, memberships: [] });
    const { putMembership } = setup("ok");
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: T1, level: "linked" }], known: [] });
    expect(res.ok).toBe(false);
    expect(putMembership).not.toHaveBeenCalled();
  });

  it("takes the person out of a tenant the page showed and the list leaves out, and no other", async () => {
    Object.assign(state, { linked: T1, identity: WHO, memberships: [membership(T2, "member"), membership(T3, "manager")] });
    const { dropFromTenant, clearLink, putMembership } = setup("ok");
    const { assignUserAction } = await import("./users");
    // T3 was added by someone else after the page loaded: it is not known, so it stays.
    const res = await assignUserAction({ id: OTHER_ID, role: "user", tenants: [], known: [T1, T2] });
    expect(res.ok).toBe(true);
    expect(dropFromTenant).toHaveBeenCalledTimes(1);
    expect(dropFromTenant).toHaveBeenCalledWith(T2, { userId: OTHER_ID, identity: WHO }, "admin@example.com");
    expect(clearLink).toHaveBeenCalledWith(OTHER_ID, T1);
    expect(putMembership).not.toHaveBeenCalled();
  });

  it("leaves a personal tenant and an unchanged membership untouched", async () => {
    Object.assign(state, { linked: null, identity: WHO, memberships: [membership(T1, "owner", "personal"), membership(T2, "member")] });
    const { dropFromTenant, putMembership } = setup("ok");
    const { assignUserAction } = await import("./users");
    await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: T2, level: "member" }], known: [T1, T2] });
    expect(dropFromTenant).not.toHaveBeenCalled();
    expect(putMembership).not.toHaveBeenCalled();
  });

  it("says the role is saved when the tenants are not", async () => {
    Object.assign(state, { linked: null, identity: null, memberships: [] });
    setup("ok");
    const { assignUserAction } = await import("./users");
    const res = await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: T1, level: "member" }], known: [] });
    expect(res).toEqual({ ok: false, error: "The role is saved, the tenants are not: no identity" });
  });

  it("refuses ids that are not tenant ids", async () => {
    const { assignUser } = setup("ok");
    const { assignUserAction } = await import("./users");
    expect((await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: "x", level: "member" }] })).ok).toBe(false);
    expect((await assignUserAction({ id: OTHER_ID, role: "user", tenants: [{ id: T1, level: "owner" }] })).ok).toBe(false);
    expect(assignUser).not.toHaveBeenCalled();
  });
});
