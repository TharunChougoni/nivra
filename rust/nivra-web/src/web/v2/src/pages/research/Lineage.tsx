import { ChevronRight, FileText } from "lucide-react";
import { useMemo, useState } from "react";
import type {
  ArenaId,
  ArenaLoopRow,
  DashboardArena,
  DashboardCandidate,
  DashboardIdea,
  ResearchEventRow,
  ResearchResponse,
} from "../../types";
import { ARENA_ORDER } from "../../types";
import { amount, clock, count, datetime, numeric, signed } from "../../data";
import {
  ARENA_LABELS,
  LINEAGE_LABELS,
  RESEARCH,
  RESEARCH_LOOP_LABELS,
  STRATEGIES,
  plain,
} from "../../labels";
import { StepSparkline, TrajectoryChart, arenaColor } from "../../charts/small";
import { cn } from "../../ui/cn";
import { Hash, TabPanel, Tabs } from "../../ui/controls";
import {
  Chip,
  Empty,
  Meter,
  Panel,
  StatusMark,
  type Status,
} from "../../ui/primitives";

const fmtSharpe = (v: number | null | undefined) =>
  typeof v === "number" && Number.isFinite(v) ? v.toFixed(2) : "—";

const fmtDelta = (v: number | null, suffix = "") =>
  v === null || !Number.isFinite(v)
    ? "—"
    : `${v > 0 ? "+" : ""}${v.toFixed(2)}${suffix}`;

const fmtBpsPct = (bps: number | null | undefined) =>
  typeof bps === "number" && Number.isFinite(bps)
    ? `${(bps / 100).toFixed(2)}%`
    : "—";

function promotionTone(state: string | null | undefined): Status {
  switch (state) {
    case "eligible":
      return "ok";
    case "probation":
      return "warn";
    case "demoted":
    case "retired":
      return "fault";
    default:
      return "info";
  }
}

function ideaStatusTone(
  status: string,
): "accent" | "gain" | "warn" | "neutral" {
  switch (status) {
    case "testing":
      return "accent";
    case "promising":
      return "gain";
    case "blocked":
      return "warn";
    default:
      return "neutral";
  }
}

function workingSummary(
  arena: DashboardArena | undefined,
  loopRow: ArenaLoopRow | undefined,
): { text: string; muted: boolean; warn?: boolean } {
  if (loopRow?.blocked) {
    return {
      text: plain(loopRow.blocked, RESEARCH_LOOP_LABELS),
      muted: false,
      warn: true,
    };
  }
  if (loopRow?.enabled === false) {
    return { text: STRATEGIES.loopOff, muted: true };
  }
  const latest = arena?.candidates.reduce<DashboardCandidate | undefined>(
    (best, row) =>
      (row.explore?.updated_ms ?? 0) > (best?.explore?.updated_ms ?? 0)
        ? row
        : best,
    undefined,
  );
  if (latest?.explore) {
    const result = latest.explore;
    return {
      text: `${RESEARCH.lastScore} #${latest.id} · ${plain(result.reason ?? result.verdict ?? result.state, RESEARCH_LOOP_LABELS)}`,
      muted: false,
    };
  }
  return { text: RESEARCH.idle, muted: true };
}

function emptyArena(arena: ArenaId): DashboardArena {
  return {
    arena,
    partition: null,
    lifetime_trials: 0,
    prior_effective: 0,
    explore: {
      scored: 0,
      passed: 0,
      rejected: 0,
      invalid: 0,
      failed: 0,
      pending: 0,
      best: null,
      best_passing: null,
      trajectory: [],
    },
    candidates: [],
    families: [],
    promotion_counts: {
      forward: 0,
      eligible: 0,
      probation: 0,
      demoted: 0,
      retired: 0,
    },
    ideas: [],
  };
}

