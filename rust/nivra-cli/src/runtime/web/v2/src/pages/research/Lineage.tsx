import { FlaskConical, Microscope } from "lucide-react";
import type {
  LineageAttempt,
  LineageCampaign,
  LineageExperiment,
  LineageShadow,
  ResearchFinding,
  ResearchIdea,
  ResearchResponse,
} from "../../types";
import { count, datetime } from "../../data";
import {
  LINEAGE_LABELS,
  RESEARCH,
  RESEARCH_LOOP_LABELS,
  REFERENCE_STRATEGY_LABELS,
  SHADOW_LABELS,
  plain,
} from "../../labels";
import { Hash } from "../../ui/controls";
import {
  Chip,
  Empty,
  Facts,
  Meter,
  StatusMark,
  type Status,
} from "../../ui/primitives";
import { experimentOutcome } from "./Loop";

/** How one experiment attempt stands. */
function attemptStatus(state?: string): Status {
  switch (state) {
    case "succeeded":
      return "ok";
    case "failed":
    case "invalid":
      return "fault";
    case "preempted":
      return "warn";
    default:
      return "pending";
  }
}

/** How a campaign's holdout stands. */
function holdoutStatus(state?: string): Status {
  switch (state) {
    case "retired":
      return "ok";
    case "opened":
      return "warn";
    case "reserved":
      return "info";
    default:
      return "idle";
  }
}

function AttemptMark({ attempt }: { attempt: LineageAttempt }) {
  return (
    <StatusMark
      status={attemptStatus(attempt.state)}
      title={attempt.failure ?? undefined}
    >
      {RESEARCH.attempt(attempt.attempt_no ?? 0)} ·{" "}
      {plain(attempt.state, LINEAGE_LABELS)}
      {attempt.failure ? ` · ${plain(attempt.failure)}` : ""}
    </StatusMark>
  );
}

