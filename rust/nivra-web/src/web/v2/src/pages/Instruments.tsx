import { ArrowUpRight, ChevronDown, Search, Star } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { useWindow, useWorkspace } from "../app/workspace";
import { chartHref, hrefFor, useRoute } from "../app/router";
import { useRead } from "../reads";
import type {
  CatalogInstrument,
  ContractStrike,
  InstrumentCatalogResponse,
  Point,
  Position,
  ScannerRow,
} from "../types";
import {
  amount,
  count,
  datetime,
  istDateString,
  istDayEndMs,
  istDayStartMs,
  numeric,
  projectSeries,
  shiftIstDate,
} from "../data";
import { instrumentLabel } from "../model";
import {
  ARCHIVE_LABELS,
  ARCHIVE_RANGE_LABELS,
  INSTRUMENTS,
  LABELS,
  SCREEN_LABELS,
  classLabel,
  plain,
  reported,
  sleeveLabel,
} from "../labels";
import { TimeChart } from "../charts/TimeChart";
import { cn } from "../ui/cn";
import { Hash, Tabs } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import {
  Button,
  Chip,
  Empty,
  Facts,
  Loadable,
  Panel,
  Stat,
} from "../ui/primitives";
import { Table } from "../ui/Table";
import type { Column } from "../ui/Table";
import { readWatchlist, toggleWatchItem, writeWatchlist } from "../wall";
import type { WatchItem } from "../wall";
import { InstrumentCell, Signed, catalogRecord, price } from "./shared";

type Scope = "verified" | "active" | "derivatives" | "all";
type Range = keyof typeof ARCHIVE_RANGE_LABELS;
const PAGE = 100;

function Select({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: string;
  options: { value: string; label: string }[];
  onChange: (v: string) => void;
}) {
  return (
    <label className="flex items-center gap-2 text-dense text-text-3">
      {label}
      <select
        value={value}
        onChange={(e) => onChange(e.target.value)}
        className="h-8 cursor-pointer rounded-control border border-line bg-raised px-2 text-dense text-text hover:border-line-strong"
      >
        {options.map((o) => (
          <option key={o.value} value={o.value}>
            {o.label}
          </option>
        ))}
      </select>
    </label>
  );
}

function MoveBadge({ bps }: { bps: number | null }) {
  if (bps === null || !Number.isFinite(bps))
    return <span className="text-text-4">—</span>;
  const pct = bps / 100;
  return (
    <span
      className={cn(
        "num font-medium",
        pct > 0 ? "text-gain" : pct < 0 ? "text-loss" : "text-text-3",
      )}
    >
      {pct > 0 ? "+" : pct < 0 ? "−" : ""}
      {Math.abs(pct).toFixed(2)}%
    </span>
  );
}

function positionUnrealised(p: Position): number | null {
  const mark = numeric(p.mark),
    entry = numeric(p.entry),
    units = numeric(p.units);
  return mark === null || entry === null || units === null
    ? null
    : (mark - entry) * units;
}

function positionChangeBps(p: Position): number | null {
  const mark = numeric(p.mark),
    entry = numeric(p.entry);
  if (mark === null || entry === null || entry <= 0) return null;
  return ((mark - entry) / entry) * 10000;
}

/** The archive range as a series query, or null for the live receipt series. */
function rangeQuery(
  range: Range,
  now: number,
  custom: { from: string; to: string },
) {
  const today = istDateString(now);
  const days = { "5d": 5, "7d": 7, "30d": 30, "90d": 90 } as Record<
    string,
    number
  >;
  if (range === "today") return null;
  if (range === "custom") {
    const from = istDayStartMs(custom.from),
      to = istDayEndMs(custom.to);
    if (from === null || to === null || to < from)
      return { error: "series_range_invalid" as const };
    const daily = to - from > 14 * 86_400_000;
    return {
      kind: daily ? "archive-daily-bar" : "archive-minute-bar",
      from,
      to,
    };
  }
  const from = istDayStartMs(shiftIstDate(today, -days[range]))!;
  return {
    kind: days[range] > 7 ? "archive-daily-bar" : "archive-minute-bar",
    from,
    to: now,
  };
}

