"use client";

import { memo, useCallback, useDeferredValue, useMemo, useState, useTransition } from "react";
import Link from "next/link";
import { useRouter } from "next/navigation";
import { MoreHorizontal, X } from "lucide-react";
import { assignUserAction, setUserStatusAction } from "@/app/actions/users";
import { Button } from "@/components/ui/button";
import { useConfirm } from "@/components/ui/confirm-dialog";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { ListFooter, useRowLimit } from "@/components/ui/list-footer";
import { Select } from "@/components/ui/select";
import { lastUsed, reachLabel, reachOf, tenantHref, type Reach } from "@/lib/access-model";
import type { AdminUser } from "@/lib/auth/users";
import { LEVEL_LABEL, LEVEL_MEANS, type Level, type PersonTenant } from "@/lib/people";
import { useLatestCallback } from "@/lib/use-latest-callback";
import { cn } from "@/lib/utils";
import { dateLabel } from "@/lib/format";
import { Pill } from "@/components/ui/pill";
import { Segmented } from "@/components/ui/segmented";
import { Notice } from "@/components/ui/notice";
import { SearchBox } from "@/components/ui/search-box";

type Show = "everyone" | "admins" | "portal" | "none";

const ROLE_OPTIONS = [
  { value: "user", label: "User: the portal" },
  { value: "admin", label: "Admin: the dashboard" },
];

const COLS = "grid-cols-[minmax(0,1.5fr)_80px_90px_minmax(0,1fr)_minmax(0,1.2fr)_90px_40px]";

function joined(at: AdminUser["createdAt"]): string {
  if (!at) return "—";
  const d = new Date(at);
  return Number.isNaN(d.getTime()) ? "—" : dateLabel(d, { year: d.getFullYear() !== new Date().getFullYear() });
}

function signedIn(at: AdminUser["createdAt"]): string {
  if (!at) return "";
  const ms = new Date(at).getTime();
  return Number.isNaN(ms) ? "" : `signed in ${lastUsed(ms)}`;
}

type TenantChoice = { id: string; name: string };

const LEVEL_OPTIONS = [
  { value: "member", label: "Member" },
  { value: "manager", label: "Manager" },
];

/** The tenants a person is in that an administrator can change: not their personal one. */
function shared(access: PersonTenant[] | undefined): PersonTenant[] {
  return (access ?? []).filter((t) => !t.personal);
}

/** A person's tenants in a few words: the first, and how many more. */
function tenantsLabel(access: PersonTenant[] | undefined): string | undefined {
  const list = access ?? [];
  if (!list.length) return undefined;
  return list.length === 1 ? list[0].name : `${list[0].name} +${list.length - 1}`;
}

/** One waiting account: pick a role and a tenant, then approve. "Not now" leaves it waiting. */
function Approval({ user, tenants, access, onDone }: { user: AdminUser; tenants: TenantChoice[]; access: PersonTenant[]; onDone: (text: string | null, error?: boolean) => void }) {
  const [role, setRole] = useState<string>(user.role);
  const [tenantId, setTenantId] = useState(shared(access)[0]?.id ?? "");
  const [later, setLater] = useState(false);
  const [pending, start] = useTransition();
  if (later) return null;
  const noTenant = role === "user" && !tenantId && access.length === 0;
  // A tenant they are already in stays as it is; a new one they join as a member.
  const joins = tenantId && !access.some((t) => t.id === tenantId) ? [{ id: tenantId, level: "member" }] : undefined;
  return (
    <div className="grid items-center gap-3 border-t border-border py-2.5 md:grid-cols-[minmax(0,1fr)_170px_200px_auto_auto]">
      <span className="flex min-w-0 flex-col">
        <span className="truncate text-[13px] font-medium">{user.email}</span>
        <span className="text-[11.5px] text-muted-foreground">{signedIn(user.createdAt)}</span>
      </span>
      <Select aria-label={`Role for ${user.email}`} value={role} onValueChange={setRole} className="h-9 text-[13px]" options={ROLE_OPTIONS} />
      <Select aria-label={`Tenant for ${user.email}`} value={tenantId} onValueChange={setTenantId} searchPlaceholder="Find a tenant" className="h-9 text-[13px]" options={[{ value: "", label: role === "admin" ? "No tenant" : "Pick a tenant" }, ...tenants.map((t) => ({ value: t.id, label: t.name }))]} />
      <Button
        type="button"
        size="sm"
        className="h-9"
        disabled={pending}
        title={noTenant ? "Without a tenant they can sign in but reach nothing" : undefined}
        onClick={() => start(async () => {
          const res = await assignUserAction({ id: user.id, role, tenants: joins, known: [] });
          onDone(res.ok ? `Approved ${user.email}${noTenant ? ". They have no tenant yet, so they can't reach anything." : "."}` : res.error, !res.ok);
        })}
      >
        {pending ? "Approving…" : "Approve"}
      </Button>
      <Button type="button" size="sm" variant="outline" className="h-9" disabled={pending} onClick={() => setLater(true)}>Not now</Button>
    </div>
  );
}

