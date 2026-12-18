import { useMemo, useState } from "react";
import { useWorkspace } from "../app/workspace";
import { useRead, useRevision } from "../reads";
import {
  ARENA_LABELS,
  LINEAGE_LABELS,
  RESEARCH,
  RESEARCH_LOOP_LABELS,
  STRATEGIES,
  desks,
  stages,
  progressText as t,
  versionName,
  plain,
} from "../labels";
import { amount, count, percentPoints } from "../data";
import { ARENA_ORDER } from "../types";
import type {
  ArenaId,
  DashboardArenaTrajectory,
  DashboardTrajectoryPoint,
  Desk,
  Stage,
  Score,
  Version,
  ResearchNight,
  LoadState,
} from "../types";
import { TrajectoryChart, arenaColor } from "../charts/small";
import { cn } from "../ui/cn";
import { PageHeader } from "../ui/PageHeader";
import { Chip, Meter, Panel, StatusMark } from "../ui/primitives";

export const deskIds = Object.keys(desks) as Desk[];
export const series: Record<Desk, import("../charts/theme").SeriesIndex> = {
  options: 4,
  cash_intraday: 1,
  cash_swing: 3,
};
export const colour = (d: Desk) => "var(--c-series-" + series[d] + ")";
export const statusText = (s: LoadState) =>
  s === "error" || s === "unavailable"
    ? t.error
    : s === "loading"
      ? t.loading
      : t.empty;
export function heat(n: number, max: number) {
  return n === 0
    ? "var(--c-raised)"
    : `color-mix(in oklch, var(--c-${n > 0 ? "gain" : "loss"}) ${12 + Math.min(1, Math.abs(n) / (max || 1)) * 40}%, var(--c-surface))`;
}
export function Identity({ v }: { v: Version }) {
  return (
    <span
      className="inline-flex flex-wrap items-center gap-1"
      title={plain(v.reason)}
    >
      <span style={{ color: colour(v.sleeve) }}>
        {versionName(v.version)} {v.slot && plain(v.slot)}
      </span>
      {v.pinned && <Chip tone="accent">{t.pin}</Chip>}
      {v.disabled && <Chip tone="warn">{t.disabled}</Chip>}
    </span>
  );
}
export const closest = (rows: Version[]) =>
  rows
    .filter((v) => v.stage === "candidate" && !v.disabled)
    .sort(
      (a, b) =>
        a.required_sessions -
        a.clean_sessions -
        (b.required_sessions - b.clean_sessions),
    );

/** Compact summary of one research night across the 5 arenas (used on Overview/Sleeve). */
export function Funnel({
  night: n,
  running,
}: {
  night: ResearchNight;
  running?: number;
}) {
  const arenaRows = ARENA_ORDER.map((id) => {
    const row = n.arenas?.find((a) => a.arena === id);
    const val = row ? row.explore_spent : (n.explore?.[id] ?? 0);
    return { id, label: plain(id, ARENA_LABELS), val, color: arenaColor(id) };
  });
  return (
    <div className="space-y-2">
      <div className="flex items-center justify-between gap-2">
        <span className="eyebrow">{n.night}</span>
        {n.plan_state && (
          <Chip tone={n.plan_state === "written" ? "gain" : "warn"}>
            {plain(n.plan_state, RESEARCH_LOOP_LABELS)}
          </Chip>
        )}
      </div>
      <div className="flex justify-between border-b border-line-subtle pb-1">
        <span className="text-text-2">{t.turns}</span>
        <b className="num">{count(n.goal_turns)}</b>
      </div>
      {arenaRows.map((row) => (
        <div
          className="flex items-center justify-between border-b border-line-subtle pb-1"
          key={row.id}
        >
          <span className="inline-flex items-center gap-2 text-text-2">
            <span
              aria-hidden
              className="size-2 rounded-full"
              style={{ background: row.color }}
            />
            {row.label}
          </span>
          <b className="num">{count(row.val)}</b>
        </div>
      ))}
      {running != null && (
        <div className="flex justify-between border-b border-line-subtle pb-1">
          <span className="text-text-2">{stages.running}</span>
          <b className="num">{count(running)}</b>
        </div>
      )}
      {n.blocking_reason && (
        <p className="text-caption text-warn">
          {t.block} · {plain(n.blocking_reason, RESEARCH_LOOP_LABELS)}
        </p>
      )}
    </div>
  );
}

const PROMOTION_STATES = [
  "forward",
  "eligible",
  "probation",
  "demoted",
  "retired",
] as const;

