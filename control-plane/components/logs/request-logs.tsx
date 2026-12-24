"use client";

import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import { Bookmark, X } from "lucide-react";
import { Facets } from "@/components/logs/facets";
import { RequestPanel } from "@/components/logs/request-panel";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuLabel, DropdownMenuSeparator, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Select } from "@/components/ui/select";
import { bucketFor, bucketLabel, DEFAULT_LOG_FILTERS, fillHistogram, filtersActive, isFailure, listLabel, listOf, LOG_WINDOWS, loadViews, logParams, parseSearch, pickOne, storeViews, timeSplit, typeOptions, windowRange, withPatterns, MAX_MATCHES, type HistogramBucket, type KeyOption, type LogFilters, type LogWindowId, type Named, type SavedView } from "@/lib/logs-model";
import { classLabel, classSide, failureReason, SIDE_PHRASE } from "@/lib/failure-classes";
import type { UsageLogEntry, UsageLogFacets, UsageLogHistogram } from "@/lib/obleth";
import { cn, getJson } from "@/lib/utils";
import { readFailed, readProblem } from "@/components/ui/read-state";
import { clock, compact, dateLabel, dateTime, formatMs, formatNumber, fullDateTime, money, plural, whenLogged } from "@/lib/format";
import { Segmented } from "@/components/ui/segmented";
import { SearchBox } from "@/components/ui/search-box";
import { useMounted } from "@/lib/use-mounted";

const PAGE = 50;
const LIVE_MS = 5_000;

type Range = { since: number; until: number };

/**
 * Paging back: the list as it was shown when paging began, with the window it
 * was read in, then each older page after it. Every page continues from the
 * last row held here, so rows that arrive meanwhile can't push any out.
 */
interface History {
  range: Range;
  rows: UsageLogEntry[];
  done: boolean;
  failed: boolean;
}

function Chip({ active, children, onClear }: { active: boolean; children: React.ReactNode; onClear?: () => void }) {
  return (
    <span className={cn("inline-flex h-8 items-center gap-1.5 rounded-lg border px-2.5 text-[12.5px]", active ? "border-foreground text-foreground" : "border-border text-secondary-foreground")}>
      {children}
      {active && onClear && <button type="button" onClick={onClear} aria-label="Remove filter" className="text-muted-foreground hover:text-foreground"><X className="h-3 w-3" /></button>}
    </span>
  );
}

function Toggle({ on, onClick, children }: { on: boolean; onClick: () => void; children: React.ReactNode }) {
  return (
    <button type="button" aria-pressed={on} onClick={onClick} className={cn("inline-flex h-8 items-center gap-1.5 rounded-lg border px-2.5 text-[12.5px] transition-colors", on ? "border-foreground text-foreground" : "border-border text-secondary-foreground hover:text-foreground")}>
      <span className={cn("h-1.5 w-1.5 rounded-full border border-current", on && "bg-current")} />
      {children}
    </button>
  );
}

/**
 * Requests per bucket: the platform's failures bright, the callers' dim, and
 * the rest dimmer. A gateway that does not split failures by side has every
 * failure bright. Drag across it to zoom the window to that stretch.
 */
