import { useMemo } from "react";
import { useWorkspace } from "../../app/workspace";
import { laneHref } from "../../app/router";
import { useRead, useRevision } from "../../reads";
import {
  LANE_ORDER,
  MODEL_LANES,
  journalCoverage,
  laneStats,
} from "../../model";
import type {
  AgentTurn,
  HealthResponse,
  LaneBudget,
  TurnScope,
} from "../../types";
import { LABELS, LANES, laneLabel, plain } from "../../labels";
import { BarList, LaneTimeline } from "../../charts/small";
import { PageHeader } from "../../ui/PageHeader";
import { Rise, Stagger } from "../../ui/motion";
import { Empty, Loadable, Panel } from "../../ui/primitives";
import { LaneCard, LiveNow, TurnRow, laneBudgetText } from "./parts";

function scopeGroup(scope?: TurnScope | null): {
  key: string;
  name: string | null;
} {
  switch (scope?.kind) {
    case "book":
      return { key: `book:${scope.session}`, name: LANES.book(scope.session) };
    case "campaign":
      return {
        key: `campaign:${scope.campaign_id}`,
        name: LANES.campaign(scope.campaign_id),
      };
    case "review":
      return {
        key: `review:${scope.review_id}`,
        name: LANES.review(scope.session),
      };
    default:
      return { key: "", name: null };
  }
}

function scopedTurns(turns: AgentTurn[]) {
  const scopes = new Map<string, { name: string | null; turns: AgentTurn[] }>();
  for (const turn of turns) {
    const { key, name } = scopeGroup(turn.scope);
    const group = scopes.get(key) ?? { name, turns: [] };
    group.turns.push(turn);
    scopes.set(key, group);
  }
  return [...scopes.entries()];
}

/** The lanes overview. A lane's conversation opens in the full-height reader. */
export function LanesPage() {
  const [state] = useWorkspace();
  const agent = state.agent;
  // Every lane that ran is model activity the owner should see; research keeps
  // its own page for the loop, budget and record.
  const turns = useMemo(() => agent?.turns ?? [], [agent]);
  const stats = useMemo(
    () =>
      laneStats(turns, agent?.usage).filter(
        (s) => MODEL_LANES.includes(s.lane) || s.turns > 0,
      ),
    [turns, agent],
  );
  // Today's roles: each lane's readiness and daily budget, read from health.
  // A dashboard with no controller state reports no roles, and a budget then
  // reads "Not reported" rather than being invented.
  const rolesRead = useRead<HealthResponse>(
    (api) => api.health(),
    useRevision("health"),
  );
  const roles = rolesRead.value?.readiness?.models?.roles ?? [];
  const budgetOf = (lane: string): LaneBudget | undefined =>
    roles.find((role) => role.role === lane);
  const coverage = journalCoverage(agent);
  const recent = turns.slice(0, 39);
  // The recent turns grouped by the role that made them, in lane order.
  const groups = useMemo(() => {
    const byLane = new Map<string, AgentTurn[]>();
    for (const turn of recent) {
      const list = byLane.get(turn.lane) ?? [];
      list.push(turn);
      byLane.set(turn.lane, list);
    }
    return [...byLane.entries()].sort((a, b) => {
      const left = LANE_ORDER.indexOf(a[0]),
        right = LANE_ORDER.indexOf(b[0]);
      return (
        (left < 0 ? LANE_ORDER.length : left) -
          (right < 0 ? LANE_ORDER.length : right) || a[0].localeCompare(b[0])
      );
    });
  }, [recent]);
  const triggers = Object.entries(agent?.triggers ?? {})
    .sort((a, b) => b[1] - a[1])
    .map(([key, value]) => ({
      key,
      label: plain(key, LABELS),
      value,
      tone: key.includes("escalated")
        ? ("accent" as const)
        : ("neutral" as const),
    }));

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="lanes" meta={LANES.executionNote} />
      </Rise>
      <Rise>
        <LiveNow />
      </Rise>
      <Rise>
        <Loadable state={state.agentState} hasValue={!!agent} rows={3}>
          <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
            {stats.map((s) => (
              <LaneCard key={s.lane} stats={s} budget={budgetOf(s.lane)} />
            ))}
          </div>
          {coverage.label && (
            <p className="mt-2 text-caption text-text-3">
              {LANES.journalTruncated} {coverage.label}
            </p>
          )}
        </Loadable>
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-8">
          <Panel fill title={LANES.timeline}>
            {turns.length ? (
              <LaneTimeline
                turns={turns}
                label={LANES.timeline}
                laneLabel={laneLabel}
              />
            ) : (
              <Empty title={LANES.noTurns} />
            )}
          </Panel>
        </Rise>
        <Rise className="xl:col-span-4">
          <Panel fill title={LANES.triggers}>
            <BarList
              rows={triggers}
              label={LANES.triggers}
              empty={<Empty title={LANES.noTriggers} />}
            />
          </Panel>
        </Rise>
      </div>
      <Rise>
        <Panel title={LANES.recent} description={LANES.recentHint} flush>
          {recent.length ? (
            <ul className="grid max-h-[640px] overflow-y-auto sm:grid-cols-2 xl:grid-cols-3">
              {groups.map(([lane, rows]) => (
                <li key={lane} className="border-b border-line-subtle">
                  <p className="sticky top-0 z-[1] flex items-baseline justify-between gap-2 bg-surface px-4 py-2 text-caption">
                    <span className="font-medium text-text-2">
                      {laneLabel(lane)}
                    </span>
                    <span className="num truncate text-text-3">
                      {LANES.budgetLeft}: {laneBudgetText(budgetOf(lane))}
                    </span>
                  </p>
                  {scopedTurns(rows).map(([key, group]) => (
                    <div key={key}>
                      {group.name && (
                        <p className="px-4 pt-2 text-caption text-text-3">
                          {group.name}
                        </p>
                      )}
                      <ul className="[&>li]:border-b [&>li]:border-line-subtle">
                        {group.turns.map((t) => (
                          <TurnRow
                            key={t.turn_id}
                            turn={t}
                            href={laneHref(t.lane, t.turn_id)}
                          />
                        ))}
                      </ul>
                    </div>
                  ))}
                </li>
              ))}
            </ul>
          ) : (
            <Empty title={LANES.noTurns} />
          )}
        </Panel>
      </Rise>
    </Stagger>
  );
}
