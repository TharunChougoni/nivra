import { useMemo } from "react";
import { useWorkspace } from "../../app/workspace";
import { laneHref } from "../../app/router";
import { MODEL_LANES, journalCoverage, laneStats } from "../../model";
import { LABELS, LANES, laneLabel, plain } from "../../labels";
import { BarList, LaneTimeline } from "../../charts/small";
import { PageHeader } from "../../ui/PageHeader";
import { Rise, Stagger } from "../../ui/motion";
import { Empty, Loadable, Panel } from "../../ui/primitives";
import { LaneCard, LiveNow, TurnRow } from "./parts";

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
  const coverage = journalCoverage(agent);
  const recent = turns.slice(0, 39);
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
              <LaneCard key={s.lane} stats={s} />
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
            <ul className="grid max-h-[640px] overflow-y-auto sm:grid-cols-2 xl:grid-cols-3 [&>li]:border-b [&>li]:border-line-subtle">
              {recent.map((t) => (
                <TurnRow
                  key={t.turn_id}
                  turn={t}
                  showLane
                  href={laneHref(t.lane, t.turn_id)}
                />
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
