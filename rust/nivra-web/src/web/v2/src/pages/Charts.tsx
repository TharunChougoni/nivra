import { ArrowUpRight, Maximize2, Search, Star, X } from "lucide-react";
import { useEffect, useId, useMemo, useRef, useState } from "react";
import { useWindow, useWorkspace } from "../app/workspace";
import { instrumentHref, useRoute } from "../app/router";
import { useRead, useRevision } from "../reads";
import {
  wallText as t,
  desks,
  moneyText,
  sleeveLabel,
} from "../labels";
import {
  clock,
  count,
  istDateString,
  numeric,
  percentPoints,
  projectSeries,
} from "../data";
import type { Fill, Point, Position } from "../types";
import { cn } from "../ui/cn";
import { PageHeader } from "../ui/PageHeader";
import { Button, Chip, Panel } from "../ui/primitives";
import { Calendar } from "./Sleeve";
import { Signed, price, useTextScale } from "./shared";
import { colour, deskIds, statusText } from "./Progress";
import {
  type Bars,
  type WatchItem,
  day,
  mergeTail,
  parallelReads,
  plan,
  readWatchlist,
  relative,
  stamp,
  toggleWatchItem,
  windowFor,
  writeWatchlist,
} from "../wall";

const run = parallelReads(3);

function seriesSummary(points: Point[]) {
  const valid = points.filter((p) => p.value != null);
  if (!valid.length) return null;
  const first = valid[0].open ?? valid[0].value!;
  const last = valid.at(-1)!.close ?? valid.at(-1)!.value!;
  let hi = -Infinity,
    lo = Infinity;
  for (const p of valid) {
    const h = p.high ?? p.value!;
    const l = p.low ?? p.value!;
    if (h > hi) hi = h;
    if (l < lo) lo = l;
  }
  const diff = last - first;
  const pct = first > 0 ? (diff / first) * 100 : null;
  return { first, last, high: hi, low: lo, diff, pct, bars: valid.length };
}

function WatchInput({
  watch,
  onAdd,
  onSelect,
}: {
  watch: WatchItem[];
  onAdd: (item: WatchItem) => void;
  onSelect: (item: WatchItem) => void;
}) {
  const [search, set] = useState(""),
    [term, commit] = useState("");
  useEffect(() => {
    const timer = setTimeout(() => commit(search.trim()), 200);
    return () => clearTimeout(timer);
  }, [search]);
  return (
    <div className="relative flex flex-wrap items-center gap-2">
      <label className="flex h-8 w-56 items-center gap-2 rounded-control border border-line bg-raised px-2.5 focus-within:border-accent-line">
        <Search aria-hidden className="size-3.5 shrink-0 text-text-3" />
        <input
          type="search"
          aria-label={t.search}
          placeholder={t.search}
          value={search}
          maxLength={60}
          onChange={(e) => set(e.target.value)}
          className="h-full min-w-0 flex-1 bg-transparent text-dense text-text outline-none placeholder:text-text-4"
        />
      </label>
      {term && watch.length < 12 && (
        <Matches
          key={term}
          term={term}
          add={(row) => {
            onAdd(row);
            onSelect(row);
            set("");
            commit("");
          }}
        />
      )}
    </div>
  );
}

function Matches({
  term,
  add,
}: {
  term: string;
  add: (s: WatchItem) => void;
}) {
  const q = useRead(
    (a) => a.instruments({ q: term, scope: "all", limit: 6 }),
    term,
  );
  return q.value?.items?.length ? (
    <div className="flex flex-wrap items-center gap-1.5">
      {q.value.items.map((i) => (
        <button
          type="button"
          key={i.instrument_key}
          onClick={() =>
            add({ key: i.instrument_key, name: i.symbol ?? t.unknown })
          }
          className="h-7 cursor-pointer rounded-control border border-line bg-raised px-2 text-caption text-text transition-colors hover:border-accent-line hover:text-accent"
        >
          + {i.symbol ?? t.unknown}
        </button>
      ))}
    </div>
  ) : (
    <span className="text-caption text-text-3">{statusText(q.state)}</span>
  );
}

