//! The host's own strategy rotation rule.
//!
//! A strategy that ran and lost this session can rotate in code even after the
//! lane spends its budget. The book's own results establish the loss. A completed
//! diagnostic comparison must name an eligible challenger before the host rotates
//! to an accepted strategy. Without a usable comparison (none ran, it was
//! refused, or it speaks to another incumbent, policy or session) the cash
//! sleeve may still leave for a configured fallback or stand down, recorded as
//! [`COMPARISON_UNAVAILABLE_FALLBACK`], so a lost comparison never pins a losing
//! strategy in place.
use crate::runtime::decision_journal::StrategySessionResult;
use crate::runtime::{
    Config, Result,
    agent::Lane,
    harness::research::{comparison::policy_sha256, comparison_evidence},
};
use chrono::NaiveDate;
use serde_json::Value;

mod hold;
pub(crate) mod selection;
pub(super) use hold::Hold;

/// What this session's diagnostic comparisons say about the strategy that ran.
#[derive(Clone, Debug, Default)]
pub(crate) enum Evidence {
    /// No diagnostic comparison was requested.
    #[default]
    None,
    /// A comparison this session started has not finished.
    Pending(Vec<String>),
    Refused(String),
    Finished {
        incumbent: String,
        policy_sha256: String,
        result: Value,
    },
}

/// The visible reason a cash switch went ahead without a usable comparison.
pub(crate) const COMPARISON_UNAVAILABLE_FALLBACK: &str = "comparison_unavailable_fallback";

/// Whether a cash switch to `target` may skip the comparison: the target is a
/// configured fallback or a stand-down, a strategy runs, and no usable
/// comparison speaks to it. Accepted-to-accepted switches always need the
/// comparison.
pub(crate) fn fallback_override(
    target: Option<&str>,
    evidence: &Evidence,
    running: Option<&str>,
    session: NaiveDate,
    policy_sha256: &str,
) -> bool {
    running.is_some()
        && target.is_none_or(|target| target.starts_with("fallback:"))
        && evidence.unavailable(running, session, policy_sha256)
}

/// What the host does about a strategy that ran and lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Nothing to do: the strategy did not lose, or there is nothing to rotate
    /// to.
    Keep,
    /// Rotate to this strategy.
    Rotate(String),
    /// Keep this session's incumbent and record why.
    Hold {
        reason: String,
        awaiting: Vec<String>,
    },
}

/// The strategy to run now, or why the host kept the one that ran.
pub(crate) fn select_on_loss(
    running: &str,
    results: &[StrategySessionResult],
    alternatives: &[String],
    evidence: &Evidence,
    session: NaiveDate,
    policy_sha256: &str,
) -> Step {
    if !lost(results, running) {
        return Step::Keep;
    }
    // An accepted strategy that lost with no usable comparison leaves for the
    // first configured fallback instead of holding until one appears.
    if !running.starts_with("fallback:")
        && let Some(fallback) = alternatives
            .iter()
            .find(|id| id.starts_with("fallback:"))
            .filter(|id| {
                fallback_override(Some(id), evidence, Some(running), session, policy_sha256)
            })
    {
        return Step::Rotate(fallback.clone());
    }
    match evidence.recommendation(Some(running), session, policy_sha256) {
        Step::Keep => Step::hold("comparison_required"),
        Step::Rotate(target) if !alternatives.contains(&target) => {
            Step::hold("comparison_challenger_unavailable")
        }
        step => step,
    }
}

impl Step {
    fn hold(reason: &str) -> Self {
        Self::Hold {
            reason: reason.to_owned(),
            awaiting: Vec::new(),
        }
    }
}

impl Evidence {
    /// Whether no usable comparison speaks to `running` this session: none
    /// ran, the jobs were refused or unreadable, or the finished one was frozen
    /// for another incumbent or policy or does not cover the session. A
    /// comparison still in flight is not unavailable: the host waits for it.
    pub(crate) fn unavailable(
        &self,
        running: Option<&str>,
        session: NaiveDate,
        current_policy: &str,
    ) -> bool {
        match self {
            Evidence::None | Evidence::Refused(_) => true,
            Evidence::Pending(_) => false,
            Evidence::Finished {
                incumbent,
                policy_sha256,
                result,
            } => {
                Some(incumbent.as_str()) != running
                    || policy_sha256 != current_policy
                    || !covers(result, session)
            }
        }
    }

