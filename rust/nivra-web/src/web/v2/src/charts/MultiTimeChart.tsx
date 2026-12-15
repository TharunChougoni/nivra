import type uPlot from "uplot";
import type { ReactNode } from "react";
import { useEffect, useMemo, useRef, useState } from "react";
import { LineChart } from "lucide-react";
import type { Point } from "../types";
import { clock, downsamplePoints } from "../data";
import { CHART_TEXT } from "../labels";
import { cn } from "../ui/cn";
import { Empty } from "../ui/primitives";
import { chartTheme } from "./theme";
import type { SeriesIndex } from "./theme";

let loading: Promise<typeof uPlot> | null = null;
const loadUPlot = () =>
  (loading ??= import("uplot").then(
    (module) => ("default" in module ? module.default : module) as typeof uPlot,
  ));

export interface MultiSeries {
  id: string;
  label: string;
  color: SeriesIndex;
  points: Point[];
}

export interface MultiTimeChartProps {
  series: MultiSeries[];
  label: string;
  summary: string;
  format: (value: number | null) => string;
  height?: number;
  stretch?: boolean;
  baseline?: number | null;
  empty?: ReactNode;
  className?: string;
}

const IST = "Asia/Kolkata";
const AXIS_CLOCK = new Intl.DateTimeFormat("en-IN", {
  timeZone: IST,
  hour: "2-digit",
  minute: "2-digit",
  hour12: false,
});
const AXIS_DATE = new Intl.DateTimeFormat("en-IN", {
  timeZone: IST,
  day: "numeric",
  month: "short",
});
const axisTime = (ms: number, days: boolean) =>
  (days ? AXIS_DATE : AXIS_CLOCK).format(ms);

/**
 * Align multiple time series onto one sorted timestamp axis so uPlot renders
 * crisp 1.5px HiDPI canvas strokes with a shared hover crosshair and readout.
 */
export function alignSeries(series: MultiSeries[]) {
  const reduced = series.map((s) => ({
    ...s,
    points: downsamplePoints(s.points, 1200),
  }));
  const stampSet = new Set<number>();
  for (const s of reduced) {
    for (const p of s.points) stampSet.add(p.at);
  }
  const stamps = [...stampSet].sort((a, b) => a - b);
  const indexByAt = new Map<number, number>();
  stamps.forEach((at, i) => indexByAt.set(at, i));

  const values: (number | null)[][] = reduced.map((s) => {
    const col: (number | null)[] = new Array(stamps.length).fill(null);
    let lastExplicitIdx = -1;
    for (const p of s.points) {
      const idx = indexByAt.get(p.at);
      if (idx !== undefined) {
        col[idx] = p.value;
        if (idx > lastExplicitIdx) lastExplicitIdx = idx;
      }
    }
    // Carry the last known non-null value only across timestamps belonging to
    // other series between this series's own observations, never across gaps
    // or past its final recorded observation.
    let last: number | null = null;
    const explicit = new Set(s.points.map((p) => p.at));
    for (let i = 0; i <= lastExplicitIdx; i++) {
      if (explicit.has(stamps[i])) {
        last = col[i];
      } else if (last !== null) {
        col[i] = last;
      }
    }
    return col;
  });

  const data: uPlot.AlignedData = [
    stamps.map((at) => at / 1000),
    ...values,
  ];
  const latest = reduced.map((s) => {
    for (let i = s.points.length - 1; i >= 0; i--) {
      if (s.points[i].value !== null) return s.points[i].value;
    }
    return null;
  });
  return { stamps, data, latest };
}

