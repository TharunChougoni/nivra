//! The overnight wait an operator must hear about. The durable loop state
//! carries how many eligible nights the enabled loop has waited through, and
//! the host's alert store keeps one notice per wait, so a tick, a restart or
//! the other entry point never repeats it. Counting is by the loop's own
//! schedule: an eligible night is one post-seal working window, from a
//! session's close to the next pre-open.
use super::coordinator::StepReport;
use crate::alert::Queued;
use crate::runtime::{Config, Fail, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Eligible nights an enabled loop may wait before the host reports it.
pub(crate) const STALL_NIGHTS: u32 = 2;

/// One uninterrupted overnight wait, as the loop keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NightWait {
    /// The eligible night of the last observation, named by the sealed session
    /// that opened it. A weekend is one night: its window never closes.
    pub night: NaiveDate,
    /// The first night of this wait. It names the incident.
    pub since: NaiveDate,
    /// Eligible nights this wait has covered.
    pub nights: u32,
    /// Why the loop waited at the last observation.
    pub reason: String,
    /// The reason's structured detail, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

/// Fold one loop observation into the durable wait.
///
/// `prior` is the eligible night before `night`, so a night the loop was not
/// observed in is neither counted nor credited. `None` means the wait is over:
/// the loop advanced, or the owner switched it off.
pub(crate) fn observe(
    previous: Option<&NightWait>,
    night: NaiveDate,
    prior: Option<NaiveDate>,
    report: &StepReport,
) -> Option<NightWait> {
    if report.state == "disabled" || report.progressed() {
        return None;
    }
    let Some(reason) = report.reason.as_deref() else {
        return previous.cloned();
    };
    // A wait the schedule or the owner's ceilings explain is neither progress
    // nor evidence: it holds the count instead of growing or resetting it.
    if !stall_evidence(reason) {
        return previous.cloned();
    }
    Some(match previous {
        // The same night keeps its first-night identity and count, and names the
        // strongest current reason.
        Some(wait) if wait.night == night => NightWait {
            reason: reason.to_owned(),
            detail: report.reason_detail.clone(),
            ..wait.clone()
        },
        Some(wait) if Some(wait.night) == prior => NightWait {
            night,
            since: wait.since,
            nights: wait.nights.saturating_add(1),
            reason: reason.to_owned(),
            detail: report.reason_detail.clone(),
        },
        _ => NightWait {
            night,
            since: night,
            nights: 1,
            reason: reason.to_owned(),
            detail: report.reason_detail.clone(),
        },
    })
}

/// Whether a wait is the enabled loop failing to advance, rather than a wait
/// the schedule or the owner's own ceilings explain.
pub(crate) fn stall_evidence(reason: &str) -> bool {
    !matches!(
        reason,
        // Outside the working window: the ordinary daytime wait, and the wait
        // for the configured delay after a close.
        "waiting_for_seal"
        | "waiting_for_close_delay"
        // The other entry point holds the loop, or trading needs the machine.
        | "lease_held" | "decision_preempted"
        // The research-day ceilings the owner set.
        | "day_variants_exhausted" | "day_turns_exhausted"
        | "day_calls_exhausted" | "day_usd_exhausted"
        // Nothing left to do because the campaign is spent or confirmed.
        | "no_eligible_work" | "campaign_closed" | "trial_allowance_spent"
        | "holdout_passed" | "holdout_finished" | "goal_achieved"
        // The owner's stop rule: the research lane ran out of things to test.
        | "arena_quota_spent"
        // The loop waits for unseen tape by design.
        | "waiting_for_future_holdout" | "waiting_for_holdout_tape"
    )
}

/// The eligible night before `day`: the previous trading session that opened
/// one. A night the loop was not observed in cannot be credited or counted.
pub(crate) fn previous_night(c: &Config, day: NaiveDate) -> Option<NaiveDate> {
    let mut day = day.pred_opt()?;
    for _ in 0..60 {
        match c.is_trading_day(day) {
            Ok(true) => return Some(day),
            Ok(false) => day = day.pred_opt()?,
            Err(_) => return None,
        }
    }
    None
}

/// Infrastructure and plan waits are visible on the first eligible night
/// instead of waiting for the second: they can wedge the whole night.
fn nights_required(reason: &str) -> u32 {
    if matches!(
        reason,
        "infrastructure_failures" | "plan_failed" | "plan_model_unavailable" | "plan_turn_failed"
    ) {
        1
    } else {
        STALL_NIGHTS
    }
}

/// The one notice a wait earns, once it has covered `STALL_NIGHTS` eligible
/// nights (or the first night for infrastructure and plan failures).
pub(crate) fn notice(wait: &NightWait) -> Option<Value> {
    (wait.nights >= nights_required(&wait.reason)).then(|| {
        json!({
            "nights_waited":wait.nights,
            "since":wait.since.to_string(),
            "night":wait.night.to_string(),
            "reason":wait.reason,
            "detail":wait.detail,
        })
    })
}

/// The notices a step has to hand to the alert store: the ones an earlier step
/// could not, oldest first, and the one this step's wait earned. A notice
/// outlives the wait that earned it, so progress cannot drop it before the
/// operator has a chance to receive it.
pub(crate) fn due(held: Vec<Value>, wait: Option<&NightWait>) -> Vec<Value> {
    let mut due = held;
    if let Some(notice) = wait.and_then(notice) {
        hold(&mut due, notice);
    }
    due
}

/// One uninterrupted wait is one incident, so it holds one notice. A later
/// night refreshes the nights it has covered instead of adding a second row.
fn hold(due: &mut Vec<Value>, notice: Value) {
    match due.iter().position(|held| held["since"] == notice["since"]) {
        Some(index) => due[index] = notice,
        None => due.push(notice),
    }
}

/// Hand every due notice to the alert store and return the ones it refused,
/// with the failure code for each. A refused notice stays in the durable loop
/// state and is retried on the next step, and the step keeps running.
pub(crate) fn settle(
    due: Vec<Value>,
    mut queue: impl FnMut(Value) -> Result<Queued>,
) -> (Vec<Value>, Vec<String>) {
    let mut held = Vec::new();
    let mut failures = Vec::new();
    for notice in due {
        if let Err(error) = queue(notice.clone()) {
            failures.push(crate::runtime::harness::failure_reason(error.as_ref()));
            held.push(notice);
        }
    }
    (held, failures)
}

/// Queue that notice in the host's durable alert store. The alert store keeps
/// one row per incident, so whichever entry point runs the loop reports it
/// once, and a notice it refuses is held for the next step instead of being
/// remembered as delivered.
pub(crate) fn queue(c: &Config, details: Value) -> Result<Queued> {
    Ok(crate::alert::notify(
        c.alert_webhook_file.as_deref(),
        crate::alert::Event::ResearchLoopStall,
        None,
        details,
    )
    .map_err(|_| Fail::new("research_loop_alert_unavailable"))?)
}
