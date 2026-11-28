import { ArrowUpRight } from "lucide-react";
import { useMemo } from "react";
import { useWorkspace } from "../../app/workspace";
import { laneHref } from "../../app/router";
import type { AgentTurn } from "../../types";
import { clock, count, duration, usd } from "../../data";
import { turnFailed } from "../../model";
import type { LaneStats } from "../../model";
import {
  LANES,
  TOOL_LABELS,
  laneLabel,
  plain,
  turnOutcome,
} from "../../labels";
import { cn } from "../../ui/cn";
import { StatusMark } from "../../ui/primitives";
import { liveRuns } from "./blocks";
import { triggerText } from "./Transcript";

/** One lane's day at a glance; opens that lane's conversation. */
export function LaneCard({ stats }: { stats: LaneStats }) {
  return (
    <a
      href={laneHref(stats.lane)}
      aria-label={`${LANES.open}: ${laneLabel(stats.lane)}`}
      className="group flex h-full w-full flex-col gap-3 rounded-panel border border-line bg-surface p-4 transition-colors duration-[120ms] ease-out hover:border-line-strong hover:bg-raised/60"
    >
      <div className="flex items-baseline justify-between gap-3">
        <span className="inline-flex items-center gap-1.5 text-title font-medium text-text">
          {laneLabel(stats.lane)}
          <ArrowUpRight
            aria-hidden
            className="size-3.5 text-text-4 transition-[color,translate] duration-[120ms] group-hover:translate-x-0.5 group-hover:-translate-y-0.5 group-hover:text-text-2"
          />
        </span>
        <span className="num text-dense text-text-2">
          {usd(stats.cost_usd)}
        </span>
      </div>
      <dl className="num grid grid-cols-3 gap-2 text-dense">
        <div>
          <dt className="text-caption text-text-3">{LANES.turns}</dt>
          <dd className="text-text">{count(stats.turns)}</dd>
        </div>
        <div>
          <dt className="text-caption text-text-3">{LANES.failed}</dt>
          <dd className={stats.failed ? "text-loss" : "text-text"}>
            {count(stats.failed)}
          </dd>
        </div>
        <div>
          <dt className="text-caption text-text-3">{LANES.latency}</dt>
          <dd className="text-text">{duration(stats.p50_ms)}</dd>
        </div>
      </dl>
      <p className="truncate text-caption text-text-3">
        {LANES.lastTurn}:{" "}
        {stats.last
          ? `${clock(stats.last.at_ms)} · ${turnOutcome(stats.last)}`
          : plain(null)}
      </p>
    </a>
  );
}

/** A turn in a list; `href` or `onOpen` decides where choosing it goes. */
export function TurnRow({
  turn,
  onOpen,
  href,
  showLane = false,
  active = false,
}: {
  turn: AgentTurn;
  onOpen?: (id: string) => void;
  href?: string;
  showLane?: boolean;
  active?: boolean;
}) {
  const failed = turnFailed(turn);
  const tools = turn.tool_calls ?? [];
  const body = (
    <>
      <div className="flex items-baseline gap-2 text-dense">
        <span className="num text-text-3">{clock(turn.at_ms)}</span>
        {showLane && (
          <span className="font-medium text-text-2">
            {laneLabel(turn.lane)}
          </span>
        )}
        <span className="num ml-auto text-caption text-text-4">
          {usd(turn.usage?.cost_usd)}
        </span>
      </div>
      <p className="truncate text-dense text-text">{triggerText(turn)}</p>
      <div className="flex min-w-0 items-center gap-2 text-caption">
        {failed ? (
          <StatusMark status="fault" className="text-caption">
            {turnOutcome(turn)}
          </StatusMark>
        ) : (
          <span className="truncate text-text-3">{turnOutcome(turn)}</span>
        )}
        {tools.length > 0 && (
          <span
            className="ml-auto shrink-0 truncate text-text-4"
            title={tools.map((t) => plain(t.name, TOOL_LABELS)).join(", ")}
          >
            {LANES.ranTools(tools.length)}
          </span>
        )}
      </div>
    </>
  );
  const className = cn(
    "block w-full cursor-pointer space-y-1 px-4 py-2.5 text-left transition-colors duration-[120ms] hover:bg-raised",
    active && "bg-accent-soft hover:bg-accent-soft",
  );
  return (
    <li>
      {href ? (
        <a href={href} className={className}>
          {body}
        </a>
      ) : (
        <button
          type="button"
          onClick={() => onOpen?.(turn.turn_id)}
          aria-current={active ? "true" : undefined}
          className={className}
        >
          {body}
        </button>
      )}
    </li>
  );
}

/** The newest run on the event stream, while it works and just after. */
export function LiveNow({ lane }: { lane?: string }) {
  const [state] = useWorkspace();
  const runs = useMemo(() => liveRuns(state.events), [state.events]);
  const run = lane ? runs.find((r) => r.lane === lane) : runs[0];
  if (!run) return null;
  const text = run.steps.flatMap((s) => (s.kind === "text" ? [s.text] : []));
  const tools = run.steps.filter((s) => s.kind === "tool");
  return (
    <div
      className="flex flex-wrap items-center gap-x-3 gap-y-1 rounded-panel border border-line bg-surface px-4 py-2.5 text-dense"
      role="status"
    >
      <span
        className={cn(
          "size-1.5 rounded-full",
          run.ended ? "bg-text-4" : "breathe bg-accent",
        )}
        aria-hidden
      />
      <span className="font-medium text-text-2">
        {run.ended ? LANES.liveEnded : LANES.liveNow} ·{" "}
        {laneLabel(run.lane ?? "")}
      </span>
      {run.model && <span className="text-text-3">{run.model}</span>}
      <span className="min-w-0 flex-1 truncate text-text-3">
        {text.at(-1) ?? ""}
      </span>
      {tools.length > 0 && (
        <span className="text-caption text-text-4">
          {LANES.ranTools(tools.length)}
        </span>
      )}
      {run.outcome && (
        <span className="text-caption text-text-3">{plain(run.outcome)}</span>
      )}
    </div>
  );
}
