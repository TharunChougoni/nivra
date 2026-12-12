//! Autonomous turn contracts, budget-gated turn execution and unfinished-attempt retries.
use super::Step;
use crate::runtime::Result;
use crate::runtime::agent::{Lane, ModelSpec};
use crate::runtime::autoresearch::{AutoGrant, AutoresearchSettings, TurnKind, jobs};
use nivra_core::autoresearch::{Stage, usd_micros};
use nivra_core::time::ist_date;
use nivra_store::research_memory::{Attempt, Experiment, FunnelCount, Outcome, Store};
use serde::Serialize;
use serde_json::{Value, json};

const MODEL_UNAVAILABLE: &str = "research_model_unavailable";

/// One turn the step asks for.
pub(crate) struct TurnPlan {
    pub lane: Lane,
    pub kind: TurnKind,
    pub brief: Value,
    pub grant: AutoGrant,
    pub campaign_id: Option<i64>,
    pub cutoff_ms: i64,
    pub day_budget: Option<ResearchDayBudget>,
    pub calls: u64,
    pub cost_usd: f64,
    pub max_tool_calls: usize,
    pub timeout_ms: u64,
    /// The model this turn runs on instead of the lane's own, with no
    /// fallback: the plan step's stronger planner.
    pub model: Option<ModelSpec>,
}

#[derive(Clone, Copy)]
pub(crate) struct ResearchDayBudget {
    pub calls: u64,
    pub usd_micros: i64,
}

/// The review lane's typed answer for one draft.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, Serialize)]
pub(crate) struct SkillVerdict {
    pub name: String,
    pub digest: String,
    pub approve: bool,
    pub reason: String,
    #[serde(default)]
    pub finding_ids: Vec<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnResult {
    Ok,
    /// The turn ended early after the model started work, or was stopped.
    Failed,
    /// The turn ended in error before the model used a tool: exhausted quota,
    /// refused credentials or an unreachable provider.
    Unanswered,
}

/// How a turn ended, as far as the loop's budget and records care.
pub(crate) struct TurnEnd {
    pub result: TurnResult,
    pub calls: u64,
    pub cost_usd: f64,
    pub skill_verdicts: Vec<SkillVerdict>,
    /// The turn's final answer.
    pub text: String,
}

/// Runs one autonomous lane turn. The controller and the timer run it on
/// the pi agent; tests script the agent.
pub(crate) trait Turns {
    fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd>;
}

pub(super) fn plan(
    settings: &AutoresearchSettings,
    grant: AutoGrant,
    brief: Value,
    campaign_id: Option<i64>,
    cutoff_ms: i64,
) -> TurnPlan {
    TurnPlan {
        lane: match grant.kind {
            TurnKind::SkillReview => Lane::Review,
            TurnKind::Goal | TurnKind::Plan => Lane::Research,
        },
        kind: grant.kind,
        brief,
        grant,
        campaign_id,
        cutoff_ms,
        day_budget: None,
        calls: settings.turn.calls,
        cost_usd: settings.turn.usd,
        max_tool_calls: settings.turn.max_tool_calls,
        timeout_ms: settings.turn.timeout_ms,
        model: None,
    }
}

/// Clamp a turn's upfront reservation to the day's remaining allowance so a
/// configured per-turn cap equal to the daily cap never blocks later turns
/// (such as `SkillReview`) while budget remains. Still reserves at least 1
/// call / 1 microdollar so an exhausted day is refused by `turn_refusal`.
pub(crate) fn clamp_turn_reservation(
    plan_calls: u64,
    plan_cost_usd: f64,
    spent: &nivra_core::autoresearch::DaySpend,
    limits: &nivra_core::autoresearch::DayLimits,
) -> (u64, i64) {
    let rem_calls = limits.calls.saturating_sub(spent.calls);
    let rem_usd = limits.usd_micros.saturating_sub(spent.usd_micros);
    (
        plan_calls.min(rem_calls).max(1),
        usd_micros(plan_cost_usd).min(rem_usd).max(1),
    )
}

/// Reserve the turn's worst case against today's ceilings, run it, then
/// settle the reservation to what the provider reported, once. `Ok(Err)` means
/// the model did no work, so the caller keeps its item for a later turn.
pub(super) fn gated_turn(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    mut plan: TurnPlan,
    now: i64,
) -> Result<std::result::Result<TurnEnd, &'static str>> {
    if store
        .model_outage()?
        .retry_at_ms()
        .is_some_and(|retry_at| now < retry_at)
    {
        return Ok(Err(MODEL_UNAVAILABLE));
    }
    let key = format!(
        "turn:{}:{now}:{}",
        s.owner,
        json!(plan.kind).as_str().unwrap_or("turn")
    );
    let day = ist_date(now);
    let limits = settings.day_limits();
    let spent = store.day_spend(day)?;
    let (reserve_calls, reserved) =
        clamp_turn_reservation(plan.calls, plan.cost_usd, &spent, &limits);
    if let Err(reason) = store.reserve_turn(&key, day, reserve_calls, reserved, &limits, now)? {
        return Ok(Err(reason));
    }
    // Publish the running turn before the model is asked, so the dashboard
    // shows it for the hours a turn can run instead of the last finished step.
    let mut state = store.loop_state()?.unwrap_or_else(|| json!({}));
    state["at_ms"] = json!(now);
    state["owner"] = json!(s.owner);
    state["report"] = json!({
        "state": match plan.kind {
            TurnKind::Plan => "plan_turn_running",
            TurnKind::Goal => "goal_turn_running",
            TurnKind::SkillReview => "skill_review_running",
        },
        "next_step_ms": now,
    });
    store.set_loop_state(&state)?;
    plan.calls = reserve_calls;
    plan.cost_usd = reserved as f64 / 1_000_000.0;
    plan.day_budget = Some(ResearchDayBudget {
        calls: limits.calls.saturating_sub(spent.calls),
        usd_micros: limits.usd_micros.saturating_sub(spent.usd_micros),
    });
    match s.turns.run(&plan) {
        // The planner's own model being out says nothing about the research
        // model, so it starts no outage backoff for the goal turns.
        Ok(end) if end.result == TurnResult::Unanswered && plan.kind != TurnKind::Plan => {
            store.settle_unanswered_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Err(MODEL_UNAVAILABLE))
        }
        Ok(end) => {
            store.settle_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Ok(end))
        }
        Err(error) => {
            // The provider may have billed before the failure: keep the worst case.
            store.settle_turn(&key, plan.calls, reserved)?;
            Err(error)
        }
    }
}

