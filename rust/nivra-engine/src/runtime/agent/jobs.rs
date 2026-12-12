//! Durable lane jobs: every trigger is journalled as a `lane_job` row in
//! `research.sqlite` before any turn runs. A crash, a controller restart or a
//! passed deadline resolves each job to another attempt, `failed` or
//! `expired`, and every `failed` or `expired` job raises an alert.
use super::Lane;
use super::breaker::is_quota;
use super::triggers::{Trigger, TriggerKind, TriggerSettings};
use crate::runtime::{Config, Result};
use nivra_store::research_memory::{JobEnd, LaneJob, NewLaneJob, Store};
use serde_json::json;

/// Attempts a job gets before it fails.
pub(crate) const MAX_ATTEMPTS: u32 = 3;
/// A desk trigger answers the market as it was: it is stale after this.
const DESK_JOB_TTL_MS: i64 = 15 * 60_000;
/// Research, review and agenda work may wait for the night.
const BACKGROUND_JOB_TTL_MS: i64 = 12 * 3_600_000;
/// How long a failed attempt waits before the next one.
const RETRY_AFTER_MS: i64 = 2_000;

/// Two triggers with one key are one waiting job: the newer supersedes it.
pub(crate) fn key(trigger: &Trigger) -> String {
    let kind = serde_json::to_value(trigger.kind).unwrap_or_default();
    let mut key = format!("{}:{}", kind.as_str().unwrap_or("trigger"), trigger.reason);
    if trigger.reason == "losing"
        && let Some(step) = trigger.score
    {
        key.push_str(&format!(":{step}"));
    }
    if let Some(instrument) = &trigger.instrument_key {
        key.push(':');
        key.push_str(instrument);
    }
    key
}

fn session_minute_ms(c: &Config, minute: u32) -> i64 {
    nivra_core::time::ist_midnight_ms(c.session).saturating_add(i64::from(minute) * 60_000)
}

/// When a job stops being worth running. The pre-open choice must be made
/// before the open; other desk work goes stale within minutes and never
/// outlives the session.
pub(crate) fn deadline(c: &Config, settings: &TriggerSettings, trigger: &Trigger) -> i64 {
    let open = session_minute_ms(c, c.execution.session_start_minute);
    let close = session_minute_ms(c, c.execution.session_end_minute);
    let at = trigger.observed_ms;
    match (trigger.kind, trigger.kind.lane()) {
        // Today's swing plan freezes at the open; its choice closes a
        // minute before, so the host's answer still reaches the plan.
        (TriggerKind::PreOpen, _) if trigger.reason == "choose_swing" => {
            open.saturating_sub(60_000)
        }
        (TriggerKind::PreOpen, _) => open,
        (TriggerKind::Schedule, _) if let Ok(slot) = trigger.reason.parse() => {
            session_minute_ms(c, c.sleeves.options.slot_schedule.window(slot).entry_from)
                .saturating_add(DESK_JOB_TTL_MS)
                .min(session_minute_ms(
                    c,
                    c.sleeves.options.slot_schedule.window(slot).entry_until,
                ))
                .min(close)
        }
        (TriggerKind::Request, _) => at.saturating_add(settings.research.request_ttl_ms),
        (_, Lane::Desk) => at.saturating_add(DESK_JOB_TTL_MS).min(close),
        _ => at.saturating_add(BACKGROUND_JOB_TTL_MS),
    }
}

pub(crate) fn enqueue(
    store: &mut Store,
    c: &Config,
    settings: &TriggerSettings,
    trigger: &Trigger,
    now: i64,
) -> Result<LaneJob> {
    let body = serde_json::to_string(trigger)?;
    let kind = serde_json::to_value(trigger.kind)?;
    let (job, _) = store.enqueue_job(&NewLaneJob {
        session: c.session,
        lane: trigger.kind.lane().as_str(),
        kind: kind.as_str().unwrap_or("trigger"),
        idempotency_key: &key(trigger),
        trigger: &body,
        max_attempts: MAX_ATTEMPTS,
        deadline_ms: deadline(c, settings, trigger),
        now_ms: now,
    })?;
    Ok(job)
}

