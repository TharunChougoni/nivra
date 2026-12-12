import { useEffect, useMemo, useRef, useState } from "react";
import { useWindow, useWorkspace } from "../app/workspace";
import { useRead, useRevision } from "../reads";
import { wallText as t, desks, moneyText } from "../labels";
import {
  clock,
  count,
  istDateString,
  percentPoints,
  projectSeries,
} from "../data";
import type { Point, Fill } from "../types";
import { PageHeader } from "../ui/PageHeader";
import { Panel, Chip } from "../ui/primitives";
import { Calendar } from "./Sleeve";
import { useTextScale } from "./shared";
import { deskIds, statusText, colour } from "./Progress";
import {
  type Bars,
  day,
  mergeTail,
  parallelReads,
  plan,
  relative,
  stamp,
  windowFor,
} from "../wall";

type Name = { key: string; name: string };
const storage = "nivra-charts-watch";
const run = parallelReads(3);
function saved(win: Window): Name[] {
  try {
    const rows: unknown = JSON.parse(win.localStorage.getItem(storage) ?? "[]");
    return Array.isArray(rows)
      ? rows
          .filter(
            (r) => typeof r?.key === "string" && typeof r.name === "string",
          )
          .slice(0, 12)
      : [];
  } catch {
    return [];
  }
}

function Watch({
  watch,
  update,
}: {
  watch: Name[];
  update: (rows: Name[]) => void;
}) {
  const [search, set] = useState(""),
    [term, commit] = useState("");
  useEffect(() => {
    const timer = setTimeout(() => commit(search.trim()), 250);
    return () => clearTimeout(timer);
  }, [search]);
  return (
    <div className="flex flex-wrap items-center gap-2">
      <input
        className="desk-filter"
        type="search"
        aria-label={t.search}
        placeholder={t.search}
        value={search}
        maxLength={60}
        onChange={(e) => set(e.target.value)}
      />
      {term && watch.length < 12 && (
        <Matches
          key={term}
          term={term}
          add={(row) => {
            update([...watch.filter((v) => v.key !== row.key), row]);
            set("");
            commit("");
          }}
        />
      )}
      {watch.map((w) => (
        <button
          key={w.key}
          className="desk-filter"
          aria-label={t.remove + " " + w.name}
          onClick={() => update(watch.filter((v) => w.key !== v.key))}
        >
          {w.name} ×
        </button>
      ))}
    </div>
  );
}
function Matches({ term, add }: { term: string; add: (s: Name) => void }) {
  const q = useRead(
    (a) => a.instruments({ q: term, scope: "all", limit: 6 }),
    term,
  );
  return q.value?.items?.length ? (
    <>
      {q.value.items.map((i) => (
        <button
          className="desk-filter"
          key={i.instrument_key}
          onClick={() =>
            add({ key: i.instrument_key, name: i.symbol ?? t.unknown })
          }
        >
          + {i.symbol ?? t.unknown}
        </button>
      ))}
    </>
  ) : (
    <span>{statusText(q.state)}</span>
  );
}

function useBars(keys: string[], range: string, to: number, entry?: number) {
  const [, app] = useWorkspace();
  const [bars, put] = useState<Record<string, Bars>>({});
  // The effect reads the bars on screen without rerunning when they change.
  const shown = useRef({ range, bars });
  shown.current.bars = bars;
  const key = JSON.stringify(keys);
  const when = stamp(range, to, entry);
  useEffect(() => {
    let active = true;
    // A new range draws different bars; a refresh keeps the old ones.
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
          // A failed refresh keeps the bars already drawn.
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
    // `to` and `entry` change the read only through `when`.
  }, [app, key, range, when]);
  return bars;
}