/// Move the unfinished experiment one transition forward. Only the lease
/// holder runs jobs, so an attempt still marked running belonged to a process
/// that died: it fails, and the next step retries the frozen experiment as a
/// new attempt without spending another trial.
pub(super) fn drive(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    generation: i64,
    experiment: &Experiment,
    attempt: &Attempt,
    now: i64,
) -> Result<&'static str> {
    match attempt.state.as_str() {
        "reserved" => Ok(
            match jobs::evaluate(
                s.c, s.cfg, store, experiment, attempt.id, generation, now, s.stop,
            )? {
                Some((outcome, detail)) => {
                    let night = s.last_sealed;
                    if matches!(experiment.stage, Stage::QuoteReplay) {
                        super::super::funnel::record_quote_acceptance(store, night, &detail, now)?;
                    }
                    store.funnel_count(
                        night,
                        match experiment.stage {
                            Stage::QuoteReplay => FunnelCount::QuoteReplayBacktest,
                            _ => FunnelCount::BarBacktest,
                        },
                        now,
                    )?;
                    if store
                        .experiment(experiment.id)?
                        .is_some_and(|e| e.verdict.is_some())
                    {
                        store.funnel_count(night, FunnelCount::Verdict, now)?;
                    }
                    outcome_state(&outcome)
                }
                None => "research_compute_busy",
            },
        ),
        "running" => {
            let interrupted = Outcome::Failed {
                reason: "research_attempt_interrupted".into(),
            };
            store.finish(attempt.id, generation, &interrupted, now)?;
            Ok(outcome_state(&interrupted))
        }
        "failed" if attempt.attempt_no >= settings.max_attempts => {
            store.abandon(experiment.id, "research_attempts_exhausted", now)?;
            Ok("abandoned")
        }
        _ => {
            let deadline = now.saturating_add(settings.turn.timeout_ms as i64);
            store.next_attempt(experiment.id, generation, deadline, now)?;
            Ok("retrying")
        }
    }
}

fn outcome_state(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Scored { .. } => "scored",
        Outcome::Invalid { .. } => "invalid",
        Outcome::Failed { .. } => "failed",
        Outcome::Preempted { .. } => "preempted",
    }
}