function History({ instrument }: { instrument: CatalogInstrument | null }) {
  const [state, app] = useWorkspace();
  const [range, setRange] = useState<Range>("today");
  const today = istDateString(Date.now());
  const [custom, setCustom] = useState({
    from: shiftIstDate(today, -7),
    to: today,
  });
  const [applied, setApplied] = useState(custom);
  const key = instrument?.instrument_key ?? "";
  const archive = state.meta?.archive_configured !== false;
  const query = useMemo(
    () => rangeQuery(range, Date.now(), applied),
    [range, applied, key],
  );
  useEffect(() => {
    if (key && range === "today") app.watch(key);
  }, [key, range]);
  const read = useRead(
    (api) =>
      query && !("error" in query) && key && archive
        ? api.series({
            kind: query.kind,
            instrument: key,
            from: query.from,
            to: query.to,
            limit: 2000,
          })
        : Promise.resolve({ points: [] }),
    `${key}|${JSON.stringify(query)}`,
  );
  const archived = useMemo<Point[]>(
    () =>
      read.value && query && !("error" in query)
        ? projectSeries(read.value, query.kind as "archive-minute-bar").points
        : [],
    [read.value, query],
  );
  if (!instrument) return <Empty title={INSTRUMENTS.historyPick} />;
  const live = range === "today";
  const points = live ? state.series.price : archived;
  const reason = read.value?.unavailable ? read.value.reason : null;
  const label = instrumentLabel(catalogRecord(instrument)).primary;
  return (
    <div className="space-y-3">
      <div
        className="flex flex-wrap items-center gap-1.5"
        role="group"
        aria-label={INSTRUMENTS.range}
      >
        {(Object.keys(ARCHIVE_RANGE_LABELS) as Range[]).map((r) => (
          <button
            key={r}
            type="button"
            aria-pressed={range === r}
            onClick={() => setRange(r)}
            className={cn(
              "h-7 cursor-pointer rounded-control px-2.5 text-dense transition-colors duration-[120ms]",
              range === r
                ? "bg-accent-soft text-text ring-1 ring-accent-line/60"
                : "text-text-3 hover:bg-raised hover:text-text-2",
            )}
          >
            {ARCHIVE_RANGE_LABELS[r]}
          </button>
        ))}
      </div>
      {range === "custom" && (
        <form
          className="flex flex-wrap items-end gap-3"
          onSubmit={(e) => {
            e.preventDefault();
            setApplied(custom);
          }}
        >
          {(["from", "to"] as const).map((side) => (
            <label
              key={side}
              className="flex flex-col gap-1 text-caption text-text-3"
            >
              {INSTRUMENTS[side]}
              <input
                type="date"
                value={custom[side]}
                onChange={(e) =>
                  setCustom((c) => ({ ...c, [side]: e.target.value }))
                }
                className="num h-8 rounded-control border border-line bg-raised px-2 text-dense text-text"
              />
            </label>
          ))}
          <Button size="sm" type="submit">
            {INSTRUMENTS.apply}
          </Button>
        </form>
      )}
      {!live && !archive ? (
        <Empty title={ARCHIVE_LABELS.archive_not_configured} />
      ) : query && "error" in query ? (
        <Empty title={plain(query.error, ARCHIVE_LABELS)} />
      ) : reason ? (
        <Empty title={plain(reason, ARCHIVE_LABELS)} />
      ) : (
        <TimeChart
          key={`${key}-${range}`}
          points={points}
          label={`${INSTRUMENTS.history}: ${label}`}
          summary={`${label}: ${INSTRUMENTS.bars(points.length)}`}
          format={(v) => price(v)}
          color={live ? 2 : 1}
          fill={!live}
          height={216}
          loading={
            live
              ? state.series.priceState === "loading"
              : read.state === "loading"
          }
        />
      )}
      <p className="text-caption text-text-3">
        {live
          ? plain(state.series.priceSource, ARCHIVE_LABELS)
          : query && !("error" in query) && query.kind === "archive-daily-bar"
            ? INSTRUMENTS.dailyNote
            : INSTRUMENTS.minuteNote}
      </p>
    </div>
  );
}

