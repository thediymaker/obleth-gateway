import { describe, expect, it, vi } from "vitest";

vi.mock("next/headers", () => ({ cookies: async () => ({ get: () => undefined }) }));
vi.mock("@/lib/auth/session", () => ({ getSession: async () => null }));
vi.mock("@/lib/auth/personal", () => ({ memberIdentity: async () => null }));
vi.mock("@/lib/obleth", () => ({ obleth: {} }));
vi.mock("@/lib/obleth-accounts", () => ({ accounts: {} }));

import { pickTenant, portalTenants } from "./portal-context";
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
