import type { ReactNode } from "react";
import type { AgentTurn } from "../types";
import { clock, count } from "../data";
import { LANE_ORDER, turnFailed } from "../model";
import { TRIGGER_LABELS, plain, turnOutcome } from "../labels";
import { cn } from "../ui/cn";
import type { Tone } from "../ui/primitives";

// Small charts that need no canvas: inline SVG and HTML bars.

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