function Chain({
  instrument,
  onSelect,
}: {
  instrument: CatalogInstrument | null;
  onSelect: (c: CatalogInstrument) => void;
}) {
  const underlying = instrument?.underlying_key ?? null;
  const expiry = numeric(instrument?.expiry_ms);
  const read = useRead(
    (api) =>
      underlying && expiry !== null
        ? api.instrumentChain({
            underlying_key: underlying,
            expiry_ms: expiry,
            limit: 200,
          })
        : Promise.resolve({ items: [] }),
    `${underlying}|${expiry}`,
  );
  if (!underlying || expiry === null)
    return <Empty title={INSTRUMENTS.chainPick} />;
  const chain = read.value;
  const strikes = chain?.items ?? [];
  const side = (
    c: CatalogInstrument | null | undefined,
    ambiguous?: boolean,
  ) =>
    ambiguous ? (
      <Chip tone="warn">{INSTRUMENTS.ambiguous}</Chip>
    ) : c ? (
      <button
        type="button"
        onClick={(e) => {
          e.stopPropagation();
          onSelect(c);
        }}
        className={cn(
          "num cursor-pointer rounded-control px-1.5 py-0.5 text-left transition-colors hover:bg-raised",
          c.instrument_key === instrument?.instrument_key
            ? "bg-accent-soft text-accent font-medium"
            : "text-text-2",
        )}
      >
        {c.symbol ?? count(c.lot_size)} · {count(c.lot_size)}
      </button>
    ) : (
      <span className="text-text-4">—</span>
    );
  return (
    <Loadable state={read.state} hasValue={!!chain}>
      {chain?.futures?.length ? (
        <div className="flex flex-wrap items-center gap-2 border-b border-line-subtle px-4 py-3 text-dense">
          <span className="text-text-3">{INSTRUMENTS.futures}</span>
          {chain.futures.map((f) => (
            <button
              key={f.instrument_key}
              type="button"
              onClick={() => onSelect(f)}
              className="cursor-pointer"
            >
              <Chip
                tone={
                  f.instrument_key === instrument?.instrument_key
                    ? "accent"
                    : "neutral"
                }
              >
                {instrumentLabel(catalogRecord(f)).primary}
              </Chip>
            </button>
          ))}
        </div>
      ) : null}
      <Table<ContractStrike>
        caption={INSTRUMENTS.chain}
        rows={strikes}
        rowKey={(r) => String(r.strike)}
        maxHeight="max-h-[420px]"
        selected={(r) =>
          r.call?.instrument_key === instrument?.instrument_key ||
          r.put?.instrument_key === instrument?.instrument_key
        }
        empty={<Empty title={INSTRUMENTS.none} />}
        columns={[
          {
            key: "call",
            header: `${INSTRUMENTS.call} · ${INSTRUMENTS.lot}`,
            numeric: true,
            render: (r) => side(r.call, r.ambiguous_call),
          },
          {
            key: "strike",
            header: INSTRUMENTS.strike,
            numeric: true,
            className: "font-medium",
            render: (r) => price(r.strike),
          },
          {
            key: "put",
            header: `${INSTRUMENTS.put} · ${INSTRUMENTS.lot}`,
            render: (r) => side(r.put, r.ambiguous_put),
          },
        ]}
      />
      {(chain?.unavailable_strikes ?? 0) > 0 && (
        <p className="px-4 py-2 text-caption text-text-3">
          {INSTRUMENTS.unavailableStrikes(chain!.unavailable_strikes!)}
        </p>
      )}
    </Loadable>
  );
}

