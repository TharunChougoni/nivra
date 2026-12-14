import type { ReactNode } from "react";
import type { AgentTurn, DashboardTrajectoryPoint } from "../types";
import { ARENA_ORDER } from "../types";
import { clock, count } from "../data";
import { LANE_ORDER, turnFailed } from "../model";
import { RESEARCH, TRIGGER_LABELS, plain, turnOutcome } from "../labels";
import { cn } from "../ui/cn";
import type { Tone } from "../ui/primitives";

// Small charts that need no canvas: inline SVG and HTML bars.

/** Fixed semantic series color for each of the five permanent arenas. */
export function arenaColor(arena: string): string {
  const idx = ARENA_ORDER.indexOf(arena as (typeof ARENA_ORDER)[number]);
  return `var(--c-series-${idx >= 0 ? idx + 1 : 1})`;
}

/** A trend line with no axes, for tiles and the ticker. */
export function Sparkline({
  values,
  tone = "neutral",
  className,
  label,
}: {
  values: (number | null)[];
  tone?: Tone;
  className?: string;
  label: string;
}) {
  const known = values.filter((v): v is number => v !== null);
  if (known.length < 2)
    return <span className={cn("block", className)} aria-hidden />;
  const min = Math.min(...known),
    max = Math.max(...known),
    span = max - min || 1;
  let d = "",
    pen = false;
  values.forEach((v, i) => {
    if (v === null) {
      pen = false;
      return;
    }
    const x = (i / (values.length - 1)) * 100;
    const y = 28 - ((v - min) / span) * 26;
    d += `${pen ? "L" : "M"}${x.toFixed(2)},${y.toFixed(2)}`;
    pen = true;
  });
  const stroke: Record<Tone, string> = {
    gain: "stroke-gain",
    loss: "stroke-loss",
    warn: "stroke-warn",
    accent: "stroke-accent",
    neutral: "stroke-text-3",
  };
  return (
    <svg
      role="img"
      aria-label={label}
      viewBox="0 0 100 30"
      preserveAspectRatio="none"
      className={cn("block h-8 w-full overflow-visible", className)}
    >
      <path
        d={d}
        fill="none"
        strokeWidth={1.5}
        vectorEffect="non-scaling-stroke"
        strokeLinejoin="round"
        strokeLinecap="round"
        className={cn("opacity-90", stroke[tone])}
      />
    </svg>
  );
}

/** Compact inline SVG step sparkline for running-best Explore Sharpe. */
export function StepSparkline({
  values,
  color = "var(--c-accent)",
  className,
  label,
}: {
  values: (number | null | undefined)[];
  color?: string;
  className?: string;
  label: string;
}) {
  const pts: { i: number; v: number }[] = [];
  values.forEach((v, i) => {
    if (typeof v === "number" && Number.isFinite(v)) pts.push({ i, v });
  });
  if (pts.length === 0) {
    return (
      <svg
        role="img"
        aria-label={label}
        viewBox="0 0 100 28"
        className={cn("block h-6 w-24 overflow-visible", className)}
      >
        <line
          x1="2"
          y1="14"
          x2="98"
          y2="14"
          stroke="var(--c-line)"
          strokeDasharray="2 3"
          strokeWidth={1}
        />
      </svg>
    );
  }
  const minVal = Math.min(...pts.map((p) => p.v));
  const maxVal = Math.max(...pts.map((p) => p.v));
  const flat = minVal === maxVal;
  const lo = flat ? minVal - 1 : minVal;
  const hi = flat ? maxVal + 1 : maxVal;
  const span = hi - lo || 1;
  const denom = Math.max(1, values.length - 1);
  const xOf = (idx: number) =>
    values.length <= 1 ? 50 : 2 + (idx / denom) * 96;
  const yOf = (v: number) => (flat ? 14 : 24 - ((v - lo) / span) * 20);
  const zeroInRange = lo < 0 && hi > 0;
  let d = "";
  if (pts.length === 1) {
    const y = yOf(pts[0].v);
    d = `M2,${y.toFixed(2)}H98`;
  } else {
    let prevY = yOf(pts[0].v);
    d = `M${xOf(pts[0].i).toFixed(2)},${prevY.toFixed(2)}`;
    for (let k = 1; k < pts.length; k++) {
      const x = xOf(pts[k].i);
      const y = yOf(pts[k].v);
      d += `H${x.toFixed(2)}V${y.toFixed(2)}`;
      prevY = y;
    }
    if (pts[pts.length - 1].i < values.length - 1) {
      d += `H98`;
    }
    void prevY;
  }
  const last = pts[pts.length - 1];
  return (
    <svg
      role="img"
      aria-label={label}
      viewBox="0 0 100 28"
      className={cn("block h-6 w-24 overflow-visible", className)}
    >
      {zeroInRange && (
        <line
          x1="2"
          y1={yOf(0).toFixed(2)}
          x2="98"
          y2={yOf(0).toFixed(2)}
          stroke="var(--c-line)"
          strokeDasharray="2 2"
          strokeWidth={1}
        />
      )}
      <path
        d={d}
        fill="none"
        stroke={color}
        strokeWidth={1.75}
        vectorEffect="non-scaling-stroke"
        strokeLinejoin="round"
        strokeLinecap="round"
      />
      <circle
        cx={pts.length === 1 ? 50 : xOf(last.i)}
        cy={yOf(last.v)}
        r={2.5}
        fill={color}
      />
    </svg>
  );
}