type Row = { id: string; name: string; level: Exclude<Level, "owner">; was?: Level };

function ChangeDialog({ user, tenants, access, complete, onClose, onDone }: { user: AdminUser; tenants: TenantChoice[]; access: PersonTenant[]; complete: boolean; onClose: () => void; onDone: (text: string | null, error?: boolean) => void }) {
  const [role, setRole] = useState<string>(user.role);
  const [rows, setRows] = useState<Row[]>(() => shared(access).map((t) => ({ id: t.id, name: t.name, level: t.level === "owner" ? "manager" : t.level, was: t.level })));
  const [error, setError] = useState<string | null>(null);
  const [pending, start] = useTransition();
  const personal = (access ?? []).filter((t) => t.personal);
  const known = useMemo(() => shared(access).map((t) => t.id), [access]);
  const reach = reachOf({ role: role as AdminUser["role"], status: "active", tenantId: null }, rows.length + personal.length > 0);
  const free = tenants.filter((t) => !rows.some((r) => r.id === t.id));
  const leaving = known.filter((id) => !rows.some((r) => r.id === id)).length;
  return (
    <Dialog open onOpenChange={(v) => { if (!v) onClose(); }}>
      <DialogContent className="max-w-lg">
        <DialogHeader>
          <DialogTitle>Change {user.email}</DialogTitle>
          <DialogDescription>A user needs a tenant to use the portal; an admin can use the dashboard with or without one. A person can be in several tenants.</DialogDescription>
        </DialogHeader>
        <div className="flex flex-col gap-3">
          <div className="space-y-1.5">
            <span className="text-[12.5px] font-medium text-secondary-foreground">Role</span>
            <Select aria-label="Role" value={role} onValueChange={setRole} className="h-9 text-[13px]" options={ROLE_OPTIONS} />
          </div>
          <div className="space-y-1.5">
            <span className="text-[12.5px] font-medium text-secondary-foreground">Tenants</span>
            {!complete ? (
              <p role="status" className="text-[12.5px] text-muted-foreground">The gateway could not list who is in which tenant just now, so tenants can&apos;t be changed here. The role can.</p>
            ) : (
              <>
                {rows.length === 0 && <p className="text-[12.5px] text-muted-foreground">In no tenant yet.</p>}
                {rows.map((r) => (
                  <div key={r.id} className="grid grid-cols-[minmax(0,1fr)_150px_32px] items-center gap-2">
                    <span className="truncate text-[13px]">{r.name}</span>
                    <Select
                      aria-label={`What they are in ${r.name}`}
                      value={r.level}
                      onValueChange={(v) => setRows((prev) => prev.map((x) => (x.id === r.id ? { ...x, level: v as Row["level"] } : x)))}
                      className="h-9 text-[13px]"
                      // "Linked" is kept where it is and never offered anew.
                      options={r.was === "linked" ? [{ value: "linked", label: "Linked" }, ...LEVEL_OPTIONS] : LEVEL_OPTIONS}
                    />
                    <button type="button" aria-label={`Take out of ${r.name}`} className="inline-flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-secondary hover:text-foreground" onClick={() => setRows((prev) => prev.filter((x) => x.id !== r.id))}><X className="h-4 w-4" aria-hidden /></button>
                  </div>
                ))}
                {free.length > 0 && (
                  <Select
                    aria-label="Add to a tenant"
                    value=""
                    onValueChange={(v) => { const t = free.find((x) => x.id === v); if (t) setRows((prev) => [...prev, { id: t.id, name: t.name, level: "member" }]); }}
                    searchPlaceholder="Find a tenant"
                    className="h-9 text-[13px]"
                    options={[{ value: "", label: "Add to a tenant…" }, ...free.map((t) => ({ value: t.id, label: t.name }))]}
                  />
                )}
                {personal.map((t) => <p key={t.id} className="text-[12.5px] text-muted-foreground">Also their personal tenant, {t.name}.</p>)}
                <p className="text-[12px] text-muted-foreground">A member {LEVEL_MEANS.member}. A manager {LEVEL_MEANS.manager}.{rows.some((r) => r.level === "linked") ? ` Linked, as before: ${LEVEL_MEANS.linked}.` : ""}</p>
                {leaving > 0 && <p role="status" className="text-[12.5px] font-medium">Taking them out of {leaving === 1 ? "a tenant" : `${leaving} tenants`} turns off the keys they made there.</p>}
              </>
            )}
          </div>
          <p className="text-[12.5px] text-secondary-foreground">They&apos;ll reach: <b className="font-medium text-foreground">{reachLabel(reach, rows.length ? (rows.length === 1 ? rows[0].name : `${rows[0].name} +${rows.length - 1}`) : personal[0]?.name)}</b></p>
          {error && <p role="alert" className="text-[12.5px] font-medium">{error}</p>}
        </div>
        <DialogFooter>
          <Button type="button" variant="outline" onClick={onClose} disabled={pending}>Cancel</Button>
          <Button
            type="button"
            disabled={pending}
            onClick={() => start(async () => {
              const res = await assignUserAction({ id: user.id, role, tenants: complete ? rows.map((r) => ({ id: r.id, level: r.level })) : undefined, known });
              if (!res.ok) { setError(res.error); onDone(null); return; }
              onDone(`Saved ${user.email}.`);
              onClose();
            })}
          >
            {pending ? "Saving…" : "Save"}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** One person's row. Memoised: typing in the search leaves it alone. */
const UserRow = memo(function UserRow({ user: u, reach, access, isMe, lastAdmin, onChange, onTakeAway, onOpen }: {
  user: AdminUser;
  reach: Reach;
  /** The tenants they are in. The same array between renders, so the row stays memoised. */
  access: PersonTenant[];
  isMe: boolean;
  /** The only admin: their access cannot be taken away. */
  lastAdmin: boolean;
  onChange: (u: AdminUser) => void;
  onTakeAway: (u: AdminUser) => void;
  onOpen: (href: string) => void;
}) {
  const tname = access[0]?.name;
  return (
    <div className={cn("grid min-h-[50px] items-center gap-3.5 border-t border-border px-[18px] py-2 text-[13px]", COLS)}>
      <span className="flex min-w-0 flex-col">
        <span className="truncate font-medium">{u.email}</span>
        {(isMe || lastAdmin) && <span className="text-[11.5px] text-muted-foreground">{[isMe ? "you" : null, lastAdmin ? "the only admin" : null].filter(Boolean).join(" · ")}</span>}
      </span>
      <span><Pill>{u.role === "admin" ? "Admin" : "User"}</Pill></span>
      <span className="text-secondary-foreground">Active</span>
      <span className="flex min-w-0 flex-col">
        {access.length === 0 && <span className="text-muted-foreground">No tenant</span>}
        {access.slice(0, 2).map((t) => (
          <span key={t.id} className="flex min-w-0 items-baseline gap-1.5">
            <Link href={tenantHref({ name: t.name })} className="truncate underline decoration-muted-foreground/40 underline-offset-[3px] hover:decoration-foreground">{t.name}</Link>
            <span className="shrink-0 text-[11.5px] text-muted-foreground">{t.personal ? "personal" : LEVEL_LABEL[t.level].toLowerCase()}</span>
          </span>
        ))}
        {access.length > 2 && <span className="text-[11.5px] text-muted-foreground">and {access.length - 2} more</span>}
      </span>
      <span className="min-w-0"><Pill inverted={reach === "nothing"} className="max-w-full truncate">{reachLabel(reach, tenantsLabel(access))}</Pill></span>
      <span className="font-mono text-[12px] text-muted-foreground">{joined(u.createdAt)}</span>
      <DropdownMenu>
        <DropdownMenuTrigger asChild>
          <button type="button" aria-label={`Change ${u.email}`} className="inline-flex h-8 w-8 items-center justify-center rounded-lg text-muted-foreground hover:bg-secondary hover:text-foreground"><MoreHorizontal className="h-4 w-4" /></button>
        </DropdownMenuTrigger>
        <DropdownMenuContent align="end">
          <DropdownMenuItem onSelect={() => onChange(u)}>Change role or tenants…</DropdownMenuItem>
          {tname && <DropdownMenuItem onSelect={() => onOpen(tenantHref({ name: tname }))}>Open {tname}</DropdownMenuItem>}
          <DropdownMenuSeparator />
          <DropdownMenuItem disabled={isMe || lastAdmin} onSelect={() => onTakeAway(u)}>
            {isMe ? "Take access away (not your own)" : lastAdmin ? "Take access away (the only admin)" : "Take access away…"}
          </DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>
    </div>
  );
});

const NO_TENANTS: PersonTenant[] = [];

export function UsersList({ users, tenants, access, complete = true, me }: {
  users: AdminUser[];
  /** The tenants a person can be put in. */
  tenants: TenantChoice[];
  /** Each person's tenants, by user id. */
  access: Record<string, PersonTenant[]>;
  /** False when the gateway's memberships could not be read: tenants are then shown from links only and not changed. */
  complete?: boolean;
  me: string;
}) {
  const router = useRouter();
  const { confirm, confirmElement } = useConfirm();
  const [, start] = useTransition();
  const [query, setQuery] = useState("");
  const [show, setShow] = useState<Show>("everyone");
  const [tenant, setTenant] = useState("");
  const [changing, setChanging] = useState<AdminUser | null>(null);
  const [notice, setNotice] = useState<{ text: string; strong?: boolean } | null>(null);
  const of = (u: AdminUser) => access[u.id] ?? NO_TENANTS;

  const waiting = users.filter((u) => u.status !== "active").sort((a, b) => String(b.createdAt ?? "").localeCompare(String(a.createdAt ?? "")));
  const active = users.filter((u) => u.status === "active");
  const admins = active.filter((u) => u.role === "admin");
  const reach = (u: AdminUser): Reach => reachOf(u, of(u).length > 0);
  const stranded = active.filter((u) => reach(u) === "nothing");
  // The search box stays responsive; the rows catch up when typing pauses.
  const q = useDeferredValue(query).trim().toLowerCase();
  const shown = active
    .filter((u) => show === "everyone" || (show === "admins" && u.role === "admin") || (show === "portal" && reach(u) === "portal") || (show === "none" && reach(u) === "nothing"))
    .filter((u) => !tenant || of(u).some((t) => t.id === tenant))
    .filter((u) => !q || `${u.email} ${of(u).map((t) => t.name).join(" ")}`.toLowerCase().includes(q))
    .sort((a, b) => Number(b.id === me) - Number(a.id === me) || Number(b.role === "admin") - Number(a.role === "admin") || a.email.localeCompare(b.email));

  const { visible, more, showMore } = useRowLimit(shown);
  const open = useCallback((href: string) => router.push(href), [router]);

  const done = (text: string | null, error?: boolean) => {
    if (text) setNotice({ text, strong: error });
    router.refresh();
  };

  function takeAway(u: AdminUser) {
    start(async () => {
      const ok = await confirm({
        tone: "destructive",
        title: `Take ${u.email}'s access away?`,
        description: "They go back to waiting for approval: signed in, but able to use nothing. Their keys in the portal stay with the tenant.",
        confirmLabel: "Take access away",
      });
      if (!ok) return;
      const res = await setUserStatusAction(u.id, "pending");
      done(res.ok ? `${u.email} is back to waiting for approval.` : res.error, !res.ok);
    });
  }

  const onTakeAway = useLatestCallback(takeAway);

  const line = [
    `${users.length} ${users.length === 1 ? "person" : "people"}`,
    `${admins.length} admin${admins.length === 1 ? "" : "s"}`,
    waiting.length ? `${waiting.length} waiting for approval` : null,
    stranded.length ? `${stranded.length} can't reach anything yet` : null,
  ].filter(Boolean).join(" · ");

  return (
    <div className="mx-auto flex max-w-[1400px] flex-col gap-[18px]">
      {confirmElement}
      <div className="flex min-w-0 flex-col gap-1.5">
        <h1 className="text-[26px] font-semibold tracking-tight">Users</h1>
        <p className="text-[13px] text-secondary-foreground">{line}</p>
      </div>
      {notice && <Notice onDismiss={() => setNotice(null)} strong={notice.strong}>{notice.text}</Notice>}

      {waiting.length > 0 && (
        <section aria-label="Waiting for approval" className="rounded-xl border border-muted-foreground/60 bg-card px-[18px] pb-2 pt-3.5">
          <div className="flex flex-wrap items-baseline justify-between gap-2 pb-2">
            <h2 className="text-sm font-semibold">Waiting for approval · {waiting.length}</h2>
            <span className="text-[11.5px] text-muted-foreground">They signed in and can&apos;t do anything until approved</span>
          </div>
          {waiting.map((u) => <Approval key={u.id} user={u} tenants={tenants} access={of(u)} onDone={done} />)}
          <p className="border-t border-border py-2.5 text-[11.5px] text-muted-foreground">A user needs a tenant to use the portal; an admin can use the dashboard with or without one.</p>
        </section>
      )}

      <div className="flex flex-wrap items-center gap-2">
        <SearchBox value={query} onChange={setQuery} label="Search people" placeholder="Search email or tenant" className="max-w-[380px]" />
        <Segmented
          label="Show"
          value={show}
          onChange={setShow}
          options={[
            { value: "everyone", label: "Everyone" },
            { value: "admins", label: "Admins" },
            { value: "portal", label: "Portal users" },
            { value: "none", label: `No access yet${stranded.length ? ` ${stranded.length}` : ""}` },
          ]}
        />
        <Select aria-label="Tenant" value={tenant} onValueChange={setTenant} searchPlaceholder="Find a tenant" className={cn("h-9 w-auto min-w-[9rem] text-[12.5px]", tenant && "border-foreground")} options={[{ value: "", label: "Any tenant" }, ...tenants.map((t) => ({ value: t.id, label: t.name }))]} />
      </div>

      <section aria-label="People" className="overflow-hidden rounded-xl border border-border bg-card">
        <div className="overflow-x-auto">
          <div className="min-w-[860px]">
            <div className={cn("grid items-center gap-3.5 px-[18px] py-2.5 text-[11px] font-semibold uppercase tracking-[0.07em] text-muted-foreground", COLS)}>
              <span>Person</span><span>Role</span><span>Status</span><span>Tenants</span><span>Can reach</span><span>Joined</span><span />
            </div>
            {shown.length === 0 && <p className="border-t border-border px-[18px] py-8 text-center text-[13px] text-muted-foreground">{active.length ? "Nobody matches these filters." : "Nobody is approved yet."}</p>}
            {visible.map((u) => (
              <UserRow key={u.id} user={u} reach={reach(u)} access={of(u)} isMe={u.id === me} lastAdmin={u.role === "admin" && admins.length === 1} onChange={setChanging} onTakeAway={onTakeAway} onOpen={open} />
            ))}
          </div>
        </div>
        <ListFooter shown={visible.length} total={shown.length} noun="people" more={more} onMore={showMore} action="Show more" />
        <p className="border-t border-border px-[18px] py-3 text-[12.5px] text-muted-foreground">The ⋯ menu changes role and tenants, or takes access away (they go back to waiting for approval). You can&apos;t remove the last admin.</p>
      </section>

      {!complete && <Notice strong>The gateway could not list who is in which tenant just now. Tenants below come from links only, and can&apos;t be changed until it answers.</Notice>}
      {changing && <ChangeDialog user={changing} tenants={tenants} access={of(changing)} complete={complete} onClose={() => setChanging(null)} onDone={done} />}
    </div>
  );
}
