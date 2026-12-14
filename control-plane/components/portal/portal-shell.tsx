"use client";

import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { useEffect, useMemo, useState, useTransition } from "react";
import {
  BarChart3,
  Boxes,
  Check,
  ChevronDown,
  ChevronsUpDown,
  ExternalLink,
  KeyRound,
  LogOut,
  PanelLeftClose,
  PanelLeftOpen,
  Users,
} from "lucide-react";
import type { LucideIcon } from "lucide-react";
import { selectPortalTenant } from "@/app/actions/portal";
import { authClient } from "@/lib/auth/client";
import { LEVEL_LABEL, type Level } from "@/lib/people";
import { cn } from "@/lib/utils";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { OblethLogo } from "@/components/obleth-logo";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "@/components/ui/tooltip";

const SIDEBAR_STORAGE_KEY = "obleth-portal-sidebar-collapsed";

const baseNav = [
  { href: "/portal/models", label: "Models", icon: Boxes },
  { href: "/portal/keys", label: "Keys", icon: KeyRound },
  { href: "/portal/usage", label: "Usage", icon: BarChart3 },
];
const peopleNav = { href: "/portal/people", label: "People", icon: Users };

export interface ShellTenant {
  id: string;
  name: string;
  level: Level;
  personal: boolean;
}

/** What a person is in a tenant, as the portal says it. A linked account reads as it always has: no label. */
function levelText(t: ShellTenant): string {
  if (t.personal) return "Personal";
  return t.level === "linked" ? "" : LEVEL_LABEL[t.level];
}