export function MultiTimeChart({
  series,
  label,
  summary,
  format,
  height = 280,
  stretch = false,
  baseline = 0,
  empty,
  className,
}: MultiTimeChartProps) {
  const frame = useRef<HTMLDivElement>(null);
  const host = useRef<HTMLDivElement>(null);
  const plot = useRef<uPlot | null>(null);
  const [failed, setFailed] = useState(false);
  const [hover, setHover] = useState<{
    at: number;
    values: (number | null)[];
  } | null>(null);

  const aligned = useMemo(() => alignSeries(series), [series]);
  const hasData = useMemo(
    () =>
      aligned.stamps.length > 0 &&
      series.some((s) => s.points.some((p) => p.value !== null)),
    [aligned.stamps.length, series],
  );
  const seriesKey = series.map((s) => `${s.id}:${s.color}`).join("|");
  const latestRef = useRef({ aligned, baseline, format });
  latestRef.current = { aligned, baseline, format };

  useEffect(() => {
    const el = host.current;
    if (!el || !hasData) return;
    let disposed = false;
    let observer: ResizeObserver | null = null;
    if (!el.ownerDocument.createElement("canvas").getContext?.("2d")) {
      setFailed(true);
      return;
    }
    void loadUPlot()
      .then((UPlot) => {
        if (disposed) return;
        const theme = chartTheme(el.ownerDocument);
        const width = el.clientWidth || 600;
        const opts: uPlot.Options = {
          width,
          height: Math.max(height, el.clientHeight),
          tzDate: (ts) => UPlot.tzDate(new Date(ts * 1000), IST),
          legend: { show: false },
          cursor: {
            y: false,
            drag: { x: false, y: false },
            points: { size: 5 },
          },
          scales: {
            x: { time: true },
            y: {
              range: (_u: uPlot, min: number, max: number) => {
                const base = latestRef.current.baseline;
                let lo = Number.isFinite(min) ? min : 0;
                let hi = Number.isFinite(max) ? max : 0;
                if (base !== null) {
                  lo = Math.min(lo, base);
                  hi = Math.max(hi, base);
                }
                const span = hi - lo;
                const pad = span > 0 ? span * 0.14 : 0.25;
                return [lo - pad, hi + pad];
              },
            },
          },
          series: [
            {},
            ...series.map((s) => {
              const stroke = theme.series(s.color);
              return {
                label: s.label,
                stroke,
                width: 1.5,
                spanGaps: false,
                points: {
                  show: true,
                  size: 4,
                  fill: stroke,
                  stroke,
                  filter: (u: uPlot, i: number) => {
                    const vals = u.data[i];
                    const isolated: number[] = [];
                    for (let j = 0; j < vals.length; j++) {
                      if (
                        vals[j] != null &&
                        vals[j - 1] == null &&
                        vals[j + 1] == null
                      ) {
                        isolated.push(j);
                      }
                    }
                    return isolated;
                  },
                },
              };
            }),
          ],
          axes: [
            {
              stroke: theme.tick,
              font: theme.font,
              grid: { show: false },
              ticks: { stroke: theme.axis, width: 1, size: 4 },
              border: { show: true, stroke: theme.axis, width: 1 },
              space: 72,
              values: (_u: uPlot, splits: number[]) => {
                const span = (splits.at(-1) ?? 0) - (splits[0] ?? 0);
                return splits.map((v) => axisTime(v * 1000, span > 2 * 86_400));
              },
            },
            {
              stroke: theme.tick,
              font: theme.font,
              size: 58,
              gap: 8,
              grid: { stroke: theme.grid, width: 1 },
              ticks: { show: false },
              values: (_u: uPlot, splits: number[]) =>
                splits.map((v) => latestRef.current.format(v)),
            },
          ],
          hooks: {
            drawClear: [
              (u: uPlot) => {
                const base = latestRef.current.baseline;
                if (base === null) return;
                const { ctx, bbox } = u;
                const y = u.valToPos(base, "y", true);
                if (y < bbox.top || y > bbox.top + bbox.height) return;
                ctx.save();
                ctx.strokeStyle = theme.baseline;
                ctx.setLineDash([4, 4]);
                ctx.lineWidth = 1;
                ctx.beginPath();
                ctx.moveTo(bbox.left, y);
                ctx.lineTo(bbox.left + bbox.width, y);
                ctx.stroke();
                ctx.restore();
              },
            ],
            setCursor: [
              (u: uPlot) => {
                const i = u.cursor.idx;
                if (i === null || i === undefined) {
                  setHover(null);
                  return;
                }
                const ts = u.data[0][i];
                if (ts == null) {
                  setHover(null);
                  return;
                }
                const values = u.data
                  .slice(1)
                  .map((col) => (col[i] == null ? null : Number(col[i])));
                setHover({ at: ts * 1000, values });
              },
            ],
          },
        };
        el.replaceChildren();
        plot.current = new UPlot(opts, latestRef.current.aligned.data, el);
        if (typeof ResizeObserver !== "undefined") {
          observer = new ResizeObserver(() => {
            const w = Math.floor(el.clientWidth);
            const h = Math.max(height, Math.floor(el.clientHeight));
            if (w > 0) plot.current?.setSize({ width: w, height: h });
          });
          observer.observe(frame.current ?? el);
        }
      })
      .catch(() => {
        if (!disposed) setFailed(true);
      });
    return () => {
      disposed = true;
      observer?.disconnect();
      plot.current?.destroy();
      plot.current = null;
    };
  }, [hasData, seriesKey, height]);

  useEffect(() => {
    if (plot.current && hasData) {
      plot.current.setData(aligned.data);
    }
  }, [aligned.data, hasData, baseline]);

  if (!hasData) {
    return (
      <div className={className}>
        {empty ?? <Empty icon={LineChart} title={CHART_TEXT.empty} />}
      </div>
    );
  }

  const shownValues = hover ? hover.values : aligned.latest;

  return (
    <figure
      className={cn(
        "relative m-0 min-w-0",
        stretch && "flex min-h-0 flex-1 flex-col",
        className,
      )}
      aria-label={label}
    >
      <figcaption className="sr-only">{summary}</figcaption>
      <div className="mb-2 flex flex-wrap items-baseline justify-between gap-x-4 gap-y-1">
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-dense">
          {series.map((s, idx) => (
            <span
              key={s.id}
              className="inline-flex items-center gap-1.5 text-text-2"
            >
              <span
                aria-hidden
                className="inline-block h-[2px] w-3 rounded-full"
                style={{ background: `var(--c-series-${s.color})` }}
              />
              <span>{s.label}</span>
              <span className="num text-text">
                {format(shownValues[idx] ?? null)}
              </span>
            </span>
          ))}
        </div>
        <span className="num text-caption text-text-3">
          {hover
            ? clock(hover.at)
            : aligned.stamps.length
              ? `${clock(aligned.stamps[0])} – ${clock(aligned.stamps.at(-1))}`
              : ""}
        </span>
      </div>
      {failed ? (
        <p className="py-8 text-center text-dense text-text-3">{summary}</p>
      ) : (
        <div
          ref={frame}
          className={cn("relative min-w-0", stretch && "flex-1")}
          style={{
            minHeight: height,
            height: stretch ? undefined : height,
          }}
        >
          <div ref={host} className="reveal absolute inset-0" />
        </div>
      )}
    </figure>
  );
}