function Strip({ buckets, bucketMs, split, loading, onZoom }: { buckets: HistogramBucket[]; bucketMs: number; split: boolean; loading: boolean; onZoom: (since: number, until: number) => void }) {
  const box = useRef<HTMLDivElement>(null);
  const [drag, setDrag] = useState<{ a: number; b: number } | null>(null);
  const max = Math.max(1, ...buckets.map((b) => b.requests));
  const indexAt = (x: number) => {
    const r = box.current!.getBoundingClientRect();
    return Math.min(buckets.length - 1, Math.max(0, Math.floor(((x - r.left) / r.width) * buckets.length)));
  };
  const lo = drag ? Math.min(drag.a, drag.b) : -1;
  const hi = drag ? Math.max(drag.a, drag.b) : -1;
  const label = (t: number) => (bucketMs >= 86_400_000 ? dateLabel(t) : clock(t));
  const ticks = buckets.length > 4 ? [0, 0.25, 0.5, 0.75].map((f) => buckets[Math.floor(f * (buckets.length - 1))]) : [];
  return (
    <section aria-label="Requests over time" className="rounded-xl border border-border bg-card px-[18px] pb-2.5 pt-3">
      <div className="flex items-center justify-between pb-2 text-[12.5px]">
        <span className="flex flex-wrap items-center gap-x-3 gap-y-1 text-secondary-foreground">
          <span>Requests per {bucketLabel(bucketMs)}</span>
          {split ? (
            <>
              <span className="inline-flex items-center gap-1.5 text-foreground"><span className="h-2 w-2 rounded-[2px] bg-foreground" />Failed on the platform</span>
              <span className="inline-flex items-center gap-1.5"><span className="h-2 w-2 rounded-[2px] bg-muted-foreground" />Failed from callers</span>
            </>
          ) : (
            <span className="text-foreground">failed shown bright</span>
          )}
        </span>
        <span className="text-[11.5px] text-muted-foreground">Drag across the chart to zoom into a moment</span>
      </div>
      <div
        ref={box}
        role="img"
        aria-label={`${plural(buckets.reduce((n, b) => n + b.requests, 0), "request")}, ${buckets.reduce((n, b) => n + b.errors, 0)} failed`}
        className="relative flex h-16 cursor-crosshair select-none items-end gap-px"
        onPointerDown={(e) => { if (buckets.length) { (e.target as HTMLElement).setPointerCapture?.(e.pointerId); const i = indexAt(e.clientX); setDrag({ a: i, b: i }); } }}
        onPointerMove={(e) => { if (drag) setDrag({ ...drag, b: indexAt(e.clientX) }); }}
        onPointerUp={() => {
          if (drag && hi > lo) onZoom(buckets[lo].bucket_ms, buckets[hi].bucket_ms + bucketMs);
          setDrag(null);
        }}
      >
        {loading && buckets.length === 0 && <div className="skeleton absolute inset-0 rounded-md" />}
        {buckets.map((b, i) => {
          const platform = split ? b.platform_errors ?? 0 : b.errors;
          const caller = b.errors - platform;
          const failed = !b.errors ? "" : split ? `, ${b.errors} failed (${platform} on the platform, ${caller} from callers)` : `, ${b.errors} failed`;
          return (
            <div key={b.bucket_ms} title={`${fullDateTime(b.bucket_ms)} · ${plural(b.requests, "request")}${failed}`} className={cn("flex h-full flex-1 flex-col justify-end", i >= lo && i <= hi && "bg-muted/60")}>
              <span className="block rounded-t-[1px] bg-foreground" style={{ height: `${(platform / max) * 100}%` }} />
              <span className="block bg-muted-foreground" style={{ height: `${(caller / max) * 100}%` }} />
              <span className={cn("block", split ? "bg-muted-foreground/35" : "bg-muted-foreground/60")} style={{ height: `${((b.requests - b.errors) / max) * 100}%` }} />
            </div>
          );
        })}
      </div>
      <div className="flex justify-between pt-1.5 font-mono text-[10.5px] text-muted-foreground">
        {ticks.map((b) => <span key={b.bucket_ms}>{label(b.bucket_ms)}</span>)}
        {ticks.length > 0 && <span>{buckets.length && Date.now() - buckets[buckets.length - 1].bucket_ms < bucketMs * 2 ? "now" : label(buckets[buckets.length - 1].bucket_ms)}</span>}
      </div>
    </section>
  );
}

/** Rows newer than this show a relative time ("12 s ago"), so they follow the clock. */
const RELATIVE_MS = 3_600_000;

/**
 * One request's row. Memoised: the 5 s clock re-renders only rows young
 * enough to show a relative time (`now` is passed to those alone), and a
 * keystroke in the search re-renders none.
 */
