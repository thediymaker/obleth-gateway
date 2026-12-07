import { PageTabs, type PageTab } from "@/components/ui/page-tabs";

export type ReportsTab = "usage" | "key-access";

const TABS: PageTab<ReportsTab>[] = [
  { id: "usage", label: "Usage", href: "/reports" },
  { id: "key-access", label: "Key access", href: "/reports?tab=key-access" },
];

/** The Reports page's tabs: usage and cost, and where keys are used from. */
export function ReportsTabs({ active }: { active: ReportsTab }) {
  return <PageTabs label="Reports" tabs={TABS} active={active} />;
}
