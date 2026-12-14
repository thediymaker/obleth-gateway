"use client";

import { useState, useTransition } from "react";
import { useRouter } from "next/navigation";
import { Plus } from "lucide-react";
import { removeTenantPersonAction, setTenantPersonAction } from "@/app/actions/members";
import { Button } from "@/components/ui/button";
import { useConfirm } from "@/components/ui/confirm-dialog";
import { Pill } from "@/components/ui/pill";
import { Select } from "@/components/ui/select";
import type { ActionResult } from "@/lib/action-result";
import { LEVEL_LABEL, LEVEL_MEANS, type Level } from "@/lib/people";

export interface TenantPersonView {
  key: string;
  email: string;
  level: Level;
  /** False for a linked account that has no identity, which can only stay linked. */
  changeable: boolean;
}

const ROLES = [
  { value: "member", label: "Member" },
  { value: "manager", label: "Manager" },
];

/**
 * Who is in one tenant: add an account, change what someone is, take someone
 * out. A personal tenant shows its owner and takes nobody else.
 */
export function TenantPeople({ tenantId, tenantName, personal, people, candidates, complete }: {
  tenantId: string;
  tenantName: string;
  personal: boolean;
  people: TenantPersonView[];
  /** Accounts that are not in this tenant yet. */
  candidates: { id: string; email: string }[];
  /** False when the gateway's memberships could not be read: the list is then links only, and is not changed. */
  complete: boolean;
}) {
  const router = useRouter();
  const { confirm, confirmElement } = useConfirm();
  const [pending, start] = useTransition();
  const [error, setError] = useState<string | null>(null);
  const [userId, setUserId] = useState("");
  const [role, setRole] = useState("member");

  function run(action: () => Promise<ActionResult>, after?: () => void) {
    start(async () => {
      const res = await action();
      if (res.ok) {
        setError(null);
        after?.();
        router.refresh();
      } else {
        setError(res.error);
      }
    });
  }

  async function remove(p: TenantPersonView) {
    const ok = await confirm({
      tone: "destructive",
      title: `Take ${p.email} out of ${tenantName}?`,
      description: p.level === "linked"
        ? "They lose this tenant in the portal. Its keys stay as they are."
        : "The keys they made here are turned off at once and stay listed, so you can turn one back on or delete it.",
      confirmLabel: "Take out",
    });
    if (ok) run(() => removeTenantPersonAction({ tenantId, key: p.key }));
  }

  return (
    <div className="flex flex-col px-[18px] pb-2">
      {confirmElement}
      {!complete && <p role="status" className="border-t border-border py-2.5 text-[12.5px] font-medium">The gateway could not list this tenant&apos;s members just now. Only linked accounts are shown, and nothing here can be changed until it answers.</p>}
      {people.map((p) => (
        <div key={p.key} className="grid grid-cols-[minmax(0,1fr)_140px_auto] items-center gap-3 border-t border-border py-1.5 text-[13px] first:border-t-0">
          <span className="truncate">{p.email}</span>
          {complete && p.changeable && p.level !== "owner" ? (
            <Select
              aria-label={`What ${p.email} is in this tenant`}
              value={p.level}
              onValueChange={(v) => { if (v !== p.level) run(() => setTenantPersonAction({ tenantId, key: p.key, role: v })); }}
              className="h-8 text-[13px]"
              options={p.level === "linked" ? [{ value: "linked", label: "Linked" }, ...ROLES] : ROLES}
            />
          ) : (
            <span><Pill>{LEVEL_LABEL[p.level]}</Pill></span>
          )}
          <span className="flex justify-end">
            {complete && p.level !== "owner" && <Button type="button" variant="ghost" size="sm" disabled={pending} onClick={() => void remove(p)}>Take out…</Button>}
          </span>
        </div>
      ))}
      {people.length === 0 && <p className="py-3 text-[12.5px] text-muted-foreground">Nobody is in this tenant yet.</p>}

      {error && <p role="alert" className="border-t border-border py-2.5 text-[12.5px] font-medium">{error}</p>}

      {personal ? (
        <p className="border-t border-border py-2.5 text-xs text-muted-foreground">A personal tenant belongs to its owner and takes no other members.</p>
      ) : (
        <>
          {complete && (
            <form
              aria-label="Add someone"
              className="flex flex-wrap items-center gap-2 border-t border-border py-2.5"
              onSubmit={(e) => {
                e.preventDefault();
                if (userId) run(() => setTenantPersonAction({ tenantId, userId, role }), () => setUserId(""));
              }}
            >
              <Select
                aria-label="Account to add"
                value={userId}
                onValueChange={setUserId}
                searchPlaceholder="Find by email"
                className="h-9 min-w-[220px] flex-1 text-[13px]"
                options={[{ value: "", label: candidates.length ? "Add an account…" : "Every account is already in this tenant" }, ...candidates.map((c) => ({ value: c.id, label: c.email }))]}
              />
              <Select aria-label="As" value={role} onValueChange={setRole} className="h-9 w-32 text-[13px]" options={ROLES} />
              <Button type="submit" size="sm" className="h-9" disabled={pending || !userId}><Plus className="h-3.5 w-3.5" aria-hidden />Add</Button>
            </form>
          )}
          <p className="border-t border-border py-2.5 text-xs text-muted-foreground">
            A member {LEVEL_MEANS.member}. A manager {LEVEL_MEANS.manager}.
            {people.some((p) => p.level === "linked") ? ` A linked account, as before memberships, ${LEVEL_MEANS.linked}.` : ""}
            {" "}An account appears here to add once its person has signed in.
          </p>
        </>
      )}
    </div>
  );
}
