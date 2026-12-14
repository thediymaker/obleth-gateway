// Typed client for the obleth accounts admin routes (members, identities,
// owned keys, member counts), over the same transport as lib/obleth: its time
// limits, and an `OblethApiError` that carries the gateway's status.
import type { ApiKey } from "./obleth";
import { api as call, auditActorHeaders, type AuditOptions } from "./obleth/client";

export type { AuditOptions };

export type MemberRole = "owner" | "manager" | "member";

export interface ProvisionedIdentity {
  tenant_id: string;
  tenant_name: string;
  key_id: string;
  tenant_created: boolean;
}

export interface Membership {
  tenant_id: string;
  tenant_name: string;
  kind: "standard" | "personal";
  role: MemberRole;
}

export interface IdentityRef {
  issuer: string;
  subject: string;
  email: string;
  personal_tenant_id: string | null;
}

export interface Member {
  tenant_id: string;
  issuer: string;
  subject: string;
  email: string | null;
  role: MemberRole;
  created_at: string;
}

export type OwnedKey = ApiKey & { owner_issuer: string; owner_subject: string };

export interface MemberCount {
  tenant_id: string;
  name: string;
  members: number;
}

function api<T>(path: string, init: RequestInit = {}, options?: AuditOptions): Promise<T> {
  return call<T>(path, { ...init, headers: auditActorHeaders(options) });
}

function qs(params: Record<string, string>): string {
  return `?${new URLSearchParams(params).toString()}`;
}

const tenantPath = (id: string) => `/tenants/${encodeURIComponent(id)}`;
const send = (method: string, body: unknown): RequestInit => ({ method, body: JSON.stringify(body) });

export const accounts = {
  /**
   * The identity's key and tenant under its issuer's tenant template. With
   * `personal_only`, an issuer whose template is one shared tenant answers
   * 409 and nothing is written.
   */
  provisionIdentity: (
    body: { issuer: string; subject: string; email: string; rehome?: boolean; personal_only?: boolean },
    opts?: AuditOptions,
  ) => api<ProvisionedIdentity>("/identities", send("POST", body), opts),
  memberships: (issuer: string, subject: string) =>
    api<Membership[]>(`/identities/memberships${qs({ issuer, subject })}`),
  identitiesByEmail: (email: string) => api<IdentityRef[]>(`/identities${qs({ email })}`),
  listMembers: (tenantId: string) => api<Member[]>(`${tenantPath(tenantId)}/members`),
  upsertMember: (
    tenantId: string,
    body: { issuer: string; subject: string; email?: string; role: "member" | "manager" },
    opts?: AuditOptions,
  ) => api<Member>(`${tenantPath(tenantId)}/members`, send("PUT", body), opts),
  removeMember: (tenantId: string, issuer: string, subject: string, opts?: AuditOptions) =>
    api<void>(`${tenantPath(tenantId)}/members${qs({ issuer, subject })}`, { method: "DELETE" }, opts),
  listOwnedKeys: (tenantId: string, owner?: { issuer: string; subject: string }) =>
    api<OwnedKey[]>(`${tenantPath(tenantId)}/owned-keys${owner ? qs(owner) : ""}`),
  createOwnedKey: (
    tenantId: string,
    body: { issuer: string; subject: string; name: string },
    opts?: AuditOptions,
  ) => api<{ key: OwnedKey; secret: string }>(`${tenantPath(tenantId)}/owned-keys`, send("POST", body), opts),
  memberCounts: () => api<MemberCount[]>("/member-counts"),
  /** Every membership, in every tenant. */
  allMembers: () => api<Member[]>("/members"),
};