/** Full-width 5-arena live board: desktop table + mobile compact two-line cards. */
export function ArenaBoard({
  arenas,
  loopArenas,
  selected,
  onSelect,
}: {
  arenas: DashboardArena[];
  loopArenas: ArenaLoopRow[];
  selected: ArenaId;
  onSelect: (arena: ArenaId) => void;
}) {
  const byId = useMemo(
    () => new Map(arenas.map((a) => [a.arena, a])),
    [arenas],
  );
  const loopById = useMemo(
    () => new Map(loopArenas.map((a) => [a.arena, a])),
    [loopArenas],
  );

  const rows = ARENA_ORDER.map((id) => {
    const data = byId.get(id) ?? emptyArena(id);
    const loop = loopById.get(id);
    const color = arenaColor(id);
    const work = workingSummary(data, loop);
    const bestPassing = data.explore.best_passing?.sharpe ?? null;
    const bestAny = data.explore.best?.sharpe ?? null;
    const sparkValues = data.explore.trajectory.map(
      (pt) => pt.best_passing_sharpe ?? pt.sharpe,
    );
    const spent = loop?.explore_spent ?? 0;
    const quota = loop?.quota ?? 0;
    const looksUsed =
      data.partition?.looks_used ?? loop?.partition?.looks_used ?? 0;
    const lookBudget =
      data.partition?.look_budget ?? loop?.partition?.look_budget ?? 0;
    const looksReserved = data.partition?.looks_reserved ?? 0;
    const forward = data.promotion_counts.forward ?? loop?.forward ?? 0;
    const eligible = data.promotion_counts.eligible ?? loop?.eligible ?? 0;
    const probation = data.promotion_counts.probation ?? loop?.probation ?? 0;
    return {
      id,
      data,
      loop,
      color,
      work,
      bestPassing,
      bestAny,
      sparkValues,
      spent,
      quota,
      looksUsed,
      lookBudget,
      looksReserved,
      forward,
      eligible,
      probation,
    };
  });

  return (
    <Panel
      title={RESEARCH.arenaBoard}
      description={RESEARCH.arenaBoardHint}
      flush
    >
      {/* Desktop table */}
      <div className="hidden overflow-x-auto md:block">
        <table className="w-full border-collapse text-left text-dense">
          <thead>
            <tr className="border-b border-line-subtle text-caption text-text-3">
              <th className="py-2.5 pl-4 pr-3 font-medium">Arena</th>
              <th className="px-3 py-2.5 font-medium">{RESEARCH.workingOn}</th>
              <th className="px-3 py-2.5 font-medium">
                {RESEARCH.bestExplore}
              </th>
              <th className="px-3 py-2.5 text-right font-medium">
                {RESEARCH.exploreProgress}
              </th>
              <th className="px-3 py-2.5 font-medium">{RESEARCH.quota}</th>
              <th className="px-3 py-2.5 text-right font-medium">
                {RESEARCH.validateCol}
              </th>
              <th className="py-2.5 pl-3 pr-4 text-right font-medium">
                {RESEARCH.forwardCol}
              </th>
            </tr>
          </thead>
          <tbody className="divide-y divide-line-subtle">
            {rows.map((r) => {
              const active = r.id === selected;
              return (
                <tr
                  key={r.id}
                  onClick={() => onSelect(r.id)}
                  aria-selected={active}
                  className={cn(
                    "cursor-pointer transition-colors duration-[120ms]",
                    active ? "bg-accent-soft/50" : "hover:bg-raised/60",
                  )}
                >
                  <td className="whitespace-nowrap py-2.5 pl-4 pr-3">
                    <button
                      type="button"
                      aria-pressed={active}
                      onClick={(e) => {
                        e.stopPropagation();
                        onSelect(r.id);
                      }}
                      className="flex cursor-pointer items-center gap-2 text-left font-medium text-text"
                    >
                      <span
                        aria-hidden
                        className="size-2.5 shrink-0 rounded-full"
                        style={{ background: r.color }}
                      />
                      <span>{plain(r.id, ARENA_LABELS)}</span>
                    </button>
                  </td>
                  <td className="max-w-[280px] px-3 py-2.5">
                    <span
                      className={cn(
                        "block truncate",
                        r.work.warn
                          ? "text-warn"
                          : r.work.muted
                            ? "text-text-4"
                            : "text-text-2",
                      )}
                      title={r.work.text}
                    >
                      {r.work.text}
                    </span>
                  </td>
                  <td className="px-3 py-2.5">
                    <div className="flex items-center gap-2.5">
                      <span
                        className={cn(
                          "num w-11 text-right font-medium",
                          r.bestPassing != null
                            ? "text-text"
                            : r.bestAny != null
                              ? "text-text-3"
                              : "text-text-4",
                        )}
                      >
                        {fmtSharpe(r.bestPassing ?? r.bestAny)}
                      </span>
                      <StepSparkline
                        values={r.sparkValues}
                        color={r.color}
                        label={`${plain(r.id, ARENA_LABELS)} ${RESEARCH.bestExplore}`}
                        className="h-5 w-20 shrink-0"
                      />
                    </div>
                  </td>
                  <td className="num whitespace-nowrap px-3 py-2.5 text-right text-text-2">
                    <span className="text-text">
                      {count(r.data.explore.passed)}
                    </span>
                    <span className="text-text-4">
                      /{count(r.data.explore.scored)}
                    </span>
                    {r.data.explore.pending > 0 && (
                      <span className="ml-1 text-caption text-accent">
                        +{r.data.explore.pending}
                      </span>
                    )}
                  </td>
                  <td className="w-32 px-3 py-2.5">
                    <div className="space-y-1">
                      <div className="num flex justify-between text-caption text-text-3">
                        <span>{count(r.spent)}</span>
                        <span>/{count(r.quota)}</span>
                      </div>
                      <Meter
                        value={r.spent}
                        max={r.quota || null}
                        tone="accent"
                        label={`${plain(r.id, ARENA_LABELS)} ${RESEARCH.quota}`}
                      />
                    </div>
                  </td>
                  <td className="num whitespace-nowrap px-3 py-2.5 text-right text-text-2">
                    {count(r.looksUsed)}/{count(r.lookBudget)}
                    {r.looksReserved > 0 && (
                      <span className="ml-1 text-caption text-accent">
                        (+{r.looksReserved})
                      </span>
                    )}
                  </td>
                  <td className="whitespace-nowrap py-2.5 pl-3 pr-4 text-right">
                    <div className="inline-flex items-center justify-end gap-1.5">
                      <span className="num text-text">{count(r.forward)}</span>
                      {r.eligible > 0 && (
                        <Chip tone="gain">
                          {RESEARCH.eligibleCount} {count(r.eligible)}
                        </Chip>
                      )}
                      {r.probation > 0 && (
                        <Chip tone="warn">
                          {plain("probation", LINEAGE_LABELS)}{" "}
                          {count(r.probation)}
                        </Chip>
                      )}
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>

      {/* Mobile two-line selectable cards */}
      <div className="divide-y divide-line-subtle md:hidden">
        {rows.map((r) => {
          const active = r.id === selected;
          return (
            <button
              key={r.id}
              type="button"
              aria-pressed={active}
              onClick={() => onSelect(r.id)}
              className={cn(
                "block w-full cursor-pointer space-y-1.5 px-4 py-3 text-left transition-colors duration-[120ms]",
                active ? "bg-accent-soft/50" : "hover:bg-raised/60",
              )}
            >
              <div className="flex items-center gap-2">
                <span
                  aria-hidden
                  className="size-2 shrink-0 rounded-full"
                  style={{ background: r.color }}
                />
                <span className="font-medium text-text">
                  {plain(r.id, ARENA_LABELS)}
                </span>
                <span className="num ml-auto text-dense font-medium text-text">
                  {fmtSharpe(r.bestPassing ?? r.bestAny)}
                </span>
                <StepSparkline
                  values={r.sparkValues}
                  color={r.color}
                  label={`${plain(r.id, ARENA_LABELS)} ${RESEARCH.bestExplore}`}
                  className="h-5 w-16 shrink-0"
                />
              </div>
              <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-caption text-text-3">
                <span className="min-w-0 flex-1 truncate">{r.work.text}</span>
                <span className="num shrink-0">
                  {count(r.data.explore.passed)}/{count(r.data.explore.scored)}{" "}
                  · {count(r.spent)}/{count(r.quota)} · {count(r.looksUsed)}/
                  {count(r.lookBudget)} · {RESEARCH.forwardCount}{" "}
                  {count(r.forward)}
                </span>
              </div>
            </button>
          );
        })}
      </div>
    </Panel>
  );
}

function IdeaCard({
  idea,
  onOpenFile,
}: {
  idea: DashboardIdea;
  onOpenFile?: (path: string) => void;
}) {
  return (
    <li className="space-y-1.5 px-3.5 py-2.5">
      <div className="flex flex-wrap items-center gap-1.5 text-caption">
        <span className="num text-text-4">#{idea.id}</span>
        <Chip tone="neutral">{plain(idea.move, RESEARCH.moveLabels)}</Chip>
        <Chip tone={ideaStatusTone(idea.status)}>
          {plain(idea.status, RESEARCH.ideaStatusLabels)}
        </Chip>
        {idea.parent_candidate != null && (
          <span className="num text-text-3">
            {RESEARCH.parentLabel(idea.parent_candidate)}
          </span>
        )}
        {idea.max_variants != null && (
          <span className="num ml-auto text-text-4">
            {RESEARCH.maxVariants(idea.max_variants)}
          </span>
        )}
      </div>
      <p className="text-dense text-text">{idea.hypothesis}</p>
      <p className="text-caption text-text-3">
        {RESEARCH.falsifier}: {idea.falsifier}
      </p>
      {idea.note && (
        <p className="text-caption text-text-4">
          {RESEARCH.note}: {idea.note}
        </p>
      )}
      {idea.path && onOpenFile && (
        <div className="pt-0.5">
          <button
            type="button"
            onClick={() => onOpenFile(idea.path!)}
            className="inline-flex cursor-pointer items-center gap-1 text-caption text-accent hover:underline"
          >
            <FileText className="size-3" aria-hidden />
            <span>{RESEARCH.openIdeaFile}</span>
            <span className="font-mono text-text-4">({idea.path})</span>
          </button>
        </div>
      )}
    </li>
  );
}

function CandidateRow({
  candidate,
  parent,
  selected,
  onSelect,
  onOpenFile,
}: {
  candidate: DashboardCandidate;
  parent?: DashboardCandidate;
  selected: boolean;
  onSelect: () => void;
  onOpenFile?: (path: string) => void;
}) {
  const score = candidate.explore?.score;
  const parentScore = parent?.explore?.score;
  const sharpeDelta =
    score?.sharpe != null && parentScore?.sharpe != null
      ? score.sharpe - parentScore.sharpe
      : null;
  const pnlDelta =
    numeric(score?.net_pnl) !== null && numeric(parentScore?.net_pnl) !== null
      ? numeric(score?.net_pnl)! - numeric(parentScore?.net_pnl)!
      : null;
  const ddDelta =
    score?.max_drawdown_bps != null && parentScore?.max_drawdown_bps != null
      ? (score.max_drawdown_bps - parentScore.max_drawdown_bps) / 100
      : null;
  const exPassed = candidate.explore?.verdict === "pass";
  const val = candidate.validate;

  return (
    <>
      <tr
        onClick={onSelect}
        className={cn(
          "cursor-pointer transition-colors duration-[120ms]",
          selected ? "bg-accent-soft/40" : "hover:bg-raised/60",
        )}
      >
        <td className="whitespace-nowrap py-2 pl-4 pr-2">
          <div className="flex items-center gap-1.5">
            <ChevronRight
              aria-hidden
              className={cn(
                "size-3.5 text-text-4 transition-transform duration-[150ms]",
                selected && "rotate-90 text-accent",
              )}
            />
            <span className="num font-medium text-text">#{candidate.id}</span>
            {candidate.parent_id != null && (
              <span className="num text-caption text-text-4">
                ← #{candidate.parent_id}
              </span>
            )}
          </div>
        </td>
        <td className="whitespace-nowrap px-2 py-2 text-caption text-text-3">
          {candidate.family != null
            ? `F#${candidate.family}`
            : (candidate.family_hint ?? "—")}
        </td>
        <td
          className={cn(
            "num whitespace-nowrap px-2 py-2 text-right font-medium",
            exPassed ? "text-gain" : "text-text",
          )}
        >
          {fmtSharpe(score?.sharpe)}
        </td>
        <td className="num whitespace-nowrap px-2 py-2 text-right text-text-2">
          {score?.net_pnl != null ? amount(score.net_pnl) : "—"}
        </td>
        <td className="num whitespace-nowrap px-2 py-2 text-right text-text-3">
          {fmtBpsPct(score?.max_drawdown_bps)}
        </td>
        <td className="num whitespace-nowrap px-2 py-2 text-right text-text-3">
          {count(score?.trades)}
        </td>
        <td className="whitespace-nowrap px-2 py-2">
          {candidate.explore ? (
            <StatusMark
              status={
                exPassed
                  ? "ok"
                  : candidate.explore.state === "reserved" ||
                      candidate.explore.state === "running"
                    ? "pending"
                    : "fault"
              }
            >
              {plain(
                candidate.explore.verdict ?? candidate.explore.state,
                RESEARCH_LOOP_LABELS,
              )}
            </StatusMark>
          ) : (
            <span className="text-text-4">—</span>
          )}
        </td>
        <td className="whitespace-nowrap px-2 py-2">
          {val ? (
            <StatusMark
              status={
                val.passed === true
                  ? "ok"
                  : val.passed === false
                    ? "fault"
                    : "pending"
              }
            >
              {val.passed === true
                ? plain("passed", RESEARCH_LOOP_LABELS)
                : val.passed === false
                  ? plain("rejected", RESEARCH_LOOP_LABELS)
                  : plain(val.state, LINEAGE_LABELS)}
            </StatusMark>
          ) : (
            <span className="text-text-4">—</span>
          )}
        </td>
        <td className="whitespace-nowrap py-2 pl-2 pr-4 text-right">
          {candidate.promotion ? (
            <StatusMark status={promotionTone(candidate.promotion)}>
              {plain(candidate.promotion, LINEAGE_LABELS)}
            </StatusMark>
          ) : (
            <span className="text-text-4">—</span>
          )}
        </td>
      </tr>
      {selected && (
        <tr className="bg-raised/35">
          <td colSpan={9} className="px-4 py-3 text-caption">
            <div className="flex flex-wrap items-center gap-x-5 gap-y-2">
              <span className="num text-text-2">
                {candidate.parent_id != null
                  ? `#${candidate.id} ← #${candidate.parent_id}`
                  : RESEARCH.noParent}
              </span>
              {parent && (
                <span className="num text-text-3">
                  {RESEARCH.parentDelta}: {RESEARCH.sharpeCol}{" "}
                  <b className="text-text">{fmtDelta(sharpeDelta)}</b> ·{" "}
                  {RESEARCH.netPnlCol}{" "}
                  <b className="text-text">{signed(pnlDelta)}</b> ·{" "}
                  {RESEARCH.drawdownCol}{" "}
                  <b className="text-text">{fmtDelta(ddDelta, "%")}</b>
                </span>
              )}
              {candidate.source_path && (
                <span className="inline-flex items-center gap-1.5 text-text-3">
                  <span>{RESEARCH.sourceFile}:</span>
                  {onOpenFile ? (
                    <button
                      type="button"
                      onClick={() => onOpenFile(candidate.source_path)}
                      className="cursor-pointer font-mono text-accent hover:underline"
                    >
                      {candidate.source_path}
                    </button>
                  ) : (
                    <span className="font-mono text-text-2">
                      {candidate.source_path}
                    </span>
                  )}
                </span>
              )}
              {candidate.explore?.reason && (
                <span className="text-text-3">
                  {RESEARCH.exploreProgress}:{" "}
                  <span className="text-text-2">
                    {plain(candidate.explore.reason, RESEARCH_LOOP_LABELS)}
                  </span>
                </span>
              )}
              {val?.reason && (
                <span className="text-text-3">
                  {RESEARCH.validateCol}:{" "}
                  <span className="text-text-2">
                    {plain(val.reason, RESEARCH_LOOP_LABELS)}
                  </span>
                  {val.at_ms != null && (
                    <span className="num text-text-4">
                      {" "}
                      · {datetime(val.at_ms)}
                    </span>
                  )}
                </span>
              )}
              <span className="num ml-auto text-text-4">
                {datetime(candidate.frozen_ms)}
              </span>
            </div>
          </td>
        </tr>
      )}
    </>
  );
}

/** Selected-arena detail panel: partition header, trajectory + idea queue, tabbed views. */
export function ArenaDetail({
  arena,
  events,
  onOpenFile,
}: {
  arena: DashboardArena;
  events: ResearchEventRow[];
  onOpenFile?: (path: string) => void;
}) {
  const [tab, setTab] = useState<"candidates" | "families" | "activity">(
    "candidates",
  );
  const [selectedCandidateId, setSelectedCandidateId] = useState<number | null>(
    null,
  );
  const color = arenaColor(arena.arena);
  const part = arena.partition;
  const looksRemaining = part
    ? Math.max(0, part.look_budget - part.looks_used - part.looks_reserved)
    : null;
  const candidateById = useMemo(
    () => new Map(arena.candidates.map((c) => [c.id, c])),
    [arena.candidates],
  );
  const arenaEvents = useMemo(
    () => events.filter((e) => e.arena === arena.arena),
    [events, arena.arena],
  );
  const pc = arena.promotion_counts;

  return (
    <Panel
      title={
        <span className="inline-flex items-center gap-2">
          <span
            aria-hidden
            className="size-2.5 shrink-0 rounded-full"
            style={{ background: color }}
          />
          <span>{plain(arena.arena, ARENA_LABELS)}</span>
          {part && (
            <span className="num text-dense font-normal text-text-3">
              · {RESEARCH.partition} v{part.version}
            </span>
          )}
        </span>
      }
      actions={
        <div className="flex flex-wrap items-center gap-1.5 text-caption">
          <Chip tone="neutral" className="num">
            {RESEARCH.lifetimeTrials}: {count(arena.lifetime_trials)}
          </Chip>
          {part && (
            <Chip
              tone={looksRemaining === 0 ? "warn" : "neutral"}
              className="num"
            >
              {RESEARCH.looksRemaining}: {count(looksRemaining)}/
              {count(part.look_budget)}
              {part.looks_reserved > 0
                ? ` (${RESEARCH.reservedCount(part.looks_reserved)})`
                : ""}
            </Chip>
          )}
        </div>
      }
    >
      <div className="space-y-4">
        {/* Partition metadata + promotion counts strip */}
        <div className="flex flex-wrap items-center gap-x-5 gap-y-2 rounded-control border border-line-subtle bg-raised/40 px-3.5 py-2 text-caption text-text-3">
          {part ? (
            <>
              <span>
                {RESEARCH.exploreDates}:{" "}
                <span className="num text-text-2">
                  {part.explore.from} – {part.explore.to}
                </span>
              </span>
              <span className="inline-flex flex-wrap items-center gap-1.5">
                <span>{RESEARCH.validateDates}:</span>
                {part.validate.map((r) => (
                  <span
                    key={`${r.from}-${r.to}`}
                    className="num inline-flex items-center gap-1 text-text-2"
                  >
                    {r.from} – {r.to}
                    {r.historical_challenge && (
                      <Chip tone="neutral">{RESEARCH.historicalChallenge}</Chip>
                    )}
                  </span>
                ))}
              </span>
            </>
          ) : (
            <span>{RESEARCH.nothingYet}</span>
          )}
          <span className="num ml-auto flex flex-wrap items-center gap-2 text-text-2">
            <span>
              {RESEARCH.forwardCount} {count(pc.forward)}
            </span>
            <span>·</span>
            <span>
              {RESEARCH.eligibleCount} {count(pc.eligible)}
            </span>
            <span>·</span>
            <span>
              {plain("probation", LINEAGE_LABELS)} {count(pc.probation)}
            </span>
            <span>·</span>
            <span>
              {RESEARCH.demotedCount} {count(pc.demoted)}
            </span>
            <span>·</span>
            <span>
              {plain("retired", LINEAGE_LABELS)} {count(pc.retired)}
            </span>
          </span>
        </div>

        <div className="grid gap-4 lg:grid-cols-12">
          <div
            className={
              arena.ideas.length
                ? "min-w-0 space-y-2 lg:col-span-7"
                : "min-w-0 space-y-2 lg:col-span-12"
            }
          >
            <div className="flex items-baseline justify-between gap-2">
              <div className="eyebrow">{RESEARCH.trajectoryTitle}</div>
              <span className="num text-caption text-text-3">
                {arena.explore.best_passing
                  ? `${RESEARCH.bestExplore}: ${fmtSharpe(arena.explore.best_passing.sharpe)} (#${arena.explore.best_passing.candidate_id})`
                  : RESEARCH.trajectoryHint}
              </span>
            </div>
            <TrajectoryChart
              points={arena.explore.trajectory}
              color={color}
              label={`${plain(arena.arena, ARENA_LABELS)} ${RESEARCH.trajectoryTitle}`}
              selectedCandidateId={selectedCandidateId}
              onSelectCandidate={(cid) => {
                setSelectedCandidateId((prev) => (prev === cid ? null : cid));
                setTab("candidates");
              }}
              height={196}
            />
          </div>
          {arena.ideas.length > 0 && (
            <div className="min-w-0 space-y-2 lg:col-span-5">
              <div className="flex items-baseline justify-between gap-2">
                <div className="eyebrow">{RESEARCH.ideaQueue}</div>
                <span className="num text-caption text-text-4">
                  {count(arena.ideas.length)}
                </span>
              </div>
              <ul className="max-h-[260px] divide-y divide-line-subtle overflow-y-auto rounded-control border border-line-subtle">
                {arena.ideas.map((idea) => (
                  <IdeaCard key={idea.id} idea={idea} onOpenFile={onOpenFile} />
                ))}
              </ul>
            </div>
          )}
        </div>

        {/* Tabbed sub-view: Candidates / Families / Activity */}
        <div className="-mx-4 border-t border-line-subtle pt-1 min-[1440px]:-mx-5">
          <Tabs
            label={plain(arena.arena, ARENA_LABELS)}
            value={tab}
            onChange={setTab}
            items={[
              {
                value: "candidates",
                label: RESEARCH.candidatesTab,
                count: arena.candidates.length,
              },
              {
                value: "families",
                label: RESEARCH.familiesTab,
                count: arena.families.length,
              },
              {
                value: "activity",
                label: RESEARCH.activityTab,
                count: arenaEvents.length,
              },
            ]}
          >
            <TabPanel value="candidates" className="pt-2">
              {arena.candidates.length ? (
                <div className="max-h-[420px] overflow-auto">
                  <table className="w-full border-collapse text-left text-dense">
                    <thead>
                      <tr className="border-b border-line-subtle text-caption text-text-3">
                        <th className="py-2 pl-4 pr-2 font-medium">
                          {RESEARCH.candidateCol}
                        </th>
                        <th className="px-2 py-2 font-medium">
                          {RESEARCH.familyCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.sharpeCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.netPnlCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.drawdownCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.tradesCol}
                        </th>
                        <th className="px-2 py-2 font-medium">
                          {RESEARCH.exploreStatusCol}
                        </th>
                        <th className="px-2 py-2 font-medium">
                          {RESEARCH.validateStatusCol}
                        </th>
                        <th className="py-2 pl-2 pr-4 text-right font-medium">
                          {RESEARCH.promotionCol}
                        </th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-line-subtle">
                      {arena.candidates.map((c) => (
                        <CandidateRow
                          key={c.id}
                          candidate={c}
                          parent={
                            c.parent_id != null
                              ? candidateById.get(c.parent_id)
                              : undefined
                          }
                          selected={selectedCandidateId === c.id}
                          onSelect={() =>
                            setSelectedCandidateId((prev) =>
                              prev === c.id ? null : c.id,
                            )
                          }
                          onOpenFile={onOpenFile}
                        />
                      ))}
                    </tbody>
                  </table>
                </div>
              ) : (
                <Empty title={RESEARCH.noCandidates} />
              )}
            </TabPanel>

            <TabPanel value="families" className="pt-2">
              {arena.families.length ? (
                <div className="max-h-[360px] overflow-auto">
                  <table className="w-full border-collapse text-left text-dense">
                    <thead>
                      <tr className="border-b border-line-subtle text-caption text-text-3">
                        <th className="py-2 pl-4 pr-2 font-medium">
                          {RESEARCH.familyCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.scoredCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.passedCol}
                        </th>
                        <th className="px-2 py-2 text-right font-medium">
                          {RESEARCH.looksUsedCol}
                        </th>
                        <th className="py-2 pl-2 pr-4 text-right font-medium">
                          {RESEARCH.bestCandidateCol}
                        </th>
                      </tr>
                    </thead>
                    <tbody className="divide-y divide-line-subtle">
                      {arena.families.map((f) => (
                        <tr key={f.family}>
                          <td className="num py-2 pl-4 pr-2 font-medium text-text">
                            F#{f.family}
                          </td>
                          <td className="num px-2 py-2 text-right text-text-2">
                            {count(f.scored)}
                          </td>
                          <td className="num px-2 py-2 text-right text-gain">
                            {count(f.passed)}
                          </td>
                          <td className="num px-2 py-2 text-right text-text-2">
                            {count(f.looks_used)}
                          </td>
                          <td className="num py-2 pl-2 pr-4 text-right text-text-2">
                            {f.best_candidate_id != null ? (
                              <button
                                type="button"
                                onClick={() => {
                                  setSelectedCandidateId(f.best_candidate_id!);
                                  setTab("candidates");
                                }}
                                className="cursor-pointer text-accent hover:underline"
                              >
                                #{f.best_candidate_id}
                                {f.best_sharpe != null &&
                                  ` (${fmtSharpe(f.best_sharpe)})`}
                              </button>
                            ) : (
                              "—"
                            )}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              ) : (
                <Empty title={RESEARCH.noFamilies} />
              )}
            </TabPanel>

            <TabPanel value="activity" className="pt-2">
              {arenaEvents.length ? (
                <ul className="max-h-[360px] divide-y divide-line-subtle overflow-y-auto">
                  {arenaEvents.map((ev) => (
                    <li
                      key={ev.id}
                      className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2 text-dense"
                    >
                      <span className="num text-caption text-text-4">
                        {clock(ev.at_ms)}
                      </span>
                      <span className="font-medium text-text">
                        {plain(ev.event, RESEARCH.eventLabels)}
                      </span>
                      <span className="num text-caption text-text-3">
                        {plain(ev.entity_kind)} #{ev.entity_id}
                      </span>
                      {ev.reason && (
                        <span className="text-caption text-text-3">
                          · {plain(ev.reason, RESEARCH_LOOP_LABELS)}
                        </span>
                      )}
                      {ev.night && (
                        <span className="num ml-auto text-caption text-text-4">
                          {ev.night}
                        </span>
                      )}
                    </li>
                  ))}
                </ul>
              ) : (
                <Empty title={RESEARCH.noActivity} />
              )}
            </TabPanel>
          </Tabs>
        </div>
      </div>
    </Panel>
  );
}

/** Diagnostic comparisons: metadata only, never a leg's report. */
export function Comparisons({
  research,
}: {
  research: ResearchResponse | null;
}) {
  const comparisons = research?.lineage?.comparisons ?? [];
  if (!comparisons.length) return <Empty title={RESEARCH.noComparisons} />;
  return (
    <ul className="max-h-[420px] divide-y divide-line-subtle overflow-y-auto">
      {comparisons.map((c) => (
        <li key={c.task_id} className="space-y-1 px-4 py-2.5">
          <div className="flex flex-wrap items-center gap-2">
            <Chip tone="neutral" title={RESEARCH.diagnosticHint}>
              {RESEARCH.diagnostic}
            </Chip>
            <StatusMark
              status={
                c.status === "finished"
                  ? "ok"
                  : c.status === "abandoned"
                    ? "fault"
                    : "pending"
              }
            >
              {plain(c.status, LINEAGE_LABELS)}
            </StatusMark>
            <span className="num ml-auto text-caption text-text-3">
              {c.requested_by.session} · {datetime(c.submitted_ms)}
            </span>
          </div>
          <Hash value={c.task_id} />
        </li>
      ))}
    </ul>
  );
}
