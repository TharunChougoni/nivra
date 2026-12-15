import {
  Figures,
  Counts,
  Returns,
  paths,
  Attention,
  useDeskData,
} from "./Sleeve";
import { colour } from "./Progress";
import { moneyText, stages } from "../labels";
import type { Desk } from "../types";
import { HoldingChart, SleeveCurve } from "./SleeveCharts";
import { ArrowRight } from "lucide-react";
import { useMemo } from "react";
import { useWorkspace } from "../app/workspace";
import { useRead, useRevision } from "../reads";
import { hrefFor } from "../app/router";
import {
  amount,
  clock,
  count,
  duration,
  finance,
  numeric,
  percentPoints,
  signed,
  tone,
  usd,
} from "../data";
import { equityStats, instrumentIndex, laneStats } from "../model";
import {
  CHART_TEXT,
  OVERVIEW,
  RISK_MODE_LABELS,
  SLEEVE_TEXT,
  STRATEGY_LABELS,
  instrumentName,
  laneLabel,
  latchSleeve,
  riskLatchLabel,
  deskLabel,
  RISK_TEXT,
  plain,
  selectionReason,
  sleeveLabel,
  turnOutcome,
  writerLabel,
} from "../labels";
import { fromMarketOpen, isCheckpoint } from "../series";
import { TimeChart } from "../charts/TimeChart";
import { LaneTimeline } from "../charts/small";
import { Tween } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import {
  Chip,
  Empty,
  Loadable,
  Meter,
  Panel,
  Stat,
  StatusMark,
  signTone,
} from "../ui/primitives";
import { PositionsTable, RiskPanel, Signed, compactInr, price } from "./shared";

function PanelLink({ href, children }: { href: string; children: string }) {
  return (
    <a
      href={href}
      className="inline-flex items-center gap-1 rounded-control px-2 py-1 text-dense text-text-3 transition-colors duration-[120ms] hover:bg-raised hover:text-text-2"
    >
      {children}
      <ArrowRight aria-hidden className="size-3.5" />
    </a>
  );
}