/** Full-width inline SVG step chart of running-best passing Explore Sharpe. */
export function TrajectoryChart({
  points,
  color = "var(--c-accent)",
  label,
  selectedCandidateId,
  onSelectCandidate,
  markers,
  height = 176,
  compact = false,
  className,
}: {
  points: DashboardTrajectoryPoint[];
  color?: string;
  label: string;
  selectedCandidateId?: number | null;
  onSelectCandidate?: (candidateId: number) => void;
  markers?: { index: number; label: string }[];
  height?: number;
  compact?: boolean;
  className?: string;
}) {
  const finiteValues: number[] = [];
  for (const pt of points) {
    if (typeof pt.sharpe === "number" && Number.isFinite(pt.sharpe))
      finiteValues.push(pt.sharpe);
    if (
      typeof pt.best_passing_sharpe === "number" &&
      Number.isFinite(pt.best_passing_sharpe)
    )
      finiteValues.push(pt.best_passing_sharpe);
  }
  if (!points.length || !finiteValues.length) {
    return (
      <div
        className={cn(
          "flex items-center justify-center rounded-control border border-line-subtle bg-raised/40 px-4 text-dense text-text-4",
          className,
        )}
        style={{ height }}
      >
        {RESEARCH.trajectoryEmpty}
      </div>
    );
  }
  const width = compact ? 360 : 640;
  const padL = compact ? 34 : 44;
  const padR = 12;
  const padT = compact ? 14 : 18;
  const padB = compact ? 16 : 22;
  const plotW = width - padL - padR;
  const plotH = height - padT - padB;

  const rawMin = Math.min(0, ...finiteValues);
  const rawMax = Math.max(0, ...finiteValues);
  const spread = rawMax - rawMin;
  const margin = spread > 0 ? spread * 0.12 : 1;
  const lo = rawMin - margin;
  const hi = rawMax + margin;
  const span = hi - lo || 1;

  const xOf = (idx: number) =>
    points.length <= 1
      ? padL + plotW / 2
      : padL + (idx / (points.length - 1)) * plotW;
  const yOf = (v: number) => padT + plotH - ((v - lo) / span) * plotH;

  const stepPts: { x: number; y: number }[] = [];
  points.forEach((pt, idx) => {
    if (
      typeof pt.best_passing_sharpe === "number" &&
      Number.isFinite(pt.best_passing_sharpe)
    ) {
      stepPts.push({ x: xOf(idx), y: yOf(pt.best_passing_sharpe) });
    }
  });
  let stepPath = "";
  if (stepPts.length === 1) {
    stepPath = `M${stepPts[0].x.toFixed(1)},${stepPts[0].y.toFixed(1)}H${(padL + plotW).toFixed(1)}`;
  } else if (stepPts.length > 1) {
    stepPath = `M${stepPts[0].x.toFixed(1)},${stepPts[0].y.toFixed(1)}`;
    for (let i = 1; i < stepPts.length; i++) {
      stepPath += `H${stepPts[i].x.toFixed(1)}V${stepPts[i].y.toFixed(1)}`;
    }
    const lastX = stepPts[stepPts.length - 1].x;
    if (lastX < padL + plotW) {
      stepPath += `H${(padL + plotW).toFixed(1)}`;
    }
  }

  const fmt = (v: number) => (Math.abs(v) < 0.005 ? "0.0" : v.toFixed(2));
  const yZero = yOf(0);
  const ticks = [rawMax, ...(rawMin < 0 && rawMax > 0 ? [0] : []), rawMin];

  return (
    <figure className={cn("m-0 min-w-0", className)} aria-label={label}>
      <figcaption className="sr-only">{label}</figcaption>
      <svg
        role="img"
        aria-label={label}
        viewBox={`0 0 ${width} ${height}`}
        className="block w-full overflow-visible"
        style={{ height }}
      >
        {/* Zero baseline */}
        <line
          x1={padL}
          y1={yZero}
          x2={padL + plotW}
          y2={yZero}
          stroke="var(--c-line-strong)"
          strokeDasharray="3 3"
          strokeWidth={1}
        />
        {/* Y-axis ticks */}
        {ticks.map((val, i) => (
          <g key={`${val}-${i}`}>
            <line
              x1={padL}
              y1={yOf(val)}
              x2={padL + plotW}
              y2={yOf(val)}
              stroke="var(--c-line-subtle)"
              strokeWidth={val === 0 ? 0 : 0.75}
            />
            <text
              x={padL - 6}
              y={yOf(val) + 3.5}
              textAnchor="end"
              fill="var(--c-text-4)"
              fontSize={10}
              className="num"
            >
              {fmt(val)}
            </text>
          </g>
        ))}
        {/* Optional partition markers */}
        {markers?.map((m) => {
          const mx = xOf(Math.max(0, Math.min(points.length - 1, m.index)));
          return (
            <g key={`${m.label}-${m.index}`}>
              <line
                x1={mx}
                y1={padT}
                x2={mx}
                y2={padT + plotH}
                stroke="var(--c-line)"
                strokeDasharray="2 3"
                strokeWidth={1}
              />
              <text
                x={mx + 3}
                y={padT + 9}
                fill="var(--c-text-3)"
                fontSize={9}
                className="num"
              >
                {m.label}
              </text>
            </g>
          );
        })}
        {/* Running-best passing step line */}
        {stepPath && (
          <path
            d={stepPath}
            fill="none"
            stroke={color}
            strokeWidth={2}
            strokeLinejoin="round"
            strokeLinecap="round"
          />
        )}
        {/* Scored attempt points */}
        {points.map((pt, idx) => {
          if (typeof pt.sharpe !== "number" || !Number.isFinite(pt.sharpe))
            return null;
          const cx = xOf(idx);
          const cy = yOf(pt.sharpe);
          const selected =
            selectedCandidateId != null &&
            pt.candidate_id === selectedCandidateId;
          const title = `#${pt.candidate_id} · Sharpe ${pt.sharpe.toFixed(2)} · ${pt.passed ? "Pass" : "Reject"}`;
          return (
            <g
              key={pt.evaluation_id}
              onClick={
                onSelectCandidate
                  ? () => onSelectCandidate(pt.candidate_id)
                  : undefined
              }
              className={onSelectCandidate ? "cursor-pointer" : undefined}
            >
              <title>{title}</title>
              {selected && (
                <circle
                  cx={cx}
                  cy={cy}
                  r={7}
                  fill="none"
                  stroke={color}
                  strokeWidth={1.75}
                  opacity={0.9}
                />
              )}
              <circle
                cx={cx}
                cy={cy}
                r={selected ? 4 : pt.passed ? 3.2 : 2.2}
                fill={pt.passed ? color : "var(--c-text-4)"}
                opacity={selected ? 1 : pt.passed ? 0.92 : 0.45}
              />
            </g>
          );
        })}
        {/* Attempt count axis hint */}
        {!compact && (
          <>
            <text
              x={padL}
              y={height - 4}
              fill="var(--c-text-4)"
              fontSize={10}
              className="num"
            >
              #1
            </text>
            <text
              x={padL + plotW}
              y={height - 4}
              textAnchor="end"
              fill="var(--c-text-4)"
              fontSize={10}
              className="num"
            >
              #{points.length}
            </text>
          </>
        )}
      </svg>
    </figure>
  );
}

