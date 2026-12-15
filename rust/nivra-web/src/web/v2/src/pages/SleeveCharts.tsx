import { series as seriesIndex } from "./Progress";
import type { Desk } from "../types";
import { useMemo, useState } from "react";
import type { Point, Position, SeriesKind } from "../types";
import {
  clock,
  count,
  datetime,
  istDateString,
  numeric,
  projectSeries,
} from "../data";
import { instrumentName, OVERVIEW, SLEEVE_TEXT } from "../labels";
import { TimeChart } from "../charts/TimeChart";
import { useRead } from "../reads";
import { holdingCurve, sleeveCurve } from "../series";
import { instrumentLabel } from "../model";
import { compactInr, price } from "./shared";

export function SleeveCurve({
  series,
  sleeve,
  capital,
  floor = null,
  height = 180,
  stretch = false,
}: {
  series: Point[];
  sleeve: string;
  floor?: number | null;
  capital: number | null;
  height?: number;
  stretch?: boolean;
}) {
  const points = useMemo(() => sleeveCurve(series, sleeve), [series, sleeve]);
  return (
    <TimeChart
      points={points}
      height={height}
      stretch={stretch}
      baseline={capital}
      floor={floor}
      color={seriesIndex[sleeve as Desk]}
      format={compactInr}
      label={SLEEVE_TEXT.curve(sleeve)}
      summary={OVERVIEW.equitySummary(
        points.length,
        clock(points[0]?.at),
        clock(points.at(-1)?.at),
      )}
    />
  );
}

/** Read only expanded lots, once per mark minute. The mark itself follows
 * every portfolio refresh and retains the receipt time from the book. */
function PriceHistory({
  instrument,
  name,
  first,
  stop,
  last,
}: {
  instrument: string;
  name: string;
  first: Point;
  stop: number | null;
  last: Point;
}) {
  const from = first.at,
    to = last.at;
  const day = 86_400_000;
  const kind: SeriesKind =
    istDateString(from) === istDateString(to)
      ? "receipt-minute-bar"
      : to - from > 5 * day
        ? "archive-daily-bar"
        : "archive-minute-bar";
  const history = useRead(
    async (api) => {
      const response = await api.series({
        kind,
        instrument,
        from: Math.max(from, to - 366 * day),
        to: kind === "receipt-minute-bar" ? undefined : to,
      });
      if (
        kind === "receipt-minute-bar" &&
        (response.unavailable ||
          (response.coverage?.store_start_ms ?? 0) > from)
      ) {
        const archive = await api.series({
          kind: "archive-minute-bar",
          instrument,
          from,
          to,
        });
        if (archive.points?.length) return archive;
      }
      return response;
    },
    [instrument, from, kind, Math.floor(to / 60000)].join("|"),
  );
  const body = history.value;
  const bars = useMemo(
    () => projectSeries(body, body?.kind ?? kind).points,
    [body, kind],
  );
  const daily = body?.kind === "archive-daily-bar";
  const points = holdingCurve(first, bars, last, daily ? 4 * day : 120_000);
  const missing = !bars.some(
    (p) => p.value !== null && p.at > from && p.at < to,
  );
  return (
    <>
      <p className="num text-caption text-text-3">
        {datetime(from)} · {price(first.value)} → {price(last.value)}
      </p>
      <TimeChart
        points={points}
        height={200}
        color={2}
        fill={false}
        baseline={first.value}
        floor={stop}
        format={price}
        label={SLEEVE_TEXT.chart(name)}
        summary={SLEEVE_TEXT.chartSummary(
          name,
          price(first.value),
          price(last.value),
        )}
      />
      {history.state !== "loading" &&
        (body?.truncated ||
          to - from > 366 * day ||
          (missing && to - from > 60000)) && (
          <p className="text-caption text-text-3">
            {missing ? SLEEVE_TEXT.noBars : SLEEVE_TEXT.partial}
          </p>
        )}
    </>
  );
}

export function HoldingChart({
  position: p,
  always = false,
}: {
  position: Position;
  always?: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const key = p.instrument?.key,
    name = p.instrument
      ? instrumentLabel(p.instrument).primary
      : instrumentName(key);
  const from = numeric(p.opening_fill?.at),
    entry = numeric(p.opening_fill?.price),
    to = numeric(p.marked_at),
    mark = numeric(p.mark);
  return (
    <details
      open={always || undefined}
      className="border-t border-line-subtle pt-2 text-dense"
      onToggle={(e) => setExpanded(e.currentTarget.open)}
    >
      <summary
        onClick={always ? (e) => e.preventDefault() : undefined}
        className="cursor-pointer text-text-2"
      >
        <span className="num float-right">
          {count(p.units)} × {price(mark)}
        </span>
        {name}
        <span className="block text-caption text-text-3">
          {SLEEVE_TEXT.since}
        </span>
      </summary>
      {(always || expanded) &&
        (key && from && entry !== null && to && to >= from && mark !== null ? (
          <PriceHistory
            instrument={key}
            stop={numeric(p.exit_intent?.stop)}
            name={name}
            first={{ at: from, value: entry }}
            last={{ at: to, value: mark }}
          />
        ) : (
          <p className="text-caption text-text-3">
            {from && entry !== null ? SLEEVE_TEXT.noMark : SLEEVE_TEXT.noEntry}
          </p>
        ))}
    </details>
  );
}
