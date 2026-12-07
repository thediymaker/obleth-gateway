import { PageTabs, type PageTab } from "@/components/ui/page-tabs";

export type BatchesTab = "batches" | "usage";

const TABS: PageTab<BatchesTab>[] = [
  { id: "batches", label: "Batches", href: "/batches" },
  { id: "usage", label: "Usage", href: "/batches?tab=usage" },
];

/** The Batches page's tabs: the batches themselves, and what they have used over time. */
export function BatchesTabs({ active }: { active: BatchesTab }) {
  return <PageTabs label="Batches" tabs={TABS} active={active} />;
}