const Row = memo(function Row({ row, selected, onOpen, now }: { row: UsageLogEntry; selected: boolean; onOpen: (row: UsageLogEntry) => void; now?: number }) {
  const failed = isFailure(row);
  const t = timeSplit(row);
  const pct = (ms: number) => `${t.total ? (ms / t.total) * 100 : 0}%`;
  return (
    <tr onClick={() => onOpen(row)} className={cn("cursor-pointer border-t border-border/70 transition-colors hover:bg-muted/30", selected && "bg-secondary")}>
      <td className="whitespace-nowrap py-2 pl-[18px] pr-3 font-mono text-[12px] text-muted-foreground" title={fullDateTime(row.ts_ms)}>{whenLogged(row.ts_ms, now ?? Date.now())}</td>
      <td className="max-w-[18rem] py-2 pr-3">
        <span className="flex min-w-0 items-center gap-2">
          <span className={cn("inline-flex h-5 shrink-0 items-center rounded-full border px-1.5 font-mono text-[11px]", failed ? "border-foreground bg-foreground font-semibold text-background" : "border-border text-secondary-foreground")}>{row.status_code}</span>
          {failed && row.error_class && <span className={cn("truncate text-[12.5px]", classSide(row.error_class) === "platform" ? "font-medium text-foreground" : "text-secondary-foreground")}>{classLabel(row.error_class)}</span>}
        </span>
        {failed && row.error_class !== undefined && <span className="mt-0.5 block truncate text-[11.5px] text-muted-foreground" title={failureReason(row)}>{failureReason(row)}</span>}
      </td>
      <td className="max-w-[16rem] py-2 pr-3">
        <span className="block truncate font-mono text-[12.5px]">{row.model}</span>
        <span className="block truncate text-[11.5px] text-muted-foreground">
          {row.request_type || "other"}
          {row.model_family ? ` · via ${row.model_family}` : ""}
          {row.reasoning_effort && row.reasoning_effort !== "unsupported" ? ` · ${row.reasoning_effort} effort` : ""}
          {row.cache_status === "hit" ? " · cached" : ""}
        </span>
      </td>
      <td className="max-w-[16rem] py-2 pr-3">
        <span className="block truncate">{row.tenant_name || row.tenant_id.slice(0, 8)}</span>
        <span className="block truncate font-mono text-[11.5px] text-muted-foreground">{row.key_name || "—"}{row.key_prefix ? ` · ${row.key_prefix}` : ""}</span>
      </td>
      <td className="whitespace-nowrap py-2 pr-3 text-right font-mono text-[12px]">{compact(row.input_tokens)} → {compact(row.output_tokens)}</td>
      <td className="py-2 pr-3">
        <div className="flex items-center gap-2.5" title={`${t.wait > 0 ? `waited ${formatMs(t.wait)} · ` : ""}${row.ttft_ms > 0 ? `first token after ${formatMs(t.wait + t.first)} · ${formatMs(t.total)} in all` : `${formatMs(t.total)} in all${row.streamed === false ? " · not streamed" : ""}`}`}>
          <span className="flex h-1.5 min-w-[6rem] flex-1 overflow-hidden rounded-full bg-muted/50">
            <span className="bg-muted-foreground/40" style={{ width: pct(t.wait) }} />
            <span className="bg-muted-foreground" style={{ width: pct(t.first) }} />
            <span className={failed ? "bg-foreground" : "bg-secondary-foreground"} style={{ width: pct(t.rest) }} />
          </span>
          <span className="w-14 text-right font-mono text-[12px]">{formatMs(row.total_ms)}</span>
        </div>
      </td>
      <td className="whitespace-nowrap py-2 pr-3 text-right font-mono text-[12px] text-secondary-foreground">{money(row.cost_usd, { precise: true })}</td>
      <td className="w-8 py-2 pr-[18px] text-center text-muted-foreground" title={row.has_trace ? "Traced" : undefined}>{row.has_trace ? "◇" : ""}</td>
    </tr>
  );
});

