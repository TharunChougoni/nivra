import { FlaskConical, Scale } from "lucide-react";
import { useMemo } from "react";
import { useWorkspace } from "../app/workspace";
import type {
  ForwardShadow,
  ResearchCandidate,
  ResearchLoopStatus,
  ShadowOutcome,
  StrategyAction,
  StrategyExecution,
  StrategyReference,
} from "../types";
import {
  amount,
  clock,
  count,
  datetime,
  numeric,
  strategyReferences,
  usd,
} from "../data";
import { instrumentIndex } from "../model";
import type { InstrumentRecord } from "../model";
import {
  REFERENCE_STRATEGY_LABELS,
  RESEARCH_LOOP_LABELS,
  SHADOW_LABELS,
  STRATEGIES,
  STRATEGY_LABELS,
  instrumentName,
  laneLabel,
  plain,
  reported,
  strategyOutcome,
} from "../labels";
import { cn } from "../ui/cn";
import { Hash } from "../ui/controls";
import { PageHeader } from "../ui/PageHeader";
import { Rise, Stagger } from "../ui/motion";
import { Chip, Empty, Facts, Meter, Panel, StatusMark } from "../ui/primitives";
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
          {s?.name ?? plain(run.reason, STRATEGY_LABELS)}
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

function Budget({
  label,
  left,
  of,
  format = count,
}: {
  label: string;
  left?: number | null;
  of?: number | null;
  format?: (v: unknown) => string;
}) {
  const l = numeric(left),
    o = numeric(of);
  return (
    <div className="space-y-1.5">
      <div className="flex justify-between text-dense">
        <span className="text-text-3">{label}</span>
        <span className="num text-text">
          {l === null ? plain(null) : format(l)}
          {o !== null && <span className="text-text-3"> / {format(o)}</span>}
        </span>
      </div>
      <Meter
        value={l}
        max={o}
        tone={l !== null && o !== null && l / o < 0.2 ? "warn" : "accent"}
        label={label}
      />
    </div>
  );
}

function ResearchLoop({
  loop,
}: {
  loop: ResearchLoopStatus | null | undefined;
}) {
  if (!loop) return <Empty icon={FlaskConical} title={STRATEGIES.loopNone} />;
  if (loop.enabled === false)
    return <Empty icon={FlaskConical} title={STRATEGIES.loopOff} />;
  const b = loop.budget,
    c = loop.campaign,
    latest = loop.latest;
  return (
    <div className="grid gap-6 lg:grid-cols-3">
      <div className="space-y-3">
        <StatusMark
          status={
            loop.state === "failed" ? "fault" : loop.reason ? "pending" : "info"
          }
        >
          {plain(loop.state, RESEARCH_LOOP_LABELS)}
        </StatusMark>
        {loop.reason && (
          <p className="text-body text-text-2">
            {plain(loop.reason, RESEARCH_LOOP_LABELS)}
          </p>
        )}
        <Facts
          items={[
            {
              label: STRATEGIES.tape,
              value: `${plain(loop.tape_state, RESEARCH_LOOP_LABELS)}${loop.tape_session ? ` · ${loop.tape_session}` : ""}`,
            },
            { label: STRATEGIES.lastStep, value: datetime(loop.last_step_ms) },
            { label: STRATEGIES.nextStep, value: datetime(loop.next_step_ms) },
            { label: STRATEGIES.incumbents, value: count(loop.incumbents) },
          ]}
        />
      </div>
      <div className="space-y-3">
        <div className="eyebrow">{STRATEGIES.budget}</div>
        <Budget
          label={STRATEGIES.ideas}
          left={b?.variants_left}
          of={b?.variants}
        />
        <Budget label={STRATEGIES.turns} left={b?.turns_left} of={b?.turns} />
        <Budget
          label={STRATEGIES.spend}
          left={b?.usd_left}
          of={b?.usd}
          format={usd}
        />
        <div className="flex justify-between text-dense">
          <span className="text-text-3">{STRATEGIES.modelCalls}</span>
          <span className="num text-text">{count(b?.calls_left)}</span>
        </div>
        {c && (
          <>
            <div className="eyebrow pt-2">
              {STRATEGIES.campaign} ·{" "}
              <span className="normal-case">{c.name ?? plain(null)}</span>
            </div>
            <Budget
              label={STRATEGIES.trials}
              left={c.trials_used}
              of={c.trial_cap}
            />
            <div className="flex justify-between text-dense">
              <span className="text-text-3">{STRATEGIES.window}</span>
              <span className="num text-text">
                {c.development_from ?? "—"} – {c.development_to ?? "—"}
              </span>
            </div>
          </>
        )}
      </div>
      <div className="space-y-2">
        <div className="eyebrow">{STRATEGIES.latest}</div>
        {latest ? (
          <>
            <div className="flex flex-wrap items-center gap-2">
              <span className="num text-dense text-text-3">
                #{latest.ordinal ?? latest.experiment_id}
              </span>
              <StatusMark
                status={
                  latest.verdict === "keep"
                    ? "ok"
                    : latest.verdict === "reject"
                      ? "fault"
                      : "pending"
                }
              >
                {plain(latest.verdict ?? latest.status, RESEARCH_LOOP_LABELS)}
              </StatusMark>
              <Signed
                value={numeric(latest.net_pnl)}
                className="ml-auto text-dense"
              />
            </div>
            {latest.idea?.hypothesis && (
              <p className="text-body text-text">{latest.idea.hypothesis}</p>
            )}
            {latest.idea?.family && (
              <p className="text-caption text-text-3">
                {STRATEGIES.family}:{" "}
                {plain(latest.idea.family, REFERENCE_STRATEGY_LABELS)}
              </p>
            )}
            {latest.reason && (
              <p className="text-dense text-text-2">{latest.reason}</p>
            )}
          </>
        ) : (
          <p className="text-dense text-text-3">{plain(null)}</p>
        )}
      </div>
    </div>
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
  const loop = state.summary?.research_loop;
  const library = state.summary?.research_library;
  const scanRows = state.scanner?.items ?? null;
  const references = useMemo(() => strategyReferences(scanRows), [scanRows]);
  const index = useMemo(
    () =>
      instrumentIndex({ fills: state.fills?.items ?? null, scanner: scanRows }),
    [state.fills, scanRows],
  );

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="strategies" />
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
      </div>
      {run && run.enabled !== false && (
        <div className="grid gap-4 xl:grid-cols-12">
          <Rise className="xl:col-span-7">
            <Panel fill title={STRATEGIES.actions} flush>
              <ActionsTable actions={run.actions ?? []} index={index} />
            </Panel>
          </Rise>
          <Rise className="xl:col-span-5">
            <Panel fill title={STRATEGIES.refusals} flush>
              {run.refusals?.length ? (
                <ul className="divide-y divide-line-subtle">
                  {run.refusals.map((r, i) => (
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
            <FillsTable fills={run.fills ?? []} empty={STRATEGIES.noFills} />
          </Panel>
        </Rise>
      )}
      <Rise>
        <Panel title={STRATEGIES.loop}>
          <ResearchLoop loop={loop} />
        </Panel>
      </Rise>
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