export function InstrumentsPage() {
  const [state] = useWorkspace();
  const win = useWindow();
  const focus = useRoute(win);
  const [scope, setScope] = useState<Scope>(
    focus.instrument ? "all" : "verified",
  );
  const [search, setSearch] = useState(focus.symbol ?? focus.instrument ?? "");
  const [query, setQuery] = useState(focus.symbol ?? focus.instrument ?? "");
  const [segment, setSegment] = useState("");
  const [kind, setKind] = useState("");
  const [limit, setLimit] = useState(PAGE);
  const [selected, setSelected] = useState<CatalogInstrument | null>(null);
  const [watch, setWatch] = useState<WatchItem[]>(() => readWatchlist(win));

  useEffect(() => {
    const id = setTimeout(() => setQuery(search.trim()), 200);
    return () => clearTimeout(id);
  }, [search]);
  useEffect(() => setLimit(PAGE), [scope, query, segment, kind]);

  const apiScope =
    scope === "all" || scope === "derivatives" ? "all" : undefined;
  const apiSegment =
    scope === "derivatives"
      ? "NSE_FO"
      : scope === "all"
        ? segment || undefined
        : undefined;
  const apiKind =
    scope === "derivatives" || scope === "all" ? kind || undefined : undefined;
  const params = {
    scope: apiScope,
    market_segment: apiSegment,
    kind: apiKind,
    q: scope === "active" ? undefined : query || undefined,
    limit,
  };
  const read = useRead<InstrumentCatalogResponse>(
    (api) => api.instruments(params),
    JSON.stringify(params),
  );
  const catalog = read.value;

  const heldMap = useMemo(() => {
    const map = new Map<string, Position>();
    for (const p of Object.values(state.portfolio?.positions ?? {})) {
      if (p.instrument?.key) map.set(p.instrument.key, p);
    }
    return map;
  }, [state.portfolio?.positions]);

  const scannerMap = useMemo(() => {
    const map = new Map<string, ScannerRow>();
    for (const row of state.scanner?.items ?? []) {
      if (row.instrument_key) map.set(row.instrument_key, row);
    }
    return map;
  }, [state.scanner?.items]);

  const watchSet = useMemo(() => new Set(watch.map((w) => w.key)), [watch]);

  // Build synthetic + live rows for the "Active today" tab (Holdings -> Scanner -> Watchlist).
  const activeRows = useMemo<CatalogInstrument[]>(() => {
    const byKey = new Map<string, CatalogInstrument>();
    const catalogByKey = new Map(
      (catalog?.items ?? []).map((item) => [item.instrument_key, item]),
    );
    const ensure = (
      key: string,
      symbol?: string | null,
      segmentName?: string | null,
      kindName?: string | null,
      tick?: string | number | null,
      lot?: number | null,
    ) => {
      if (byKey.has(key)) return;
      const base = catalogByKey.get(key);
      if (base) {
        byKey.set(key, base);
        return;
      }
      const seg = segmentName || key.split("|")[0] || "NSE_EQ";
      byKey.set(key, {
        instrument_key: key,
        symbol: symbol ?? key.split("|").at(-1) ?? key,
        segment: seg,
        kind: kindName ?? (seg === "NSE_EQ" ? "cash" : undefined),
        tick: tick ?? undefined,
        lot_size: lot ?? (seg === "NSE_EQ" ? 1 : undefined),
        cash_execution_verified: seg === "NSE_EQ",
        display_only: true,
      });
    };
    for (const p of heldMap.values()) {
      if (!p.instrument?.key) continue;
      ensure(
        p.instrument.key,
        p.instrument.symbol,
        p.instrument.segment,
        p.instrument.kind,
        p.instrument.tick,
        p.instrument.lot_size ?? p.instrument.lot,
      );
    }
    for (const row of scannerMap.values()) {
      if (!row.instrument_key) continue;
      ensure(row.instrument_key, row.symbol, "NSE_EQ", "cash");
    }
    for (const w of watch) {
      ensure(w.key, w.name);
    }
    const q = query.toLowerCase();
    const list = [...byKey.values()];
    if (!q) return list;
    return list.filter(
      (r) =>
        (r.symbol ?? "").toLowerCase().includes(q) ||
        r.instrument_key.toLowerCase().includes(q) ||
        (r.underlying_symbol ?? "").toLowerCase().includes(q),
    );
  }, [catalog?.items, heldMap, scannerMap, watch, query]);

  const rows = scope === "active" ? activeRows : (catalog?.items ?? []);

  // A palette pick (#/instruments/<key>/<symbol>) searches for and selects its row.
  useEffect(() => {
    if (!focus.instrument) return;
    setScope("all");
    setSearch(focus.symbol ?? focus.instrument);
  }, [focus.instrument, focus.symbol]);

  // Auto-select focused row, or keep current row if present, else pick the first row.
  useEffect(() => {
    if (!rows.length) return;
    if (focus.instrument) {
      const exact = rows.find((r) => r.instrument_key === focus.instrument);
      if (exact) {
        if (exact.instrument_key !== selected?.instrument_key)
          setSelected(exact);
        return;
      }
    }
    if (selected && rows.some((r) => r.instrument_key === selected.instrument_key))
      return;
    const preferred =
      rows.find((r) => heldMap.has(r.instrument_key)) ?? rows[0];
    setSelected(preferred);
  }, [rows, focus.instrument, heldMap]);

  const derivative =
    selected && ["future", "call", "put"].includes(String(selected.kind));

  const selectedPos = selected
    ? (heldMap.get(selected.instrument_key) ?? null)
    : null;
  const selectedScan = selected
    ? (scannerMap.get(selected.instrument_key) ?? null)
    : null;
  const selectedLabel = selected
    ? instrumentLabel(catalogRecord(selected)).primary
    : null;
  const selectedWatched = selected
    ? watchSet.has(selected.instrument_key)
    : false;

  function onToggleWatch(item: CatalogInstrument) {
    const label = instrumentLabel(catalogRecord(item)).primary;
    const next = toggleWatchItem(watch, {
      key: item.instrument_key,
      name: item.symbol ?? label,
    });
    setWatch(next);
    writeWatchlist(win, next);
  }

  const verifiedTotal =
    scope === "verified"
      ? (catalog?.total ?? state.scanner?.coverage?.universe)
      : state.scanner?.coverage?.universe;
  const activeCount = new Set([
    ...heldMap.keys(),
    ...scannerMap.keys(),
    ...watch.map((w) => w.key),
  ]).size;
  const optionsCov = state.summary?.strategy_execution?.options?.coverage;
  const optionsContracts =
    optionsCov?.fresh_contracts ??
    (catalog?.kinds
      ? (catalog.kinds.call ?? 0) + (catalog.kinds.put ?? 0)
      : null);

  const cashColumns: Column<CatalogInstrument>[] = [
    {
      key: "symbol",
      header: INSTRUMENTS.symbol,
      render: (r) => {
        const isHeld = heldMap.has(r.instrument_key);
        const isScan = scannerMap.has(r.instrument_key);
        const isWatched = watchSet.has(r.instrument_key);
        return (
          <div className="flex min-w-0 flex-wrap items-center gap-1.5">
            <InstrumentCell record={catalogRecord(r)} />
            {isHeld && (
              <Chip tone="gain" className="h-5 px-1.5">
                {INSTRUMENTS.held}
              </Chip>
            )}
            {isScan && (
              <Chip tone="accent" className="h-5 px-1.5">
                {INSTRUMENTS.shortlist}
              </Chip>
            )}
            {isWatched && (
              <Chip tone="neutral" className="h-5 px-1.5">
                {INSTRUMENTS.watching}
              </Chip>
            )}
          </div>
        );
      },
    },
    {
      key: "price",
      header: INSTRUMENTS.livePrice,
      numeric: true,
      render: (r) => {
        const pos = heldMap.get(r.instrument_key);
        const scan = scannerMap.get(r.instrument_key);
        const p = pos?.mark ?? scan?.latest_screening_price;
        return p != null ? (
          price(p)
        ) : (
          <span className="text-text-4">—</span>
        );
      },
    },
    {
      key: "move",
      header: INSTRUMENTS.sessionMove,
      numeric: true,
      hideBelow: "sm",
      render: (r) => {
        const scan = scannerMap.get(r.instrument_key);
        const pos = heldMap.get(r.instrument_key);
        const bps =
          numeric(scan?.sample_change_bps) ??
          (pos ? positionChangeBps(pos) : null);
        return <MoveBadge bps={bps} />;
      },
    },
    {
      key: "tick",
      header: INSTRUMENTS.tick,
      numeric: true,
      hideBelow: "md",
      render: (r) => price(r.tick),
    },
    {
      key: "verified",
      header: INSTRUMENTS.cashVerified,
      hideBelow: "md",
      render: (r) => {
        const ok =
          scope === "verified"
            ? r.cash_execution_verified !== false
            : Boolean(r.cash_execution_verified);
        return ok ? (
          <Chip tone="gain" className="h-5 px-1.5">
            {INSTRUMENTS.yes}
          </Chip>
        ) : (
          <span className="text-text-3">{INSTRUMENTS.no}</span>
        );
      },
    },
  ];

  const derivativeColumns: Column<CatalogInstrument>[] = [
    {
      key: "symbol",
      header: INSTRUMENTS.symbol,
      render: (r) => <InstrumentCell record={catalogRecord(r)} />,
    },
    {
      key: "segment",
      header: INSTRUMENTS.segment,
      hideBelow: "sm",
      render: (r) => plain(r.segment),
    },
    {
      key: "strike",
      header: INSTRUMENTS.strike,
      numeric: true,
      render: (r) =>
        r.strike != null ? (
          price(r.strike)
        ) : (
          <span className="text-text-4">—</span>
        ),
    },
    {
      key: "expiry",
      header: INSTRUMENTS.expiry,
      numeric: true,
      hideBelow: "md",
      render: (r) =>
        numeric(r.expiry_ms) !== null ? (
          istDateString(numeric(r.expiry_ms)!)
        ) : (
          <span className="text-text-4">—</span>
        ),
    },
    {
      key: "lot",
      header: INSTRUMENTS.lot,
      numeric: true,
      render: (r) => count(r.lot_size),
    },
    {
      key: "tick",
      header: INSTRUMENTS.tick,
      numeric: true,
      hideBelow: "md",
      render: (r) => price(r.tick ?? r.provider_tick),
    },
  ];

  const columns =
    scope === "verified" || scope === "active"
      ? cashColumns
      : derivativeColumns;

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="instruments" meta={INSTRUMENTS.displayOnly} />
      </Rise>

      <Rise>
        <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
          <button
            type="button"
            onClick={() => setScope("verified")}
            className={cn(
              "cursor-pointer rounded-panel border bg-surface p-4 text-left transition-colors hover:border-line-strong",
              scope === "verified" ? "border-accent-line" : "border-line",
            )}
          >
            <Stat
              label={INSTRUMENTS.statVerified}
              value={count(verifiedTotal)}
              sub={
                catalog?.file_date
                  ? `${INSTRUMENTS.fileDate} ${catalog.file_date}`
                  : undefined
              }
            />
          </button>
          <button
            type="button"
            onClick={() => setScope("active")}
            className={cn(
              "cursor-pointer rounded-panel border bg-surface p-4 text-left transition-colors hover:border-line-strong",
              scope === "active" ? "border-accent-line" : "border-line",
            )}
          >
            <Stat
              label={INSTRUMENTS.statActive}
              value={count(activeCount)}
              sub={`${heldMap.size} ${INSTRUMENTS.held.toLowerCase()} · ${scannerMap.size} ${INSTRUMENTS.shortlist.toLowerCase()}`}
              tone={heldMap.size > 0 ? "gain" : "neutral"}
            />
          </button>
          <button
            type="button"
            onClick={() => setScope("derivatives")}
            className={cn(
              "cursor-pointer rounded-panel border bg-surface p-4 text-left transition-colors hover:border-line-strong",
              scope === "derivatives" ? "border-accent-line" : "border-line",
            )}
          >
            <Stat
              label={INSTRUMENTS.statDerivatives}
              value={
                optionsContracts != null ? count(optionsContracts) : "NSE F&O"
              }
              sub={
                optionsCov?.expiry
                  ? `${INSTRUMENTS.expiry} ${optionsCov.expiry}`
                  : INSTRUMENTS.chain
              }
            />
          </button>
          <a
            href={hrefFor("charts")}
            className="block rounded-panel border border-line bg-surface p-4 text-left transition-colors hover:border-line-strong"
          >
            <Stat
              label={INSTRUMENTS.statWatchlist}
              value={count(watch.length)}
              sub={`${INSTRUMENTS.openChart} ↗`}
              tone={watch.length > 0 ? "accent" : "neutral"}
            />
          </a>
        </div>
      </Rise>

      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-7">
          <Panel fill flush>
            <Tabs<Scope>
              label={INSTRUMENTS.scopeLabel}
              value={scope}
              onChange={(next) => {
                setScope(next);
                if (next !== "all") setSegment("");
                if (next !== "all" && next !== "derivatives") setKind("");
              }}
              items={[
                { value: "verified", label: INSTRUMENTS.verified },
                {
                  value: "active",
                  label: `${INSTRUMENTS.active} (${activeCount})`,
                },
                { value: "derivatives", label: INSTRUMENTS.derivatives },
                { value: "all", label: INSTRUMENTS.all },
              ]}
            />
            <div className="flex flex-wrap items-center gap-3 border-b border-line-subtle px-4 py-3">
              <label className="flex h-8 min-w-[200px] flex-1 items-center gap-2 rounded-control border border-line bg-raised px-2.5 focus-within:border-accent-line">
                <Search aria-hidden className="size-3.5 text-text-3" />
                <input
                  value={search}
                  onChange={(e) => setSearch(e.target.value)}
                  placeholder={INSTRUMENTS.search}
                  aria-label={INSTRUMENTS.search}
                  className="h-full min-w-0 flex-1 bg-transparent text-dense text-text outline-none placeholder:text-text-4"
                />
              </label>
              {scope === "all" && (
                <Select
                  label={INSTRUMENTS.segment}
                  value={segment}
                  onChange={setSegment}
                  options={[
                    { value: "", label: INSTRUMENTS.any },
                    ...Object.keys(catalog?.segments ?? {}).map((s) => ({
                      value: s,
                      label: plain(s),
                    })),
                  ]}
                />
              )}
              {(scope === "all" || scope === "derivatives") && (
                <Select
                  label={INSTRUMENTS.kind}
                  value={kind}
                  onChange={setKind}
                  options={[
                    { value: "", label: INSTRUMENTS.any },
                    ...(scope === "derivatives"
                      ? ["call", "put", "future"]
                      : Object.keys(catalog?.kinds ?? {})
                    ).map((k) => ({
                      value: k,
                      label: classLabel(k),
                    })),
                  ]}
                />
              )}
            </div>
            <Loadable
              state={scope === "active" ? "ready" : read.state}
              hasValue={scope === "active" || !!catalog}
              rows={8}
            >
              <Table<CatalogInstrument>
                caption={INSTRUMENTS.catalogCaption}
                rows={rows}
                rowKey={(r) => r.instrument_key}
                onRowClick={setSelected}
                selected={(r) => r.instrument_key === selected?.instrument_key}
                maxHeight="max-h-[540px]"
                empty={
                  <Empty
                    title={
                      scope === "active"
                        ? INSTRUMENTS.noneActive
                        : INSTRUMENTS.none
                    }
                  />
                }
                columns={columns}
              />
              <div className="flex items-center justify-between gap-3 border-t border-line-subtle px-4 py-2.5 text-caption text-text-3">
                <span className="num">
                  {INSTRUMENTS.shown(
                    rows.length,
                    scope === "active"
                      ? rows.length
                      : (catalog?.total ?? rows.length),
                  )}
                </span>
                {scope !== "active" && catalog?.next != null && (
                  <Button
                    size="sm"
                    variant="quiet"
                    onClick={() => setLimit((l) => l + PAGE)}
                  >
                    {INSTRUMENTS.loadMore}
                  </Button>
                )}
              </div>
            </Loadable>
          </Panel>
        </Rise>

        <Rise className="space-y-4 xl:col-span-5">
          <Panel
            title={selectedLabel ?? INSTRUMENTS.history}
            eyebrow={
              selected
                ? [
                    plain(selected.segment),
                    selected.kind ? classLabel(selected.kind) : null,
                  ]
                    .filter(Boolean)
                    .join(" · ")
                : INSTRUMENTS.history
            }
            actions={
              selected ? (
                <div className="flex items-center gap-1.5">
                  <Button
                    size="sm"
                    variant={selectedWatched ? "primary" : "quiet"}
                    onClick={() => onToggleWatch(selected)}
                  >
                    <Star
                      aria-hidden
                      className={cn(
                        "size-3.5",
                        selectedWatched && "fill-current",
                      )}
                    />
                    {selectedWatched ? INSTRUMENTS.watching : INSTRUMENTS.watch}
                  </Button>
                  <a
                    href={chartHref(
                      selected.instrument_key,
                      selected.symbol ?? selectedLabel,
                    )}
                    className="inline-flex h-7 items-center gap-1 rounded-control border border-line bg-raised px-2.5 text-dense text-text transition-colors hover:border-line-strong hover:bg-surface"
                  >
                    {INSTRUMENTS.openChart}
                    <ArrowUpRight aria-hidden className="size-3.5" />
                  </a>
                </div>
              ) : undefined
            }
          >
            {selected && (selectedPos || selectedScan) && (
              <div className="mb-4 rounded-control border border-line-subtle bg-raised/60 p-3">
                <div className="mb-2 flex items-center justify-between gap-2">
                  <span className="eyebrow">{INSTRUMENTS.liveSnapshot}</span>
                  <div className="flex items-center gap-1.5">
                    {selectedPos?.sleeve && (
                      <Chip tone="gain">{sleeveLabel(selectedPos.sleeve)}</Chip>
                    )}
                    {selectedScan?.screening_reason && (
                      <Chip tone="accent">
                        {plain(selectedScan.screening_reason, SCREEN_LABELS)}
                      </Chip>
                    )}
                  </div>
                </div>
                <div className="num grid grid-cols-2 gap-3 sm:grid-cols-4">
                  {selectedPos ? (
                    <>
                      <div>
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.qty}
                        </div>
                        <div className="text-dense font-medium text-text">
                          {count(selectedPos.units)}
                        </div>
                      </div>
                      <div>
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.entry}
                        </div>
                        <div className="text-dense text-text">
                          {price(selectedPos.entry)}
                        </div>
                      </div>
                      <div>
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.livePrice}
                        </div>
                        <div className="text-dense text-text">
                          {price(selectedPos.mark)}
                        </div>
                      </div>
                      <div>
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.unrealised}
                        </div>
                        <div className="text-dense font-medium">
                          <Signed value={positionUnrealised(selectedPos)} />
                        </div>
                      </div>
                    </>
                  ) : selectedScan ? (
                    <>
                      <div>
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.livePrice}
                        </div>
                        <div className="text-dense font-medium text-text">
                          {price(selectedScan.latest_screening_price)}
                        </div>
                      </div>
                      <div>
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.sessionMove}
                        </div>
                        <div className="text-dense">
                          <MoveBadge
                            bps={numeric(selectedScan.sample_change_bps)}
                          />
                        </div>
                      </div>
                      <div className="col-span-2">
                        <div className="text-caption text-text-3">
                          {INSTRUMENTS.screen}
                        </div>
                        <div className="text-dense text-text-2">
                          {plain(selectedScan.screening_reason, SCREEN_LABELS)}
                        </div>
                      </div>
                    </>
                  ) : null}
                </div>
              </div>
            )}

            <History instrument={selected} />

            {selected && (
              <div className="mt-4 border-t border-line-subtle pt-3">
                <Facts
                  columns={2}
                  items={[
                    {
                      label: INSTRUMENTS.instrumentKey,
                      value: selected.instrument_key,
                      mono: true,
                    },
                    {
                      label: INSTRUMENTS.lot,
                      value: count(
                        selected.lot_size ??
                          (selected.segment === "NSE_EQ" ? 1 : null),
                      ),
                    },
                    {
                      label: INSTRUMENTS.tick,
                      value: price(selected.tick ?? selected.provider_tick),
                    },
                    {
                      label: INSTRUMENTS.cashVerified,
                      value:
                        selected.cash_execution_verified ||
                        (scope === "verified" &&
                          selected.cash_execution_verified !== false)
                          ? INSTRUMENTS.yes
                          : INSTRUMENTS.no,
                    },
                    ...(selected.strike != null
                      ? [
                          {
                            label: INSTRUMENTS.strike,
                            value: price(selected.strike),
                          },
                        ]
                      : []),
                    ...(numeric(selected.expiry_ms) !== null
                      ? [
                          {
                            label: INSTRUMENTS.expiry,
                            value: istDateString(numeric(selected.expiry_ms)!),
                          },
                        ]
                      : []),
                    ...(selected.margin?.total_margin != null
                      ? [
                          {
                            label: INSTRUMENTS.margin,
                            value: amount(selected.margin.total_margin),
                          },
                        ]
                      : []),
                  ]}
                />
              </div>
            )}
          </Panel>

          <section className="rounded-panel border border-line bg-surface">
            <details className="group">
              <summary className="flex cursor-pointer list-none items-center justify-between gap-3 px-4 py-3 text-dense text-text-2 hover:text-text">
                <div className="min-w-0">
                  <span className="font-medium text-text">
                    {INSTRUMENTS.source}
                  </span>
                  <span className="ml-2 text-caption text-text-3">
                    {[
                      plain(catalog?.source),
                      catalog?.file_date,
                      catalog?.total != null
                        ? `${count(catalog.total)} rows`
                        : null,
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </span>
                </div>
                <ChevronDown
                  aria-hidden
                  className="size-4 shrink-0 text-text-3 transition-transform group-open:rotate-180"
                />
              </summary>
              <div className="border-t border-line-subtle px-4 py-3">
                <Facts
                  items={[
                    {
                      label: INSTRUMENTS.source,
                      value: plain(catalog?.source),
                    },
                    {
                      label: INSTRUMENTS.coverage,
                      value: plain(catalog?.coverage_kind),
                    },
                    {
                      label: INSTRUMENTS.fileDate,
                      value: reported(catalog?.file_date),
                    },
                    {
                      label: INSTRUMENTS.received,
                      value: datetime(catalog?.received_at_ms),
                    },
                    {
                      label: INSTRUMENTS.rows,
                      value: count(catalog?.rows_seen),
                    },
                    {
                      label: INSTRUMENTS.rejected,
                      value: count(catalog?.rejected_rows),
                    },
                    ...Object.entries(catalog?.segments ?? {}).map(
                      ([k, v]) => ({
                        label: plain(k),
                        value: count(v),
                      }),
                    ),
                    ...Object.entries(catalog?.source_hashes ?? {}).map(
                      ([k, v]) => ({
                        label: LABELS[k] ?? plain(k),
                        value: <Hash value={v} />,
                      }),
                    ),
                  ]}
                />
              </div>
            </details>
          </section>
        </Rise>
      </div>

      {derivative && (
        <Rise>
          <Panel
            title={INSTRUMENTS.chain}
            eyebrow={selectedLabel ?? undefined}
            flush
          >
            <Chain instrument={selected} onSelect={setSelected} />
          </Panel>
        </Rise>
      )}
    </Stagger>
  );
}
