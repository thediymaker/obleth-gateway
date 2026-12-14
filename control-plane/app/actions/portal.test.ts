import { afterEach, describe, expect, it, vi } from "vitest";
import type { Level } from "@/lib/people";

afterEach(() => vi.resetModules());

/** The tenant the page was showing, which every action names. */
const T = "tenant-A";
const ME = { issuer: "https://idp.example", subject: "me" };
const OTHER = { issuer: "https://idp.example", subject: "other" };

/**
 * A person looking at tenant-A as `level`. The tenant holds one key each of:
 * theirs, another member's, and one nobody is recorded as having made.
 * tenant-B's key is never theirs to touch.
 */
function setup(level: Level, over: { kind?: "standard" | "personal"; identity?: typeof ME | null; tenants?: string[]; people?: unknown[]; members?: unknown[] } = {}) {
  const current = { id: "tenant-A", name: "lab", kind: over.kind ?? "standard", level };
  const ctx = {
    user: { id: "user-A", email: "user-a@example.com", role: "user", status: "active", tenantId: null },
    identity: over.identity === undefined ? ME : over.identity,
    tenants: [current, ...(over.tenants ?? []).map((id) => ({ id, name: id, kind: "standard", level: "member" }))],
    current,
  };
  const calls = {
    deleteKey: vi.fn(async () => undefined),
    setKeyDisabled: vi.fn(async () => ({})),
    createKey: vi.fn(async () => ({ secret: "sk_plain" })),
    createOwnedKey: vi.fn(async () => ({ secret: "sk_owned" })),
    putMembership: vi.fn(async () => undefined),
    dropFromTenant: vi.fn(async () => true),
    cookieSet: vi.fn(),
  };
  vi.doMock("@/lib/portal-context", () => ({
    PORTAL_TENANT_COOKIE: "portal_tenant",
    requirePortal: async () => ctx,
    // As the real one: the named tenant, when it is one of the caller's.
    requirePortalIn: async (id: string) => {
      const found = ctx.tenants.find((t: { id: string }) => t.id === id);
      if (!found) throw new Error("Tenant not found");
      return { ...ctx, current: found };
    },
  }));
  vi.doMock("@/lib/obleth", () => ({
    obleth: {
      listKeys: async (tid: string) => (tid === "tenant-A" ? [{ id: "k-mine" }, { id: "k-other" }, { id: "k-plain" }] : [{ id: "k-B" }]),
      deleteKey: calls.deleteKey,
      setKeyDisabled: calls.setKeyDisabled,
      createKey: calls.createKey,
    },
  }));
  vi.doMock("@/lib/obleth-accounts", () => ({
    accounts: {
      listOwnedKeys: async () => [
        { id: "k-mine", owner_issuer: ME.issuer, owner_subject: ME.subject },
        { id: "k-other", owner_issuer: OTHER.issuer, owner_subject: OTHER.subject },
      ],
      createOwnedKey: calls.createOwnedKey,
      listMembers: async () => over.members ?? [],
    },
  }));
  vi.doMock("@/lib/memberships", async () => ({
    ...(await vi.importActual<typeof import("@/lib/memberships")>("@/lib/memberships")),
    putMembership: calls.putMembership,
    dropFromTenant: calls.dropFromTenant,
    tenantPeople: async () => over.people ?? [],
  }));
  vi.doMock("@/lib/identity-lookup", () => ({
    NO_IDENTITY: "no identity",
    resolveIdentityByEmail: async (email: string) =>
      email === "new@example.com" ? { ok: true, identity: { ...OTHER, userId: "user-B", email } } : { ok: false, error: "unknown" },
  }));
  vi.doMock("next/cache", () => ({ revalidatePath: vi.fn() }));
  vi.doMock("next/headers", () => ({ cookies: async () => ({ set: calls.cookieSet }) }));
  return calls;
}

