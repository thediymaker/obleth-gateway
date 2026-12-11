// Pure labeling/sorting for the Reports breakdown table. Kept out of the
// component so grouping behavior is vitest-testable.
import type { UsageDailyRow } from "@/lib/obleth";

export type BreakdownGroup = "day" | "tenant" | "key" | "model" | "key_model";

export interface NameLookups {
  tenantNames: Map<string, string>;
  keyNames: Map<string, string>;
  keyPrefixes: Map<string, string>;
}

export interface BreakdownRow extends UsageDailyRow {
  label: string;
  sublabel: string;
}

/** What a tenant that no longer exists is called wherever its usage is listed. */
export const DELETED_TEAM = "Deleted team";

/// Label rollup rows for display. Day rows stay chronological; every other
/// grouping sorts by frozen spend, highest first.
/// Name lookups degrade to "Deleted team" for a tenant and a truncated raw id for a key.
export function toBreakdownRows(
  rows: UsageDailyRow[],
  groupBy: BreakdownGroup,
  lookups: NameLookups,
): BreakdownRow[] {
  const labeled = rows.map((r): BreakdownRow => {
    let label = "";
    let sublabel = "";
    switch (groupBy) {
      case "day":
        label = r.day;
        break;
      case "tenant":
        label = lookups.tenantNames.get(r.tenant_id) ?? DELETED_TEAM;
        break;
      case "key":
        label = lookups.keyNames.get(r.key_id) || r.key_id.slice(0, 8);
        sublabel = lookups.keyPrefixes.get(r.key_id) ?? "";
        break;
      case "model":
        label = r.model || "(unknown)";
        break;
      case "key_model":
        label = `${lookups.keyNames.get(r.key_id) || r.key_id.slice(0, 8)} · ${r.model || "(unknown)"}`;
        sublabel = lookups.tenantNames.get(r.tenant_id) ?? "";
        break;
    }
    return { ...r, label, sublabel };
  });
  if (groupBy === "day") {
    return labeled.sort((a, b) => a.day.localeCompare(b.day));
  }
  return labeled.sort((a, b) => b.cost_usd - a.cost_usd);
}
