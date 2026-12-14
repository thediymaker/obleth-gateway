import { describe, expect, it, vi } from "vitest";
import { MULTIPLE_ACCOUNTS, NO_IDENTITY, UNKNOWN_EMAIL, resolveIdentityByEmail, type IdentityLookupDeps } from "./identity-lookup";

const WHO = { issuer: "https://idp.example", subject: "s1" };

function deps(over: Partial<IdentityLookupDeps> = {}): IdentityLookupDeps {
  return {
    usersByEmail: vi.fn(async () => [{ id: "u1", email: "a@x" }]),
    memberIdentity: vi.fn(async () => WHO),
    ...over,
  };
}

describe("resolveIdentityByEmail", () => {
  it("finds the one account with the email, from the dashboard's own accounts", async () => {
    const d = deps();
    expect(await resolveIdentityByEmail(" a@x ", d)).toEqual({ ok: true, identity: { ...WHO, userId: "u1", email: "a@x" } });
    expect(d.usersByEmail).toHaveBeenCalledWith("a@x");
  });

  it("says when nobody has signed in with it", async () => {
    expect(await resolveIdentityByEmail("a@x", deps({ usersByEmail: async () => [] }))).toEqual({ ok: false, error: UNKNOWN_EMAIL });
  });

  it("does not guess between two accounts that share an address", async () => {
    const d = deps({ usersByEmail: async () => [{ id: "u1", email: "a@x" }, { id: "u2", email: "a@x" }] });
    expect(await resolveIdentityByEmail("a@x", d)).toEqual({ ok: false, error: MULTIPLE_ACCOUNTS });
    expect(d.memberIdentity).not.toHaveBeenCalled();
  });

  it("says when the account has no identity to file a membership under", async () => {
    expect(await resolveIdentityByEmail("a@x", deps({ memberIdentity: async () => null }))).toEqual({ ok: false, error: NO_IDENTITY });
  });
});