/** One experiment's chain from version to the status its evidence earned. */
function ExperimentChain({
  experiment,
  research,
}: {
  experiment: LineageExperiment;
  research: ResearchResponse;
}) {
  const lineage = research.lineage;
  const registration = (lineage?.registrations ?? []).find(
    (r) => r.experiment_id === experiment.id,
  );
  const shadow: LineageShadow | undefined = registration?.library_id
    ? (lineage?.shadow ?? []).find(
        (s) => s.strategy_id === registration.library_id,
      )
    : undefined;
  const incumbent = (lineage?.incumbents ?? []).find(
    (i) => i.incumbent_experiment_id === experiment.id,
  );
  const outcome = experimentOutcome(experiment);
  const findings = (research.memory?.findings ?? []).filter(
    (f) => f.experiment_id === experiment.id,
  );
  return (
    <div className="space-y-2 rounded border border-line-subtle px-3 py-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="num text-dense text-text-3">
          {RESEARCH.trial} #{experiment.ordinal ?? experiment.id}
        </span>
        <Chip tone="accent" title={RESEARCH.qualifyingHint}>
          {RESEARCH.qualifying}
        </Chip>
        <StatusMark status={outcome.status}>{outcome.label}</StatusMark>
        <span className="ml-auto text-caption text-text-4">
          {plain(experiment.stage, LINEAGE_LABELS)}
        </span>
      </div>
      {experiment.reason && (
        <p className="text-dense text-text-2">{experiment.reason}</p>
      )}
      <Facts
        items={[
          {
            label: RESEARCH.version,
            mono: true,
            value: (
              <>
                <Hash value={experiment.source_sha256} /> ·{" "}
                <Hash value={experiment.params_sha256} />
              </>
            ),
          },
          {
            label: RESEARCH.frozen,
            mono: true,
            value: <Hash value={experiment.manifest_sha256} />,
          },
          {
            label: RESEARCH.evaluator,
            mono: true,
            value: (
              <span className="font-mono text-caption">
                {experiment.evaluator_sha256 ?? plain(null)}
              </span>
            ),
          },
          {
            label: RESEARCH.attempts,
            value: experiment.attempts?.length ? (
              <span className="flex flex-wrap justify-end gap-x-3">
                {experiment.attempts.map((a) => (
                  <AttemptMark key={a.attempt_no} attempt={a} />
                ))}
              </span>
            ) : (
              <span className="text-text-4">{RESEARCH.nothingYet}</span>
            ),
          },
          {
            label: RESEARCH.review,
            value: experiment.interpreted ? (
              <StatusMark status="ok">
                {count(findings.length)} {RESEARCH.findings.toLowerCase()}
              </StatusMark>
            ) : (
              <StatusMark status="pending">{plain(null)}</StatusMark>
            ),
          },
          {
            label: RESEARCH.registration,
            value: registration ? (
              <span className="flex flex-wrap items-center justify-end gap-2">
                <StatusMark
                  status={
                    registration.state === "completed"
                      ? "ok"
                      : registration.state === "refused"
                        ? "fault"
                        : "pending"
                  }
                >
                  {plain(registration.state, LINEAGE_LABELS)}
                </StatusMark>
                <Hash value={registration.library_id} />
              </span>
            ) : (
              <span className="text-text-4">{RESEARCH.noRegistrations}</span>
            ),
          },
          {
            label: RESEARCH.shadow,
            value: shadow ? (
              <span className="flex flex-wrap items-center justify-end gap-2">
                <StatusMark
                  status={
                    shadow.state === "completed"
                      ? "ok"
                      : shadow.state === "inconclusive"
                        ? "fault"
                        : "pending"
                  }
                >
                  {plain(shadow.state, SHADOW_LABELS)}
                </StatusMark>
                <span className="num text-caption text-text-3">
                  {count(shadow.sessions?.length)}{" "}
                  {RESEARCH.shadowSessions.toLowerCase()} ·{" "}
                  {RESEARCH.shadowUntil} {datetime(shadow.end_ms)}
                </span>
              </span>
            ) : (
              <span className="text-text-4">{RESEARCH.nothingYet}</span>
            ),
          },
          {
            label: RESEARCH.selection,
            value: incumbent ? (
              <span className="flex flex-wrap items-center justify-end gap-2">
                <StatusMark status="ok">{RESEARCH.incumbent}</StatusMark>
                <span className="text-caption text-text-3">
                  {plain(incumbent.family, REFERENCE_STRATEGY_LABELS)} ·{" "}
                  {plain(incumbent.regime, LINEAGE_LABELS)}
                </span>
              </span>
            ) : (
              <span className="text-text-4">{RESEARCH.nothingYet}</span>
            ),
          },
        ]}
      />
      {findings.map((f) => (
        <div key={f.id} className="text-dense">
          <span className="text-text-3">{RESEARCH.findings}: </span>
          <span className="text-text-2">{f.claim}</span>
          {f.next_test && (
            <span className="text-text-3">
              {" "}
              · {RESEARCH.nextTest}: {f.next_test}
            </span>
          )}
        </div>
      ))}
    </div>
  );
}

function CampaignLineage({ campaign }: { campaign: LineageCampaign }) {
  const holdout = campaign.holdout;
  const used = campaign.trials_used ?? 0,
    cap = campaign.trial_cap ?? 0;
  return (
    <div className="space-y-2 rounded border border-line-subtle px-3 py-2.5">
      <div className="flex flex-wrap items-center gap-2">
        <span className="text-dense text-text">{campaign.name}</span>
        <StatusMark status={campaign.status === "active" ? "info" : "idle"}>
          {plain(campaign.status, LINEAGE_LABELS)}
        </StatusMark>
        <span className="num ml-auto text-caption text-text-3">
          {campaign.development_from ?? "—"} – {campaign.development_to ?? "—"}
        </span>
      </div>
      <Facts
        columns={2}
        items={[
          {
            label: RESEARCH.trials,
            value: `${count(used)} / ${count(cap)}`,
          },
          {
            label: RESEARCH.holdout,
            value: holdout ? (
              <span className="flex flex-wrap items-center justify-end gap-2">
                <StatusMark status={holdoutStatus(holdout.state)}>
                  {plain(holdout.state, LINEAGE_LABELS)}
                  {holdout.verdict
                    ? ` · ${plain(holdout.verdict, RESEARCH_LOOP_LABELS)}`
                    : ""}
                </StatusMark>
                <span className="num text-caption text-text-3">
                  {RESEARCH.holdoutWindow(
                    holdout.from ?? "—",
                    holdout.to ?? "—",
                  )}
                </span>
              </span>
            ) : (
              <span className="text-text-4">{plain(null)}</span>
            ),
          },
        ]}
      />
      {holdout && (
        <p className="text-caption text-text-4">{RESEARCH.holdoutSealed}</p>
      )}
      <Meter value={used} max={cap} label={RESEARCH.trials} />
    </div>
  );
}

