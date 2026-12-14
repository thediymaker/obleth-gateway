import { describe, expect, it, vi } from "vitest";

vi.mock("next/headers", () => ({ cookies: async () => ({ get: () => undefined }) }));
vi.mock("@/lib/auth/session", () => ({ getSession: async () => null }));
const gateway = vi.hoisted(() => {
  class OblethApiError extends Error {
    constructor(public status: number, message: string) { super(message); }
  }
  return { OblethApiError, memberships: vi.fn(), getTenant: vi.fn() };
});
vi.mock("@/lib/auth/personal", () => ({ memberIdentity: async () => ({ issuer: "https://idp.example", subject: "s1" }) }));
vi.mock("@/lib/obleth", () => ({ obleth: { getTenant: gateway.getTenant }, OblethApiError: gateway.OblethApiError }));
vi.mock("@/lib/obleth-accounts", () => ({ accounts: { memberships: gateway.memberships } }));

import { pickTenant, portalAccess, portalTenants } from "./portal-context";
import type { SessionUser } from "./auth/session";
import type { Membership } from "./obleth-accounts";

const m = (tenant_id: string, tenant_name: string, role: Membership["role"], kind: Membership["kind"] = "standard"): Membership => ({ tenant_id, tenant_name, kind, role });

describe("portalTenants", () => {
  it("is the linked tenant alone for an account from before memberships", () => {
    expect(portalTenants([], { id: "t1", name: "lab" })).toEqual([{ id: "t1", name: "lab", kind: "standard", level: "linked" }]);
  });

  it("adds memberships to the link: linked first, then by name, a personal tenant last", () => {
    const list = portalTenants([m("p", "u-me", "owner", "personal"), m("t3", "zoo", "member"), m("t2", "class", "manager")], { id: "t1", name: "lab" });
    expect(list.map((t) => [t.name, t.level])).toEqual([["lab", "linked"], ["class", "manager"], ["zoo", "member"], ["u-me", "owner"]]);
  });

  it("counts a membership over the link to the same tenant", () => {
    expect(portalTenants([m("t1", "lab", "member")], { id: "t1", name: "lab" })).toEqual([{ id: "t1", name: "lab", kind: "standard", level: "member" }]);
  });

  it("is empty for an account in nothing", () => {
    expect(portalTenants([], null)).toEqual([]);
  });
});

describe("pickTenant", () => {
  const list = portalTenants([m("t2", "class", "member")], { id: "t1", name: "lab" });
  it("opens the linked tenant first, as the portal always has", () => {
    expect(pickTenant(list, undefined)?.id).toBe("t1");
  });
  it("opens the one asked for when it is theirs", () => {
    expect(pickTenant(list, "t2")?.id).toBe("t2");
  });
  it("ignores a tenant that is not theirs", () => {
    expect(pickTenant(list, "someone-elses")?.id).toBe("t1");
    expect(pickTenant([], "anything")).toBeNull();
  });
});

describe("portalAccess", () => {
  const user = (over: Partial<SessionUser> = {}) => ({ id: "u1", email: "a@x", role: "user", status: "active", tenantId: null, ...over }) as SessionUser;
  const down = () => Promise.reject(new Error("fetch failed"));

  it("is none for an approved account the gateway says is in no tenant", async () => {
    gateway.memberships.mockResolvedValue([]);
    expect(await portalAccess(user())).toBe("none");
  });

  it("is unknown, not none, when the gateway could not say", async () => {
    const log = vi.spyOn(console, "error").mockImplementation(() => {});
    gateway.memberships.mockImplementation(down);
    expect(await portalAccess(user())).toBe("unknown");
    // A linked account whose tenant could not be read is not told it has none either.
    gateway.memberships.mockResolvedValue([]);
    gateway.getTenant.mockImplementation(down);
    expect(await portalAccess(user({ tenantId: "t1" }))).toBe("unknown");
    log.mockRestore();
  });

  it("keeps the link when only the memberships could not be read", async () => {
    const log = vi.spyOn(console, "error").mockImplementation(() => {});
    gateway.memberships.mockImplementation(down);
    gateway.getTenant.mockResolvedValue({ id: "t1", name: "lab" });
    expect(await portalAccess(user({ tenantId: "t1" }))).toBe("some");
    log.mockRestore();
  });

  it("takes a deleted tenant as an answer: none", async () => {
    gateway.memberships.mockResolvedValue([]);
    gateway.getTenant.mockRejectedValue(new gateway.OblethApiError(404, "not found"));
    expect(await portalAccess(user({ tenantId: "gone" }))).toBe("none");
  });

  it("is none for an account still waiting for approval, without asking", async () => {
    gateway.memberships.mockClear();
    expect(await portalAccess(user({ status: "pending" }))).toBe("none");
    expect(gateway.memberships).not.toHaveBeenCalled();
  });
});