describe("which keys a person may turn off or delete", () => {
  const cases: Array<[Level, Record<string, boolean>]> = [
    ["member", { "k-mine": true, "k-other": false, "k-plain": false, "k-B": false }],
    ["linked", { "k-mine": false, "k-other": false, "k-plain": true, "k-B": false }],
    ["manager", { "k-mine": true, "k-other": true, "k-plain": true, "k-B": false }],
    ["owner", { "k-mine": true, "k-other": true, "k-plain": true, "k-B": false }],
  ];
  for (const [level, allowed] of cases) {
    for (const [key, may] of Object.entries(allowed)) {
      it(`a ${level} ${may ? "may change" : "may not touch"} ${key}`, async () => {
        const calls = setup(level);
        const { deletePortalKey, disablePortalKey } = await import("./portal");
        expect((await deletePortalKey(T, key)).ok).toBe(may);
        expect((await disablePortalKey(T, key)).ok).toBe(may);
        expect(calls.deleteKey).toHaveBeenCalledTimes(may ? 1 : 0);
        expect(calls.setKeyDisabled).toHaveBeenCalledTimes(may ? 1 : 0);
      });
    }
  }

  it("a member with no identity sees no key as theirs", async () => {
    const calls = setup("member", { identity: null });
    const { deletePortalKey } = await import("./portal");
    expect((await deletePortalKey(T, "k-mine")).ok).toBe(false);
    expect(calls.deleteKey).not.toHaveBeenCalled();
  });

  it("turning a key off is all the portal does: there is no turning one on", async () => {
    const calls = setup("manager");
    const { disablePortalKey } = await import("./portal");
    await disablePortalKey(T, "k-plain");
    expect(calls.setKeyDisabled).toHaveBeenCalledWith("k-plain", true, { auditActor: "user-a@example.com" });
  });
});

describe("making a key", () => {
  it("a member's key is recorded as theirs, in the tenant they are looking at", async () => {
    const calls = setup("member");
    const { createPortalKey } = await import("./portal");
    expect(await createPortalKey(T, " notebook ")).toEqual({ ok: true, secret: "sk_owned" });
    expect(calls.createOwnedKey).toHaveBeenCalledWith("tenant-A", { ...ME, name: "notebook" }, { auditActor: "user-a@example.com" });
    expect(calls.createKey).not.toHaveBeenCalled();
  });

  it("a linked account makes a key with no recorded maker, as before", async () => {
    const calls = setup("linked");
    const { createPortalKey } = await import("./portal");
    expect(await createPortalKey(T, "notebook")).toEqual({ ok: true, secret: "sk_plain" });
    expect(calls.createKey).toHaveBeenCalledWith("tenant-A", { name: "notebook" }, { auditActor: "user-a@example.com" });
    expect(calls.createOwnedKey).not.toHaveBeenCalled();
  });

  it("refuses an empty name", async () => {
    const calls = setup("member");
    const { createPortalKey } = await import("./portal");
    expect((await createPortalKey(T, "  ")).ok).toBe(false);
    expect(calls.createOwnedKey).not.toHaveBeenCalled();
  });
});

describe("showing another tenant", () => {
  it("takes one of the person's own", async () => {
    const calls = setup("member", { tenants: ["tenant-C"] });
    const { selectPortalTenant } = await import("./portal");
    expect((await selectPortalTenant("tenant-C")).ok).toBe(true);
    expect(calls.cookieSet).toHaveBeenCalledWith("portal_tenant", "tenant-C", expect.objectContaining({ httpOnly: true, sameSite: "lax" }));
  });

  it("refuses a tenant they are not in and sets nothing", async () => {
    const calls = setup("member", { tenants: ["tenant-C"] });
    const { selectPortalTenant } = await import("./portal");
    expect((await selectPortalTenant("tenant-B")).ok).toBe(false);
    expect(calls.cookieSet).not.toHaveBeenCalled();
  });
});