/** Ranked horizontal bars for counts by reason, lane or outcome. */
export function BarList({
  rows,
  label,
  className,
  empty,
}: {
  rows: { key: string; label: ReactNode; value: number; tone?: Tone }[];
  label: string;
  className?: string;
  empty?: ReactNode;
}) {
  if (!rows.length) return <>{empty}</>;
  const max = Math.max(1, ...rows.map((r) => r.value));
  const fill: Record<Tone, string> = {
    gain: "bg-gain/20",
    loss: "bg-loss/20",
    warn: "bg-warn/20",
    accent: "bg-accent/22",
    neutral: "bg-text-3/18",
  };
  return (
    <ul aria-label={label} className={cn("space-y-1.5", className)}>
      {rows.map((r) => (
        <li
          key={r.key}
          className="relative flex h-7 items-center gap-3 px-2 text-dense"
        >
          <span
            aria-hidden
            className={cn(
              "absolute inset-y-0 left-0 rounded-chip transition-[width] duration-200 ease-out",
              fill[r.tone ?? "neutral"],
            )}
            style={{ width: `${Math.max(2, (r.value / max) * 100)}%` }}
          />
          <span className="relative min-w-0 flex-1 truncate text-text-2">
            {r.label}
          </span>
          <span className="num relative text-text">{count(r.value)}</span>
        </li>
      ))}
    </ul>
  );
}

