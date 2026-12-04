import { Scale } from "lucide-react";
import { useMemo } from "react";
import { laneHref } from "../app/router";
import { useWorkspace } from "../app/workspace";
import type {
  ForwardShadow,
  ResearchCandidate,
  SelectionRecord,
  ShadowOutcome,
  StrategyAction,
  StrategyExecution,
  StrategyReference,
} from "../types";
import {
  amount,
  clock,
  comparisonReading,
  count,
  datetime,
  numeric,
  strategyIdentity,
  strategyReferences,
} from "../data";
import { instrumentIndex } from "../model";
import type { InstrumentRecord } from "../model";
import {
  IDENTITY_LABELS,
  REFERENCE_STRATEGY_LABELS,
  SELECTION,
  SELECTION_DECISION_LABELS,
  SHADOW_LABELS,
  STRATEGIES,
  STRATEGY_LABELS,
  instrumentName,
  laneLabel,
  plain,
  reported,
  selectionReason,
  strategyOutcome,
} from "../labels";
import { useRead, useRevision } from "../reads";
import { cn } from "../ui/cn";
import { Hash } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import {
  Chip,
  Empty,
  Facts,
  Loadable,
  Meter,
  Panel,
  StatusMark,
} from "../ui/primitives";
import type { Status } from "../ui/primitives";
import { Table } from "../ui/Table";
import { FillsTable, Signed } from "./shared";


const RUN_STATUS: Record<string, Status> = {
  ready: "ok",
  calling: "info",
  blocked: "warn",
};
const SHADOW_STATUS: Record<ForwardShadow["state"], Status> = {
  idle: "idle",
  running: "info",
  between_sessions: "pending",
  completed: "ok",
  inconclusive: "warn",
  unavailable: "fault",
};
const shadowText = (code: string | null | undefined) =>
  code && Object.hasOwn(SHADOW_LABELS, code)
    ? SHADOW_LABELS[code as keyof typeof SHADOW_LABELS]
    : plain(code);

/** What the options runner has to act on now, and why it may have nothing. */
function OptionCoverage({ run }: { run: StrategyExecution }) {
  const c = run.coverage;
  if (!c) return null;
  return (
    <div className="space-y-2">
      <StatusMark status={c.reason ? "warn" : "ok"}>
        {c.reason
          ? plain(c.reason, STRATEGY_LABELS)
          : STRATEGIES.optionsWatching(
              c.fresh_contracts ?? 0,
              c.affordable_contracts ?? 0,
            )}
      </StatusMark>
      <Facts
        columns={2}
        items={[
          { label: STRATEGIES.optionsMinutes, value: count(c.spot_minutes) },
          { label: STRATEGIES.optionsEntries, value: count(c.entries_today) },
        ]}
      />
    </div>
  );
}

