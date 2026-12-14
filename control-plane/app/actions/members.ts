"use server";

import { revalidatePath } from "next/cache";
import { z } from "zod";
import { requireAdmin } from "@/lib/auth/roles";
import { getUserLink } from "@/lib/auth/users";
import { actionError, type ActionResult } from "@/lib/action-result";
import { resolveIdentityOfUser } from "@/lib/identity-lookup";
import { dropFromTenant, putMembership, tenantPeople } from "@/lib/memberships";

const putSchema = z.object({
  tenantId: z.string().uuid(),
  /** A dashboard account, or the person's key in the tenant's list for one who has none. */
  userId: z.string().min(1).optional(),
  key: z.string().min(1).optional(),
  role: z.enum(["member", "manager"]),
});

const removeSchema = z.object({ tenantId: z.string().uuid(), key: z.string().min(1) });

function refresh() {
  revalidatePath("/tenants", "layout");
  revalidatePath("/users");
}

/**
 * Make an account a member or manager of a tenant (in place of an old link to
 * it), or change what someone already in it is.
 */
export async function setTenantPersonAction(input: { tenantId: string; userId?: string; key?: string; role: string }): Promise<ActionResult> {
  const admin = await requireAdmin();
  const parsed = putSchema.safeParse(input);
  if (!parsed.success) return { ok: false, error: parsed.error.issues[0]?.message ?? "Invalid input" };
  const p = parsed.data;
  try {
    if (p.userId) {
      const user = await getUserLink(p.userId);
      if (!user) return { ok: false, error: "User not found" };
      const found = await resolveIdentityOfUser(user);
      if (!found.ok) return found;
      await putMembership(p.tenantId, found.identity, p.role, admin.email);
    } else {
      const person = (await tenantPeople(p.tenantId)).find((x) => x.key === p.key);
      if (!person?.identity) return { ok: false, error: "They are not in this tenant" };
      if (person.level === "owner") return { ok: false, error: "The owner of a personal tenant cannot be changed" };
      await putMembership(p.tenantId, { ...person.identity, userId: person.userId, email: person.email }, p.role, admin.email);
    }
    refresh();
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}

/** Take someone out of a tenant. The keys they made there are turned off. */
export async function removeTenantPersonAction(input: { tenantId: string; key: string }): Promise<ActionResult> {
  const admin = await requireAdmin();
  const parsed = removeSchema.safeParse(input);
  if (!parsed.success) return { ok: false, error: parsed.error.issues[0]?.message ?? "Invalid input" };
  const p = parsed.data;
  try {
    const person = (await tenantPeople(p.tenantId)).find((x) => x.key === p.key);
    if (!person) return { ok: false, error: "They are not in this tenant" };
    if (person.level === "owner") return { ok: false, error: "The owner of a personal tenant cannot be removed" };
    await dropFromTenant(p.tenantId, { userId: person.userId, identity: person.level === "linked" ? null : person.identity }, admin.email);
    refresh();
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}