export function RequestLogs({
  tenants,
  models,
  keys,
  initial,
  initialRequestId,
}: {
  tenants: Named[];
  models: string[];
  keys: KeyOption[];
  initial?: Partial<LogFilters>;
  initialRequestId?: string;
}) {
  const [filters, setFilters] = useState<LogFilters>({ ...DEFAULT_LOG_FILTERS, ...initial, ...(initialRequestId ? { requestId: initialRequestId, includeInternal: true, window: "30d" as const } : {}) });
  const [live, setLive] = useState(!initialRequestId && initial?.window !== "custom");
  const [pinnedAt, setPinnedAt] = useState(() => Date.now());
  const [history, setHistory] = useState<History | null>(null);
  const [loadingOlder, setLoadingOlder] = useState(false);
  // The open request is the row itself, not a place in the list: the list
  // moves on, and the panel stays open on a request that has left it.
  const [open, setOpen] = useState<UsageLogEntry | null>(null);
  const linked = useRef(initialRequestId);
  const [draft, setDraft] = useState("");
  const [searchNote, setSearchNote] = useState<string | null>(null);
  const [views, setViews] = useState<SavedView[]>([]);
  const [naming, setNaming] = useState<string | null>(null);
  const mounted = useMounted();
  const [now, setNow] = useState(() => Date.now());

  useEffect(() => setViews(loadViews()), []);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 5_000);
    return () => clearInterval(t);
  }, []);

  const patch = useCallback((p: Partial<LogFilters>) => {
    setFilters((f) => ({ ...f, ...p }));
    setHistory(null);
    setPinnedAt(Date.now());
  }, []);

  // Live, the window slides with every poll; paused, it stays where it was
  // when paused, so paging back through history stays put.
  const rangeAt = live ? undefined : pinnedAt;
  // An open request holds the list still: each poll would move its row down
  // the page, and on a busy gateway off it. Closing the panel resumes.
  const head = useQuery({
    queryKey: ["request-logs", filters, rangeAt],
    queryFn: async () => {
      const range: Range = windowRange(filters, rangeAt ?? Date.now());
      return { range, rows: await getJson<UsageLogEntry[]>(`/api/live/usage/logs?${logParams(filters, range, { limit: PAGE })}`) };
    },
    refetchInterval: live && !open ? LIVE_MS : false,
    placeholderData: keepPreviousData,
  });
  // A link's request opens when its row arrives.
  useEffect(() => {
    const row = linked.current && head.data?.rows.find((r) => r.request_id === linked.current);
    if (row) {
      linked.current = undefined;
      setOpen(row);
    }
  }, [head.data]);
  const bucketMs = bucketFor(filters, rangeAt ?? now);
  const histogram = useQuery({
    queryKey: ["request-logs-histogram", filters, rangeAt, bucketMs],
    queryFn: () => getJson<UsageLogHistogram>(`/api/live/usage/logs/histogram?${logParams(filters, windowRange(filters, rangeAt ?? Date.now()), { bucket_ms: bucketMs })}`),
    refetchInterval: live ? 15_000 : false,
    placeholderData: keepPreviousData,
  });
  const facets = useQuery({
    queryKey: ["request-logs-facets", filters, rangeAt],
    queryFn: () => getJson<UsageLogFacets>(`/api/live/usage/logs/facets?${logParams(filters, windowRange(filters, rangeAt ?? Date.now()))}`),
    refetchInterval: live ? 30_000 : false,
    placeholderData: keepPreviousData,
  });
  // Every type the log has shown this visit, so the Type menu keeps
  // offering them while a filter narrows the facets.
  const [seenTypes, setSeenTypes] = useState<string[]>([]);
  useEffect(() => {
    const types = facets.data?.request_types.map((t) => t.value).filter(Boolean) ?? [];
    setSeenTypes((seen) => (types.every((t) => seen.includes(t)) ? seen : [...new Set([...seen, ...types])]));
  }, [facets.data]);
  const rows = useMemo(() => history?.rows ?? head.data?.rows ?? [], [history, head.data]);
  const top = rows[0];
  // Paused: count what has arrived since, without moving the list.
  const newer = useQuery({
    queryKey: ["request-logs-newer", filters, top?.ts_ms],
    enabled: !live && !!top && filters.window !== "custom",
    queryFn: () => getJson<UsageLogEntry[]>(`/api/live/usage/logs?${logParams(filters, { since: top!.ts_ms + 1, until: Date.now() }, { limit: 100 })}`),
    refetchInterval: 15_000,
  });

  const range = windowRange(filters, rangeAt ?? now);
  const buckets = useMemo(
    () => fillHistogram(histogram.data?.buckets ?? [], { since: range.since, until: range.until }, histogram.data?.bucket_ms ?? bucketMs),
    [histogram.data, range.since, range.until, bucketMs],
  );
  const total = buckets.reduce((n, b) => n + b.requests, 0);
  const failedCount = buckets.reduce((n, b) => n + b.errors, 0);
  // Every bucket from the gateway splits its failures by side, or none does.
  const split = histogram.data?.buckets.every((b) => b.platform_errors !== undefined) ?? true;
  const platformCount = split ? buckets.reduce((n, b) => n + (b.platform_errors ?? 0), 0) : 0;
  const lastPage = history ? history.done : (head.data?.rows.length ?? 0) < PAGE;

  // Live resumes from the newest rows, leaving history behind.
  function resume() {
    setLive(true);
    setHistory(null);
  }

  // Just after a filter or range change the rows on screen are still the last
  // one's. Paging back from them would keep them under the new filter.
  const settling = !history && head.isPlaceholderData;

  async function loadOlder() {
    if (settling) return;
    // The first page back pauses the list as shown and pins the window it was read in.
    const from = history ?? (head.data && { ...head.data, done: false, failed: false });
    const last = from?.rows[from.rows.length - 1];
    if (!from || !last) return;
    if (live) {
      setLive(false);
      setPinnedAt(from.range.until);
    }
    setHistory({ ...from, failed: false });
    setLoadingOlder(true);
    // A reply that lands after the list has moved on is dropped.
    const same = (h: History | null): h is History => h?.range === from.range;
    try {
      const page = await getJson<UsageLogEntry[]>(`/api/live/usage/logs?${logParams(filters, from.range, { limit: PAGE, before_ms: last.ts_ms, before_request_id: last.request_id })}`);
      setHistory((h) => (same(h) ? { ...h, rows: [...h.rows, ...page], done: page.length < PAGE } : h));
    } catch {
      setHistory((h) => (same(h) ? { ...h, failed: true } : h));
    } finally {
      setLoadingOlder(false);
    }
  }

  function runSearch() {
    const { patch: p, unknown, tooBroad } = parseSearch(draft, { tenants, keys, models });
    if (Object.keys(p).length) patch(withPatterns(filters, p));
    const notes = [
      ...(unknown.length ? [`Didn't recognise ${unknown.join(", ")}. Try model:, team:, key:, status:, fault: (platform or caller), class: (such as capacity), type: or session:, with * for any characters (key:jdoe*).`] : []),
      ...(tooBroad.length ? [`${tooBroad.join(", ")} matches more than ${MAX_MATCHES}. Narrow it down.`] : []),
    ];
    setSearchNote(notes.length ? notes.join(" ") : null);
    if (!notes.length) setDraft("");
  }

  // Where the open request is in the list, or -1 once it has left: the panel
  // then keeps the row it was opened with, and has no neighbours to step to.
  const openIndex = open ? rows.findIndex((r) => r.request_id === open.request_id) : -1;
  const step = useCallback((dir: -1 | 1) => {
    setOpen((row) => {
      const i = row ? rows.findIndex((r) => r.request_id === row.request_id) : -1;
      return (i >= 0 && rows[i + dir]) || row;
    });
  }, [rows]);

  const tenantName = useMemo(() => new Map(tenants.map((t) => [t.id, t.name])), [tenants]);
  const teamOptions = useMemo(() => tenants.map((t) => ({ value: t.id, label: t.name })), [tenants]);
  const modelOptions = useMemo(() => models.map((m) => ({ value: m, label: m })), [models]);
  // Every key of the chosen teams (every key there is when none is chosen),
  // built when the team or the key list changes. The menu draws the first
  // hundred and its filter box searches them all.
  const keyOptions = useMemo(() => {
    const chosen = listOf(filters.tenantId);
    const teamKeys = chosen.length ? keys.filter((k) => chosen.includes(k.tenantId)) : keys;
    return teamKeys.map((k) => ({ value: k.id, label: `${k.name || k.prefix}`, hint: chosen.length === 1 ? k.prefix : `${k.prefix} · ${tenantName.get(k.tenantId) ?? ""}` }));
  }, [filters.tenantId, keys, tenantName]);
  // A `*` search's list shows in its menu as one choice: the pattern and its count.
  const listOption = (field: "model" | "tenantId" | "keyId", noun: string) => {
    const label = listLabel(filters, field, noun);
    return label ? [{ value: filters[field], label }] : [];
  };
  const sameDay = new Date(range.since).toDateString() === new Date(range.until).toDateString();
  const winLabel = filters.window === "custom" ? `between ${dateTime(range.since)} and ${sameDay ? clock(range.until) : dateTime(range.until)}` : `in the last ${{ "15m": "15 minutes", "1h": "hour", "24h": "24 hours", "7d": "7 days", "30d": "30 days" }[filters.window]}`;
  const saveView = () => {
    const name = naming?.trim();
    if (!name) return;
    const next = [...views.filter((v) => v.name !== name), { name, filters }];
    setViews(next);
    storeViews(next);
    setNaming(null);
  };

  return (
    <div className="mx-auto flex max-w-[1600px] flex-col gap-4">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div className="min-w-0">
          <h1 className="text-[26px] font-semibold tracking-tight">Request logs</h1>
          <p className="mt-1 text-[13px] text-muted-foreground">
            {readFailed(histogram) ? readProblem(histogram, "the request count") : histogram.isLoading ? "Counting…" : `${plural(total, "request")} ${winLabel}${total ? ` · ${((failedCount / total) * 100).toFixed(1)}% failed` : ""}${total && failedCount && split ? `, ${((platformCount / total) * 100).toFixed(1)}% ${SIDE_PHRASE.platform}` : ""}`}
          </p>
        </div>
        <div className="flex items-center gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            aria-pressed={live}
            onClick={() => { if (live) { setLive(false); setPinnedAt(Date.now()); } else resume(); }}
            disabled={filters.window === "custom"}
            className={cn("h-9 gap-2", live && "border-foreground")}
          >
            <span className={cn("h-2 w-2 rounded-full", live ? "bg-foreground" : "border-[1.5px] border-muted-foreground")} />
            {live ? "Live" : "Paused"}
          </Button>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <Button type="button" variant="outline" size="sm" className="h-9"><Bookmark className="h-3.5 w-3.5" />Views</Button>
            </DropdownMenuTrigger>
            <DropdownMenuContent align="end" className="w-64">
              <DropdownMenuLabel className="text-[11px] uppercase tracking-[0.07em] text-muted-foreground">Saved in this browser</DropdownMenuLabel>
              {views.length === 0 && <p className="px-2 py-1.5 text-xs text-muted-foreground">None yet.</p>}
              {views.map((v) => (
                <DropdownMenuItem key={v.name} onSelect={() => { patch(v.filters); setLive(v.filters.window !== "custom"); }} className="justify-between">
                  <span className="truncate">{v.name}</span>
                  <button type="button" aria-label={`Delete ${v.name}`} onClick={(e) => { e.stopPropagation(); const next = views.filter((x) => x.name !== v.name); setViews(next); storeViews(next); }} className="text-muted-foreground hover:text-foreground"><X className="h-3 w-3" /></button>
                </DropdownMenuItem>
              ))}
              <DropdownMenuSeparator />
              <DropdownMenuItem disabled={!filtersActive(filters)} onSelect={() => setNaming("")}>Save these filters…</DropdownMenuItem>
            </DropdownMenuContent>
          </DropdownMenu>
        </div>
      </div>

      {naming !== null && (
        <form onSubmit={(e) => { e.preventDefault(); saveView(); }} className="flex items-center gap-2 rounded-lg border border-border px-3 py-2 text-[13px]">
          <span className="text-muted-foreground">Name this view</span>
          <input autoFocus value={naming} onChange={(e) => setNaming(e.target.value)} placeholder="Failed chat on glm-5-3" aria-label="View name" className="min-w-0 flex-1 bg-transparent outline-none" />
          <Button type="submit" size="sm" disabled={!naming.trim()}>Save</Button>
          <Button type="button" size="sm" variant="ghost" onClick={() => setNaming(null)}>Cancel</Button>
        </form>
      )}

      <div className="flex flex-col gap-2.5">
        <div className="flex flex-wrap items-center gap-2">
          <SearchBox
            slash
            value={draft}
            onChange={setDraft}
            onKeyDown={(e) => { if (e.key === "Enter") runSearch(); }}
            label="Search requests"
            placeholder="Request ID, a key or team name, or model:, team:, key:, status:, fault:, class:, type:, session: (* for any characters)"
            className="min-w-[18rem]"
          />
          <Segmented<LogWindowId | "custom">
            label="Time window"
            value={filters.window}
            onChange={(w) => { if (w !== "custom") { patch({ window: w, sinceMs: undefined, untilMs: undefined }); } }}
            options={[...LOG_WINDOWS.map((w) => ({ value: w.id, label: w.label })), ...(filters.window === "custom" ? [{ value: "custom" as const, label: "Custom" }] : [])]}
          />
        </div>
        {searchNote && <p className="text-xs text-foreground">{searchNote}</p>}
        <div className="flex flex-wrap items-center gap-2">
          <Select aria-label="Status" value={filters.status} onValueChange={(v) => patch({ status: v as LogFilters["status"] })} className={cn("h-8 w-auto min-w-[8.5rem] text-[12.5px]", filters.status && "border-foreground")} options={[{ value: "", label: "Any status" }, { value: "success", label: "Succeeded" }, { value: "error", label: "Failed" }]} />
          <Select aria-label="Model" value={filters.model} onValueChange={(v) => patch(pickOne(filters, "model", v))} searchPlaceholder="Find a model" className={cn("h-8 w-auto min-w-[9rem] text-[12.5px]", filters.model && "border-foreground")} options={[{ value: "", label: "Any model" }, ...listOption("model", "models"), ...modelOptions]} />
          <Select aria-label="Team" value={filters.tenantId} onValueChange={(v) => patch({ ...pickOne(filters, "tenantId", v), keyId: "" })} searchPlaceholder="Find a team" className={cn("h-8 w-auto min-w-[9rem] text-[12.5px]", filters.tenantId && "border-foreground")} options={[{ value: "", label: "Any team" }, ...listOption("tenantId", "teams"), ...teamOptions]} />
          <Select aria-label="Key" value={filters.keyId} onValueChange={(v) => { const k = keys.find((x) => x.id === v); patch({ ...pickOne(filters, "keyId", v), ...(k ? { tenantId: k.tenantId } : {}) }); }} searchPlaceholder="Find a key" className={cn("h-8 w-auto min-w-[8rem] text-[12.5px]", filters.keyId && "border-foreground")} options={[{ value: "", label: "Any key" }, ...listOption("keyId", "keys"), ...keyOptions]} />
          <Select aria-label="Type" value={filters.requestType} onValueChange={(v) => patch({ requestType: v })} className={cn("h-8 w-auto min-w-[7.5rem] text-[12.5px]", filters.requestType && "border-foreground")} options={[{ value: "", label: "Any type" }, ...typeOptions(seenTypes, filters.requestType).map((t) => ({ value: t, label: t }))]} />
          <Toggle on={filters.tracedOnly} onClick={() => patch({ tracedOnly: !filters.tracedOnly })}>Traced only</Toggle>
          <Toggle on={filters.includeInternal} onClick={() => patch({ includeInternal: !filters.includeInternal })}>Include health checks</Toggle>
          {filters.statusCode && <Chip active onClear={() => patch({ statusCode: "" })}>HTTP <span className="font-mono">{filters.statusCode}</span></Chip>}
          {filters.fault && <Chip active onClear={() => patch({ fault: "" })}>Failed {SIDE_PHRASE[filters.fault]}</Chip>}
          {filters.errorClass && <Chip active onClear={() => patch({ errorClass: "" })}>Why: {filters.errorClass.split(",").map(classLabel).join(", ")}</Chip>}
          {filters.sessionId && <Chip active onClear={() => patch({ sessionId: "" })}>Session <span className="font-mono">{filters.sessionId.slice(0, 12)}{filters.sessionId.length > 12 ? "…" : ""}</span></Chip>}
          {filters.requestId && <Chip active onClear={() => patch({ requestId: "" })}>ID starts <span className="font-mono">{filters.requestId}</span></Chip>}
          {filtersActive(filters) && (
            <button type="button" onClick={() => { patch({ ...DEFAULT_LOG_FILTERS }); setLive(true); }} className="ml-auto text-[12.5px] text-muted-foreground hover:text-foreground">Clear filters</button>
          )}
        </div>
      </div>

      <Strip
        buckets={mounted ? buckets : []}
        bucketMs={histogram.data?.bucket_ms ?? bucketMs}
        split={split}
        loading={histogram.isLoading}
        onZoom={(since, until) => { setLive(false); patch({ window: "custom", sinceMs: since, untilMs: Math.min(until, Date.now()) }); }}
      />

      <Facets facets={facets.data} filters={filters} onPatch={patch} loading={facets.isLoading} failed={readFailed(facets) ? readProblem(facets, "the breakdown") : null} />

      <section aria-label="Requests" className="overflow-hidden rounded-xl border border-border bg-card">
        {!live && (newer.data?.length ?? 0) > 0 && (
          <div className="flex justify-center border-b border-border py-2">
            <button type="button" onClick={resume} className="inline-flex h-7 items-center rounded-full border border-border px-3 text-xs hover:border-muted-foreground">
              ↑ {newer.data!.length >= 100 ? "100+" : newer.data!.length} newer · show
            </button>
          </div>
        )}
        <div className="overflow-x-auto">
          <table className="w-full min-w-[960px] text-[13px]">
            <thead>
              <tr className="text-left text-[11px] font-semibold uppercase tracking-[0.07em] text-muted-foreground">
                <th className="py-2.5 pl-[18px] pr-3 font-semibold">When</th>
                <th className="py-2.5 pr-3 font-semibold">Status</th>
                <th className="py-2.5 pr-3 font-semibold">Model</th>
                <th className="py-2.5 pr-3 font-semibold">Team · key</th>
                <th className="py-2.5 pr-3 text-right font-semibold">Tokens in → out</th>
                <th className="py-2.5 pr-3 font-semibold">Wait · first token · rest</th>
                <th className="py-2.5 pr-3 text-right font-semibold">Cost</th>
                <th className="py-2.5 pr-[18px]"><span className="sr-only">Traced</span></th>
              </tr>
            </thead>
            <tbody>
              {rows.map((r) => <Row key={r.request_id} row={r} selected={r.request_id === open?.request_id} onOpen={setOpen} now={now - r.ts_ms < RELATIVE_MS ? now : undefined} />)}
            </tbody>
          </table>
        </div>
        {rows.length === 0 && (
          <div className="flex flex-col items-center gap-3 px-6 py-14 text-center text-[13px] text-muted-foreground">
            {head.isLoading ? <div className="skeleton h-4 w-48 rounded" /> : readFailed(head) ? readProblem(head, "the request log") : <>No requests match{filtersActive(filters) ? " these filters" : ""} {winLabel}.{filtersActive(filters) && <Button type="button" size="sm" variant="outline" onClick={() => patch({ ...DEFAULT_LOG_FILTERS })}>Clear filters</Button>}</>}
          </div>
        )}
        {rows.length > 0 && (
          <div className="flex items-center justify-between border-t border-border px-[18px] py-3 text-[12.5px] text-muted-foreground">
            <span>{formatNumber(rows.length)} shown of {formatNumber(total)} {winLabel} · ◇ traced</span>
            <span className="flex items-center gap-3">
              {history?.failed && !loadingOlder && <span role="alert" className="text-foreground">Couldn&apos;t load older requests.</span>}
              <Button type="button" variant="outline" size="sm" disabled={lastPage || loadingOlder || settling} onClick={loadOlder}>{loadingOlder ? "Loading…" : lastPage ? "That's all" : history?.failed ? "Try again" : "Load older"}</Button>
            </span>
          </div>
        )}
      </section>

      {open && (
        <RequestPanel
          row={rows[openIndex] ?? open}
          onClose={() => setOpen(null)}
          onStep={step}
          canStep={{ newer: openIndex > 0, older: openIndex >= 0 && openIndex < rows.length - 1 }}
          onFilter={(p) => { setOpen(null); patch(p); }}
        />
      )}
    </div>
  );
}
