//! Autonomous turn contracts and budget-gated turn execution.
use super::Step;
use crate::runtime::Result;
use crate::runtime::agent::{Lane, ModelSpec};
use crate::runtime::autoresearch::{AutoGrant, AutoresearchSettings, TurnKind};
use nivra_core::autoresearch::usd_micros;
use nivra_store::research_memory::Store;
use serde::Serialize;
use serde_json::{Value, json};

const MODEL_UNAVAILABLE: &str = "research_model_unavailable";

/// One turn the step asks for.
pub(crate) struct TurnPlan {
    pub lane: Lane,
    pub kind: TurnKind,
    pub brief: Value,
    pub grant: AutoGrant,
    pub cutoff_ms: i64,
    pub day_budget: Option<ResearchDayBudget>,
    pub calls: u64,
    pub cost_usd: f64,
    pub max_tool_calls: usize,
    pub timeout_ms: u64,
    /// The model this turn runs on instead of the lane's own, with no
    /// fallback: the plan step's stronger planner.
    pub model: Option<ModelSpec>,
    /// Open `reservation.key` in `research.sqlite` for live usage checkpoints.
    pub reservation_key: Option<String>,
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
        cutoff_ms,
        day_budget: None,
        calls: settings.turn.calls,
        cost_usd: settings.turn.usd,
        max_tool_calls: settings.turn.max_tool_calls,
        timeout_ms: settings.turn.timeout_ms,
        model: None,
        reservation_key: None,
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

/// Reserve the turn's worst case against the research night's ceilings, run
/// it, then settle the reservation to what the provider reported, once.
/// `Ok(Err)` means the model did no work, so the caller keeps its item for a
/// later turn without counting a failure. Planner turns (`TurnKind::Plan`) run
/// on their own model and are excluded from the research lane's night spend,
/// call ceilings and outage backoff.
pub(super) fn gated_turn(
    s: &mut Step<'_>,
    settings: &AutoresearchSettings,
    store: &mut Store,
    mut plan: TurnPlan,
    now: i64,
) -> Result<std::result::Result<TurnEnd, &'static str>> {
    if (s.stop)() {
        return Ok(Err("agent_preempted"));
    }
    let is_plan = plan.kind == TurnKind::Plan;
    if !is_plan
        && store
            .model_outage()?
            .retry_at_ms()
            .is_some_and(|retry_at| now < retry_at)
    {
        return Ok(Err(MODEL_UNAVAILABLE));
    }
    let publish_running = |store: &mut Store| -> Result<()> {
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
            "night": plan.grant.night,
        });
        store.set_loop_state(&state)?;
        Ok(())
    };
    if is_plan {
        publish_running(store)?;
        return Ok(Ok(s.turns.run(&plan)?));
    }
    let key = format!(
        "turn:{}:{now}:{}",
        s.owner,
        json!(plan.kind).as_str().unwrap_or("turn")
    );
    let night = plan.grant.night;
    let limits = settings.day_limits();
    let spent = store.day_spend(night)?;
    let (reserve_calls, reserved) =
        clamp_turn_reservation(plan.calls, plan.cost_usd, &spent, &limits);
    if let Err(reason) = store.reserve_turn(&key, night, reserve_calls, reserved, &limits, now)? {
        return Ok(Err(reason));
    }
    publish_running(store)?;
    plan.calls = reserve_calls;
    plan.cost_usd = reserved as f64 / 1_000_000.0;
    plan.reservation_key = Some(key.clone());
    plan.day_budget = Some(ResearchDayBudget {
        calls: limits.calls.saturating_sub(spent.calls),
        usd_micros: limits.usd_micros.saturating_sub(spent.usd_micros),
    });
    match s.turns.run(&plan) {
        Ok(end) if end.result == TurnResult::Ok => {
            store.settle_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Ok(end))
        }
        Ok(end) if (s.stop)() => {
            store.settle_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Err("agent_preempted"))
        }
        Ok(end) if end.result == TurnResult::Unanswered => {
            store.settle_unanswered_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Err(MODEL_UNAVAILABLE))
        }
        Ok(end) => {
            store.settle_turn(&key, end.calls, usd_micros(end.cost_usd))?;
            Ok(Ok(end))
        }
        Err(error) => {
            if crate::runtime::failure_code(error.as_ref()) == "agent_budget_exhausted" {
                // The turn refused before any provider call: release its worst case.
                store.settle_turn(&key, 0, 0)?;
            } else {
                // Settle to the actual usage checkpointed while the turn ran so
                // an interrupted long-horizon turn does not burn the whole night.
                store.settle_turn_to_checkpoint(&key)?;
            }
            Err(error)
        }
    }
}