function useBars(keys: string[], range: string, to: number, entry?: number) {
  const [, app] = useWorkspace();
  const [bars, put] = useState<Record<string, Bars>>({});
  const shown = useRef({ range, bars });
  shown.current.bars = bars;
  const key = JSON.stringify(keys);
  const when = stamp(range, to, entry);
  useEffect(() => {
    let active = true;
    const base = shown.current.range === range ? shown.current.bars : {};
    shown.current.range = range;
    put(
      Object.fromEntries(keys.flatMap((k) => (base[k] ? [[k, base[k]]] : []))),
    );
    if (!to || (range === "entry" && !entry)) return;
    for (const instrument of keys) {
      run(async () => {
        if (!active) return;
        const prev = base[instrument];
        const read = async (q: ReturnType<typeof plan>): Promise<Bars> => {
          const body = await app.api.series({
            from: q.from,
            to: q.to,
            kind: q.kind,
            instrument,
          });
          return {
            points: projectSeries(body, q.kind).points,
            partial: !!body.truncated,
            failed: !!body.unavailable,
            kind: q.kind,
          };
        };
        try {
          const q = plan(prev, range, to, entry);
          let result = await read(q);
          if (q.tail && prev)
            result = {
              ...result,
              points: mergeTail(prev.points, result.points),
              partial: prev.partial || result.partial,
            };
          else if (active && range === "day" && !result.points.length)
            result = await read({ ...q, kind: windowFor(range, to).kind });
          if (active) put((old) => ({ ...old, [instrument]: result }));
        } catch {
          if (active && !prev?.points.length)
            put((old) => ({
              ...old,
              [instrument]: { failed: true, points: [], partial: false },
            }));
        }
      });
    }
    return () => {
      active = false;
    };
  }, [app, key, range, when]);
  return bars;
}

type Cursor = {
  times: number[];
  at?: number;
  set: (at?: number) => void;
  daily: boolean;
};

interface GuideLines {
  entry?: number | null;
  target?: number | null;
  stop?: number | null;
}