/** One idea with its lineage chain: hypothesis to status. */
function IdeaLineage({
  idea,
  research,
}: {
  idea: ResearchIdea;
  research: ResearchResponse;
}) {
  const experiments = (research.lineage?.experiments ?? []).filter(
    (e) => e.idea_id === idea.id,
  );
  const findings: ResearchFinding[] = (research.memory?.findings ?? []).filter(
    (f) => f.idea_id === idea.id && !f.experiment_id,
  );
  return (
    <li className="space-y-2 px-4 py-3">
      <div className="flex flex-wrap items-baseline gap-2 text-caption text-text-3">
        <span className="num">#{idea.id}</span>
        {idea.family && (
          <span>{plain(idea.family, REFERENCE_STRATEGY_LABELS)}</span>
        )}
        <span className="ml-auto">
          {plain(idea.status, RESEARCH_LOOP_LABELS)}
        </span>
      </div>
      <p className="text-body text-text">{idea.hypothesis ?? plain(null)}</p>
      {idea.falsifier && (
        <p className="text-dense text-text-3">
          {RESEARCH.falsifier}: {idea.falsifier}
        </p>
      )}
      {experiments.length ? (
        <div className="space-y-2">
          {experiments.map((e) => (
            <ExperimentChain key={e.id} experiment={e} research={research} />
          ))}
        </div>
      ) : (
        <p className="text-dense text-text-4">{RESEARCH.nothingYet}</p>
      )}
      {findings.map((f) => (
        <div key={f.id} className="text-dense">
          <span className="text-text-3">{RESEARCH.findings}: </span>
          <span className="text-text-2">{f.claim}</span>
          {f.next_test && (
            <span className="text-text-3">
              {" "}
              · {RESEARCH.nextTest}: {f.next_test}
            </span>
          )}
        </div>
      ))}
    </li>
  );
}

/** The diagnostic comparisons: metadata only, never a leg's report. */
function Comparisons({ research }: { research: ResearchResponse }) {
  const comparisons = research.lineage?.comparisons ?? [];
  if (!comparisons.length)
    return (
      <p className="px-4 py-2 text-dense text-text-4">
        {RESEARCH.noComparisons}
      </p>
    );
  return (
    <ul className="divide-y divide-line-subtle">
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

/** Every idea's lineage in one view: hypothesis to status, plus the
 * diagnostic comparisons beside the graded trials. */
export function Lineage({ research }: { research: ResearchResponse | null }) {
  if (!research)
    return <Empty icon={Microscope} title={RESEARCH.recordUnavailable} />;
  const memory = research.memory;
  const lineage = research.lineage;
  const ideas = memory?.ideas ?? [];
  return (
    <div>
      {lineage?.campaigns?.length ? (
        <div className="space-y-2 border-b border-line-subtle px-4 py-3">
          {lineage.campaigns.map((c) => (
            <CampaignLineage key={c.id ?? c.name} campaign={c} />
          ))}
        </div>
      ) : null}
      {memory?.unavailable ? (
        <Empty icon={Microscope} title={RESEARCH.recordUnavailable} />
      ) : lineage?.unavailable ? (
        <Empty icon={FlaskConical} title={RESEARCH.lineageUnavailable} />
      ) : ideas.length ? (
        <ul className="max-h-[560px] divide-y divide-line-subtle overflow-y-auto">
          {ideas.map((idea) => (
            <IdeaLineage key={idea.id} idea={idea} research={research} />
          ))}
        </ul>
      ) : (
        <Empty icon={Microscope} title={RESEARCH.noIdeas} />
      )}
      <div className="border-t border-line-subtle">
        <div className="eyebrow px-4 pt-3">{RESEARCH.comparisons}</div>
        <p className="px-4 pb-1 text-caption text-text-4">
          {RESEARCH.comparisonsHint}
        </p>
        <Comparisons research={research} />
      </div>
    </div>
  );
}
