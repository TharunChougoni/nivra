import { FlaskConical } from "lucide-react";
import type { ResearchExperiment, ResearchLoopStatus, ResearchNight } from "../../types";
import { count, datetime, numeric, usd } from "../../data";
import {
  REFERENCE_STRATEGY_LABELS,
  RESEARCH_LOOP_LABELS,
  STRATEGIES,
  plain,
} from "../../labels";
import { Empty, Facts, Meter, StatusMark, type Status } from "../../ui/primitives";
import { Signed } from "../shared";

export function experimentOutcome(
  exp: Pick<ResearchExperiment, "status" | "verdict">,
): { status: Status; label: string } {
  const outcome = exp.verdict ?? exp.status;
  const status: Status =
    outcome === "keep"
      ? "ok"
      : outcome === "reject" ||
          outcome === "failed" ||
          outcome === "invalid" ||
          outcome === "abandoned"
        ? "fault"
        : "pending";
  return {
    status,
    label: plain(outcome, RESEARCH_LOOP_LABELS),
  };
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

function reasonDetail(detail: {
  months?: number;
  missing?: string[];
  extra?: string[];
}): string | null {
  const parts = [
    detail.missing?.length ? STRATEGIES.missingDays(detail.missing) : null,
    detail.extra?.length ? STRATEGIES.extraDays(detail.extra) : null,
    detail.months != null && detail.months !== 11
      ? STRATEGIES.monthsCovered(detail.months)
      : null,
  ];
  const text = parts.filter((part): part is string => part !== null);
  return text.length ? text.join(" · ") : null;
}

/** One research night's funnel, from research turns to the library. */
function Night({ night }: { night: ResearchNight }) {
  const b = night.backtests,
    r = night.runnable;
  return (
    <div className="space-y-2">
      <div className="eyebrow pt-2">{STRATEGIES.night(night.night)}</div>
      {night.goal_turns > 0 && !night.progressed && (
        <StatusMark status="fault">{STRATEGIES.noProgress}</StatusMark>
      )}
      <Facts
        items={[
          {
            label: STRATEGIES.nightPlan,
            value: night.plan_state
              ? plain(night.plan_state, RESEARCH_LOOP_LABELS)
              : STRATEGIES.nightPlanNone,
          },
          { label: STRATEGIES.goalTurns, value: count(night.goal_turns) },
          {
            label: STRATEGIES.backtestsLabel,
            value: STRATEGIES.backtests(b.bars, b.quote_replay, b.minute, b.option),
          },
          { label: STRATEGIES.verdicts, value: count(night.verdicts) },
          { label: STRATEGIES.registrations, value: count(night.registrations) },
          {
            label: STRATEGIES.runnableLabel,
            value: r ? STRATEGIES.runnable(r.cash_intraday, r.options, r.cash_swing) : plain(null),
          },
          {
            label: STRATEGIES.blocker,
            value: night.blocking_reason
              ? plain(night.blocking_reason, RESEARCH_LOOP_LABELS)
              : STRATEGIES.blockerNone,
          },
        ]}
      />
    </div>
  );
}

/** The research loop: its step, today's budget, campaign and latest experiment. */
export function ResearchLoop({
  loop,
}: {
  loop: ResearchLoopStatus | null | undefined;
}) {
  if (!loop) return <Empty icon={FlaskConical} title={STRATEGIES.loopNone} />;
  if (loop.enabled === false)
    return <Empty icon={FlaskConical} title={STRATEGIES.loopOff} />;
  const b = loop.budget,
    c = loop.campaign,
    latest = loop.latest,
    latestOutcome = latest ? experimentOutcome(latest) : null;
  const detail = loop.reason_detail ? reasonDetail(loop.reason_detail) : null;
  const delay = loop.close_delay_minutes ?? 0;
  const waitingForDelay = loop.reason === "waiting_for_close_delay";
  const night = loop.funnel?.tonight ?? loop.funnel?.previous?.[0];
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
        {detail && <p className="text-dense text-text-3">{detail}</p>}
        {waitingForDelay && delay > 0 && (
          <p className="text-dense text-text-3">
            {STRATEGIES.loopAfterClose(delay)}
          </p>
        )}
        <Facts
          items={[
            {
              label: STRATEGIES.tape,
              value: `${plain(loop.tape_state, RESEARCH_LOOP_LABELS)}${loop.tape_session ? ` · ${loop.tape_session}` : ""}`,
            },
            { label: STRATEGIES.lastStep, value: datetime(loop.last_step_ms) },
            {
              label: waitingForDelay ? STRATEGIES.nextWork : STRATEGIES.nextStep,
              value: datetime(loop.next_work_ms ?? loop.next_step_ms),
            },
            { label: STRATEGIES.incumbents, value: count(loop.incumbents) },
          ]}
        />
        {night && <Night night={night} />}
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
        {latest && latestOutcome ? (
          <>
            <div className="flex flex-wrap items-center gap-2">
              <span className="num text-dense text-text-3">
                #{latest.ordinal ?? latest.experiment_id}
              </span>
              <StatusMark status={latestOutcome.status}>
                {latestOutcome.label}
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