    pub(crate) fn recommendation(
        &self,
        running: Option<&str>,
        session: NaiveDate,
        current_policy: &str,
    ) -> Step {
        match self {
            Evidence::None => Step::Keep,
            Evidence::Pending(awaiting) => Step::Hold {
                reason: "comparison_pending".into(),
                awaiting: awaiting.clone(),
            },
            Evidence::Refused(reason) => Step::hold(reason),
            Evidence::Finished {
                incumbent,
                policy_sha256,
                result,
            } => {
                if Some(incumbent.as_str()) != running {
                    return Step::hold("comparison_incumbent_mismatch");
                }
                if policy_sha256 != current_policy {
                    return Step::hold("comparison_policy_mismatch");
                }
                let retention = &result["retention"];
                if retention["keep"].as_str() != running {
                    return Step::hold("comparison_incomplete");
                }
                let Some(challenger) = retention["challenger"].as_str() else {
                    return Step::hold(
                        retention["reason"]
                            .as_str()
                            .unwrap_or("comparison_incomplete"),
                    );
                };
                if !covers(result, session) {
                    return Step::hold("comparison_stale");
                }
                Step::Rotate(challenger.to_owned())
            }
        }
    }
}

/// Check a lane's cash switch against this session's comparison. `Ok(Some)`
/// names the override that let a fallback or stand-down through without one.
pub(crate) fn check_lane_switch(
    c: &Config,
    running: Option<&str>,
    target: Option<&str>,
    planner_sha256: &str,
    now: i64,
) -> Result<Option<&'static str>> {
    if target == running {
        return Ok(None);
    }
    let evidence = comparison_evidence(c, c.session, Lane::Desk.as_str())
        .unwrap_or_else(|_| Evidence::Refused("strategy_replay_jobs_unreadable".into()));
    let policy = policy_sha256(c, planner_sha256)?;
    let (reason, awaiting) = match lane_switch(&evidence, running, target, c.session, &policy) {
        Ok(allowed) => return Ok(allowed),
        Err(held) => held,
    };
    let error = if awaiting.is_empty() {
        format!("agent_strategy_select_comparison_held: {reason}")
    } else {
        format!(
            "agent_strategy_select_comparison_pending: {}",
            awaiting.join(",")
        )
    };
    if let Some(running) = running {
        Hold::write(
            c,
            c.session,
            &Hold {
                running: running.into(),
                reason,
                awaiting,
                at_ms: now,
            },
        )?;
    }
    Err(error.into())
}

/// The comparison's verdict on a lane switch from `running` to `target`:
/// allowed (with the override that allowed it, if any), or held with a reason
/// and what it waits for.
fn lane_switch(
    evidence: &Evidence,
    running: Option<&str>,
    target: Option<&str>,
    session: NaiveDate,
    policy: &str,
) -> std::result::Result<Option<&'static str>, (String, Vec<String>)> {
    if target == running {
        return Ok(None);
    }
    if fallback_override(target, evidence, running, session, policy) {
        return Ok(Some(COMPARISON_UNAVAILABLE_FALLBACK));
    }
    if target.is_none() {
        return Ok(None);
    }
    match evidence.recommendation(running, session, policy) {
        Step::Keep if running.is_none() => Ok(None),
        Step::Keep => Err(("comparison_required".into(), Vec::new())),
        Step::Rotate(challenger) if Some(challenger.as_str()) == target => Ok(None),
        Step::Rotate(_) => Err(("comparison_challenger_mismatch".into(), Vec::new())),
        Step::Hold { reason, awaiting } => Err((reason, awaiting)),
    }
}

fn covers(batch: &Value, session: NaiveDate) -> bool {
    let day = session.to_string();
    let date = |field: &str| {
        batch["window"][field]
            .as_str()
            .and_then(|text| text.parse::<NaiveDate>().ok())
    };
    matches!((date("from_day"), date("to_day")), (Some(from), Some(to)) if from <= session && session <= to)
        && batch["legs"].as_array().is_some_and(|legs| {
            !legs.is_empty()
                && legs.iter().all(|leg| {
                    leg["tape"]["dates"]
                        .as_array()
                        .is_some_and(|days| days.iter().any(|d| d.as_str() == Some(&day)))
                })
        })
}

