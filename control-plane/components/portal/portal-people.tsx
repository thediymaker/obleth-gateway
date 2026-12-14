"use client";

import { useState, useTransition } from "react";
import { useRouter } from "next/navigation";
import { Plus } from "lucide-react";
import { addPortalMember, changePortalMember, removePortalMember } from "@/app/actions/portal";
import { Button } from "@/components/ui/button";
import { useConfirm } from "@/components/ui/confirm-dialog";
import { Cell, DataRow, DataTable, RowTitle } from "@/components/ui/data-table";
import { Input } from "@/components/ui/input";
import { Notice } from "@/components/ui/notice";
import { Select } from "@/components/ui/select";
import { PortalHeader } from "@/components/portal/ui";
import type { ActionResult } from "@/lib/action-result";
import { LEVEL_LABEL, LEVEL_MEANS, type Level } from "@/lib/people";

export interface PortalPerson {
  key: string;
  email: string;
  level: Level;
  /** False for an account that can only stay linked. */
  changeable: boolean;
}

const ROLES = [
  { value: "member", label: "Member" },
  { value: "manager", label: "Manager" },
];

const ONLY_MANAGER = "A tenant with members needs a manager. Make someone else a manager first.";

/** A tenant's people, for its managers: add someone, change what they are, take them out. */
export function PortalPeople({ tenantId, tenantName, me, people }: { tenantId: string; tenantName: string; me: string; people: PortalPerson[] }) {
  const router = useRouter();
  const { confirm, confirmElement } = useConfirm();
  const [pending, start] = useTransition();
  const [email, setEmail] = useState("");
  const [role, setRole] = useState("member");
  const [notice, setNotice] = useState<{ text: string; strong?: boolean } | null>(null);

  function run(action: () => Promise<ActionResult>, done: string, after?: () => void) {
    start(async () => {
      const res = await action();
      if (res.ok) {
        setNotice({ text: done });
        after?.();
        router.refresh();
      } else {
        setNotice({ text: res.error, strong: true });
      }
    });
  }

  async function remove(p: PortalPerson) {
    const ok = await confirm({
      tone: "destructive",
      title: `Take ${p.email} out of ${tenantName}?`,
      description: "The keys they made here are turned off at once and stay listed. Only an administrator can turn one back on.",
      confirmLabel: "Take out",
    });
    if (ok) run(() => removePortalMember(tenantId, p.key), `${p.email} is no longer in ${tenantName}.`);
  }

  const managers = people.filter((p) => p.level === "manager").length;

  return (
    <div className="flex flex-col gap-5">
      {confirmElement}
      <PortalHeader title="People">
        Who can use {tenantName}. A member {LEVEL_MEANS.member}; a manager {LEVEL_MEANS.manager}.
      </PortalHeader>

      {notice && <Notice strong={notice.strong} onDismiss={() => setNotice(null)}>{notice.text}</Notice>}

      <form
        aria-label="Add someone"
        className="flex flex-wrap items-end gap-2 rounded-xl border border-border bg-card px-[18px] py-4"
        onSubmit={(e) => {
          e.preventDefault();
          const who = email.trim();
          run(() => addPortalMember({ tenantId, email: who, role }), `${who} is now a ${role} of ${tenantName}.`, () => setEmail(""));
        }}
      >
        <label className="flex min-w-[220px] flex-1 flex-col gap-1.5 text-[12.5px] font-medium text-secondary-foreground">
          Add someone by email
          <Input type="email" required value={email} onChange={(e) => setEmail(e.target.value)} placeholder="name@example.edu" disabled={pending} />
        </label>
        <Select aria-label="As" value={role} onValueChange={setRole} className="h-9 w-36 text-[13px]" options={ROLES} />
        <Button type="submit" size="sm" className="h-9" disabled={pending || !email.trim()}><Plus className="h-4 w-4" aria-hidden />Add</Button>
        <p className="basis-full text-xs text-muted-foreground">They must have signed in here once, so there is an account to add.</p>
      </form>

      <DataTable
        label="People"
        minWidth="min-w-[560px]"
        columns={[{ label: "Person" }, { label: "In this tenant" }, { label: <span className="sr-only">Actions</span> }]}
        empty="Nobody is in this tenant yet."
        footer={<span>{people.length} {people.length === 1 ? "person" : "people"}</span>}
      >
        {people.map((p) => {
          // The tenant keeps a manager: its only one stays one until there is another.
          const onlyManager = p.level === "manager" && managers === 1;
          return (
            <DataRow key={p.key}>
              <Cell className="max-w-[22rem]">
                <RowTitle sub={p.email === me ? "you" : undefined}>{p.email}</RowTitle>
              </Cell>
              <Cell>
                {onlyManager ? (
                  <span className="text-[13px]" title={ONLY_MANAGER}>{LEVEL_LABEL.manager} · the only one</span>
                ) : p.level === "member" || p.level === "manager" ? (
                  <Select
                    aria-label={`What ${p.email} is in this tenant`}
                    value={p.level}
                    onValueChange={(v) => { if (v !== p.level) run(() => changePortalMember({ tenantId, key: p.key, role: v }), `${p.email} is now a ${v}.`); }}
                    className="h-8 w-32 text-[13px]"
                    options={ROLES}
                  />
                ) : (
                  <span className="text-[13px]" title={LEVEL_MEANS[p.level]}>{LEVEL_LABEL[p.level]}</span>
                )}
              </Cell>
              <Cell>
                <span className="flex justify-end gap-1">
                  {p.level === "linked" && p.changeable && (
                    <Button type="button" size="sm" variant="ghost" disabled={pending} title="They would then see only the keys they make" onClick={() => run(() => changePortalMember({ tenantId, key: p.key, role: "member" }), `${p.email} is now a member.`)}>Make member</Button>
                  )}
                  {p.level !== "owner" && <Button type="button" size="sm" variant="ghost" disabled={pending || onlyManager} title={onlyManager ? ONLY_MANAGER : undefined} onClick={() => void remove(p)}>Take out…</Button>}
                </span>
              </Cell>
            </DataRow>
          );
        })}
      </DataTable>
      {people.some((p) => p.level === "linked") && (
        <p className="text-xs text-muted-foreground">Linked: an administrator linked this account to the tenant. They {LEVEL_MEANS.linked}.</p>
      )}
    </div>
  );
}
