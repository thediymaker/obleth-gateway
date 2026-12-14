"use server";

import { cookies } from "next/headers";
import { revalidatePath } from "next/cache";
import { z } from "zod";
import { obleth } from "@/lib/obleth";
import { accounts } from "@/lib/obleth-accounts";
import { actionError, type ActionResult } from "@/lib/action-result";
import { NO_IDENTITY, resolveIdentityByEmail } from "@/lib/identity-lookup";
import { dropFromTenant, isLastManager, putMembership, tenantPeople } from "@/lib/memberships";
import { PORTAL_TENANT_COOKIE, requirePortal, requirePortalIn, type PortalContext } from "@/lib/portal-context";
import { ownersById, visibleKeys } from "@/lib/portal-keys";

export type CreatePortalKeyResult =
  | { ok: true; secret: string }
  | { ok: false; error: string };

const NOT_MANAGER = "Only a manager of this tenant can change who is in it";
const NEEDS_MANAGER = "A tenant with members needs a manager. Make someone else a manager first.";
const OWNER_LOCKED = "A personal tenant belongs to its owner and takes no other members";

/**
 * Whether the caller may change this key: it has to be one the portal shows
 * them in that tenant. The tenant is one from the caller's own list (see
 * `requirePortalIn`), so naming somebody else's tenant gets nowhere.
 */
async function mayChangeKey(ctx: PortalContext, keyId: string): Promise<boolean> {
  const [keys, owned] = await Promise.all([obleth.listKeys(ctx.current.id), accounts.listOwnedKeys(ctx.current.id)]);
  return visibleKeys(keys, ownersById(owned), ctx.current.level, ctx.identity).some((k) => k.id === keyId);
}

/** Show another of the caller's tenants in the portal. One they are not in changes nothing. */
export async function selectPortalTenant(tenantId: string): Promise<ActionResult> {
  const ctx = await requirePortal();
  if (!ctx.tenants.some((t) => t.id === tenantId)) return { ok: false, error: "Tenant not found" };
  (await cookies()).set(PORTAL_TENANT_COOKIE, tenantId, {
    httpOnly: true,
    sameSite: "lax",
    path: "/",
    secure: process.env.NODE_ENV === "production",
    maxAge: 60 * 60 * 24 * 365,
  });
  // The layout holds the tenant's name, so it is redrawn with the pages.
  revalidatePath("/portal", "layout");
  return { ok: true };
}

/**
 * Make a key in one of the caller's tenants: the one the page was showing. A
 * member's key is recorded as theirs. An account linked the old way makes a
 * key with no recorded maker, as it always has.
 */
export async function createPortalKey(tenantId: string, name: string): Promise<CreatePortalKeyResult> {
  let ctx: PortalContext;
  try {
    ctx = await requirePortalIn(tenantId);
  } catch (e) {
    return actionError(e);
  }
  const parsed = z.string().trim().min(1, "Key name is required").max(100, "Key name is too long").safeParse(name);
  if (!parsed.success) {
    return { ok: false, error: parsed.error.issues[0]?.message ?? "Invalid name" };
  }
  try {
    const audit = { auditActor: ctx.user.email };
    const created =
      ctx.current.level === "linked" || !ctx.identity
        ? await obleth.createKey(ctx.current.id, { name: parsed.data }, audit)
        : await accounts.createOwnedKey(ctx.current.id, { ...ctx.identity, name: parsed.data }, audit);
    revalidatePath("/portal/keys");
    return { ok: true, secret: created.secret };
  } catch (e) {
    return actionError(e);
  }
}

/**
 * Turn one of the caller's keys off. There is no portal action to turn one
 * back on: that would let a tenant undo an administrator's revocation.
 */
