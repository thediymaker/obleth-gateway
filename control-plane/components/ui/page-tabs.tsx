import Link from "next/link";
import { cn } from "@/lib/utils";

export interface PageTab<T extends string> {
  id: T;
  label: string;
  href: string;
}

/** A page's tabs as links, so each tab has its own address. */
export function PageTabs<T extends string>({ label, tabs, active }: { label: string; tabs: PageTab<T>[]; active: T }) {
  return (
    <nav aria-label={label} className="flex gap-1 border-b border-border">
      {tabs.map((t) => (
        <Link
          key={t.id}
          href={t.href}
          aria-current={active === t.id ? "page" : undefined}
          className={cn(
            "-mb-px border-b-2 px-3 py-2.5 text-[13.5px]",
            active === t.id ? "border-foreground text-foreground" : "border-transparent text-muted-foreground hover:text-foreground",
          )}
        >
          {t.label}
        </Link>
      ))}
    </nav>
  );
}