function flattenArenaHistory(traj: DashboardArenaTrajectory | undefined): {
  points: DashboardTrajectoryPoint[];
  markers: { index: number; label: string }[];
  latestVersion: number | null;
  bestPassing: number | null;
  scored: number;
  passed: number;
  looksUsed: number;
  lookBudget: number;
} {
  if (!traj || !traj.partitions.length) {
    return {
      points: [],
      markers: [],
      latestVersion: null,
      bestPassing: null,
      scored: 0,
      passed: 0,
      looksUsed: 0,
      lookBudget: 0,
    };
  }
  const points: DashboardTrajectoryPoint[] = [];
  const markers: { index: number; label: string }[] = [];
  let scored = 0;
  let passed = 0;
  let bestPassing: number | null = null;
  for (const part of traj.partitions) {
    scored += part.scored;
    passed += part.passed;
    if (part.points.length > 0) {
      markers.push({
        index: points.length,
        label: `v${part.partition_version}`,
      });
      for (const pt of part.points) {
        points.push(pt);
        if (
          typeof pt.best_passing_sharpe === "number" &&
          Number.isFinite(pt.best_passing_sharpe)
        ) {
          bestPassing =
            bestPassing === null
              ? pt.best_passing_sharpe
              : Math.max(bestPassing, pt.best_passing_sharpe);
        }
      }
    }
  }
  const latest = traj.partitions[traj.partitions.length - 1];
  return {
    points,
    markers,
    latestVersion: latest?.partition_version ?? null,
    bestPassing,
    scored,
    passed,
    looksUsed: latest?.looks_used ?? 0,
    lookBudget: latest?.look_budget ?? 0,
  };
}