function Plot({
  points,
  cursor,
  name,
  ink,
  fills,
  guides,
  percent = false,
  isOptionsBenchmark = false,
}: {
  points: Point[];
  cursor: Cursor;
  name: string;
  ink: string;
  fills?: Fill[];
  guides?: GuideLines;
  percent?: boolean;
  isOptionsBenchmark?: boolean;
}) {
  const gradId = useId().replace(/:/g, "");
  const big = !!fills,
    width = big ? 1000 : 420,
    h = big ? 330 : 136;
  const { times, at, set, daily } = cursor;
  const text = useTextScale(width),
    font = 11 * text.scale;
  const indices = useMemo(() => new Map(times.map((v, i) => [v, i])), [times]);
  const span = width - Math.min(78 * text.scale, width / 3),
    step = span / Math.max(1, times.length);
  const x = (time: number) => 6 + ((indices.get(time) ?? 0) + 0.5) * step;
  const guideVals = big
    ? [guides?.entry, guides?.target, guides?.stop].filter(
        (v): v is number => v != null && Number.isFinite(v),
      )
    : [];
  const values = [
    ...points.flatMap((p) =>
      p.value === null
        ? []
        : big
          ? [p.high ?? p.value, p.low ?? p.value]
          : [p.value],
    ),
    ...guideVals,
  ];
  if (!values.length)
    return <p className="py-8 text-text-3">{statusText("ready")}</p>;
  const low = Math.min(...values),
    high = Math.max(...values),
    pad = (high - low) * 0.06 || 1;
  const y = (v: number) =>
    8 + ((high + pad - v) / (high - low + 2 * pad)) * (h - 26);
  const format = percent ? percentPoints : count;
  const current =
    at === undefined ? points.at(-1) : points.find((p) => p.at === at);
  const time = (ms: number) =>
    daily ? istDateString(ms) : istDateString(ms).slice(5) + " " + clock(ms);
  const candles = points.filter(
    (p) => p.open != null && p.close != null && p.low != null && p.high != null,
  );
  const markerKey = (ms: number) =>
    daily ? istDateString(ms) : Math.floor(ms / 60000);
  const byBar = new Map(candles.map((p) => [markerKey(p.at), p]));
  const lineSegments = points
    .map((p, i) =>
      p.value === null
        ? ""
        : (p.gap || points[i - 1]?.value == null ? "M" : "L") +
          x(p.at) +
          " " +
          y(p.value),
    )
    .join(" ");
  const validLinePts = points.filter((p) => p.value !== null);
  const areaPath =
    !big && validLinePts.length >= 2
      ? `${lineSegments} L${x(validLinePts.at(-1)!.at)} ${h - 18} L${x(validLinePts[0].at)} ${h - 18} Z`
      : null;

  return (
    <div>
      <div className="num flex min-h-7 flex-wrap items-center gap-x-3 gap-y-1 text-caption text-text-2">
        {current && (
          <>
            <span className="text-text-3">{time(current.at)}</span>
            {big && current.open != null ? (
              (
                [
                  ["open", t.open],
                  ["high", t.high],
                  ["low", t.low],
                  ["close", t.close],
                ] as const
              ).map(([k, l]) => (
                <span key={k}>
                  <span className="text-text-3">{l}</span> {count(current[k])}
                </span>
              ))
            ) : (
              <strong style={{ color: ink }}>{format(current.value)}</strong>
            )}
          </>
        )}
      </div>
      <svg
        ref={text.ref}
        className="w-full touch-pan-y"
        viewBox={`0 0 ${width} ${h + 10}`}
        tabIndex={0}
        aria-label={name}
        role="img"
        onKeyDown={(e) => {
          if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
            e.preventDefault();
            set(
              times[
                Math.max(
                  0,
                  Math.min(
                    times.length - 1,
                    (indices.get(at ?? times.at(-1)!) ?? 0) +
                      (e.key === "ArrowLeft" ? -1 : 1),
                  ),
                )
              ],
            );
          }
        }}
        onPointerMove={(e) => {
          const b = e.currentTarget.getBoundingClientRect();
          set(
            times[
              Math.min(
                times.length - 1,
                Math.max(
                  0,
                  Math.floor(
                    (((e.clientX - b.left) * width) / b.width - 6) / step,
                  ),
                ),
              )
            ],
          );
        }}
        onPointerLeave={() => set()}
        onBlur={() => set()}
      >
        {!big && (
          <defs>
            <linearGradient id={gradId} x1="0" y1="0" x2="0" y2="1">
              <stop offset="0%" stopColor={ink} stopOpacity="0.22" />
              <stop offset="100%" stopColor={ink} stopOpacity="0" />
            </linearGradient>
          </defs>
        )}
        {Array.from(
          { length: big ? 5 : 3 },
          (_, i) => high - ((high - low) * i) / (big ? 4 : 2),
        ).map((v, i) =>
          high === low && i ? null : (
            <g key={i}>
              <path d={`M6 ${y(v)}h${span}`} stroke="var(--c-line-subtle)" />
              {(!text.narrow || i === 0 || i === (big ? 4 : 2)) && (
                <text
                  x={span + 11}
                  y={y(v) + 4}
                  fontSize={font}
                  fill="var(--c-text-3)"
                >
                  {format(v)}
                </text>
              )}
            </g>
          ),
        )}
        {big && guides?.entry != null && (
          <g>
            <path
              d={`M6 ${y(guides.entry)}h${span}`}
              stroke="var(--c-accent)"
              strokeDasharray="4 4"
              strokeWidth="1.2"
            />
            <text
              x="10"
              y={y(guides.entry) - 4}
              fontSize={font * 0.9}
              fill="var(--c-accent)"
            >
              {t.entryLine} {price(guides.entry)}
            </text>
          </g>
        )}
        {big && guides?.target != null && (
          <g>
            <path
              d={`M6 ${y(guides.target)}h${span}`}
              stroke="var(--c-gain)"
              strokeDasharray="3 3"
              strokeWidth="1"
            />
            <text
              x="10"
              y={y(guides.target) - 4}
              fontSize={font * 0.9}
              fill="var(--c-gain)"
            >
              {t.target} {price(guides.target)}
            </text>
          </g>
        )}
        {big && guides?.stop != null && (
          <g>
            <path
              d={`M6 ${y(guides.stop)}h${span}`}
              stroke="var(--c-loss)"
              strokeDasharray="3 3"
              strokeWidth="1"
            />
            <text
              x="10"
              y={y(guides.stop) + 12}
              fontSize={font * 0.9}
              fill="var(--c-loss)"
            >
              {t.stop} {price(guides.stop)}
            </text>
          </g>
        )}
        {big && candles.length > 0 ? (
          candles.map((p) => {
            const up = p.close! >= p.open!,
              color = up ? "var(--c-gain)" : "var(--c-loss)",
              w = Math.min(12, step * 0.75);
            return (
              <g key={p.at} fill={color}>
                <path
                  d={`M${x(p.at)} ${y(p.high!)}V${y(p.low!)}`}
                  stroke={color}
                  strokeWidth={Math.min(1, w)}
                />
                <rect
                  x={x(p.at) - w / 2}
                  y={y(Math.max(p.open!, p.close!))}
                  width={w}
                  height={Math.max(1, Math.abs(y(p.close!) - y(p.open!)))}
                />
              </g>
            );
          })
        ) : (
          <>
            {areaPath && <path d={areaPath} fill={`url(#${gradId})`} />}
            <path
              d={lineSegments}
              fill="none"
              stroke={ink}
              strokeWidth={big ? "2" : "1.8"}
            />
          </>
        )}
        {fills?.map((f, i) => {
          const p = f.at && byBar.get(markerKey(+f.at));
          if (!p) return null;
          const label = isOptionsBenchmark
            ? f.buy
              ? t.entry
              : t.exit
            : f.buy
              ? t.buyFill
              : t.sellFill;
          return (
            <path
              key={i}
              d="M0 -5L5 4H-5Z"
              transform={`translate(${x(p.at)} ${f.buy ? y(p.low!) + 7 : y(p.high!) - 7}) rotate(${f.buy ? 0 : 180})`}
              fill={f.buy ? "var(--c-accent)" : "var(--c-warn)"}
            >
              <title>{label + " · " + clock(f.at)}</title>
            </path>
          );
        })}
        {at !== undefined && indices.has(at) && (
          <path
            stroke="var(--c-text-3)"
            strokeDasharray="3 3"
            d={`M${x(at)} 3V${h - 14}`}
          />
        )}
        {times.length > 0 && (
          <g fontSize={font} fill="var(--c-text-3)">
            <text x="6" y={h + 5}>
              {time(times[0])}
            </text>
            <text x={span} y={h + 5} textAnchor="end">
              {time(times.at(-1)!)}
            </text>
          </g>
        )}
      </svg>
    </div>
  );
}

