import { FlaskConical } from "lucide-react";
import type { DashboardNightPlan, ResearchLoopStatus } from "../../types";
import { count, datetime, numeric, usd } from "../../data";
import {
  RESEARCH,
  RESEARCH_LOOP_LABELS,
  STRATEGIES,
  plain,
} from "../../labels";
import { Chip, Empty, Meter, StatusMark } from "../../ui/primitives";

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
    <div className="min-w-0 space-y-1">
      <div className="flex justify-between gap-2 text-caption">
        <span className="truncate text-text-3">{label}</span>
        <span className="num shrink-0 text-text">
          {l === null ? plain(null) : format(l)}
          {o !== null && <span className="text-text-3"> / {format(o)}</span>}
        </span>
      </div>
      <Meter
        value={l}
        max={o}
        tone={
          l !== null && o !== null && o > 0 && l / o < 0.2 ? "warn" : "accent"
        }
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

/** Compact operational summary of the autonomous 5-arena research loop. */
export function ResearchLoop({
  loop,
  plan,
}: {
  loop: ResearchLoopStatus | null | undefined;
  plan?: DashboardNightPlan | null;
}) {
  if (!loop) return <Empty icon={FlaskConical} title={STRATEGIES.loopNone} />;
  if (loop.enabled === false)
    return <Empty icon={FlaskConical} title={STRATEGIES.loopOff} />;
  const b = loop.budget;
  const detail = loop.reason_detail ? reasonDetail(loop.reason_detail) : null;
  const delay = loop.close_delay_minutes ?? 0;
  const waitingForDelay = loop.reason === "waiting_for_close_delay";
  const nightDate = loop.night?.night ?? plan?.night ?? null;
  const planState = loop.night?.plan_state ?? plan?.plan_state ?? null;
  const replans = loop.night?.replans ?? plan?.replans ?? 0;
  const planModel = loop.plan_model?.id ?? null;

  return (
    <div className="grid gap-4 lg:grid-cols-12">
      <div className="space-y-2 lg:col-span-5">
        <div className="flex flex-wrap items-center gap-2">
          <StatusMark
            status={
              loop.state === "failed"
                ? "fault"
                : loop.reason
                  ? "pending"
                  : "info"
            }
          >
            {plain(loop.state, RESEARCH_LOOP_LABELS)}
          </StatusMark>
          {nightDate && (
            <Chip tone="neutral" className="num">
              {STRATEGIES.night(nightDate)}
            </Chip>
          )}
          {planState && (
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
              {RESEARCH.planState}: {plain(planState, RESEARCH_LOOP_LABELS)}
            </Chip>
          )}
          {planModel && (
            <span className="rounded-chip border border-line-subtle bg-raised px-1.5 py-0.5 font-mono text-[11px] text-text-3">
              {planModel}
            </span>
          )}
        </div>
        {loop.reason && (
          <p className="text-dense text-text-2">
            {plain(loop.reason, RESEARCH_LOOP_LABELS)}
          </p>
        )}
        {detail && <p className="text-caption text-text-3">{detail}</p>}
        {waitingForDelay && delay > 0 && (
          <p className="text-caption text-text-3">
            {STRATEGIES.loopAfterClose(delay)}
          </p>
        )}
        <div className="flex flex-wrap gap-x-4 gap-y-1 text-caption text-text-3">
          <span>
            {STRATEGIES.lastStep}:{" "}
            <span className="num text-text-2">
              {datetime(loop.last_step_ms)}
            </span>
          </span>
          <span>
            {waitingForDelay ? STRATEGIES.nextWork : STRATEGIES.nextStep}:{" "}
            <span className="num text-text-2">
              {datetime(loop.next_work_ms ?? loop.next_step_ms)}
            </span>
          </span>
          {plan &&
            (plan.idea_ids.length > 0 ||
              plan.refused.length > 0 ||
              replans > 0) && (
              <span className="num">
                {RESEARCH.admittedIdeas}: {count(plan.idea_ids.length)}
                {plan.refused.length > 0 &&
                  ` · ${RESEARCH.refusedIdeas}: ${count(plan.refused.length)}`}
                {replans > 0 && ` · ${STRATEGIES.replans}: ${count(replans)}`}
              </span>
            )}
        </div>
      </div>
      <div className="grid gap-3 sm:grid-cols-3 lg:col-span-7">
        <Budget
          label={STRATEGIES.ideas}
          left={b?.variants_left}
          of={b?.variants}
        />
        <Budget label={STRATEGIES.turns} left={b?.turns_left} of={b?.turns} />
        <div className="space-y-1">
          <Budget
            label={STRATEGIES.spend}
            left={b?.usd_left}
            of={b?.usd}
            format={usd}
          />
          {b?.calls_left != null && (
            <div className="flex justify-between text-caption text-text-4">
              <span>{STRATEGIES.modelCalls}</span>
              <span className="num text-text-3">{count(b.calls_left)}</span>
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
