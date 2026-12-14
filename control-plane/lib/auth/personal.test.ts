import { describe, expect, it, vi } from "vitest";
import { OblethApiError } from "@/lib/obleth";
import { DASHBOARD_ISSUER, ensurePersonalTenant, memberIdentities, memberIdentity, userIdentity, type PersonalDeps } from "./personal";

const ISSUER = "https://bao/v1/identity/oidc/provider/obleth";
const providers = [{ providerId: "openbao", discoveryUrl: `${ISSUER}/.well-known/openid-configuration` }];

function makeDeps(
  accounts: Array<{ userId?: string; providerId: string; accountId: string }>,
  over: Partial<PersonalDeps> = {},
  status = "active",
) {
  const query = vi.fn(async (sql: string) => {
    if (sql.includes('from "account"')) return { rows: accounts };
    if (sql.includes('from "user"')) return { rows: [{ email: "a@x", status }] };
    return { rows: [] };
  });
  const provisionIdentity = vi.fn(async () => ({ tenant_id: "t1", tenant_name: "u-s1", key_id: "k", tenant_created: true }));
  const deps: PersonalDeps = { query, provisionIdentity, providers, ...over };
  return { deps, query, provisionIdentity };
}
const writes = (q: ReturnType<typeof vi.fn>) => q.mock.calls.filter((c) => /update|insert|delete/i.test(String(c[0])));

describe("userIdentity", () => {
  it("maps an OIDC account to issuer and subject", async () => {
    const { deps } = makeDeps([{ providerId: "openbao", accountId: "s1" }]);
    expect(await userIdentity("u1", deps)).toEqual({ issuer: ISSUER, subject: "s1" });
  });
  it("returns null for credential-only users", async () => {
    const { deps } = makeDeps([{ providerId: "credential", accountId: "u1" }]);
    expect(await userIdentity("u1", deps)).toBeNull();
  });
  it("skips providers whose discoveryUrl lacks the exact suffix", async () => {
    const { deps } = makeDeps([{ providerId: "openbao", accountId: "s1" }], {
      providers: [{ providerId: "openbao", discoveryUrl: `${ISSUER}/.well-known/openid-configuration/x` }],
    });
    expect(await userIdentity("u1", deps)).toBeNull();
  });
});

describe("memberIdentity", () => {
  it("is the provider's identity for a single sign-on account", async () => {
    const { deps } = makeDeps([{ providerId: "openbao", accountId: "s1" }]);
    expect(await memberIdentity("u1", deps)).toEqual({ issuer: ISSUER, subject: "s1" });
  });
  it("files a password account under the dashboard itself, by its account id", async () => {
    const { deps } = makeDeps([{ providerId: "credential", accountId: "whatever" }]);
    expect(await memberIdentity("u1", deps)).toEqual({ issuer: DASHBOARD_ISSUER, subject: "u1" });
    // Not a web address, so no provider's issuer can equal it.
    expect(new URL(DASHBOARD_ISSUER).protocol).toBe("urn:");
  });
  it("is null for an account whose provider is no longer set up", async () => {
    const { deps } = makeDeps([{ providerId: "gone", accountId: "s1" }]);
    expect(await memberIdentity("u1", deps)).toBeNull();
  });
  it("answers for every account at once", async () => {
    const { deps } = makeDeps([
      { userId: "u1", providerId: "openbao", accountId: "s1" },
      { userId: "u2", providerId: "credential", accountId: "x" },
      { userId: "u3", providerId: "gone", accountId: "s3" },
    ]);
    expect([...(await memberIdentities(deps))]).toEqual([
      ["u1", { issuer: ISSUER, subject: "s1" }],
      ["u2", { issuer: DASHBOARD_ISSUER, subject: "u2" }],
    ]);
  });
});

describe("ensurePersonalTenant", () => {
  it("asks the gateway for a personal tenant only, and writes nothing to the user", async () => {
    const { deps, query, provisionIdentity } = makeDeps([{ providerId: "openbao", accountId: "s1" }]);
    expect(await ensurePersonalTenant("u1", deps)).toBe(true);
    // The audit log names the person themself for a sign-in.
    expect(provisionIdentity).toHaveBeenCalledWith({ issuer: ISSUER, subject: "s1", email: "a@x", personal_only: true }, { auditActor: "a@x" });
    // And the administrator who approved the account, when that is what made it.
    await ensurePersonalTenant("u1", deps, "admin@x");
    expect(provisionIdentity).toHaveBeenLastCalledWith(expect.anything(), { auditActor: "admin@x" });
    // The tenant the person was linked to stays theirs: no write at all.
    expect(writes(query)).toEqual([]);
  });

  it("does nothing for an account still waiting for approval", async () => {
    // The tenant comes with a gateway identity: signing in at the provider is not approval.
    const { deps, provisionIdentity } = makeDeps([{ providerId: "openbao", accountId: "s1" }], {}, "pending");
    expect(await ensurePersonalTenant("u1", deps)).toBe(false);
    expect(provisionIdentity).not.toHaveBeenCalled();
  });

  it("does nothing for a password account", async () => {
    const { deps, provisionIdentity } = makeDeps([{ providerId: "credential", accountId: "u1" }]);
    expect(await ensurePersonalTenant("u1", deps)).toBe(false);
    expect(provisionIdentity).not.toHaveBeenCalled();
  });

  for (const status of [400, 409]) {
    it(`is quiet when the gateway has nothing to do (${status})`, async () => {
      const log = vi.spyOn(console, "error").mockImplementation(() => {});
      const { deps, query } = makeDeps([{ providerId: "openbao", accountId: "s1" }], {
        provisionIdentity: vi.fn(async () => {
          throw new OblethApiError(status, "no", "/identities");
        }),
      });
      expect(await ensurePersonalTenant("u1", deps)).toBe(false);
      expect(log).not.toHaveBeenCalled();
      expect(writes(query)).toEqual([]);
      log.mockRestore();
    });
  }

  it("never throws, and logs a real failure", async () => {
    const log = vi.spyOn(console, "error").mockImplementation(() => {});
    const { deps } = makeDeps([{ providerId: "openbao", accountId: "s1" }], {
      provisionIdentity: vi.fn(async () => {
        throw new OblethApiError(502, "gateway down", "/identities");
      }),
    });
    expect(await ensurePersonalTenant("u1", deps)).toBe(false);
    expect(log).toHaveBeenCalled();
    log.mockRestore();
  });
});
