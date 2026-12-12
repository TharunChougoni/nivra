import type uPlot from "uplot";
import type { ReactNode } from "react";
import { useEffect, useMemo, useRef, useState } from "react";
import { LineChart } from "lucide-react";
import type { Point } from "../types";
import { clock, downsamplePoints } from "../data";
import { CHART_TEXT } from "../labels";
import { cn } from "../ui/cn";
import { Empty, Skeleton } from "../ui/primitives";
import { chartTheme, withAlpha } from "./theme";
import type { SeriesIndex } from "./theme";

let loading: Promise<typeof uPlot> | null = null;
/** uPlot loads on the first chart as the separate `uPlot.esm.js` asset. */
const loadUPlot = () =>
  (loading ??= import("uplot").then(
    (module) => ("default" in module ? module.default : module) as typeof uPlot,
  ));

export interface TimeChartProps {
  points: Point[];
  /** Accessible name, also the chart's figure caption. */
  label: string;
  /** One sentence a screen reader hears instead of the plot. */
  summary: string;
  format: (value: number | null) => string;
  height?: number;
  /** Grow to fill the parent's height (at least `height`), as in a stretched card. */
  stretch?: boolean;
  color?: SeriesIndex;
  /** A dashed reference level, such as the starting capital. */
  floor?: number | null;
  baseline?: number | null;
  fill?: boolean;
  loading?: boolean;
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
/** IST clock for intraday spans, day and month across several days. */
const axisTime = (ms: number, days: boolean) =>
  (days ? AXIS_DATE : AXIS_CLOCK).format(ms);

/**
 * A time series on uPlot in the workspace's tokens. Unobserved spans break
 * the line and are shaded; carried no-trade minutes draw as a flat step.
 */
export function TimeChart({
  points,
  label,
  summary,
  format,
  height = 220,
  stretch = false,
  color = 1,
  baseline = null,
  floor = null,
  fill = true,
  loading = false,
  empty,
  className,
}: TimeChartProps) {
  const frame = useRef<HTMLDivElement>(null);
  const host = useRef<HTMLDivElement>(null);
  const plot = useRef<uPlot | null>(null);
  const [failed, setFailed] = useState(false);
  const [readout, setReadout] = useState<{
    at: number;
    value: number | null;
    stale: boolean;
  } | null>(null);
  const shown = useMemo(() => downsamplePoints(points, 1600), [points]);
  const gaps = useMemo(
    () =>
      shown
        .filter((p) => p.gap && p.gapTo !== undefined)
        .map((p) => [p.at / 1000, p.gapTo! / 1000] as const),
    [shown],
  );
  const data = useMemo<uPlot.AlignedData>(
    () => [shown.map((p) => p.at / 1000), shown.map((p) => p.value)],
    [shown],
  );
  const hasData = shown.some((p) => p.value !== null);
  const stale = useMemo(() => shown.map((p) => p.marksStale === true), [shown]);
  const latest = useRef({ data, gaps, floor, baseline, format, stale });
  latest.current = { data, gaps, floor, baseline, format, stale };

  // Create once per mount and colour; later data only calls setData.
  useEffect(() => {
    const el = host.current;
    if (!el || !hasData) return;
    let disposed = false;
    let observer: ResizeObserver | null = null;
    // Without a 2D canvas the chart shows its text summary instead.
    if (!el.ownerDocument.createElement("canvas").getContext?.("2d")) {
      setFailed(true);
      return;
    }
    void loadUPlot()
      .then((UPlot) => {
        if (disposed) return;
        const doc = el.ownerDocument;
        const theme = chartTheme(doc);
        const line = theme.series(color);
        const width = el.clientWidth || 600;
        const opts: uPlot.Options = {
          width,
          height: Math.max(height, el.clientHeight),
          tzDate: (ts) => UPlot.tzDate(new Date(ts * 1000), IST),
          legend: { show: false },
          cursor: {
            y: false,
            points: { size: 6, fill: line, stroke: line },
            drag: { x: false, y: false },
          },
          scales: {
            x: { time: true },
            // Fit the data tightly with a small margin; keep the reference
            // level in view only when it sits near the data.
            y: {
              range: (_u: uPlot, min: number, max: number) => {
                let lo = min,
                  hi = max;
                const base = latest.current.baseline;
                const span = hi - lo;
                const floor = latest.current.floor;
                if (floor !== null) {
                  lo = Math.min(lo, floor, base ?? lo);
                  hi = Math.max(hi, floor, base ?? hi);
                }
                if (base !== null && base >= lo - span && base <= hi + span) {
                  lo = Math.min(lo, base);
                  hi = Math.max(hi, base);
                }
                const pad = (hi - lo) * 0.08 || Math.abs(hi) * 0.002 || 1;
                return [lo - pad, hi + pad];
              },
            },
          },
          series: [
            {},
            {
              stroke: line,
              width: 1.5,
              spanGaps: false,
              // A lone checkpoint or fill beside a gap has no line segment.
              points: {
                show: true,
                size: 5,
                filter: (u, i) => {
                  const values = u.data[i];
                  const isolated: number[] = [];
                  for (let j = 0; j < values.length; j++)
                    if (
                      values[j] != null &&
                      values[j - 1] == null &&
                      values[j + 1] == null
                    )
                      isolated.push(j);
                  return isolated;
                },
              },
              fill: fill
                ? (u: uPlot) => {
                    const g = u.ctx.createLinearGradient(
                      0,
                      u.bbox.top,
                      0,
                      u.bbox.top + u.bbox.height,
                    );
                    g.addColorStop(0, withAlpha(line, 0.12));
                    g.addColorStop(1, withAlpha(line, 0));
                    return g;
                  }
                : undefined,
            },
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
              size: 64,
              gap: 6,
              grid: { stroke: theme.grid, width: 1 },
              ticks: { show: false },
              values: (_u: uPlot, splits: number[]) =>
                splits.map((v) => latest.current.format(v)),
            },
          ],
          hooks: {
            drawClear: [
              (u: uPlot) => {
                const { ctx, bbox } = u;
                ctx.save();
                ctx.fillStyle = theme.gap;
                for (const [from, to] of latest.current.gaps) {
                  const x0 = u.valToPos(from, "x", true);
                  const x1 = u.valToPos(to, "x", true);
                  ctx.fillRect(x0, bbox.top, Math.max(2, x1 - x0), bbox.height);
                }
                const base = latest.current.baseline;
                if (latest.current.floor !== null) {
                  const y = u.valToPos(latest.current.floor, "y", true);
                  ctx.fillStyle = withAlpha(theme.loss, 0.12);
                  ctx.fillRect(
                    bbox.left,
                    y,
                    bbox.width,
                    Math.max(0, bbox.top + bbox.height - y),
                  );
                  ctx.strokeStyle = theme.loss;
                  ctx.beginPath();
                  ctx.moveTo(bbox.left, y);
                  ctx.lineTo(bbox.left + bbox.width, y);
                  ctx.stroke();
                }
                if (base !== null) {
                  const y = u.valToPos(base, "y", true);
                  if (y >= bbox.top && y <= bbox.top + bbox.height) {
                    ctx.strokeStyle = theme.baseline;
                    ctx.setLineDash([3, 4]);
                    ctx.lineWidth = 1;
                    ctx.beginPath();
                    ctx.moveTo(bbox.left, y);
                    ctx.lineTo(bbox.left + bbox.width, y);
                    ctx.stroke();
                  }
                }
                ctx.restore();
              },
            ],
            setCursor: [
              (u: uPlot) => {
                const i = u.cursor.idx;
                if (i === null || i === undefined) setReadout(null);
                else {
                  const at = u.data[0][i];
                  const value = u.data[1][i];
                  setReadout({
                    at: at * 1000,
                    value: value ?? null,
                    stale: latest.current.stale[i] === true,
                  });
                }
              },
            ],
          },
        };
        el.replaceChildren();
        plot.current = new UPlot(opts, latest.current.data, el);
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
  }, [hasData, color, height, fill]);

  useEffect(() => {
    plot.current?.setData(data);
  }, [data, gaps, floor, baseline]);

  if (loading && !hasData)
    return <Skeleton className={cn("w-full rounded-panel", className)} />;
  if (!hasData)
    return (
      <div className={className}>
        {empty ?? <Empty icon={LineChart} title={CHART_TEXT.empty} />}
      </div>
    );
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
      <div
        aria-live="off"
        className="num pointer-events-none absolute top-0 right-0 z-[1] h-4 text-caption text-text-3"
      >
        {readout &&
          `${clock(readout.at)} · ${format(readout.value)}${
            readout.stale ? ` · ${CHART_TEXT.staleValuation}` : ""
          }`}
      </div>
      {failed ? (
        <p className="py-8 text-center text-dense text-text-3">{summary}</p>
      ) : (
        <div
          ref={frame}
          className={cn("relative min-w-0", stretch && "flex-1")}
          style={{
            minHeight: height + 20,
            height: stretch ? undefined : height + 20,
          }}
        >
          <div
            ref={host}
            className="reveal absolute inset-x-0 top-5 bottom-0"
          />
        </div>
      )}
    </figure>
  );
}