function StrategyRun({ run }: { run: StrategyExecution }) {
  const s = run.strategy;
  const summary = s?.summary;
  return (
    <div className="space-y-4">
      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-2">
          <StatusMark status={RUN_STATUS[run.state ?? ""] ?? "idle"}>
            {plain(run.state, STRATEGY_LABELS)}
          </StatusMark>
          {s?.basis && (
            <Chip
              tone={s.basis === "accepted" ? "gain" : "warn"}
              title={plain(s.basis, STRATEGY_LABELS)}
            >
              {s.basis === "accepted"
                ? plain("accepted", STRATEGY_LABELS)
                : plain("fallback")}
            </Chip>
          )}
        </div>
        <p className="text-title font-medium text-text">
          {s?.name
            ? plain(s.name, REFERENCE_STRATEGY_LABELS)
            : plain(run.reason, STRATEGY_LABELS)}
        </p>
        {run.reason && s && (
          <p className="text-dense text-text-3">
            {plain(run.reason, STRATEGY_LABELS)}
          </p>
        )}
        {s?.strategy_id && (
          <span className="font-mono text-caption text-text-3">
            {s.strategy_id}
          </span>
        )}
      </div>
      {summary && (
        <div className="grid grid-cols-2 gap-px overflow-hidden rounded-control border border-line-subtle bg-line-subtle sm:grid-cols-4">
          {[
            { label: STRATEGIES.trades, value: count(summary.trades) },
            {
              label: STRATEGIES.net,
              value: <Signed value={numeric(summary.net_pnl)} />,
            },
            {
              label: STRATEGIES.winRate,
              value:
                numeric(summary.win_rate) === null
                  ? plain(null)
                  : `${(Number(summary.win_rate) * 100).toFixed(0)}%`,
            },
            {
              label: STRATEGIES.worstDrawdown,
              value: amount(summary.worst_drawdown),
            },
          ].map((c) => (
            <div key={c.label} className="bg-surface px-3 py-2.5">
              <div className="eyebrow">{c.label}</div>
              <div className="num mt-0.5 text-body font-medium text-text">
                {c.value}
              </div>
            </div>
          ))}
        </div>
      )}
      <Facts
        columns={2}
        items={[
          {
            label: STRATEGIES.author,
            value: s?.author
              ? `${laneLabel(s.author.lane ?? "")}${s.author.model ? ` · ${s.author.model}` : ""}`
              : plain(null),
          },
          {
            label: STRATEGIES.registered,
            value: datetime(s?.registered_at_ms),
          },
          { label: STRATEGIES.calls, value: count(run.calls) },
          {
            label: STRATEGIES.failures,
            value: count(run.failures),
            tone: (run.failures ?? 0) > 0 ? "loss" : undefined,
          },
          { label: STRATEGIES.skipped, value: count(run.skipped) },
          { label: STRATEGIES.lastCall, value: clock(run.last_call_at_ms) },
          {
            label: STRATEGIES.lastFailure,
            value: run.last_failure
              ? plain(run.last_failure, STRATEGY_LABELS)
              : "—",
          },
          {
            label: STRATEGIES.tapes,
            value: s?.tape_dates?.length
              ? `${s.tape_dates[0]} – ${s.tape_dates.at(-1)}`
              : plain(null),
          },
        ]}
      />
      {run.fallback?.length ? (
        <div>
          <div className="eyebrow mb-1.5" title={STRATEGIES.fallbackHint}>
            {STRATEGIES.fallbacks}
          </div>
          <ol className="flex flex-wrap gap-1.5">
            {run.fallback.map((id, i) => (
              <li key={id}>
                <Chip>
                  <span className="num text-text-4">{i + 1}</span>{" "}
                  {plain(id, REFERENCE_STRATEGY_LABELS)}
                </Chip>
              </li>
            ))}
          </ol>
        </div>
      ) : null}
    </div>
  );
}

function OutcomeColumn({
  title,
  outcome,
  tone,
}: {
  title: string;
  outcome: ShadowOutcome | null | undefined;
  tone: "accent" | "neutral";
}) {
  const refused = outcome
    ? Object.entries(outcome.outcomes ?? {})
        .filter(([k]) => k !== "filled")
        .reduce((n, [, v]) => n + v, 0)
    : null;
  return (
    <div
      className={cn(
        "min-w-0 space-y-1 px-4 py-3",
        tone === "accent" && "bg-accent-soft/40",
      )}
    >
      <div className="eyebrow">{title}</div>
      {outcome ? (
        <>
          <div className="num text-title font-medium whitespace-nowrap sm:text-figure">
            <Signed value={numeric(outcome.marked_pnl)} />
          </div>
          <div className="text-caption text-text-3">
            {SHADOW_LABELS.markedPnl}
          </div>
          <dl className="num mt-2 space-y-1 text-dense">
            {[
              [SHADOW_LABELS.fees, amount(outcome.fees)],
              [SHADOW_LABELS.fills, count(outcome.fills)],
              [SHADOW_LABELS.open, count(outcome.open_positions)],
              [SHADOW_LABELS.refusals, count(refused)],
            ].map(([k, v]) => (
              <div key={k} className="flex justify-between gap-3">
                <dt className="text-text-3">{k}</dt>
                <dd className="text-text">{v}</dd>
              </div>
            ))}
          </dl>
        </>
      ) : (
        <p className="text-dense text-text-3">{plain(null)}</p>
      )}
    </div>
  );
}

