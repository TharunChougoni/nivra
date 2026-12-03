//! The host's own strategy rotation rule.
//!
//! The equity lane's playbook asks for the same order, but the rule cannot
//! depend on a model turn: a strategy that ran and lost this session rotates in
//! code, whether or not the lane has budget left and whatever the model would
//! have said. The book's own `strategies.session_results` answers "ran and lost
//! this session" without the model.
//!
//! Order: an alternative that has not lost this session, in the order the
//! planner prefers it (a runnable accepted version, then the configured
//! fallbacks). When every alternative lost too, the smallest session loss after
//! costs wins, and a tie keeps the running strategy so the book does not flip
//! between equals.
//!
//! A diagnostic comparison, once the lane has asked for one, governs the
//! rotation instead of the session's own losses. Evidence that is still running,
//! was refused, was frozen for another strategy or does not cover this session
//! keeps the incumbent with a durable reason: the host never rotates on partial
//! evidence.
use crate::runtime::decision_journal::StrategySessionResult;
use crate::runtime::{
    Config, Result,
    agent::Lane,
    harness::research::{comparison::policy_sha256, comparison_evidence},
};
use chrono::NaiveDate;
use nivra_core::finance::Amount;
use serde_json::Value;

mod hold;
pub(crate) mod selection;
pub(super) use hold::Hold;

/// What this session's diagnostic comparisons say about the strategy that ran.
#[derive(Clone, Debug, Default)]
pub(crate) enum Evidence {
    /// Use the session's own results.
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
    match evidence.recommendation(Some(running), session, policy_sha256) {
        Step::Keep => target(running, results, alternatives).map_or(Step::Keep, Step::Rotate),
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

pub(crate) fn check_lane_switch(
    c: &Config,
    running: Option<&str>,
    target: Option<&str>,
    planner_sha256: &str,
    now: i64,
) -> Result<()> {
    if target == running {
        return Ok(());
    }
    let evidence = comparison_evidence(c, c.session, Lane::Equity.as_str())
        .unwrap_or_else(|_| Evidence::Refused("strategy_replay_jobs_unreadable".into()));
    let policy = policy_sha256(c, planner_sha256)?;
    let (reason, awaiting) = match evidence.recommendation(running, c.session, &policy) {
        Step::Keep => return Ok(()),
        Step::Rotate(challenger) if Some(challenger.as_str()) == target => return Ok(()),
        Step::Rotate(_) => ("comparison_challenger_mismatch".into(), Vec::new()),
        Step::Hold { reason, awaiting } => (reason, awaiting),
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

/// The strategy to run now on this session's own results, or `None` to keep the
/// running one.
fn target(
    running: &str,
    results: &[StrategySessionResult],
    alternatives: &[String],
) -> Option<String> {
    let result = |id: &str| results.iter().find(|result| result.strategy_id == id);
    let lost = |id: &str| result(id).is_some_and(|result| result.lost_this_session);
    let net = |id: &str| {
        result(id)
            .and_then(|result| result.net_pnl_after_costs.as_deref())
            .and_then(|text| Amount::parse(text).ok())
    };
    let alternatives: Vec<&String> = alternatives
        .iter()
        .filter(|id| id.as_str() != running)
        .collect();
    if let Some(fresh) = alternatives.iter().find(|id| !lost(id)) {
        return Some((*fresh).clone());
    }
    // Every alternative lost too: the smallest loss wins, which is the largest
    // net, and the running strategy keeps a tie.
    let mut best = running.to_owned();
    let mut least_loss = net(running);
    for id in &alternatives {
        let Some(candidate) = net(id) else {
            continue;
        };
        if least_loss.is_none_or(|best| candidate > best) {
            best = (*id).clone();
            least_loss = Some(candidate);
        }
    }
    (best != running).then_some(best)
}

/// Why the host rotated, for the library control log and the next brief.
pub(crate) fn reason(
    running: &str,
    target: &str,
    results: &[StrategySessionResult],
    target_lost: bool,
) -> String {
    let net = |id: &str| {
        results
            .iter()
            .find(|result| result.strategy_id == id)
            .and_then(|result| result.net_pnl_after_costs.clone())
    };
    let left = net(running).unwrap_or_else(|| "no lot".into());
    let why = if target_lost {
        "lost least"
    } else {
        "has not lost this session"
    };
    match net(target) {
        Some(net) => format!(
            "host rotation: {running} ran and lost this session ({left} after costs); {target} {why} ({net})"
        ),
        None => format!(
            "host rotation: {running} ran and lost this session ({left} after costs); {target} {why}"
        ),
    }
}

/// Whether this session's own results say the strategy ran and lost.
pub(crate) fn lost(results: &[StrategySessionResult], id: &str) -> bool {
    results
        .iter()
        .find(|result| result.strategy_id == id)
        .is_some_and(|result| result.lost_this_session)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_first_alternative_that_has_not_lost_today_wins() {
        let results = [
            result("fallback:lost", Some("-120")),
            result("fallback:tried", Some("-40")),
        ];
        let fallbacks = alternatives(&["fallback:lost", "fallback:tried", "accepted"]);
        assert_eq!(
            target("fallback:lost", &results, &fallbacks),
            Some("accepted".into())
        );
        // The running strategy is never its own rotation.
        assert_eq!(
            target("fallback:lost", &results, &alternatives(&["fallback:lost"])),
            None
        );
    }

    #[test]
    fn when_every_alternative_lost_the_smallest_loss_wins_and_ties_keep() {
        let results = [
            result("fallback:a", Some("-120")),
            result("fallback:b", Some("-60")),
            result("fallback:c", Some("-90")),
        ];
        let fallbacks = alternatives(&["fallback:a", "fallback:b", "fallback:c"]);
        assert_eq!(
            target("fallback:a", &results, &fallbacks),
            Some("fallback:b".into())
        );
        // Equal losses keep the running strategy: no flip between equals.
        let tied = [
            result("fallback:a", Some("-60")),
            result("fallback:b", Some("-60")),
        ];
        assert_eq!(
            target(
                "fallback:a",
                &tied,
                &alternatives(&["fallback:a", "fallback:b"])
            ),
            None
        );
    }

    /// Roadmap milestone 1: once a diagnosis is in play, only its own complete
    /// evidence rotates the book. A running comparison, a crash, a batch frozen
    /// for another strategy, a window that does not cover today and a batch that
    /// named no challenger all keep this session's incumbent with a reason.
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
        // Without a comparison the session's own rule still rotates, so a book
        // outside the diagnostic trigger behaves as before.
        assert_eq!(
            rotate(&Evidence::None),
            Step::Rotate("fallback:fresh".into())
        );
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

    #[test]
    fn the_reason_names_both_results_after_costs() {
        let results = [
            result("fallback:a", Some("-120")),
            result("fallback:b", Some("-60")),
        ];
        let reason = self::reason("fallback:a", "fallback:b", &results, true);
        assert!(
            reason.contains("fallback:a ran and lost this session (-120"),
            "{reason}"
        );
        assert!(reason.contains("fallback:b lost least (-60)"), "{reason}");
    }
}