export function OverviewPage() {
  const [state, app] = useWorkspace();
  const record = app.record();
  const current = record?.current === true;
  const f = finance(record);
  const capital = numeric(record?.capital);
  const equity = f.equity;
  const vsCapital =
    equity !== null && capital !== null ? equity - capital : null;
  const series = current ? state.series.equity : [];
  const stats = useMemo(() => equityStats(series), [series]);
  const session = record?.id?.date;
  const plotted = useMemo(
    () => fromMarketOpen(series, session),
    [series, session],
  );
  const plottedStats = useMemo(() => equityStats(plotted), [plotted]);
  // The latest recorded checkpoint says whether its equity used older marks.
  const latest = series.findLast(isCheckpoint);
  const marksStale = latest?.marksStale === true;
  const staleMarks = latest?.staleMarkCount ?? 0;
  const lanes = useMemo(
    () => laneStats(state.agent?.turns, state.agent?.usage),
    [state.agent],
  );
  const spend = lanes.every((l) => l.cost_usd === null)
    ? null
    : lanes.reduce((sum, l) => sum + (l.cost_usd ?? 0), 0);
  const index = useMemo(
    () =>
      instrumentIndex({
        positions: f.positions,
        fills: state.fills?.items ?? null,
        scanner: state.scanner?.items ?? null,
      }),
    [f.positions, state.fills, state.scanner],
  );
  const sleeves = state.portfolio?.sleeves ?? state.summary?.sleeves ?? null;
  const { stats: performance, versions } = useDeskData();
  // Every page measures today from the session's fixed opening, net of
  // the capital moved in or out since.
  const dayNet =
    current &&
    sleeves?.length &&
    sleeves.every(
      (s) => numeric(s.opening_equity) !== null && numeric(s.equity) !== null,
    )
      ? sleeves.reduce(
          (n, s) =>
            n +
            Number(s.equity) -
            Number(s.opening_equity) -
            (numeric(s.day_transfers) ?? 0),
          0,
        )
      : stats.dayNet;
  const strategy = state.summary?.strategy_execution;
  // The last selection decision per sleeve, read from the record file and the
  // trigger journal. A refresh reads them and starts no turn.
  const selectionRevision = useRevision("agent");
  const selection = useRead(
    (api) => api.selection({ limit: 1 }),
    selectionRevision,
  );
  const latestDecision = (sleeve: string) =>
    selection.value?.latest?.find((row) => row.sleeve === sleeve) ?? null;
  const watchName = state.watch ? instrumentName(state.watch, index) : null;
  const priceState = state.series.priceState;

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader
          route="overview"
          meta={current ? undefined : OVERVIEW.archived}
        />
      </Rise>

      <Rise>
        <section
          aria-label={OVERVIEW.equity}
          className="grid grid-cols-2 gap-px overflow-hidden rounded-panel border border-line bg-line-subtle md:grid-cols-3 xl:grid-cols-[1.6fr_repeat(5,minmax(0,1fr))]"
        >
          <div className="col-span-2 bg-surface p-4 md:col-span-3 xl:col-span-1 min-[1440px]:p-5">
            <Stat
              size="hero"
              label={OVERVIEW.equity}
              hint={marksStale ? OVERVIEW.staleValuationHint : undefined}
              value={<Tween value={equity} format={amount} />}
              sub={
                vsCapital === null ? (
                  plain(null)
                ) : (
                  <>
                    <Signed value={vsCapital} /> {OVERVIEW.vsCapital}{" "}
                    {amount(capital)}
                  </>
                )
              }
            />
          </div>
          <Stat
            className="bg-surface p-4 min-[1440px]:p-5"
            size="title"
            label={moneyText.today}
            hint={OVERVIEW.todayHint}
            value={<Tween value={dayNet} format={signed} />}
            tone={signTone(tone(dayNet))}
            sub={stats.last ? clock(stats.last.at) : plain(null)}
          />
          <Stat
            className="bg-surface p-4 min-[1440px]:p-5"
            size="title"
            label={moneyText.since}
            value={<Tween value={vsCapital} format={signed} />}
            sub={`${OVERVIEW.exposure} ${compactInr(f.gross)}`}
          />
          <Stat
            className="bg-surface p-4 min-[1440px]:p-5"
            size="title"
            label={OVERVIEW.fees}
            value={amount(f.fees)}
            sub={`${count(record?.portfolio?.fills_count ?? record?.fills ?? state.summary?.counts?.fills)} ${OVERVIEW.fills}`}
          />
          <Stat
            className="bg-surface p-4 min-[1440px]:p-5"
            size="title"
            label={OVERVIEW.drawdown}
            hint={OVERVIEW.drawdownHint}
            value={percentPoints(stats.maxDrawdownPct)}
            tone={stats.maxDrawdownPct ? "loss" : "neutral"}
            sub={stats.troughAt ? clock(stats.troughAt) : plain(null)}
          />
          <Stat
            className="col-span-2 bg-surface p-4 xl:col-span-1 min-[1440px]:p-5"
            size="title"
            label={OVERVIEW.spend}
            hint={OVERVIEW.spendHint}
            value={usd(spend)}
            sub={`${count(lanes.reduce((n, l) => n + l.turns, 0))} ${OVERVIEW.turns}`}
          />
        </section>
      </Rise>

      {current && (
        <div className="grid gap-4 xl:grid-cols-12">
          <Rise className="xl:col-span-8">
            <Returns points={plotted} sleeves={sleeves ?? []} fill />
          </Rise>
          <Rise className="xl:col-span-4">
            <Attention stacked />
          </Rise>
        </div>
      )}
      {current && (
        <Rise>
          <Panel title={OVERVIEW.sleeves} flush>
            {sleeves?.length ? (
              <ul className="grid divide-y divide-line-subtle xl:grid-cols-3 xl:divide-x xl:divide-y-0">
                {sleeves.map((s) => {
                  const cap = numeric(s.capital),
                    eq = numeric(s.equity),
                    pnl = numeric(s.pnl),
                    decision = latestDecision(s.sleeve);
                  const desk = selection.value?.desk?.find(
                    (row) => row.sleeve === s.sleeve,
                  );
                  const id = s.sleeve as Desk,
                    rows = versions.filter((v) => v.sleeve === id);
                  const entries = s.entries;
                  const writers = entries?.writers ?? [];
                  const standingDown = entries?.status === "standing_down";
                  const risk = s.risk;
                  const mode = risk?.mode;
                  const latchNames = (risk?.latches ?? []).some(
                    (latch) => latchSleeve(latch) === s.sleeve,
                  );
                  const evidence = s.evidence;
                  return (
                    <li
                      key={s.sleeve}
                      aria-label={sleeveLabel(s.sleeve)}
                      className="min-w-0 space-y-2 px-4 py-3"
                    >
                      <div className="flex items-baseline justify-between gap-3">
                        <span className="text-body font-medium text-text">
                          <a
                            className="text-title"
                            style={{ color: colour(id) }}
                            href={"#/" + paths[id]}
                          >
                            {sleeveLabel(s.sleeve)} ↗
                          </a>
                        </span>
                        <span className="text-caption text-text-3">
                          {moneyText.since}{" "}
                          <Signed value={pnl} className="text-dense" />
                        </span>
                      </div>
                      <Meter
                        value={cap}
                        max={capital}
                        tone="neutral"
                        label={`${sleeveLabel(s.sleeve)} ${OVERVIEW.sleeveCapital}`}
                      />
                      <div className="num flex justify-between gap-3 text-caption text-text-3">
                        <span className="truncate">
                          {OVERVIEW.sleeveEquity} {compactInr(eq)} ·{" "}
                          {count(s.open_positions)}{" "}
                          {OVERVIEW.sleeveOpen.toLowerCase()}
                        </span>
                        <span className="shrink-0">
                          {OVERVIEW.sleeveShare(cap, capital)}
                        </span>
                      </div>
                      <SleeveCurve
                        series={plotted}
                        sleeve={s.sleeve}
                        capital={cap}
                      />
                      <Figures
                        compact
                        s={s}
                        p={performance.find((p) => p.sleeve === id)}
                      />
                      <Counts rows={rows} />
                      <div className="flex flex-wrap gap-1">
                        <Chip tone={risk?.latches?.length ? "warn" : "neutral"}>
                          {risk?.latches?.length
                            ? moneyText.active
                            : moneyText.clear}
                        </Chip>
                        {writers.map((w) => (
                          <Chip key={w.id}>
                            {w.basis === "fallback"
                              ? moneyText.fallback
                              : stages[
                                  rows.find((v) => v.version === w.id)?.stage ??
                                    "running"
                                ]}
                          </Chip>
                        ))}
                      </div>
                      {entries && (
                        <p className="text-caption text-text-2">
                          <span className="text-text-3">
                            {SLEEVE_TEXT.entries}:{" "}
                          </span>
                          {standingDown ? (
                            <span className="text-warn">
                              {SLEEVE_TEXT.standingDown} —{" "}
                              {plain(entries.reason)}
                            </span>
                          ) : (
                            writers.map(writerLabel).join(" · ")
                          )}
                        </p>
                      )}
                      {standingDown && writers.length > 0 && (
                        <p className="text-caption text-text-2">
                          {writers.map(writerLabel).join(" · ")}
                        </p>
                      )}
                      {entries?.assignment && (
                        <p className="text-caption text-text-3">
                          {SLEEVE_TEXT.assignment(
                            entries.assignment.writer,
                            entries.assignment.generation,
                          )}
                        </p>
                      )}
                      <div className="flex flex-wrap gap-x-3 gap-y-1 text-caption text-text-3">
                        {mode && (
                          <span>
                            {SLEEVE_TEXT.risk} {plain(mode, RISK_MODE_LABELS)}
                            {latchNames && ` · ${SLEEVE_TEXT.riskNamesSleeve}`}
                          </span>
                        )}
                        {numeric(s.exposure) !== null && (
                          <span>
                            {SLEEVE_TEXT.exposure}{" "}
                            {compactInr(numeric(s.exposure))}
                          </span>
                        )}
                        {evidence &&
                          (evidence.open_positions ? (
                            <span>
                              {SLEEVE_TEXT.marks}:{" "}
                              {SLEEVE_TEXT.markAge(
                                duration(evidence.oldest_mark_age_ms),
                              )}
                              {evidence.stale_marks
                                ? ` · ${SLEEVE_TEXT.stale(evidence.stale_marks)}`
                                : ""}
                            </span>
                          ) : (
                            <span>
                              {SLEEVE_TEXT.marks}: {SLEEVE_TEXT.noMarks}
                            </span>
                          ))}
                      </div>
                      {risk?.latches?.map((latch) => (
                        <p
                          className="text-caption text-warn"
                          key={riskLatchLabel(latch)}
                        >
                          {latch.scope === "book" && `${SLEEVE_TEXT.book} · `}
                          {riskLatchLabel(latch)} ·{" "}
                          {RISK_TEXT.latchDetail(
                            amount(numeric(latch.loss)),
                            amount(numeric(latch.limit)),
                          )}
                        </p>
                      ))}
                      <p className="text-caption text-text-2">
                        {SLEEVE_TEXT.desk}: {deskLabel(desk)}
                        {desk?.at_ms && ` · ${clock(desk.at_ms)}`}
                      </p>
                      {s.inherited_positions ? (
                        <p className="text-caption text-warn">
                          {SLEEVE_TEXT.inherited(s.inherited_positions)}
                        </p>
                      ) : null}
                      {decision?.decision?.reason && (
                        <p
                          className="text-caption text-text-3"
                          title={OVERVIEW.lastDecisionHint}
                        >
                          {OVERVIEW.lastDecision}:{" "}
                          {selectionReason(decision.decision.reason)}
                        </p>
                      )}
                      {f.positions
                        .filter((p) => p.sleeve === s.sleeve)
                        .map((p) => (
                          <HoldingChart
                            key={`${p.instrument?.key}-${p.opening_fill?.at}`}
                            position={p}
                          />
                        ))}
                    </li>
                  );
                })}
              </ul>
            ) : (
              <Empty title={plain(null)} />
            )}
          </Panel>
        </Rise>
      )}

      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-8">
          <Panel
            fill
            bodyClassName="flex flex-col"
            title={OVERVIEW.equityChart}
            actions={
              <>
                {marksStale && (
                  <Chip tone="warn" title={OVERVIEW.staleValuationHint}>
                    {CHART_TEXT.staleValuation}
                  </Chip>
                )}
                {capital !== null && (
                  <span className="text-caption text-text-3 max-sm:hidden">
                    {CHART_TEXT.baseline}
                  </span>
                )}
              </>
            }
          >
            <TimeChart
              points={plotted}
              label={OVERVIEW.equityChart}
              summary={`${OVERVIEW.equitySummary(
                plottedStats.count,
                clock(plottedStats.first?.at),
                clock(plottedStats.last?.at),
              )}${marksStale ? ` ${OVERVIEW.staleValuation(staleMarks)}` : ""}`}
              format={compactInr}
              baseline={capital}
              height={260}
              stretch
              loading={
                state.series.equityState === "loading" ||
                state.series.equityState === "idle"
              }
              empty={
                <Empty title={current ? CHART_TEXT.empty : OVERVIEW.archived} />
              }
            />
          </Panel>
        </Rise>
        <Rise className="space-y-4 xl:col-span-4">
          <Panel
            title={OVERVIEW.strategy}
            actions={
              <PanelLink href={hrefFor("strategies")}>
                {OVERVIEW.strategyLink}
              </PanelLink>
            }
          >
            {strategy ? (
              <div className="space-y-2">
                <StatusMark
                  status={
                    strategy.state === "ready"
                      ? "ok"
                      : strategy.state === "blocked"
                        ? "warn"
                        : "info"
                  }
                >
                  {plain(strategy.state, STRATEGY_LABELS)}
                </StatusMark>
                <p className="text-body text-text">
                  {strategy.strategy?.name ??
                    plain(strategy.reason, STRATEGY_LABELS)}
                </p>
                {strategy.strategy?.basis && (
                  <Chip
                    tone={
                      strategy.strategy.basis === "accepted" ? "gain" : "warn"
                    }
                  >
                    {
                      plain(strategy.strategy.basis, STRATEGY_LABELS).split(
                        ":",
                      )[0]
                    }
                  </Chip>
                )}
              </div>
            ) : (
              <p className="text-dense text-text-3">{OVERVIEW.noStrategy}</p>
            )}
          </Panel>
          <RiskPanel risk={state.summary?.risk} />
        </Rise>
      </div>

      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-12">
          <Panel fill title={OVERVIEW.positions} flush>
            <Loadable
              state={current ? state.portfolioState : "ready"}
              hasValue={f.positionsKnown}
            >
              <PositionsTable
                positions={f.positions}
                empty={OVERVIEW.noPositions}
              />
            </Loadable>
          </Panel>
        </Rise>
      </div>

      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-6">
          <Panel
            title={watchName ?? OVERVIEW.priceChart}
            eyebrow={OVERVIEW.priceChart}
            actions={
              state.quotes[state.watch] && (
                <span className="num text-title text-text">
                  {price(state.quotes[state.watch].price)}
                </span>
              )
            }
          >
            <TimeChart
              points={current ? state.series.price : []}
              label={OVERVIEW.priceChart}
              summary={OVERVIEW.priceSummary(
                watchName ?? "",
                state.series.price.length,
              )}
              format={(v) => price(v)}
              color={2}
              height={200}
              fill={false}
              loading={priceState === "loading"}
              empty={<Empty title={OVERVIEW.priceEmpty} />}
            />
            <p className="mt-2 text-caption text-text-3">
              {OVERVIEW.priceNote}
              {(state.series.priceCoverage?.gap_count ?? 0) > 0 &&
                ` ${CHART_TEXT.gap}`}
            </p>
          </Panel>
        </Rise>
        <Rise className="xl:col-span-6">
          <Panel
            title={OVERVIEW.lanes}
            actions={
              <PanelLink href={hrefFor("lanes")}>
                {OVERVIEW.lanesLink}
              </PanelLink>
            }
          >
            <Loadable state={state.agentState} hasValue={!!state.agent}>
              <div className="space-y-4">
                <LaneTimeline
                  turns={state.agent?.turns ?? []}
                  label={OVERVIEW.lanes}
                  laneLabel={laneLabel}
                />
                <ul className="divide-y divide-line-subtle">
                  {lanes.map((l) => (
                    <li
                      key={l.lane}
                      className="grid grid-cols-[88px_minmax(0,1fr)_auto] items-baseline gap-3 py-2 text-dense"
                    >
                      <span className="font-medium text-text-2">
                        {laneLabel(l.lane)}
                      </span>
                      <span className="truncate text-text-3">
                        {l.last ? turnOutcome(l.last) : plain(null)}
                      </span>
                      <span className="num text-right text-text-3">
                        {count(l.turns)} {OVERVIEW.turns}
                        {l.failed > 0 && (
                          <span className="text-loss">
                            {" · "}
                            {l.failed} {OVERVIEW.failed}
                          </span>
                        )}
                        {" · "}
                        {usd(l.cost_usd)}
                      </span>
                    </li>
                  ))}
                </ul>
              </div>
            </Loadable>
          </Panel>
        </Rise>
      </div>
    </Stagger>
  );
}