export default function Charts() {
  const [state] = useWorkspace(),
    win = useWindow(),
    focusRoute = useRoute(win),
    [range, choose] = useState("day"),
    [compare, toggle] = useState(false),
    [at, set] = useState<number>(),
    [watch, save] = useState<WatchItem[]>(() => readWatchlist(win)),
    [temporary, warn] = useState(false),
    [selected, setSelected] = useState<WatchItem | null>(() =>
      focusRoute.name === "charts" && focusRoute.instrument
        ? {
            key: focusRoute.instrument,
            name:
              focusRoute.symbol ??
              focusRoute.instrument.split("|").at(-1) ??
              t.unknown,
          }
        : null,
    );

  // Follow deep links (#/charts/<key>/<symbol>) from Instruments or Scanner.
  useEffect(() => {
    if (focusRoute.name === "charts" && focusRoute.instrument) {
      setSelected({
        key: focusRoute.instrument,
        name:
          focusRoute.symbol ??
          focusRoute.instrument.split("|").at(-1) ??
          t.unknown,
      });
    }
  }, [focusRoute.name, focusRoute.instrument, focusRoute.symbol]);

  const indices = state.summary?.chart_indices,
    nifty = indices?.nifty;
  const positions = Object.values(state.portfolio?.positions ?? {});
  const heldByKey = useMemo(() => {
    const map = new Map<string, Position>();
    for (const p of positions) {
      if (p.instrument?.key) map.set(p.instrument.key, p);
    }
    return map;
  }, [positions]);
  const held: WatchItem[] = positions.flatMap((p) =>
    p.instrument?.key
      ? [{ key: p.instrument.key, name: p.instrument.symbol ?? t.unknown }]
      : [],
  );
  const movers: WatchItem[] = useMemo(() => {
    const seen = new Set(held.map((h) => h.key));
    const list: WatchItem[] = [];
    for (const r of state.scanner?.items ?? []) {
      const k = r.instrument_key;
      if (!k || seen.has(k)) continue;
      seen.add(k);
      list.push({
        key: k,
        name: r.symbol ?? k.split("|").at(-1) ?? t.unknown,
      });
      if (list.length >= 6) break;
    }
    return list;
  }, [state.scanner?.items, held]);
  const moverBps = useMemo(() => {
    const map = new Map<string, number>();
    for (const r of state.scanner?.items ?? []) {
      const bps = numeric(r.sample_change_bps);
      if (r.instrument_key && bps !== null) map.set(r.instrument_key, bps);
    }
    return map;
  }, [state.scanner?.items]);

  const otherIndices: WatchItem[] = (indices?.indices ?? [])
    .filter((key) => key !== nifty)
    .map((key) => ({ key, name: key.split("|").at(-1) ?? t.unknown }));

  const activeMain: WatchItem | null =
    selected ?? (nifty ? { key: nifty, name: t.nifty } : (held[0] ?? null));

  const entries = positions.flatMap((p) =>
    p.opening_fill?.at ? [p.opening_fill.at] : [],
  );
  const entry = entries.length ? Math.min(...entries) : undefined;
  useEffect(() => {
    if (range === "entry" && !entry) choose("day");
  }, [range, entry]);

  const groups = [
    { title: t.portfolio, items: held },
    { title: t.watch, items: watch },
    { title: t.movers, items: movers },
    { title: t.indices, items: otherIndices },
  ];
  const keys = [
    ...new Set([
      ...(nifty ? [nifty] : []),
      ...(activeMain ? [activeMain.key] : []),
      ...groups.flatMap((g) => g.items.map((i) => i.key)),
    ]),
  ];
  const to = Math.ceil((state.summary?.as_of_ms ?? 0) / 60000) * 60000;
  const bars = useBars(keys, range, to, range === "entry" ? entry : undefined);
  const times = useMemo(
    () =>
      [
        ...new Set(
          Object.values(bars).flatMap((b) => b.points.map((p) => p.at)),
        ),
      ].sort((a, b) => a - b),
    [bars],
  );
  const cursor = {
    times,
    set,
    at,
    daily: windowFor(range, to, entry).kind === "archive-daily-bar",
  };
  const fills = useRead((a) => a.fills({ limit: 500 }), useRevision("fills"));
  const perf = useRead((a) => a.performance(), String(Math.floor(to / 60000)));
  const benchmark = nifty ? bars[nifty] : undefined;

  function persistWatch(next: WatchItem[]) {
    save(next);
    if (!writeWatchlist(win, next)) warn(true);
  }

  function onToggleWatch(item: WatchItem) {
    persistWatch(toggleWatchItem(watch, item));
  }

  const activePos = activeMain ? (heldByKey.get(activeMain.key) ?? null) : null;
  const activeBars = activeMain ? bars[activeMain.key] : undefined;
  const activeStats = activeBars ? seriesSummary(activeBars.points) : null;
  const isNiftyMain = !!activeMain && activeMain.key === nifty;
  const mainFills = useMemo(() => {
    const all = fills.value?.items ?? [];
    if (!activeMain) return [];
    if (isNiftyMain) return all.filter((f) => f.sleeve === "options");
    return all.filter((f) => f.instrument?.key === activeMain.key);
  }, [fills.value?.items, activeMain, isNiftyMain]);

  const activeUnrealised = useMemo(() => {
    if (!activePos) return null;
    const m = numeric(activePos.mark),
      e = numeric(activePos.entry),
      u = numeric(activePos.units);
    return m !== null && e !== null && u !== null ? (m - e) * u : null;
  }, [activePos]);

  const switcherPills: { item: WatchItem; badge?: string; tone?: "gain" | "loss" | "accent" | "neutral" }[] = [
    ...(nifty ? [{ item: { key: nifty, name: t.nifty } }] : []),
    ...otherIndices.map((item) => ({ item })),
    ...held.map((item) => {
      const p = heldByKey.get(item.key);
      const m = numeric(p?.mark),
        e = numeric(p?.entry);
      const pct = m !== null && e !== null && e > 0 ? ((m - e) / e) * 100 : null;
      return {
        item,
        badge:
          pct != null ? `${pct >= 0 ? "+" : ""}${pct.toFixed(1)}%` : undefined,
        tone: (pct == null ? "accent" : pct >= 0 ? "gain" : "loss") as
          | "gain"
          | "loss"
          | "accent",
      };
    }),
    ...movers.map((item) => {
      const bps = moverBps.get(item.key);
      const pct = bps != null ? bps / 100 : null;
      return {
        item,
        badge:
          pct != null ? `${pct >= 0 ? "+" : ""}${pct.toFixed(1)}%` : undefined,
        tone: (pct == null ? "neutral" : pct >= 0 ? "gain" : "loss") as
          | "gain"
          | "loss"
          | "neutral",
      };
    }),
    ...watch
      .filter(
        (w) =>
          w.key !== nifty &&
          !otherIndices.some((i) => i.key === w.key) &&
          !heldByKey.has(w.key) &&
          !movers.some((m) => m.key === w.key),
      )
      .map((item) => ({ item })),
  ];

  function draw(row: WatchItem, big = false, i = 0) {
    const b = bars[row.key];
    if (!b || !b.points.length)
      return (
        <p className="py-8 text-text-3">
          {statusText(!b ? "loading" : b.failed ? "error" : "ready")}
        </p>
      );
    const percent = compare && !big;
    const guides =
      big && activePos
        ? {
            entry: numeric(activePos.entry),
            target: numeric(activePos.exit_intent?.target),
            stop: numeric(activePos.exit_intent?.stop),
          }
        : undefined;
    return (
      <>
        {b.partial || (range === "entry" && entry && to - entry > 366 * day) ? (
          <Chip tone="warn">{t.limited}</Chip>
        ) : null}
        <Plot
          name={row.name}
          points={
            percent ? relative(b.points, benchmark?.points ?? []) : b.points
          }
          cursor={cursor}
          percent={percent}
          ink={colour(deskIds[i % 3])}
          fills={big ? mainFills : undefined}
          guides={guides}
          isOptionsBenchmark={big && isNiftyMain}
        />
      </>
    );
  }

  return (
    <div className="space-y-4">
      <PageHeader
        route="charts"
        actions={
          <div role="group" aria-label={t.range} className="flex gap-1">
            {Object.entries(t.ranges).map(([k, v]) => (
              <button
                className="desk-filter disabled:opacity-40"
                key={k}
                disabled={k === "entry" && !entry}
                aria-pressed={range === k}
                onClick={() => {
                  choose(k);
                  set(undefined);
                }}
              >
                {v}
              </button>
            ))}
          </div>
        }
      />

      {switcherPills.length > 1 && (
        <div
          className="flex flex-wrap items-center gap-1.5"
          role="group"
          aria-label="Chart symbol switcher"
        >
          {switcherPills.map(({ item, badge, tone }) => {
            const active = activeMain?.key === item.key;
            return (
              <button
                key={item.key}
                type="button"
                aria-pressed={active}
                onClick={() => {
                  setSelected(item);
                  set(undefined);
                }}
                className={cn(
                  "inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-control border px-2.5 text-dense transition-colors",
                  active
                    ? "border-accent-line bg-accent-soft text-text font-medium"
                    : "border-line bg-surface text-text-2 hover:border-line-strong hover:text-text",
                )}
              >
                <span>{item.name}</span>
                {badge && (
                  <span
                    className={cn(
                      "num text-caption",
                      tone === "gain"
                        ? "text-gain"
                        : tone === "loss"
                          ? "text-loss"
                          : "text-text-3",
                    )}
                  >
                    {badge}
                  </span>
                )}
              </button>
            );
          })}
        </div>
      )}

      <Panel
        title={activeMain?.name ?? t.nifty}
        eyebrow={
          activePos?.sleeve
            ? `${sleeveLabel(activePos.sleeve)} · ${count(activePos.units)} qty`
            : activeMain && !isNiftyMain
              ? activeMain.key
              : undefined
        }
        actions={
          <div className="flex flex-wrap items-center gap-2.5 text-caption">
            <span className="text-accent">
              ▲ {isNiftyMain ? t.entry : t.buyFill}
            </span>
            <span className="text-warn">
              ▼ {isNiftyMain ? t.exit : t.sellFill}
            </span>
            {activeMain && !isNiftyMain && (
              <>
                <Button
                  size="sm"
                  variant={
                    watch.some((w) => w.key === activeMain.key)
                      ? "primary"
                      : "quiet"
                  }
                  onClick={() => onToggleWatch(activeMain)}
                >
                  <Star
                    aria-hidden
                    className={cn(
                      "size-3.5",
                      watch.some((w) => w.key === activeMain.key) &&
                        "fill-current",
                    )}
                  />
                  {watch.some((w) => w.key === activeMain.key)
                    ? t.watching
                    : t.watchAdd}
                </Button>
                <a
                  href={instrumentHref(activeMain.key, activeMain.name)}
                  className="inline-flex h-7 items-center gap-1 rounded-control border border-line bg-raised px-2 text-caption text-text-2 transition-colors hover:border-line-strong hover:text-text"
                >
                  {t.inspect}
                  <ArrowUpRight aria-hidden className="size-3.5" />
                </a>
              </>
            )}
          </div>
        }
      >
        {(activeStats || activePos) && (
          <div className="num mb-3 flex flex-wrap items-center gap-x-5 gap-y-2 border-b border-line-subtle pb-3 text-dense">
            {activeStats && (
              <>
                <div>
                  <span className="mr-1.5 text-caption text-text-3">
                    {t.last}
                  </span>
                  <strong className="text-text">{price(activeStats.last)}</strong>
                </div>
                {activeStats.pct !== null && (
                  <div>
                    <span className="mr-1.5 text-caption text-text-3">
                      {t.change}
                    </span>
                    <span
                      className={
                        activeStats.pct > 0
                          ? "text-gain font-medium"
                          : activeStats.pct < 0
                            ? "text-loss font-medium"
                            : "text-text-3"
                      }
                    >
                      {activeStats.pct > 0 ? "+" : activeStats.pct < 0 ? "−" : ""}
                      {Math.abs(activeStats.pct).toFixed(2)}%
                    </span>
                  </div>
                )}
                <div>
                  <span className="mr-1.5 text-caption text-text-3">
                    {t.span}
                  </span>
                  <span className="text-text-2">
                    {price(activeStats.low)} – {price(activeStats.high)}
                  </span>
                </div>
                <div>
                  <span className="mr-1.5 text-caption text-text-3">
                    {t.bars}
                  </span>
                  <span className="text-text-2">{count(activeStats.bars)}</span>
                </div>
              </>
            )}
            {activePos && (
              <>
                <div>
                  <span className="mr-1.5 text-caption text-text-3">
                    {t.entryLine}
                  </span>
                  <span className="text-text">{price(activePos.entry)}</span>
                </div>
                {activeUnrealised !== null && (
                  <div>
                    <span className="mr-1.5 text-caption text-text-3">
                      P&amp;L
                    </span>
                    <Signed value={activeUnrealised} className="font-medium" />
                  </div>
                )}
              </>
            )}
          </div>
        )}
        {activeMain ? draw(activeMain, true) : statusText("ready")}
      </Panel>

      <Panel
        title={t.watch}
        actions={
          <button
            className="desk-filter"
            aria-pressed={compare}
            onClick={() => toggle(!compare)}
          >
            {t.relative}
          </button>
        }
      >
        <div className="flex flex-wrap items-center gap-2">
          <WatchInput
            watch={watch}
            onAdd={(row) =>
              persistWatch([...watch.filter((v) => v.key !== row.key), row])
            }
            onSelect={(row) => {
              setSelected(row);
              set(undefined);
            }}
          />
          {watch.length > 0 ? (
            watch.map((w) => (
              <div
                key={w.key}
                className={cn(
                  "inline-flex h-8 items-center rounded-control border text-dense",
                  activeMain?.key === w.key
                    ? "border-accent-line bg-accent-soft text-text"
                    : "border-line bg-raised text-text-2",
                )}
              >
                <button
                  type="button"
                  onClick={() => {
                    setSelected(w);
                    set(undefined);
                  }}
                  className="h-full cursor-pointer px-2.5 hover:text-text"
                >
                  {w.name}
                </button>
                <button
                  type="button"
                  aria-label={t.remove + " " + w.name}
                  onClick={() =>
                    persistWatch(watch.filter((v) => v.key !== w.key))
                  }
                  className="inline-flex h-full cursor-pointer items-center border-l border-line-subtle px-1.5 text-text-3 hover:text-loss"
                >
                  <X aria-hidden className="size-3" />
                </button>
              </div>
            ))
          ) : (
            <span className="text-caption text-text-3">{t.emptyWatch}</span>
          )}
        </div>
        {temporary && (
          <p className="mt-2 text-caption text-warn">{t.noStorage}</p>
        )}
      </Panel>

      {groups.map(
        (g) =>
          g.items.length > 0 && (
            <section key={g.title}>
              <div className="my-3 flex items-center justify-between gap-2">
                <h2 className="eyebrow">{g.title}</h2>
                <span className="num text-caption text-text-3">
                  {g.items.length}
                </span>
              </div>
              <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
                {g.items.map((row, i) => {
                  const summary = bars[row.key]
                    ? seriesSummary(bars[row.key].points)
                    : null;
                  const isFocused = activeMain?.key === row.key;
                  return (
                    <Panel
                      key={row.key}
                      title={row.name}
                      className={cn(isFocused && "border-accent-line")}
                      actions={
                        <div className="flex items-center gap-2">
                          {summary && (
                            <span className="num text-caption text-text-2">
                              {price(summary.last)}
                              {summary.pct !== null && (
                                <span
                                  className={cn(
                                    "ml-1.5",
                                    summary.pct > 0
                                      ? "text-gain"
                                      : summary.pct < 0
                                        ? "text-loss"
                                        : "text-text-3",
                                  )}
                                >
                                  {summary.pct > 0
                                    ? "+"
                                    : summary.pct < 0
                                      ? "−"
                                      : ""}
                                  {Math.abs(summary.pct).toFixed(2)}%
                                </span>
                              )}
                            </span>
                          )}
                          <button
                            type="button"
                            onClick={() => {
                              setSelected(row);
                              set(undefined);
                            }}
                            title={t.focus}
                            className={cn(
                              "inline-flex h-6 cursor-pointer items-center gap-1 rounded-control px-1.5 text-caption transition-colors",
                              isFocused
                                ? "bg-accent-soft text-accent"
                                : "text-text-3 hover:bg-raised hover:text-text",
                            )}
                          >
                            <Maximize2 aria-hidden className="size-3" />
                            {isFocused ? t.focused : t.focus}
                          </button>
                        </div>
                      }
                    >
                      {draw(row, false, i)}
                    </Panel>
                  );
                })}
              </div>
            </section>
          ),
      )}

      <div className="grid gap-4 xl:grid-cols-3">
        {deskIds.map((d) => (
          <Panel key={d} title={desks[d]} eyebrow={moneyText.history}>
            <Calendar
              daily={perf.value?.rows?.find((p) => p.sleeve === d)?.daily ?? []}
            />
          </Panel>
        ))}
      </div>
    </div>
  );
}