export async function disablePortalKey(tenantId: string, id: string): Promise<ActionResult> {
  try {
    const ctx = await requirePortalIn(tenantId);
    if (!id) return { ok: false, error: "Missing key id" };
    if (!(await mayChangeKey(ctx, id))) {
      return { ok: false, error: "Key not found" };
    }
    await obleth.setKeyDisabled(id, true, { auditActor: ctx.user.email });
    revalidatePath("/portal/keys");
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}

export async function deletePortalKey(tenantId: string, id: string): Promise<ActionResult> {
  try {
    const ctx = await requirePortalIn(tenantId);
    if (!id) return { ok: false, error: "Missing key id" };
    if (!(await mayChangeKey(ctx, id))) {
      return { ok: false, error: "Key not found" };
    }
    await obleth.deleteKey(id, { auditActor: ctx.user.email });
    revalidatePath("/portal/keys");
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}

/** The caller as a manager of that tenant of theirs, or why not. */
async function managerContext(tenantId: string): Promise<{ ok: true; ctx: PortalContext } | { ok: false; error: string }> {
  let ctx: PortalContext;
  try {
    ctx = await requirePortalIn(tenantId);
  } catch (e) {
    return actionError(e);
  }
  if (ctx.current.kind === "personal") return { ok: false, error: OWNER_LOCKED };
  if (ctx.current.level !== "manager") return { ok: false, error: NOT_MANAGER };
  return { ok: true, ctx };
}

const addSchema = z.object({
  tenantId: z.string().min(1),
  email: z.string().trim().toLowerCase().email("That is not an email address"),
  role: z.enum(["member", "manager"]),
});

/** Add someone who has signed in here to the tenant. */
export async function addPortalMember(input: { tenantId: string; email: string; role: string }): Promise<ActionResult> {
  const m = await managerContext(String(input?.tenantId ?? ""));
  if (!m.ok) return m;
  try {
    const parsed = addSchema.safeParse(input);
    if (!parsed.success) return { ok: false, error: parsed.error.issues[0]?.message ?? "Invalid input" };
    const p = parsed.data;
    const found = await resolveIdentityByEmail(p.email);
    if (!found.ok) return found;
    if (p.role !== "manager" && isLastManager(await accounts.listMembers(m.ctx.current.id), found.identity)) {
      return { ok: false, error: NEEDS_MANAGER };
    }
    await putMembership(m.ctx.current.id, found.identity, p.role, m.ctx.user.email);
    revalidatePath("/portal/people");
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}

const changeSchema = z.object({ tenantId: z.string().min(1), key: z.string().min(1), role: z.enum(["member", "manager"]) });

/**
 * Change what someone already in the tenant is. `key` is the person's key in
 * the list the page was given; it is looked up again here.
 */
export async function changePortalMember(input: { tenantId: string; key: string; role: string }): Promise<ActionResult> {
  const m = await managerContext(String(input?.tenantId ?? ""));
  if (!m.ok) return m;
  try {
    const parsed = changeSchema.safeParse(input);
    if (!parsed.success) return { ok: false, error: parsed.error.issues[0]?.message ?? "Invalid input" };
    const people = await tenantPeople(m.ctx.current.id);
    const person = people.find((p) => p.key === parsed.data.key);
    if (!person) return { ok: false, error: "They are not in this tenant" };
    if (person.level === "owner") return { ok: false, error: OWNER_LOCKED };
    if (!person.identity) return { ok: false, error: NO_IDENTITY };
    if (parsed.data.role !== "manager" && person.level === "manager" && people.filter((p) => p.level === "manager").length <= 1) {
      return { ok: false, error: NEEDS_MANAGER };
    }
    await putMembership(m.ctx.current.id, { ...person.identity, userId: person.userId, email: person.email }, parsed.data.role, m.ctx.user.email);
    revalidatePath("/portal", "layout");
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}

/**
 * Take someone out of the tenant. `key` is the person's key in the list the
 * page was given; it is looked up again here, so only someone who is in this
 * tenant now can be taken out of it.
 */
export async function removePortalMember(tenantId: string, key: string): Promise<ActionResult> {
  const m = await managerContext(tenantId);
  if (!m.ok) return m;
  try {
    const people = await tenantPeople(m.ctx.current.id);
    const person = people.find((p) => p.key === key);
    if (!person) return { ok: false, error: "They are not in this tenant" };
    if (person.level === "owner") return { ok: false, error: OWNER_LOCKED };
    if (person.identity && person.level === "manager" && people.filter((p) => p.level === "manager").length <= 1) {
      return { ok: false, error: NEEDS_MANAGER };
    }
    await dropFromTenant(m.ctx.current.id, { userId: person.userId, identity: person.level === "linked" ? null : person.identity }, m.ctx.user.email);
    revalidatePath("/portal", "layout");
    return { ok: true };
  } catch (e) {
    return actionError(e);
  }
}
