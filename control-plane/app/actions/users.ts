"use server";

import { revalidatePath } from "next/cache";
import { z } from "zod";
import { requireAdmin } from "@/lib/auth/roles";
import { ensurePersonalTenant, memberIdentity } from "@/lib/auth/personal";
import { assignUser, clearLink, getUserLink, setUserStatus, type UserChangeResult } from "@/lib/auth/users";
import { actionError, type ActionResult } from "@/lib/action-result";
import { NO_IDENTITY } from "@/lib/identity-lookup";
import { dropFromTenant, putMembership } from "@/lib/memberships";
import { accounts } from "@/lib/obleth-accounts";

const assignSchema = z.object({
  id: z.string().min(1),
  role: z.enum(["admin", "user"]),
  /** The tenants the person should be in. Absent: leave them as they are. */
  tenants: z
    .array(z.object({ id: z.string().uuid(), level: z.enum(["linked", "member", "manager"]) }))
    .max(200)
    .optional(),
  /** The tenants the page showed the person in. One it never showed is never taken away. */
  known: z.array(z.string().uuid()).max(200).optional(),
});

// Stripping admin access from yourself, or from the last active admin (checked
// atomically in lib/auth/users.ts), would lock every administrator out.
const SELF_REFUSAL = "You cannot remove admin access from your own account";

function changeResult(result: UserChangeResult): ActionResult {
  if (result === "last-admin") return { ok: false, error: "Cannot remove the last active admin" };
  if (result === "not-found") return { ok: false, error: "User not found" };
  revalidatePath("/users");
  return { ok: true };
}

const statusSchema = z.object({
  id: z.string().trim().min(1, "Missing user id"),
  status: z.enum(["active", "pending"]),
});

type Wanted = { id: string; level: "linked" | "member" | "manager" };

/**
 * Bring the tenants a person is in to the wanted list.
 *
 * - `member` or `manager`: they are made that, in place of an old link to the
 *   same tenant.
 * - `linked`: the old link is kept. It cannot be made new: a person joins a
 *   tenant as a member or a manager.
 * - A tenant the page showed them in and the list leaves out: they are taken
 *   out, which turns off the keys they made there.
 *
 * Personal tenants are never touched.
 */
async function syncTenants(userId: string, wanted: Wanted[], known: Set<string>, actor: string): Promise<void> {
  const user = await getUserLink(userId);
  if (!user) throw new Error("User not found");
  const identity = await memberIdentity(userId);
  const memberships = identity
    ? (await accounts.memberships(identity.issuer, identity.subject)).filter((m) => m.kind !== "personal" && m.role !== "owner")
    : [];
  const have = new Map(memberships.map((m) => [m.tenant_id, m.role]));
  const want = new Map(wanted.map((w) => [w.id, w.level]));

  for (const [tenantId, level] of want) {
    if (level === "linked") {
      if (user.tenantId !== tenantId) throw new Error("A person joins a tenant as a member or a manager");
      continue;
    }
    if (have.get(tenantId) === level && user.tenantId !== tenantId) continue;
    if (!identity) throw new Error(NO_IDENTITY);
    await putMembership(tenantId, { ...identity, userId, email: user.email }, level, actor);
  }
  for (const tenantId of have.keys()) {
    if (known.has(tenantId) && !want.has(tenantId)) await dropFromTenant(tenantId, { userId, identity }, actor);
  }
  if (user.tenantId && known.has(user.tenantId) && !want.has(user.tenantId)) await clearLink(userId, user.tenantId);
}

/** Give a user a role, approve them, and (when `tenants` is given) set which tenants they are in. */
export async function assignUserAction(input: {
  id: string;
  role: string;
  tenants?: Array<{ id: string; level: string }>;
  known?: string[];
}): Promise<ActionResult> {
  const caller = await requireAdmin();
  const parsed = assignSchema.safeParse(input);
  if (!parsed.success) return { ok: false, error: parsed.error.issues[0]?.message ?? "Invalid input" };
  const p = parsed.data;
  try {
    if (p.role !== "admin" && p.id === caller.id) return { ok: false, error: SELF_REFUSAL };
    const res = changeResult(await assignUser(p.id, p.role));
    if (!res.ok) return res;
    // Approved: the personal tenant the sign-in did not make while they waited.
    await ensurePersonalTenant(p.id, undefined, caller.email);
    if (!p.tenants) return res;
    try {
      await syncTenants(p.id, p.tenants, new Set(p.known ?? []), caller.email);
    } catch (e) {
      const why = actionError(e).error;
      return { ok: false, error: `The role is saved, the tenants are not: ${why}` };
    }
    revalidatePath("/tenants", "layout");
    return res;
  } catch (e) {
    return actionError(e);
  }
}

/** Approve a user, or send them back to waiting for approval. */
export async function setUserStatusAction(id: string, status: "active" | "pending"): Promise<ActionResult> {
  const caller = await requireAdmin();
  try {
    const p = statusSchema.parse({ id, status });
    if (p.status !== "active" && p.id === caller.id) return { ok: false, error: SELF_REFUSAL };
    const res = changeResult(await setUserStatus(p.id, p.status));
    if (res.ok && p.status === "active") await ensurePersonalTenant(p.id, undefined, caller.email);
    return res;
  } catch (e) {
    return actionError(e);
  }
}