/// Whether this session's own results say the strategy ran and lost.
fn lost(results: &[StrategySessionResult], id: &str) -> bool {
    results
        .iter()
        .find(|result| result.strategy_id == id)
        .is_some_and(|result| result.lost_this_session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::finance::Amount;

    fn result(id: &str, net: Option<&str>) -> StrategySessionResult {
        StrategySessionResult {
            strategy_id: id.into(),
            selected_at_ms: Some(1),
            selected_reason: None,
            outcomes: Default::default(),
            evaluations: 1,
            applied_actions: 1,
            refused_actions: 0,
            fills: 1,
            net_pnl_after_costs: net.map(str::to_owned),
            ran: true,
            lost_this_session: net.is_some_and(|net| Amount::parse(net).unwrap() < Amount::ZERO),
        }
    }

    fn alternatives(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn session() -> NaiveDate {
        "2026-12-01".parse().unwrap()
    }

    fn window(from: &str, to: &str) -> Value {
        serde_json::json!({"from_day":from,"to_day":to,"from_ms":0,"to_ms":1})
    }

    fn batch(incumbent: &str, covered: (&str, &str), challenger: Option<&str>) -> Evidence {
        Evidence::Finished {
            incumbent: incumbent.into(),
            policy_sha256: "fixture".into(),
            result: serde_json::json!({
                "window": window(covered.0, covered.1),
                "legs": [{"tape":{"dates":[covered.1]}}],
                "retention": {
                    "keep": incumbent,
                    "challenger": challenger,
                    "reason": if challenger.is_some() {"challenger_ahead"} else {"comparison_incomplete"},
                }
            }),
        }
    }

    #[test]
    fn only_a_strategy_that_ran_and_lost_this_session_rotates() {
        let results = [result("fallback:won", Some("120"))];
        let fallbacks = alternatives(&["fallback:won", "fallback:other"]);
        for running in ["fallback:won", "fallback:absent"] {
            assert_eq!(
                select_on_loss(
                    running,
                    &results,
                    &fallbacks,
                    &Evidence::None,
                    session(),
                    "fixture"
                ),
                Step::Keep
            );
        }
    }

    #[test]
    fn diagnostic_evidence_governs_the_rotation_it_was_frozen_for() {
        let results = [
            result("fallback:lost", Some("-120")),
            result("fallback:fresh", Some("120")),
        ];
        let fallbacks = alternatives(&["fallback:lost", "fallback:fresh"]);
        let rotate = |evidence: &Evidence| {
            select_on_loss(
                "fallback:lost",
                &results,
                &fallbacks,
                evidence,
                session(),
                "fixture",
            )
        };
        assert_eq!(rotate(&Evidence::None), Step::hold("comparison_required"));
        // A comparison still in flight, or one a stopped process left behind,
        // keeps the incumbent and names what it waits for.
        assert_eq!(
            rotate(&Evidence::Pending(vec!["compare-0".into()])),
            Step::Hold {
                reason: "comparison_pending".into(),
                awaiting: vec!["compare-0".into()]
            }
        );
        // A complete batch that names a challenger rotates to it.
        assert_eq!(
            rotate(&batch(
                "fallback:lost",
                ("2026-12-01", "2026-12-01"),
                Some("fallback:fresh")
            )),
            Step::Rotate("fallback:fresh".into())
        );
        // A batch that named none keeps the incumbent and keeps its reason.
        assert_eq!(
            rotate(&batch("fallback:lost", ("2026-12-01", "2026-12-01"), None)),
            Step::Hold {
                reason: "comparison_incomplete".into(),
                awaiting: Vec::new()
            }
        );
        // A batch frozen for the strategy the lane has since left is not about
        // the one that lost.
        assert_eq!(
            rotate(&batch(
                "fallback:other",
                ("2026-12-01", "2026-12-01"),
                Some("fallback:fresh")
            )),
            Step::Hold {
                reason: "comparison_incumbent_mismatch".into(),
                awaiting: Vec::new()
            }
        );
        // A batch over yesterday does not describe today's loss.
        assert_eq!(
            rotate(&batch(
                "fallback:lost",
                ("2026-11-30", "2026-11-30"),
                Some("fallback:fresh")
            )),
            Step::Hold {
                reason: "comparison_stale".into(),
                awaiting: Vec::new()
            }
        );
    }
}