function ForwardTest({ shadow }: { shadow: ForwardShadow | null | undefined }) {
  if (!shadow) return <Empty icon={Scale} title={STRATEGIES.shadowNone} />;
  const sum = shadow.summary;
  const bps = numeric(sum?.coverage_bps);
  const failures = Object.entries(sum?.failures ?? {});
  return (
    <div className="space-y-4">
      <div className="space-y-1.5">
        <StatusMark status={SHADOW_STATUS[shadow.state] ?? "idle"}>
          {shadowText(shadow.state)}
        </StatusMark>
        {shadow.reason && (
          <p className="text-dense text-text-2">{shadowText(shadow.reason)}</p>
        )}
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-dense text-text-3">
          <span>{STRATEGIES.shadowStrategy}</span>
          <span className="font-mono text-caption text-text-2">
            {reported(shadow.strategy_id)}
          </span>
          <span>{STRATEGIES.vs}</span>
          <span className="font-mono text-caption text-text-2">
            {reported(shadow.comparator_id)}
          </span>
        </div>
      </div>
      {sum && (
        <>
          <div className="space-y-1.5">
            <div className="flex items-baseline justify-between text-dense">
              <span className="text-text-3">{SHADOW_LABELS.coverage}</span>
              <span className="num text-text">
                {count(sum.evaluated_scans)} / {count(sum.eligible_scans)}
                {bps !== null && (
                  <span className="text-text-3">
                    {" "}
                    · {STRATEGIES.coveragePct(bps)}
                  </span>
                )}
              </span>
            </div>
            <Meter
              value={numeric(sum.evaluated_scans)}
              max={numeric(sum.eligible_scans)}
              label={SHADOW_LABELS.coverage}
            />
          </div>
          <div className="grid grid-cols-2 divide-x divide-line-subtle overflow-hidden rounded-control border border-line-subtle">
            <OutcomeColumn
              title={SHADOW_LABELS.paper}
              outcome={sum.live}
              tone="neutral"
            />
            <OutcomeColumn
              title={SHADOW_LABELS.shadow}
              outcome={sum.shadow}
              tone="accent"
            />
          </div>
          <StatusMark status={sum.comparable ? "ok" : "warn"}>
            {sum.comparable
              ? SHADOW_LABELS.comparable
              : SHADOW_LABELS.insufficient}
          </StatusMark>
        </>
      )}
      <Facts
        items={[
          {
            label: SHADOW_LABELS.scheduledEnd,
            value: datetime(shadow.scheduled_end_ms),
          },
          { label: STRATEGIES.skipped, value: count(sum?.skipped_scans) },
          {
            label: SHADOW_LABELS.workerFailures,
            value: count(failures.reduce((n, [, v]) => n + v, 0)),
            tone: failures.length ? "warn" : undefined,
          },
        ]}
      />
      {failures.length > 0 && (
        <ul className="space-y-1">
          {failures.map(([k, v]) => (
            <li key={k} className="flex justify-between gap-3 text-dense">
              <StatusMark status="warn">{plain(k, STRATEGY_LABELS)}</StatusMark>
              <span className="num text-text-2">{count(v)}</span>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

const DECISION_STATUS: Record<string, Status> = {
  switch: "ok",
  keep: "info",
  stand_down: "warn",
};

/** What the comparison measured, in the owner's words, with its paired nets. */
function PairedResult({ record }: { record: SelectionRecord }) {
  const reading = comparisonReading(record);
  if (reading === "inconclusive" || reading === "rejected" || reading === "none") {
    return (
      <p className="text-dense text-text-3">
        {reading === "inconclusive"
          ? SELECTION.pairedPending
          : reading === "rejected"
            ? SELECTION.pairedRefused
            : SELECTION.pairedNone}
      </p>
    );
  }
  const comparable = record.comparable;
  const days = comparable?.common_dates ?? 0;
  const legs = [
    { title: SELECTION.incumbent, leg: comparable?.incumbent },
    { title: SELECTION.challenger, leg: comparable?.challenger },
  ];
  const costs = legs.some(
    ({ leg }) => leg?.worst_drawdown != null || leg?.fees != null,
  );
  return (
    <div className="space-y-1">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1 text-dense">
        <span className="text-text-3">{SELECTION.incumbent}</span>
        <Signed
          value={numeric(comparable?.incumbent?.net_pnl_after_costs)}
          className="text-dense"
        />
        <span className="text-text-3">{SELECTION.challenger}</span>
        <Signed
          value={numeric(comparable?.challenger?.net_pnl_after_costs)}
          className="text-dense"
        />
      </div>
      <p className="text-caption text-text-3">
        {reading === "zero" ? SELECTION.pairedZero : SELECTION.commonDates(days)}
      </p>
      {costs && (
        <dl className="num flex flex-wrap gap-x-4 gap-y-1 text-caption text-text-3">
          {legs.map(({ title, leg }) => (
            <div key={title} className="flex flex-wrap gap-x-2">
              <dt>{title}</dt>
              {leg?.worst_drawdown != null && (
                <dd>
                  {SELECTION.drawdown} {amount(leg.worst_drawdown)}
                </dd>
              )}
              {leg?.fees != null && (
                <dd>
                  {SELECTION.fees} {amount(leg.fees)}
                </dd>
              )}
            </div>
          ))}
        </dl>
      )}
    </div>
  );
}

/** One journalled selection decision: what was chosen, on what evidence, why. */
function SelectionRow({
  record,
  book,
}: {
  record: SelectionRecord;
  book: { active?: string | null; shadow?: string | null };
}) {
  const decision = record.decision?.decision ?? null;
  const identity = (id: string | null | undefined, eligible: boolean) => {
    const kind = strategyIdentity(id, book, eligible);
    return kind ? (
      <Chip title={IDENTITY_LABELS[kind]}>{IDENTITY_LABELS[kind]}</Chip>
    ) : null;
  };
  return (
    <li className="space-y-2 px-4 py-3">
      <div className="flex flex-wrap items-baseline gap-2">
        <StatusMark status={decision ? (DECISION_STATUS[decision] ?? "idle") : "idle"}>
          {decision ? (SELECTION_DECISION_LABELS[decision] ?? plain(decision)) : plain(null)}
        </StatusMark>
        {record.decision?.to && (
          <span className="font-mono text-caption text-text-2">
            {record.decision.to}
          </span>
        )}
        {record.owner_pinned && (
          <Chip tone="warn" title={SELECTION.pinned}>
            {SELECTION.pinned}
          </Chip>
        )}
        <span className="num ml-auto text-caption text-text-3">
          {SELECTION.cutoff} {clock(record.cutoff_ms ?? record.at_ms)}
        </span>
      </div>
      <p className="text-dense text-text-2">
        {selectionReason(record.decision?.reason)}
      </p>
      <dl className="flex flex-wrap items-center gap-x-4 gap-y-1 text-caption text-text-2">
        {record.incumbent && (
          <div className="flex items-center gap-2">
            <dt>{SELECTION.incumbent}</dt>
            <dd className="font-mono">{record.incumbent}</dd>
            {identity(record.incumbent, record.incumbent_eligible === true)}
          </div>
        )}
        {record.challenger && (
          <div className="flex items-center gap-2">
            <dt>{SELECTION.challenger}</dt>
            <dd className="font-mono">{record.challenger}</dd>
            {identity(record.challenger, record.decision?.to === record.challenger)}
          </div>
        )}
        {record.cash_baseline?.net_pnl_after_costs != null && (
          <div className="flex items-center gap-2">
            <dt>{SELECTION.cashBaseline}</dt>
            <dd>{amount(record.cash_baseline.net_pnl_after_costs)}</dd>
          </div>
        )}
      </dl>
      {record.decision?.awaiting?.length ? (
        <p className="text-caption text-text-3">
          {SELECTION.awaiting(record.decision.awaiting)}
        </p>
      ) : null}
      <PairedResult record={record} />
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-caption text-text-3">
        <span>
          {SELECTION.authority}: {plain(record.authority)}
        </span>
        <span>
          {SELECTION.session}: {record.session ?? plain(null)}
        </span>
        <span>
          {SELECTION.nextReview}: {record.next_review ?? plain(null)}
        </span>
        {record.turn_id && (
          <a
            className="text-accent underline decoration-line-strong underline-offset-2"
            href={laneHref("equity", record.turn_id)}
          >
            {SELECTION.turn}
          </a>
        )}
      </div>
    </li>
  );
}

function ActionsTable({
  actions,
  index,
}: {
  actions: StrategyAction[];
  index: Map<string, InstrumentRecord>;
}) {
  return (
    <Table<StrategyAction>
      caption={STRATEGIES.actions}
      rows={actions}
      rowKey={(a, i) => `${a.at_ms}-${a.index}-${i}`}
      maxHeight="max-h-[360px]"
      empty={<Empty title={STRATEGIES.noActions} />}
      columns={[
        {
          key: "at",
          header: STRATEGIES.time,
          numeric: true,
          render: (a) => clock(a.at_ms),
        },
        {
          key: "side",
          header: STRATEGIES.side,
          render: (a) => (
            <span
              className={
                a.side === "buy"
                  ? "text-gain"
                  : a.side === "sell"
                    ? "text-loss"
                    : "text-text-3"
              }
            >
              {plain(a.side)}
            </span>
          ),
        },
        {
          key: "instrument",
          header: STRATEGIES.instrument,
          render: (a) => (
            <span className="font-medium">
              {instrumentName(a.instrument_key, index)}
            </span>
          ),
        },
        {
          key: "units",
          header: STRATEGIES.units,
          numeric: true,
          render: (a) => count(a.units),
        },
        {
          key: "outcome",
          header: STRATEGIES.outcome,
          render: (a) => (
            <StatusMark
              status={
                a.outcome === "filled" || a.outcome === "exit_revised"
                  ? "ok"
                  : "warn"
              }
            >
              {strategyOutcome(a.outcome)}
            </StatusMark>
          ),
        },
      ]}
    />
  );
}

export function StrategiesPage() {
  const [state] = useWorkspace();
  const run = state.summary?.strategy_execution;
  const options = run?.options;
  // Both runners share the tables below; the instrument tells them apart.
  const newest = <T,>(rows: T[], at: (row: T) => unknown) =>
    [...rows].sort((a, b) => (Number(at(b)) || 0) - (Number(at(a)) || 0));
  const actions = newest(
    [...(run?.actions ?? []), ...(options?.actions ?? [])],
    (a) => a.at_ms,
  );
  const refusals = newest(
    [...(run?.refusals ?? []), ...(options?.refusals ?? [])],
    (r) => r.at_ms,
  );
  const fills = newest(
    [...(run?.fills ?? []), ...(options?.fills ?? [])],
    (f) => f.at,
  );
  const library = state.summary?.research_library;
  const scanRows = state.scanner?.items ?? null;
  const references = useMemo(() => strategyReferences(scanRows), [scanRows]);
  const index = useMemo(
    () =>
      instrumentIndex({ fills: state.fills?.items ?? null, scanner: scanRows }),
    [state.fills, scanRows],
  );
  // The selection record is a file read keyed on the agent revision: a
  // refresh reads the journalled decisions and never starts a turn.
  const revision = useRevision("agent");
  const selection = useRead((api) => api.selection({ limit: 20 }), revision);
  const records = selection.value?.history ?? [];
  const book = {
    active: run?.strategy?.strategy_id ?? null,
    shadow: run?.forward_shadow?.strategy_id ?? null,
  };

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="strategies" />
      </Rise>
      <Rise>
        <Panel
          fill
          title={SELECTION.title}
          description={SELECTION.titleHint}
          flush
        >
          <Loadable
            state={selection.state}
            hasValue={!!selection.value}
            rows={3}
          >
            {records.length ? (
              <ul className="divide-y divide-line-subtle">
                {records.map((record, i) => (
                  <SelectionRow
                    key={`${record.at_ms}-${record.sleeve}-${i}`}
                    record={record}
                    book={book}
                  />
                ))}
              </ul>
            ) : (
              <Empty
                title={
                  selection.value?.unavailable
                    ? SELECTION.unavailable
                    : SELECTION.noHistory
                }
              />
            )}
          </Loadable>
          {selection.value?.truncated && (
            <p className="px-4 py-2 text-caption text-text-3">
              {SELECTION.truncation}
            </p>
          )}
        </Panel>
      </Rise>
      <div className="grid gap-4 xl:grid-cols-2">
        <Rise>
          <Panel fill title={STRATEGIES.run}>
            {!run ? (
              <Empty title={STRATEGIES.notReported} />
            ) : run.enabled === false ? (
              <Empty title={STRATEGIES.off} />
            ) : (
              <StrategyRun run={run} />
            )}
          </Panel>
        </Rise>
        <Rise>
          <Panel fill title={SHADOW_LABELS.title}>
            <ForwardTest shadow={run?.forward_shadow} />
          </Panel>
        </Rise>
        {options && (options.enabled || options.reason) && (
          <Rise className="xl:col-span-2">
            <Panel fill title={STRATEGIES.optionsRun}>
              {options.enabled ? (
                <div className="space-y-4">
                  <OptionCoverage run={options} />
                  <StrategyRun run={options} />
                </div>
              ) : (
                <Empty title={plain(options.reason, STRATEGY_LABELS)} />
              )}
            </Panel>
          </Rise>
        )}
      </div>
      {run && run.enabled !== false && (
        <div className="grid gap-4 xl:grid-cols-12">
          <Rise className="xl:col-span-7">
            <Panel fill title={STRATEGIES.actions} flush>
              <ActionsTable actions={actions} index={index} />
            </Panel>
          </Rise>
          <Rise className="xl:col-span-5">
            <Panel fill title={STRATEGIES.refusals} flush>
              {refusals.length ? (
                <ul className="divide-y divide-line-subtle">
                  {refusals.map((r, i) => (
                    <li key={i} className="space-y-1 px-4 py-3">
                      <div className="flex items-baseline gap-2 text-body">
                        <span
                          className={
                            r.action?.side === "buy" ? "text-gain" : "text-loss"
                          }
                        >
                          {plain(r.action?.side)}
                        </span>
                        <span className="num">{count(r.action?.units)}</span>
                        <span className="font-medium text-text">
                          {instrumentName(r.action?.instrument_key, index)}
                        </span>
                        <span className="num ml-auto text-caption text-text-3">
                          {clock(r.at_ms)}
                        </span>
                      </div>
                      <StatusMark status="warn">
                        {strategyOutcome(r.reason)}
                      </StatusMark>
                      {r.reason_text && (
                        <p className="text-caption text-text-3">
                          {r.reason_text}
                        </p>
                      )}
                    </li>
                  ))}
                </ul>
              ) : (
                <Empty title={STRATEGIES.noRefusals} />
              )}
            </Panel>
          </Rise>
        </div>
      )}
      {run && run.enabled !== false && (
        <Rise>
          <Panel title={STRATEGIES.fills} flush>
            <FillsTable fills={fills} empty={STRATEGIES.noFills} />
          </Panel>
        </Rise>
      )}
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-12">
          <Panel fill title={STRATEGIES.library} flush>
            <Table<ResearchCandidate>
              caption={STRATEGIES.library}
              rows={library?.items ?? []}
              rowKey={(c) => c.candidate_id}
              empty={<Empty title={STRATEGIES.libraryEmpty} />}
              columns={[
                {
                  key: "hyp",
                  header: STRATEGIES.hypothesis,
                  className:
                    "min-w-[240px] max-w-[520px] whitespace-normal py-2",
                  render: (c) => (
                    <div>
                      <div className="text-text">
                        {c.hypothesis ?? plain(null)}
                      </div>
                      <div className="mt-0.5 font-mono text-caption text-text-3">
                        {c.candidate_id}
                      </div>
                    </div>
                  ),
                },
                {
                  key: "state",
                  header: STRATEGIES.state,
                  render: (c) => plain(c.state),
                },
                {
                  key: "evidence",
                  header: STRATEGIES.evidence,
                  hideBelow: "md",
                  render: (c) => plain(c.scientific_state),
                },
                {
                  key: "session",
                  header: STRATEGIES.session,
                  numeric: true,
                  hideBelow: "lg",
                  render: (c) => c.session ?? "—",
                },
                {
                  key: "source",
                  header: STRATEGIES.source,
                  hideBelow: "lg",
                  render: (c) => <Hash value={c.source_sha256} />,
                },
                {
                  key: "result",
                  header: STRATEGIES.result,
                  hideBelow: "lg",
                  render: (c) =>
                    c.result_sha256 ? (
                      <Hash value={c.result_sha256} />
                    ) : (
                      <span className="text-text-4">—</span>
                    ),
                },
              ]}
            />
            {library?.truncated && (
              <p className="px-4 py-2 text-caption text-text-3">
                {STRATEGIES.libraryTruncated}
              </p>
            )}
          </Panel>
        </Rise>
        <Rise className="xl:col-span-12">
          <Panel fill title={STRATEGIES.references} flush>
            <Table<StrategyReference>
              caption={STRATEGIES.references}
              rows={references}
              rowKey={(r) => r.key}
              empty={<Empty title={STRATEGIES.referencesEmpty} />}
              columns={[
                {
                  key: "spec",
                  header: STRATEGIES.spec,
                  render: (r) => (
                    <span className="text-text">
                      {plain(
                        String(r.strategy_spec_id ?? "").replaceAll("-", "_"),
                        REFERENCE_STRATEGY_LABELS,
                      )}
                      {r.strategy_spec_version != null && (
                        <span className="text-text-3">
                          {" "}
                          v{r.strategy_spec_version}
                        </span>
                      )}
                    </span>
                  ),
                },
                {
                  key: "scan",
                  header: STRATEGIES.scan,
                  hideBelow: "sm",
                  render: (r) => (
                    <span className="font-mono text-caption text-text-2">
                      {r.strategy_scan_id ?? "—"}
                    </span>
                  ),
                },
                {
                  key: "score",
                  header: STRATEGIES.score,
                  numeric: true,
                  render: (r) =>
                    r.strategy_score != null
                      ? Number(r.strategy_score).toFixed(2)
                      : r.scores.length
                        ? STRATEGIES.scoresVary
                        : "—",
                },
                {
                  key: "n",
                  header: STRATEGIES.instruments,
                  numeric: true,
                  render: (r) => count(r.instruments.length),
                },
              ]}
            />
          </Panel>
        </Rise>
      </div>
    </Stagger>
  );
}