function turnTone(t: AgentTurn): string {
  if (turnFailed(t)) return "bg-loss";
  if (t.fallback) return "bg-warn";
  if (t.verdict?.escalate || (t.plan?.actions ?? 0) > 0) return "bg-accent";
  return "bg-text-3";
}

/** One row per lane, one mark per turn, across the loaded time span. */
export function LaneTimeline({
  turns,
  label,
  laneLabel,
}: {
  turns: AgentTurn[];
  label: string;
  laneLabel: (lane: string) => string;
}) {
  const timed = turns.filter((t) => typeof t.at_ms === "number");
  if (timed.length < 1) return null;
  const lanes = [
    ...LANE_ORDER.filter((l) => timed.some((t) => t.lane === l)),
    ...[...new Set(timed.map((t) => t.lane))].filter(
      (l) => !LANE_ORDER.includes(l),
    ),
  ];
  const from = Math.min(...timed.map((t) => t.at_ms!)),
    to = Math.max(...timed.map((t) => t.at_ms!)),
    span = Math.max(1, to - from);
  return (
    <figure className="m-0 min-w-0" aria-label={label}>
      <figcaption className="sr-only">{label}</figcaption>
      <div className="space-y-1">
        {lanes.map((lane) => (
          <div
            key={lane}
            className="grid grid-cols-[72px_minmax(0,1fr)] items-center gap-3"
          >
            <span className="truncate text-caption text-text-3">
              {laneLabel(lane)}
            </span>
            <div className="relative h-4">
              <span
                aria-hidden
                className="absolute inset-x-0 top-1/2 h-px bg-line-subtle"
              />
              {timed
                .filter((t) => t.lane === lane)
                .map((t) => (
                  <span
                    key={t.turn_id}
                    title={`${clock(t.at_ms)} · ${plain(t.trigger?.kind, TRIGGER_LABELS)} · ${turnOutcome(t)}`}
                    className={cn(
                      "absolute top-1/2 size-[7px] -translate-x-1/2 -translate-y-1/2 rounded-full opacity-85",
                      turnTone(t),
                    )}
                    style={{ left: `${((t.at_ms! - from) / span) * 100}%` }}
                  />
                ))}
            </div>
          </div>
        ))}
        <div className="num grid grid-cols-[72px_minmax(0,1fr)] gap-3 text-caption text-text-4">
          <span />
          <span className="flex justify-between">
            <span>{clock(from)}</span>
            <span>{clock(to)}</span>
          </span>
        </div>
      </div>
    </figure>
  );
}