/// The trigger a job carries. A row this build cannot read is no trigger.
pub(crate) fn trigger(job: &LaneJob) -> Option<Trigger> {
    serde_json::from_str(&job.trigger).ok()
}

/// How a batch's attempt ended, owned so the coordinator can settle it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Settle {
    Done,
    Retry { reason: String, at_ms: i64 },
    Park { reason: String, at_ms: i64 },
    Fail(String),
    Expire(String),
}

impl Settle {
    pub(crate) fn end(&self) -> JobEnd<'_> {
        match self {
            Self::Done => JobEnd::Done,
            Self::Retry { reason, at_ms } => JobEnd::Retry {
                reason,
                not_before_ms: *at_ms,
            },
            Self::Park { reason, at_ms } => JobEnd::Park {
                reason,
                not_before_ms: *at_ms,
            },
            Self::Fail(reason) => JobEnd::Fail { reason },
            Self::Expire(reason) => JobEnd::Expire { reason },
        }
    }
}

/// What the worker reports for one attempt: the error that stopped it before
/// or between turns, and each turn's ending.
pub(crate) struct AttemptReport<'a> {
    pub error: Option<&'a str>,
    /// When the agent may start again after a crash.
    pub retry_at_ms: Option<i64>,
    /// `(ok, error)` of each turn.
    pub turns: &'a [(bool, Option<String>)],
    pub deadline_ms: i64,
    pub now: i64,
}

/// How a batch's attempt ends. A passed deadline expires it; a used
/// up budget fails it; a quota error or an agent that cannot start parks it
/// without spending the attempt; anything else is tried again.
pub(crate) fn settle(report: &AttemptReport<'_>, parked_until: Option<i64>) -> Settle {
    let failure = report.error.map(str::to_owned).or_else(|| {
        report
            .turns
            .iter()
            .find(|(ok, _)| !ok)
            .map(|(_, error)| error.clone().unwrap_or_else(|| "agent_turn_not_ok".into()))
    });
    let Some(reason) = failure else {
        return Settle::Done;
    };
    if report.now >= report.deadline_ms || reason == "lane_job_deadline_passed" {
        return Settle::Expire(if reason == "agent_turn_timeout" {
            "lane_job_deadline_passed".into()
        } else {
            reason
        });
    }
    if reason == "agent_budget_exhausted" {
        return Settle::Fail(reason);
    }
    if let Some(at_ms) = parked_until.filter(|_| is_quota(&reason)) {
        return Settle::Park {
            reason: "lane_provider_parked".into(),
            at_ms,
        };
    }
    // An agent that cannot start waits on its own restart backoff; the
    // job's deadline bounds the wait.
    if matches!(
        reason.as_str(),
        "agent_restart_backoff" | "agent_spawn_failed" | "agent_ready_timeout"
    ) {
        return Settle::Park {
            at_ms: report.retry_at_ms.unwrap_or(report.now + RETRY_AFTER_MS),
            reason,
        };
    }
    Settle::Retry {
        at_ms: report.retry_at_ms.unwrap_or(report.now + RETRY_AFTER_MS),
        reason,
    }
}

/// Raise one alert for each job that ended `failed` or `expired` without
/// one. The diagnostics journal always records it; the webhook gets it when
/// one is configured.
pub(crate) fn raise_alerts(store: &mut Store, c: &Config, now: i64) -> Result<usize> {
    let lost = store.unalerted_jobs()?;
    for job in &lost {
        let details = json!({"job_id":job.id,"session":job.session.to_string(),"lane":job.lane,
            "kind":job.kind,"state":job.state,"attempts":job.attempts,"reason":job.reason});
        crate::runtime::diagnostics::note(&c.directory, now, "lane_job_lost", details.clone());
        if crate::alert::notify(
            c.alert_webhook_file.as_deref(),
            crate::alert::Event::LaneJobLost,
            Some(job.session),
            details,
        )
        .is_err()
        {
            eprintln!("lane_job_alert_unavailable job={}", job.id);
        }
        store.mark_job_alerted(job.id, now)?;
    }
    Ok(lost.len())
}
