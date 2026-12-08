import { Search } from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { useWindow, useWorkspace } from "../app/workspace";
import { useRoute } from "../app/router";
import { useRead } from "../reads";
import type {
  CatalogInstrument,
  ContractStrike,
  InstrumentCatalogResponse,
  Point,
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
  classLabel,
  plain,
  reported,
} from "../labels";
import { TimeChart } from "../charts/TimeChart";
import { cn } from "../ui/cn";
import { Hash, Tabs } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import { Button, Chip, Empty, Facts, Loadable, Panel } from "../ui/primitives";
import { Table } from "../ui/Table";
import { InstrumentCell, catalogRecord, price } from "./shared";

type Scope = "verified" | "all";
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
          height={240}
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

function Chain({ instrument }: { instrument: CatalogInstrument | null }) {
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
      <span
        className={cn(
          c.instrument_key === instrument?.instrument_key && "text-accent",
        )}
      >
        {count(c.lot_size)} · {price(c.tick)}
      </span>
    ) : (
      <span className="text-text-4">—</span>
    );
  return (
    <Loadable state={read.state} hasValue={!!chain}>
      {chain?.futures?.length ? (
        <div className="flex flex-wrap items-center gap-2 px-4 py-3 text-dense">
          <span className="text-text-3">{INSTRUMENTS.futures}</span>
          {chain.futures.map((f) => (
            <Chip key={f.instrument_key}>
              {instrumentLabel(catalogRecord(f)).primary}
            </Chip>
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
            header: `${INSTRUMENTS.call} · ${INSTRUMENTS.lot} · ${INSTRUMENTS.tick}`,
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
            header: `${INSTRUMENTS.put} · ${INSTRUMENTS.lot} · ${INSTRUMENTS.tick}`,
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
  useEffect(() => {
    const id = setTimeout(() => setQuery(search.trim()), 250);
    return () => clearTimeout(id);
  }, [search]);
  useEffect(() => setLimit(PAGE), [scope, query, segment, kind]);
  const params = {
    scope: scope === "all" ? "all" : undefined,
    market_segment: scope === "all" ? segment || undefined : undefined,
    kind: scope === "all" ? kind || undefined : undefined,
    q: query || undefined,
    limit,
  };
  const read = useRead<InstrumentCatalogResponse>(
    (api) => api.instruments(params),
    JSON.stringify(params),
  );
  const catalog = read.value;
  const rows = catalog?.items ?? [];
  // A palette pick (#/instruments/<key>/<symbol>) searches for and selects its row.
  useEffect(() => {
    if (!focus.instrument) return;
    setScope("all");
    setSearch(focus.symbol ?? focus.instrument);
  }, [focus.instrument, focus.symbol]);
  useEffect(() => {
    const row = focus.instrument
      ? rows.find((r) => r.instrument_key === focus.instrument)
      : undefined;
    if (row && row.instrument_key !== selected?.instrument_key)
      setSelected(row);
  }, [rows, focus.instrument]);
  const derivative =
    selected && ["future", "call", "put"].includes(String(selected.kind));

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="instruments" meta={INSTRUMENTS.displayOnly} />
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-7">
          <Panel fill flush>
            <Tabs<Scope>
              label={INSTRUMENTS.scopeLabel}
              value={scope}
              onChange={setScope}
              items={[
                { value: "verified", label: INSTRUMENTS.verified },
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
                <>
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
                  <Select
                    label={INSTRUMENTS.kind}
                    value={kind}
                    onChange={setKind}
                    options={[
                      { value: "", label: INSTRUMENTS.any },
                      ...Object.keys(catalog?.kinds ?? {}).map((k) => ({
                        value: k,
                        label: classLabel(k),
                      })),
                    ]}
                  />
                </>
              )}
            </div>
            <Loadable state={read.state} hasValue={!!catalog} rows={8}>
              <Table<CatalogInstrument>
                caption={INSTRUMENTS.catalogCaption}
                rows={rows}
                rowKey={(r) => r.instrument_key}
                onRowClick={setSelected}
                selected={(r) => r.instrument_key === selected?.instrument_key}
                maxHeight="max-h-[560px]"
                empty={<Empty title={INSTRUMENTS.none} />}
                columns={[
                  {
                    key: "symbol",
                    header: INSTRUMENTS.symbol,
                    render: (r) => <InstrumentCell record={catalogRecord(r)} />,
                  },
                  {
                    key: "segment",
                    header: INSTRUMENTS.segment,
                    render: (r) => plain(r.segment),
                    hideBelow: "sm",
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
                    render: (r) => price(r.tick),
                    hideBelow: "sm",
                  },
                  {
                    key: "margin",
                    header: INSTRUMENTS.margin,
                    numeric: true,
                    hideBelow: "md",
                    render: (r) =>
                      r.margin?.total_margin != null ? (
                        amount(r.margin.total_margin)
                      ) : (
                        <span className="text-text-4">—</span>
                      ),
                  },
                  {
                    key: "verified",
                    header: INSTRUMENTS.cashVerified,
                    hideBelow: "md",
                    render: (r) =>
                      r.cash_execution_verified ? (
                        INSTRUMENTS.yes
                      ) : (
                        <span className="text-text-3">{INSTRUMENTS.no}</span>
                      ),
                  },
                ]}
              />
              <div className="flex items-center justify-between gap-3 border-t border-line-subtle px-4 py-2.5 text-caption text-text-3">
                <span className="num">
                  {INSTRUMENTS.shown(
                    rows.length,
                    catalog?.total ?? rows.length,
                  )}
                </span>
                {catalog?.next != null && (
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
            title={
              selected
                ? instrumentLabel(catalogRecord(selected)).primary
                : INSTRUMENTS.history
            }
            eyebrow={selected ? INSTRUMENTS.history : undefined}
          >
            <History instrument={selected} />
          </Panel>
          <Panel title={INSTRUMENTS.source}>
            <Facts
              items={[
                { label: INSTRUMENTS.source, value: plain(catalog?.source) },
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
                { label: INSTRUMENTS.rows, value: count(catalog?.rows_seen) },
                {
                  label: INSTRUMENTS.rejected,
                  value: count(catalog?.rejected_rows),
                },
                ...Object.entries(catalog?.segments ?? {}).map(([k, v]) => ({
                  label: plain(k),
                  value: count(v),
                })),
                ...Object.entries(catalog?.source_hashes ?? {}).map(
                  ([k, v]) => ({
                    label: LABELS[k] ?? plain(k),
                    value: <Hash value={v} />,
                  }),
                ),
              ]}
            />
          </Panel>
        </Rise>
      </div>
      {derivative && (
        <Rise>
          <Panel
            title={INSTRUMENTS.chain}
            eyebrow={instrumentLabel(catalogRecord(selected)).primary}
            flush
          >
            <Chain instrument={selected} />
          </Panel>
        </Rise>
      )}
    </Stagger>
  );
}