function NightDetail({ night }: { night: ResearchNight }) {
  const plan = night.plan;
  const planState = plan?.plan_state ?? night.plan_state;
  const arenas = night.arenas ?? [];
  return (
    <div className="space-y-3">
      <div className="flex flex-wrap items-center gap-2">
        <span className="num font-medium text-text">{night.night}</span>
        {planState ? (
          <Chip
            tone={
              planState === "written"
                ? "gain"
                : planState === "plan_model_unavailable" ||
                    planState === "plan_turn_failed"
                  ? "warn"
                  : "neutral"
            }
          >
            {t.plan}: {plain(planState, RESEARCH_LOOP_LABELS)}
          </Chip>
        ) : (
          <Chip tone="neutral">{STRATEGIES.nightPlanNone}</Chip>
        )}
        <Chip tone="neutral" className="num">
          {t.turns}: {count(night.goal_turns)}
        </Chip>
        {plan &&
          (plan.idea_ids.length > 0 ||
            plan.refused.length > 0 ||
            plan.replans > 0) && (
            <>
              <Chip tone="neutral" className="num">
                {RESEARCH.admittedIdeas}: {count(plan.idea_ids.length)}
              </Chip>
              {plan.refused.length > 0 && (
                <Chip tone="warn" className="num">
                  {RESEARCH.refusedIdeas}: {count(plan.refused.length)}
                </Chip>
              )}
              {plan.replans > 0 && (
                <Chip tone="neutral" className="num">
                  {STRATEGIES.replans}: {count(plan.replans)}
                </Chip>
              )}
            </>
          )}
      </div>
      {night.blocking_reason && (
        <p className="text-dense text-warn">
          {t.block} · {plain(night.blocking_reason, RESEARCH_LOOP_LABELS)}
        </p>
      )}
      {plan && plan.refused.length > 0 && (
        <div className="flex flex-wrap gap-1.5 text-caption">
          {plan.refused.map((r, i) => (
            <Chip key={`${r.arena}-${r.reason}-${i}`} tone="warn">
              {plain(r.arena, ARENA_LABELS)} ·{" "}
              {plain(r.reason, RESEARCH_LOOP_LABELS)}
            </Chip>
          ))}
        </div>
      )}
      {arenas.length > 0 && (
        <div className="overflow-x-auto">
          <table className="w-full border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-line-subtle text-text-3">
                <th className="py-1.5 pr-2 font-medium">Arena</th>
                <th className="px-2 py-1.5 text-right font-medium">
                  {RESEARCH.quota}
                </th>
                <th className="px-2 py-1.5 text-right font-medium">
                  {RESEARCH.scoredCol}
                </th>
                <th className="px-2 py-1.5 text-right font-medium">
                  {RESEARCH.explorePassed}
                </th>
                <th className="px-2 py-1.5 text-right font-medium">
                  {RESEARCH.valQueued}
                </th>
                <th className="px-2 py-1.5 text-right font-medium">
                  {RESEARCH.valLooked}
                </th>
                <th className="px-2 py-1.5 text-right font-medium">
                  {RESEARCH.promotedForward}
                </th>
                <th className="py-1.5 pl-2 font-medium">{RESEARCH.status}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-line-subtle">
              {ARENA_ORDER.map((id) => {
                const row = arenas.find((a) => a.arena === id);
                if (!row) return null;
                return (
                  <tr key={id}>
                    <td className="whitespace-nowrap py-1.5 pr-2 font-medium text-text">
                      <span
                        aria-hidden
                        className="mr-1.5 inline-block size-2 rounded-full"
                        style={{ background: arenaColor(id) }}
                      />
                      {plain(id, ARENA_LABELS)}
                    </td>
                    <td className="num px-2 py-1.5 text-right text-text-2">
                      {count(row.explore_spent)}/{count(row.quota)}
                    </td>
                    <td className="num px-2 py-1.5 text-right text-text-2">
                      {count(row.explore_scored)}
                    </td>
                    <td className="num px-2 py-1.5 text-right text-gain">
                      {count(row.explore_passed)}
                    </td>
                    <td className="num px-2 py-1.5 text-right text-text-3">
                      {count(row.validation_queued)}
                    </td>
                    <td className="num px-2 py-1.5 text-right text-text-3">
                      {count(row.validation_looked)}
                    </td>
                    <td className="num px-2 py-1.5 text-right text-text-2">
                      {count(row.promoted_forward)}
                    </td>
                    <td className="py-1.5 pl-2">
                      {row.blocked ? (
                        <span className="text-warn">
                          {plain(row.blocked, RESEARCH_LOOP_LABELS)}
                        </span>
                      ) : (
                        <span className="text-text-4">—</span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </div>
  );
}

export function ProgressPage() {
  const [state] = useWorkspace();
  const revision = `${useRevision("research")}|${useRevision("agent")}`;
  const p = useRead((a) => a.progress(), revision);
  const q = useRead((a) => a.qualification(), revision);
  const nights = p.value?.nights ?? [];
  const trajectories = p.value?.trajectories ?? [];
  const forwardTests = p.value?.forward_tests ?? [];
  const loopArenas = state.summary?.research_loop?.arenas ?? [];
  const [selectedNightKey, setSelectedNightKey] = useState<string | null>(null);

  const selectedNight = useMemo(
    () => nights.find((d) => d.night === selectedNightKey) ?? nights[0] ?? null,
    [nights, selectedNightKey],
  );

  const maxBar = Math.max(
    1,
    ...nights.map((d) => {
      if (d.arenas?.length) {
        return d.arenas.reduce((sum, a) => sum + (a.explore_spent || 0), 0);
      }
      return d.backtests.total;
    }),
  );

  const minSessionsByArena = useMemo(() => {
    const map = new Map<string, number>();
    for (const row of loopArenas) {
      if (row.min_forward_sessions != null) {
        map.set(row.arena, row.min_forward_sessions);
      }
    }
    return map;
  }, [loopArenas]);

  const liveForward = useMemo(
    () =>
      forwardTests.filter(
        (f) =>
          f.state === "forward" ||
          f.state === "eligible" ||
          f.state === "probation",
      ),
    [forwardTests],
  );

  return (
    <div className="space-y-4">
      <PageHeader route="progress" />

      {/* 1. 14-night activity stacked bar + selected night plan & breakdown */}
      <div className="grid gap-4 xl:grid-cols-12">
        <Panel
          title={t.history}
          description={RESEARCH.selectNightHint}
          className="xl:col-span-6"
        >
          <div className="flex flex-wrap gap-3 text-caption">
            {ARENA_ORDER.map((id) => (
              <span
                key={id}
                className="inline-flex items-center gap-1.5 text-text-2"
              >
                <span
                  aria-hidden
                  className="size-2 rounded-full"
                  style={{ background: arenaColor(id) }}
                />
                {plain(id, ARENA_LABELS)}
              </span>
            ))}
          </div>
          {nights.length ? (
            <div className="mt-4 flex gap-2 overflow-x-auto pb-1">
              {[...nights].reverse().map((d) => {
                const isSelected = selectedNight?.night === d.night;
                const total = d.arenas?.length
                  ? d.arenas.reduce((s, a) => s + (a.explore_spent || 0), 0)
                  : d.backtests.total;
                const promoted =
                  d.arenas?.reduce(
                    (s, a) => s + (a.promoted_forward || 0),
                    0,
                  ) ?? 0;
                return (
                  <button
                    key={d.night}
                    type="button"
                    aria-pressed={isSelected}
                    onClick={() => setSelectedNightKey(d.night)}
                    className={cn(
                      "min-w-10 flex-1 cursor-pointer rounded-control p-1 text-center text-caption num transition-colors duration-[120ms]",
                      isSelected
                        ? "bg-accent-soft/60 ring-1 ring-accent-line"
                        : "hover:bg-raised/70",
                    )}
                  >
                    <div className="flex h-40 flex-col-reverse overflow-hidden rounded-chip bg-raised">
                      {ARENA_ORDER.map((id) => {
                        const row = d.arenas?.find((a) => a.arena === id);
                        const v = row
                          ? row.explore_spent
                          : (d.explore?.[id] ?? 0);
                        if (!v) return null;
                        return (
                          <div
                            key={id}
                            title={`${plain(id, ARENA_LABELS)} · ${v}`}
                            style={{
                              height: `${(v * 100) / maxBar}%`,
                              background: arenaColor(id),
                            }}
                          />
                        );
                      })}
                    </div>
                    <div className="mt-1.5 text-text-2">{count(total)}</div>
                    {promoted > 0 && (
                      <div className="text-gain">+{promoted}</div>
                    )}
                    <div className="text-text-4">{d.night.slice(5)}</div>
                  </button>
                );
              })}
            </div>
          ) : (
            <p className="mt-4 text-dense text-text-3">{statusText(p.state)}</p>
          )}
        </Panel>

        <Panel
          title={RESEARCH.nightBreakdown}
          eyebrow={selectedNight?.night}
          className="xl:col-span-6"
        >
          {selectedNight ? (
            <NightDetail night={selectedNight} />
          ) : (
            <p className="text-dense text-text-3">{statusText(p.state)}</p>
          )}
        </Panel>
      </div>

      {/* 2. 5-arena trajectories across partitions */}
      <Panel
        title={RESEARCH.trajectories}
        description={RESEARCH.trajectoriesHint}
      >
        <div className="grid gap-3 md:grid-cols-2 xl:grid-cols-5">
          {ARENA_ORDER.map((id: ArenaId) => {
            const traj = trajectories.find((x) => x.arena === id);
            const flat = flattenArenaHistory(traj);
            const color = arenaColor(id);
            return (
              <div
                key={id}
                className="flex flex-col gap-2 rounded-control border border-line-subtle bg-raised/30 p-3"
              >
                <div className="flex items-center justify-between gap-2">
                  <span className="inline-flex items-center gap-1.5 text-dense font-medium text-text">
                    <span
                      aria-hidden
                      className="size-2 shrink-0 rounded-full"
                      style={{ background: color }}
                    />
                    <span className="truncate">{plain(id, ARENA_LABELS)}</span>
                  </span>
                  {flat.latestVersion != null && (
                    <span className="num text-caption text-text-4">
                      v{flat.latestVersion}
                    </span>
                  )}
                </div>
                <TrajectoryChart
                  points={flat.points}
                  markers={flat.markers}
                  color={color}
                  label={`${plain(id, ARENA_LABELS)} ${RESEARCH.trajectories}`}
                  height={118}
                  compact
                />
                <div className="num flex items-center justify-between text-caption text-text-3">
                  <span>
                    {flat.bestPassing != null
                      ? `Best ${flat.bestPassing.toFixed(2)}`
                      : "—"}
                  </span>
                  <span>
                    {count(flat.passed)}/{count(flat.scored)} ·{" "}
                    {count(flat.looksUsed)}/{count(flat.lookBudget)}
                  </span>
                </div>
              </div>
            );
          })}
        </div>
      </Panel>

      {/* 3. Forward tests & 5-arena promotion matrix */}
      <Panel title={RESEARCH.forwardBoard}>
        <div className="space-y-5">
          <div className="overflow-x-auto">
            <table className="desk-grid">
              <thead>
                <tr>
                  <th>Arena</th>
                  {PROMOTION_STATES.map((st) => (
                    <th key={st}>{plain(st, LINEAGE_LABELS)}</th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {ARENA_ORDER.map((id) => {
                  const mine = forwardTests.filter((f) => f.arena === id);
                  const fallbackRows = (q.value?.rows ?? []).filter((v) => {
                    const arenaKey = v.slot
                      ? `${v.sleeve}:${v.slot}`
                      : v.sleeve;
                    return arenaKey === id;
                  });
                  return (
                    <tr key={id}>
                      <th className="whitespace-nowrap">
                        <span
                          aria-hidden
                          className="mr-1.5 inline-block size-2 rounded-full"
                          style={{ background: arenaColor(id) }}
                        />
                        {plain(id, ARENA_LABELS)}
                      </th>
                      {PROMOTION_STATES.map((st) => {
                        const items = mine.filter((f) => f.state === st);
                        const countValue =
                          forwardTests.length > 0
                            ? items.length
                            : fallbackRows.filter((v) =>
                                st === "forward"
                                  ? v.stage === "candidate"
                                  : v.stage === st,
                              ).length;
                        return (
                          <td key={st}>
                            <b className="num">
                              {p.value || q.value ? countValue : "—"}
                            </b>
                            {items.map((item) => (
                              <div
                                key={item.candidate_id}
                                className="mt-1 rounded-control bg-raised px-2 py-1 text-caption text-text-2"
                                title={plain(item.reason, RESEARCH_LOOP_LABELS)}
                              >
                                <span className="font-mono">
                                  {versionName(item.strategy_id)}
                                </span>
                                <span className="num ml-1.5 text-text-4">
                                  ({item.sessions}d)
                                </span>
                              </div>
                            ))}
                          </td>
                        );
                      })}
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>

          {liveForward.length > 0 && (
            <div className="overflow-x-auto">
              <table className="desk-grid">
                <thead>
                  <tr>
                    <th>Arena</th>
                    <th>{t.version}</th>
                    <th>{RESEARCH.status}</th>
                    <th>{RESEARCH.forwardSessions}</th>
                    <th>{t.trades}</th>
                    <th>{t.net}</th>
                    <th>{t.drawdown}</th>
                  </tr>
                </thead>
                <tbody>
                  {liveForward.map((f) => {
                    const required =
                      minSessionsByArena.get(f.arena) ??
                      (f.arena.startsWith("options:") ? 30 : 20);
                    return (
                      <tr key={f.candidate_id}>
                        <td className="whitespace-nowrap">
                          <span
                            aria-hidden
                            className="mr-1.5 inline-block size-2 rounded-full"
                            style={{ background: arenaColor(f.arena) }}
                          />
                          {plain(f.arena, ARENA_LABELS)}
                        </td>
                        <td className="font-mono text-caption text-text">
                          {versionName(f.strategy_id)}
                        </td>
                        <td>
                          <div className="inline-flex items-center gap-1.5">
                            <StatusMark
                              status={
                                f.state === "eligible"
                                  ? "ok"
                                  : f.state === "probation"
                                    ? "warn"
                                    : "info"
                              }
                            >
                              {plain(f.state, LINEAGE_LABELS)}
                            </StatusMark>
                            {f.statistically_confirmed && (
                              <Chip tone="gain">{RESEARCH.confirmed}</Chip>
                            )}
                          </div>
                        </td>
                        <td className="w-40">
                          <div className="space-y-1">
                            <div className="num text-caption text-text-2">
                              {count(f.sessions)} / {count(required)}
                            </div>
                            <Meter
                              value={f.sessions}
                              max={required}
                              tone={f.sessions >= required ? "gain" : "accent"}
                              label={`${versionName(f.strategy_id)} ${RESEARCH.forwardSessions}`}
                            />
                          </div>
                        </td>
                        <td className="num">{count(f.trades)}</td>
                        <td className="num">{amount(f.forward_net)}</td>
                        <td className="num">
                          {f.worst_drawdown_bps != null
                            ? percentPoints(f.worst_drawdown_bps / 100)
                            : "—"}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </Panel>
    </div>
  );
}

/** Whether `date` came before the scoreboard first scored `v`. */
function before(v: Version, date: string) {
  return v.first_session == null || date < v.first_session;
}
/** What a scoreboard cell says, for its tooltip and its accessible name. */
function cellText(v: Version, date: string, s?: Score) {
  if (s?.inconclusive) return plain(s.inconclusive);
  if (s) return amount(s.net_pnl);
  return before(v, date) ? t.notYet : t.missing;
}

function detail(s: Score) {
  return [
    [t.net, amount(s.net_pnl)],
    [t.trades, s.trades],
    [t.drawdown, percentPoints(s.drawdown_bps / 100)],
    [t.actions, s.actions],
    [t.refusals, s.refusals],
    [t.failures, s.failures],
    [t.tags, s.regime_tags.map((v) => plain(v)).join(" · ") || "—"],
  ];
}
export function ScoreboardPage() {
  const [filters, set] = useState({
    sleeve: "",
    stage: "",
    sessions: "12",
    cursor: "",
  });
  const [pick, select] = useState<{ v: Version; date: string; s?: Score }>();
  const researchRev = useRevision("research");
  const agentRev = useRevision("agent");
  const result = useRead(
      (a) => a.scoreboard(filters),
      JSON.stringify(filters) + researchRev + agentRev,
    ),
    b = result.value;
  const max = Math.max(
    1,
    ...(b?.rows ?? []).flatMap((v) =>
      v.scores.map((s) => Math.abs(+s.net_pnl)),
    ),
  );
  const update = (key: string, value: string) => {
    select(undefined);
    set({ ...filters, cursor: "", [key]: value });
  };
  return (
    <div className="space-y-4">
      <PageHeader
        route="scoreboard"
        actions={
          <>
            {(["sleeve", "stage", "sessions"] as const).map((k) => (
              <select
                key={k}
                className="desk-filter"
                aria-label={
                  k === "sessions" ? t.sessions : k === "stage" ? t.any : t.all
                }
                value={filters[k]}
                onChange={(e) => update(k, e.target.value)}
              >
                {Object.entries(
                  k === "sleeve"
                    ? { "": t.all, ...desks }
                    : k === "stage"
                      ? { "": t.any, ...stages }
                      : { 12: 12, 20: 20 },
                ).map(([v, l]) => (
                  <option key={v} value={v}>
                    {l}
                  </option>
                ))}
              </select>
            ))}
          </>
        }
      />
      <Panel
        title={"? " + t.unknown + " · × " + t.breach + " · — " + t.missing}
        actions={
          <>
            <button
              className="desk-filter"
              disabled={!filters.cursor}
              onClick={() =>
                update("cursor", String(Math.max(0, +filters.cursor - 30)))
              }
            >
              {t.prev}
            </button>
            <button
              className="desk-filter"
              disabled={!b?.next}
              onClick={() => update("cursor", b?.next ?? "")}
            >
              {t.next}
            </button>
          </>
        }
      >
        {b?.rows.length ? (
          <div className="overflow-auto">
            <table className="desk-grid">
              <thead>
                <tr>
                  <th>{t.version}</th>
                  {b.sessions.map((d) => (
                    <th key={d}>{d.slice(5)}</th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {b.rows.map((v) => (
                  <tr key={v.sleeve + v.version + v.slot}>
                    <th className="sticky left-0 bg-surface">
                      <div>
                        {desks[v.sleeve]} · <Chip>{stages[v.stage]}</Chip>
                      </div>
                      <Identity v={v} />
                    </th>
                    {b.sessions.map((date) => {
                      const s = v.scores.find((x) => x.session === date);
                      const title = cellText(v, date, s);
                      return (
                        <td key={date}>
                          <button
                            aria-pressed={pick?.date === date && pick.v === v}
                            aria-label={date + " · " + title}
                            title={title}
                            onClick={() => select({ v, date, s })}
                            style={{
                              background:
                                s && !s.inconclusive
                                  ? heat(+s.net_pnl, max)
                                  : undefined,
                            }}
                          >
                            {!s
                              ? before(v, date)
                                ? ""
                                : "—"
                              : s.inconclusive
                                ? "?"
                                : s.breach
                                  ? "×"
                                  : count(s.net_pnl)}
                          </button>
                        </td>
                      );
                    })}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          statusText(result.state)
        )}
      </Panel>
      {pick && (
        <Panel title={<Identity v={pick.v} />} eyebrow={pick.date}>
          {!pick.s ? (
            cellText(pick.v, pick.date)
          ) : (
            <>
              {pick.s.inconclusive
                ? plain(pick.s.inconclusive)
                : pick.s.breach
                  ? t.breach
                  : null}
              <div className="flex flex-wrap gap-6">
                {detail(pick.s).map(([k, v]) => (
                  <div key={k}>
                    <div className="eyebrow">{k}</div>
                    {v}
                  </div>
                ))}
              </div>
            </>
          )}
        </Panel>
      )}
    </div>
  );
}