type Cursor = {
  times: number[];
  at?: number;
  set: (at?: number) => void;
  daily: boolean;
};
function Plot({
  points,
  cursor,
  name,
  ink,
  fills,
  percent = false,
}: {
  points: Point[];
  cursor: Cursor;
  name: string;
  ink: string;
  fills?: Fill[];
  percent?: boolean;
}) {
  const big = !!fills,
    width = big ? 1000 : 420,
    h = big ? 310 : 138;
  const { times, at, set, daily } = cursor;
  const text = useTextScale(width),
    font = 11 * text.scale;
  const indices = useMemo(() => new Map(times.map((v, i) => [v, i])), [times]);
  const span = width - Math.min(74 * text.scale, width / 3),
    step = span / Math.max(1, times.length);
  const x = (time: number) => 6 + ((indices.get(time) ?? 0) + 0.5) * step;
  const values = points.flatMap((p) =>
    p.value === null
      ? []
      : big
        ? [p.high ?? p.value, p.low ?? p.value]
        : [p.value],
  );
  if (!values.length)
    return <p className="py-8 text-text-3">{statusText("ready")}</p>;
  const low = Math.min(...values),
    high = Math.max(...values),
    pad = (high - low) * 0.06 || 1;
  const y = (v: number) =>
    8 + ((high + pad - v) / (high - low + 2 * pad)) * (h - 25);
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
  return (
    <div>
      <div className="num flex min-h-7 flex-wrap gap-3 text-caption text-text-2">
        {current && (
          <>
            <span>{time(current.at)}</span>
            {big ? (
              (
                [
                  ["open", t.open],
                  ["high", t.high],
                  ["low", t.low],
                  ["close", t.close],
                ] as const
              ).map(([k, l]) => (
                <span key={k}>
                  {l} {count(current[k])}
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
        {Array.from(
          { length: big ? 5 : 3 },
          (_, i) => high - ((high - low) * i) / (big ? 4 : 2),
        ).map((v, i) =>
          high === low && i ? null : (
            <g key={i}>
              <path d={`M6 ${y(v)}h${span}`} stroke="var(--c-line-subtle)" />
              {/* At phone width only the top and bottom values are labelled. */}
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
        {big ? (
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
          <path
            d={points
              .map((p, i) =>
                p.value === null
                  ? ""
                  : (p.gap || points[i - 1]?.value == null ? "M" : "L") +
                    x(p.at) +
                    " " +
                    y(p.value),
              )
              .join(" ")}
            fill="none"
            stroke={ink}
            strokeWidth="1.8"
          />
        )}
        {fills?.map((f, i) => {
          const p = f.at && byBar.get(markerKey(+f.at));
          if (!p) return null;
          return (
            <path
              key={i}
              d="M0 -5L5 4H-5Z"
              transform={`translate(${x(p.at)} ${f.buy ? y(p.low!) + 7 : y(p.high!) - 7}) rotate(${f.buy ? 0 : 180})`}
              fill={f.buy ? "var(--c-accent)" : "var(--c-warn)"}
            >
              <title>{(f.buy ? t.entry : t.exit) + " · " + clock(f.at)}</title>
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
    [range, choose] = useState("day"),
    [compare, toggle] = useState(false),
    [at, set] = useState<number>(),
    [watch, save] = useState(() => saved(win)),
    [temporary, warn] = useState(false);
  const indices = state.summary?.chart_indices,
    nifty = indices?.nifty;
  const positions = Object.values(state.portfolio?.positions ?? {});
  const held = positions.flatMap((p) =>
    p.instrument?.key
      ? [{ key: p.instrument.key, name: p.instrument.symbol ?? t.unknown }]
      : [],
  );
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
    {
      title: t.indices,
      items: (indices?.indices ?? [])
        .filter((key) => key !== nifty)
        .map((key) => ({ key, name: key.split("|").at(-1) ?? t.unknown })),
    },
  ];
  const keys = [
    ...new Set([
      ...(nifty ? [nifty] : []),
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
  const main = nifty ? bars[nifty] : undefined;
  function draw(row: Name, big = false, i = 0) {
    const b = bars[row.key];
    if (!b || !b.points.length)
      return (
        <p className="py-8 text-text-3">
          {statusText(!b ? "loading" : b.failed ? "error" : "ready")}
        </p>
      );
    const percent = compare && !big;
    return (
      <>
        {b.partial || (range === "entry" && entry && to - entry > 366 * day) ? (
          <Chip tone="warn">{t.limited}</Chip>
        ) : null}
        <Plot
          name={row.name}
          points={percent ? relative(b.points, main?.points ?? []) : b.points}
          cursor={cursor}
          percent={percent}
          ink={colour(deskIds[i % 3])}
          fills={
            big
              ? (fills.value?.items ?? []).filter((f) => f.sleeve === "options")
              : undefined
          }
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
      <Panel
        title={t.nifty}
        actions={
          <div className="flex gap-3 text-caption">
            <span className="text-accent">▲ {t.entry}</span>
            <span className="text-warn">▼ {t.exit}</span>
          </div>
        }
      >
        {nifty
          ? draw({ key: nifty, name: t.nifty }, true)
          : statusText("ready")}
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
        <Watch
          watch={watch}
          update={(rows) => {
            save(rows);
            try {
              win.localStorage.setItem(storage, JSON.stringify(rows));
            } catch {
              warn(true);
            }
          }}
        />
        {temporary && t.noStorage}
      </Panel>
      {groups.map(
        (g) =>
          g.items.length > 0 && (
            <section key={g.title}>
              <h2 className="eyebrow my-3">{g.title}</h2>
              <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-3">
                {g.items.map((row, i) => (
                  <Panel key={row.key} title={row.name}>
                    {draw(row, false, i)}
                  </Panel>
                ))}
              </div>
            </section>
          ),
      )}
      {deskIds.map((d) => (
        <Panel key={d} title={desks[d]} eyebrow={moneyText.history}>
          <Calendar
            daily={perf.value?.rows?.find((p) => p.sleeve === d)?.daily ?? []}
          />
        </Panel>
      ))}
    </div>
  );
}