describe("who is in the tenant", () => {
  const manager = { key: "m1", userId: null, email: "boss@example.com", level: "manager", identity: ME };
  const member = { key: "m2", userId: null, email: "new@example.com", level: "member", identity: OTHER };
  const linked = { key: "user\nu9", userId: "u9", email: "old@example.com", level: "linked", identity: null };

  for (const level of ["member", "linked", "owner"] as Level[]) {
    it(`a ${level} cannot add, change or take out anyone`, async () => {
      const calls = setup(level, { people: [manager, member] });
      const { addPortalMember, changePortalMember, removePortalMember } = await import("./portal");
      expect((await addPortalMember({ tenantId: T, email: "new@example.com", role: "member" })).ok).toBe(false);
      expect((await changePortalMember({ tenantId: T, key: "m2", role: "manager" })).ok).toBe(false);
      expect((await removePortalMember(T, "m2")).ok).toBe(false);
      expect(calls.putMembership).not.toHaveBeenCalled();
      expect(calls.dropFromTenant).not.toHaveBeenCalled();
    });
  }

  it("a manager of a personal tenant cannot add anyone either", async () => {
    const calls = setup("manager", { kind: "personal" });
    const { addPortalMember } = await import("./portal");
    expect((await addPortalMember({ tenantId: T, email: "new@example.com", role: "member" })).ok).toBe(false);
    expect(calls.putMembership).not.toHaveBeenCalled();
  });

  it("a manager adds someone who has an account, into their own tenant", async () => {
    const calls = setup("manager");
    const { addPortalMember } = await import("./portal");
    expect((await addPortalMember({ tenantId: T, email: " New@Example.com ", role: "member" })).ok).toBe(true);
    expect(calls.putMembership).toHaveBeenCalledWith("tenant-A", expect.objectContaining({ ...OTHER, userId: "user-B" }), "member", "user-a@example.com");
  });

  it("an email nobody has signed in with adds nobody", async () => {
    const calls = setup("manager");
    const { addPortalMember } = await import("./portal");
    expect(await addPortalMember({ tenantId: T, email: "ghost@example.com", role: "member" })).toEqual({ ok: false, error: "unknown" });
    expect((await addPortalMember({ tenantId: T, email: "not an email", role: "member" })).ok).toBe(false);
    expect((await addPortalMember({ tenantId: T, email: "new@example.com", role: "owner" })).ok).toBe(false);
    expect(calls.putMembership).not.toHaveBeenCalled();
  });

  it("the last manager cannot be made a member or taken out", async () => {
    const calls = setup("manager", { people: [manager, member] });
    const { changePortalMember, removePortalMember } = await import("./portal");
    expect((await changePortalMember({ tenantId: T, key: "m1", role: "member" })).ok).toBe(false);
    expect((await removePortalMember(T, "m1")).ok).toBe(false);
    expect(calls.putMembership).not.toHaveBeenCalled();
    expect(calls.dropFromTenant).not.toHaveBeenCalled();
  });

  it("a member is taken out with their membership; a linked account with only its link", async () => {
    const calls = setup("manager", { people: [manager, member, linked] });
    const { removePortalMember } = await import("./portal");
    expect((await removePortalMember(T, "m2")).ok).toBe(true);
    expect(calls.dropFromTenant).toHaveBeenLastCalledWith("tenant-A", { userId: null, identity: OTHER }, "user-a@example.com");
    expect((await removePortalMember(T, "user\nu9")).ok).toBe(true);
    expect(calls.dropFromTenant).toHaveBeenLastCalledWith("tenant-A", { userId: "u9", identity: null }, "user-a@example.com");
  });

  it("someone who is not in the tenant cannot be taken out of it, nor an owner", async () => {
    const calls = setup("manager", { people: [manager, { ...member, level: "owner" }] });
    const { removePortalMember, changePortalMember } = await import("./portal");
    expect((await removePortalMember(T, "somebody-else")).ok).toBe(false);
    expect((await removePortalMember(T, "m2")).ok).toBe(false);
    expect((await changePortalMember({ tenantId: T, key: "m2", role: "member" })).ok).toBe(false);
    expect(calls.dropFromTenant).not.toHaveBeenCalled();
    expect(calls.putMembership).not.toHaveBeenCalled();
  });
});

describe("an action names the tenant its page showed", () => {
  it("acts in that tenant even when the portal has since switched to another", async () => {
    // The caller is a manager of tenant-A and a member of tenant-B; the page was showing tenant-B.
    const calls = setup("manager", { tenants: ["tenant-B"] });
    const { createPortalKey, removePortalMember, addPortalMember } = await import("./portal");
    expect((await createPortalKey("tenant-B", "notebook")).ok).toBe(true);
    expect(calls.createOwnedKey).toHaveBeenCalledWith("tenant-B", { ...ME, name: "notebook" }, { auditActor: "user-a@example.com" });
    // Only a member there: the people of tenant-B are not theirs to change.
    expect((await removePortalMember("tenant-B", "m2")).ok).toBe(false);
    expect((await addPortalMember({ tenantId: "tenant-B", email: "new@example.com", role: "member" })).ok).toBe(false);
    expect(calls.dropFromTenant).not.toHaveBeenCalled();
    expect(calls.putMembership).not.toHaveBeenCalled();
  });

  it("refuses a tenant the caller is not in, whatever the page sent", async () => {
    const calls = setup("manager");
    const { createPortalKey, deletePortalKey, disablePortalKey, addPortalMember, changePortalMember, removePortalMember } = await import("./portal");
    const refused = { ok: false, error: "Tenant not found" };
    expect(await createPortalKey("tenant-Z", "notebook")).toEqual(refused);
    expect(await deletePortalKey("tenant-Z", "k-mine")).toEqual(refused);
    expect(await disablePortalKey("tenant-Z", "k-mine")).toEqual(refused);
    expect(await addPortalMember({ tenantId: "tenant-Z", email: "new@example.com", role: "member" })).toEqual(refused);
    expect(await changePortalMember({ tenantId: "tenant-Z", key: "m2", role: "manager" })).toEqual(refused);
    expect(await removePortalMember("tenant-Z", "m2")).toEqual(refused);
    for (const fn of Object.values(calls)) expect(fn).not.toHaveBeenCalled();
  });
});