/** The tenant the portal is showing; with more than one, a menu to show another. */
function TenantSwitcher({ tenant, tenants, onPick, pending }: { tenant: ShellTenant; tenants: ShellTenant[]; onPick: (id: string) => void; pending: boolean }) {
  const label = levelText(tenant);
  const name = (
    <span className="flex min-w-0 flex-col text-left">
      <span className="truncate text-sm font-medium" title={tenant.name}>{tenant.name}</span>
      {label && <span className="truncate text-[11px] text-muted-foreground">{label}</span>}
    </span>
  );
  if (tenants.length < 2) return <div className="mt-1">{name}</div>;
  return (
    <DropdownMenu>
      <DropdownMenuTrigger asChild>
        <button
          type="button"
          disabled={pending}
          aria-label={`Tenant: ${tenant.name}. Show another tenant`}
          className="mt-1 flex w-full items-center justify-between gap-2 rounded-md border border-border px-2 py-1.5 hover:bg-accent disabled:opacity-60"
        >
          {name}
          <ChevronsUpDown className="h-3.5 w-3.5 shrink-0 opacity-60" aria-hidden />
        </button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="max-h-80 w-64 overflow-y-auto">
        <DropdownMenuLabel className="text-xs font-normal text-muted-foreground">Your tenants</DropdownMenuLabel>
        {tenants.map((t) => (
          <DropdownMenuItem key={t.id} onSelect={() => { if (t.id !== tenant.id) onPick(t.id); }} className="gap-2">
            <Check className={cn("h-3.5 w-3.5 shrink-0", t.id === tenant.id ? "opacity-100" : "opacity-0")} aria-hidden />
            <span className="min-w-0 flex-1 truncate">{t.name}</span>
            <span className="shrink-0 text-[11px] text-muted-foreground">{levelText(t)}</span>
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

function userInitials(name: string) {
  const parts = name.trim().split(/[\s._-]+/).filter(Boolean);
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase();
  return name.slice(0, 2).toUpperCase();
}

function NavItem({
  href,
  label,
  icon: Icon,
  active,
  collapsed,
}: {
  href: string;
  label: string;
  icon: LucideIcon;
  active: boolean;
  collapsed: boolean;
}) {
  const link = (
    <Link
      href={href}
      className={cn(
        "flex items-center rounded-md py-2 text-sm transition-colors",
        collapsed ? "justify-center px-2" : "gap-2.5 px-3",
        active
          ? "bg-secondary text-foreground"
          : "text-muted-foreground hover:bg-accent hover:text-foreground",
      )}
    >
      <Icon className="h-4 w-4 shrink-0 opacity-80" aria-hidden />
      {!collapsed && <span className="truncate">{label}</span>}
    </Link>
  );

  if (!collapsed) return link;

  return (
    <Tooltip delayDuration={0}>
      <TooltipTrigger asChild>{link}</TooltipTrigger>
      <TooltipContent side="right">{label}</TooltipContent>
    </Tooltip>
  );
}

export function PortalShell({
  children,
  username,
  tenant,
  tenants,
  role,
  version,
}: {
  children: React.ReactNode;
  username: string;
  /** The tenant the portal is showing. */
  tenant: ShellTenant;
  /** Every tenant the person is in. */
  tenants: ShellTenant[];
  role: "admin" | "user";
  version: string;
}) {
  const pathname = usePathname();
  const router = useRouter();
  const [switching, startSwitch] = useTransition();
  const tenantName = tenant.name;
  // A manager of a shared tenant sees who is in it.
  const nav = useMemo(
    () => (tenant.level === "manager" && !tenant.personal ? [...baseNav, peopleNav] : baseNav),
    [tenant.level, tenant.personal],
  );

  function pickTenant(id: string) {
    startSwitch(async () => {
      const res = await selectPortalTenant(id);
      if (!res.ok) return;
      // The People page belongs to one tenant; the others carry over.
      if (pathname.startsWith("/portal/people")) router.push("/portal/keys");
      router.refresh();
    });
  }
  const [collapsed, setCollapsed] = useState(false);
  const [hydrated, setHydrated] = useState(false);

  useEffect(() => {
    const stored = localStorage.getItem(SIDEBAR_STORAGE_KEY);
    if (stored !== null) {
      setCollapsed(stored === "true");
    } else {
      setCollapsed(window.matchMedia("(max-width: 767px)").matches);
    }
    setHydrated(true);
  }, []);

  function toggleSidebar() {
    setCollapsed((prev) => {
      const next = !prev;
      localStorage.setItem(SIDEBAR_STORAGE_KEY, String(next));
      return next;
    });
  }

  async function logout() {
    await authClient.signOut();
    router.push("/login");
    router.refresh();
  }

  const pageTitle = useMemo(() => {
    const match = nav.find(({ href }) => pathname.startsWith(href));
    return match?.label ?? "Portal";
  }, [nav, pathname]);

  const initials = userInitials(username);
  const sidebarCollapsed = hydrated && collapsed;

  return (
    <TooltipProvider delayDuration={300}>
      <div className="flex h-screen overflow-hidden bg-background">
        <aside
          className={cn(
            "hidden h-full shrink-0 flex-col border-r border-border bg-card/40 transition-[width] duration-200 ease-in-out sm:flex",
            sidebarCollapsed ? "w-14" : "w-56",
          )}
        >
          <div
            className={cn(
              "flex h-14 shrink-0 items-center border-b border-border",
              sidebarCollapsed ? "justify-center px-2" : "gap-2.5 px-4",
            )}
          >
            <OblethLogo size={28} />
            {!sidebarCollapsed && (
              <div className="min-w-0 flex-1">
                <div className="truncate text-sm font-semibold tracking-tight">obleth</div>
                <div className="truncate text-[10px] uppercase tracking-wider text-muted-foreground">
                  User Portal
                </div>
              </div>
            )}
          </div>
          <nav className="flex min-h-0 flex-1 flex-col gap-0.5 overflow-y-auto p-2">
            {nav.map(({ href, label, icon }) => (
              <NavItem
                key={href}
                href={href}
                label={label}
                icon={icon}
                active={pathname.startsWith(href)}
                collapsed={sidebarCollapsed}
              />
            ))}
          </nav>
          {!sidebarCollapsed && (
            <div className="border-t border-border p-3">
              <p className="truncate text-[10px] uppercase tracking-wider text-muted-foreground">
                Tenant
              </p>
              <TenantSwitcher tenant={tenant} tenants={tenants} onPick={pickTenant} pending={switching} />
            </div>
          )}
        </aside>

        <div className="flex min-h-0 min-w-0 flex-1 flex-col">
          <header className="flex h-14 shrink-0 items-center justify-between gap-3 border-b border-border px-3 sm:px-6">
            <div className="flex min-w-0 items-center gap-2">
              <Button
                variant="ghost"
                size="icon"
                className="hidden shrink-0 sm:inline-flex"
                onClick={toggleSidebar}
                aria-label={sidebarCollapsed ? "Expand sidebar" : "Collapse sidebar"}
              >
                {sidebarCollapsed ? (
                  <PanelLeftOpen className="h-4 w-4" aria-hidden />
                ) : (
                  <PanelLeftClose className="h-4 w-4" aria-hidden />
                )}
              </Button>
              <div className="flex items-center gap-2 sm:hidden">
                <OblethLogo size={24} />
              </div>
              <div className="min-w-0">
                <h1 className="truncate text-sm font-medium">{pageTitle}</h1>
                <p className="truncate text-[11px] text-muted-foreground sm:hidden">{tenantName}</p>
              </div>
            </div>

            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button variant="ghost" className="h-9 shrink-0 gap-2 px-2 sm:px-3">
                  <div className="flex h-7 w-7 items-center justify-center rounded-full bg-secondary text-xs font-medium">
                    {initials}
                  </div>
                  <span className="hidden max-w-[12rem] truncate md:inline">{username}</span>
                  <ChevronDown className="h-4 w-4 shrink-0 opacity-50" aria-hidden />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end" className="w-64">
                <DropdownMenuLabel className="font-normal">
                  <div className="flex flex-col gap-0.5">
                    <span className="truncate font-medium">{username}</span>
                    <span className="truncate text-xs font-normal text-muted-foreground">
                      {tenantName}
                    </span>
                  </div>
                </DropdownMenuLabel>
                <DropdownMenuSeparator />
                <DropdownMenuItem disabled className="text-xs text-muted-foreground">
                  Portal v{version}
                </DropdownMenuItem>
                {role === "admin" && (
                  <>
                    <DropdownMenuSeparator />
                    <DropdownMenuItem asChild>
                      <Link href="/">
                        <ExternalLink className="mr-2 h-4 w-4" aria-hidden />
                        Admin dashboard
                      </Link>
                    </DropdownMenuItem>
                  </>
                )}
                <DropdownMenuSeparator />
                <DropdownMenuItem onClick={logout} className="text-destructive focus:text-destructive">
                  <LogOut className="mr-2 h-4 w-4" aria-hidden />
                  Sign out
                </DropdownMenuItem>
              </DropdownMenuContent>
            </DropdownMenu>
          </header>

          {tenants.length > 1 && (
            <div className="border-b border-border px-3 pb-2 pt-1 sm:hidden">
              <TenantSwitcher tenant={tenant} tenants={tenants} onPick={pickTenant} pending={switching} />
            </div>
          )}
          <nav className={cn("grid gap-1 border-b border-border bg-card/35 p-2 sm:hidden", nav.length > 3 ? "grid-cols-4" : "grid-cols-3")}>
            {nav.map(({ href, label, icon: Icon }) => {
              const active = pathname.startsWith(href);
              return (
                <Link
                  key={href}
                  href={href}
                  className={cn(
                    "inline-flex items-center justify-center gap-1.5 rounded-md px-2 py-2 text-xs font-medium transition-colors",
                    active ? "bg-secondary text-foreground" : "text-muted-foreground hover:bg-accent",
                  )}
                >
                  <Icon className="h-3.5 w-3.5" aria-hidden />
                  {label}
                </Link>
              );
            })}
          </nav>

          {/* No status footer: its figures cover every tenant and its route is
              for administrators, so a portal user would only ever see it fail. */}
          <main className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6 lg:p-8">{children}</main>
        </div>
      </div>
    </TooltipProvider>
  );
}
