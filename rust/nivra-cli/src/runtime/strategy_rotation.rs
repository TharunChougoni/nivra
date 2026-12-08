//! The host's cash rotation: one deterministic decision path.
//!
//! [`choose`] picks which strategy may take new cash risk from the book's
//! own results, the library's runnable versions and configured fallbacks, and
//! the latest comparison the host queued this session. Two proposers reach it:
//! the host's own scan, on a loss trigger or at the session boundary, and the
//! desk lane's `strategy_select` advice once its turn completes ok. The host
//! queues the comparison replays it needs itself; no model turn starts or
//! reads one.
//!
//! A strategy that ran and lost this session can rotate in code even after the
//! lane spends its budget, intraday as soon as the session's comparison proves
//! a better eligible challenger. A completed comparison must name an eligible
//! challenger before the host rotates to an accepted strategy. Without a
//! usable comparison (none ran, it was refused, or it speaks to another
//! incumbent, policy or session) a losing cash sleeve may still leave for a
//! configured fallback, recorded as [`COMPARISON_UNAVAILABLE_FALLBACK`], so a
//! lost comparison never pins a losing strategy in place. A strategy that is
//! not losing leaves for a fallback without a comparison only when one cannot
//! run.
use crate::runtime::decision_journal::StrategySessionResult;
use crate::runtime::harness::research::{comparison::policy_sha256, comparison_evidence};
use crate::runtime::strategy_library::{Library, choice};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::finance::Amount;
use nivra_core::selection::{PolicyFilterInput, SelectionPolicy};
use nivra_core::sleeve::Sleeve;
use selection::{Decision, Selection, SelectionRecord};
use serde_json::Value;

pub(crate) mod selection;

/// What this session's host comparisons say about the strategy that ran.
#[derive(Clone, Debug, Default)]
pub(crate) enum Evidence {
    /// The host queued no comparison this session.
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
/// configured fallback or a stand-down, a strategy runs, no usable comparison
/// speaks to it, and either the strategy lost this session or the comparison
/// was refused and cannot run. Accepted-to-accepted switches always need the
/// comparison.
pub(crate) fn fallback_override(
    target: Option<&str>,
    evidence: &Evidence,
    running: Option<&str>,
    losing: bool,
    session: NaiveDate,
    policy_sha256: &str,
) -> bool {
    running.is_some()
        && target.is_none_or(|target| target.starts_with("fallback:"))
        && (losing || matches!(evidence, Evidence::Refused(_)))
        && evidence.unavailable(running, session, policy_sha256)
}

/// What a proposer asks of the cash sleeve, before the selector ratifies it.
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

impl Step {
    fn hold(reason: &str) -> Self {
        Self::Hold {
            reason: reason.to_owned(),
            awaiting: Vec::new(),
        }
    }
}

/// Who proposes a change to the cash sleeve.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Proposer<'a> {
    /// The host's own scan; `losing` when a loss trigger fired.
    Host { losing: bool },
    /// The desk lane's `strategy_select` advice after its turn completed ok:
    /// a target, or a stand-down (`None`) with its reason.
    Desk {
        turn_id: &'a str,
        target: Option<&'a str>,
        reason: &'a str,
    },
}

/// Everything the host freezes at the cutoff to choose for the cash sleeve.
pub(crate) struct Book {
    pub session: NaiveDate,
    /// Only evidence frozen before this can win.
    pub cutoff_ms: i64,
    pub now_ms: i64,
    /// What the executor runs now.
    pub running: Option<String>,
    /// Why nothing runs, when nothing does.
    pub running_blocked: Option<&'static str>,
    /// What each strategy that ran this session did, from the book.
    pub results: Vec<StrategySessionResult>,
    /// Runnable library versions, then configured fallbacks.
    pub eligible: Vec<String>,
    /// The latest comparison the host queued this session.
    pub evidence: Evidence,
    /// The comparison policy the evidence must be frozen under.
    pub comparison_policy: String,
    pub owner_pinned: bool,
    pub last_switch_session: Option<NaiveDate>,
    pub session_boundary: bool,
    pub risk_capacity_ok: bool,
    pub capital: Amount,
}

/// The book's state the caller already holds: its results and the clock.
pub(crate) struct Moment {
    pub results: Vec<StrategySessionResult>,
    pub cutoff_ms: i64,
    pub now_ms: i64,
    pub session_boundary: bool,
    /// The book can take new risk: not halted or stopped.
    pub book_open: bool,
}

impl Book {
    /// Freeze the cash sleeve's inputs at the cutoff.
    pub(crate) fn read(
        c: &Config,
        policy: &choice::ChoicePolicy,
        library: &Library,
        moment: Moment,
    ) -> Result<Self> {
        let choice = choice::choose(library, policy)?;
        let running = choice.running.as_ref().map(|running| running.run_id());
        let mut eligible: Vec<String> = choice
            .runnable(library)
            .into_iter()
            .map(|entry| entry.strategy_id.clone())
            .collect();
        eligible.extend(
            policy
                .fallback
                .iter()
                .map(|name| format!("fallback:{name}")),
        );
        Ok(Self {
            session: c.session,
            cutoff_ms: moment.cutoff_ms,
            now_ms: moment.now_ms,
            running_blocked: running.is_none().then_some(choice.reason).flatten(),
            running,
            results: moment.results,
            eligible,
            evidence: latest_comparison(c),
            comparison_policy: policy_sha256(c, &policy.policy_sha256)?,
            owner_pinned: choice.resolved.pinned.is_some(),
            last_switch_session: SelectionRecord::read(c, Sleeve::Cash)?
                .and_then(|record| record.last_switch_session),
            session_boundary: moment.session_boundary,
            risk_capacity_ok: moment.book_open && c.sleeves.cash.capital > Amount::ZERO,
            capital: c.sleeves.cash.capital,
        })
    }

    /// Whether a fresh host comparison could answer for the running strategy:
    /// none ran this session, or the latest was frozen for another incumbent
    /// or policy, or does not cover the session. A refused one is not asked
    /// again: the host would only be refused again.
    pub(crate) fn wants_comparison(&self) -> bool {
        self.running.is_some()
            && match self.evidence {
                Evidence::Pending(_) | Evidence::Refused(_) => false,
                Evidence::None | Evidence::Finished { .. } => self.evidence.unavailable(
                    self.running.as_deref(),
                    self.session,
                    &self.comparison_policy,
                ),
            }
    }
}

/// The latest host comparison this session. An unreadable job directory is a
/// refusal, never a crash.
pub(crate) fn latest_comparison(c: &Config) -> Evidence {
    comparison_evidence(c, c.session)
        .unwrap_or_else(|_| Evidence::Refused("strategy_replay_jobs_unreadable".into()))
}

/// The host's decision on one proposal, and the record that keeps it.
pub(crate) struct Choice {
    pub proposal: Step,
    pub decision: Decision,
    pub record: SelectionRecord,
}

/// The one deterministic cash decision. The proposer suggests; the selector
/// ratifies against the book's results, the eligible set and the latest
/// comparison. The same inputs always choose the same way, whoever proposed.
pub(crate) fn choose(book: &Book, library: &Library, proposer: Proposer<'_>) -> Choice {
    let running = book.running.as_deref();
    let (proposal, stand_down, authority, turn_id) = match proposer {
        Proposer::Host { losing } => (host_proposal(book, losing), None, "host", None),
        Proposer::Desk {
            turn_id,
            target,
            reason,
        } => (
            // Choosing the incumbent again ratifies it; standing down
            // proposes no strategy at all.
            match target {
                Some(id) if Some(id) != running => Step::Rotate(id.to_owned()),
                _ => Step::Keep,
            },
            target.is_none().then_some(reason),
            "lane",
            Some(turn_id),
        ),
    };
    let target = match &proposal {
        Step::Rotate(target) => Some(target.as_str()),
        _ => None,
    };
    let (challenger_mandate, current_hashes) =
        selection::target_mandate_and_hashes(library, target);
    let selection_policy = SelectionPolicy::frozen();
    let input = Selection {
        sleeve: Sleeve::Cash,
        authority,
        turn_id,
        session: book.session,
        cutoff_ms: book.cutoff_ms,
        incumbent: running,
        incumbent_blocked: book.running_blocked,
        eligible: &book.eligible,
        evidence: &book.evidence,
        policy_sha256: &book.comparison_policy,
        selection_policy: &selection_policy,
        filters: PolicyFilterInput {
            sleeve: Sleeve::Cash,
            challenger_mandate,
            current_hashes,
            fresh_coverage: selection::evidence_fresh_coverage(&book.evidence),
            risk_capacity_ok: book.risk_capacity_ok,
            session: book.session,
            session_boundary: book.session_boundary,
            incumbent_losing: running.is_some_and(|running| lost(&book.results, running)),
            last_switch_session: book.last_switch_session,
            capital: book.capital,
        },
        owner_pinned: book.owner_pinned,
        proposal: proposal.clone(),
        stand_down,
        now_ms: book.now_ms,
    };
    let decision = selection::select(&input);
    let record = SelectionRecord::of(&input, &decision);
    Choice {
        proposal,
        decision,
        record,
    }
}

/// What the host's own scan proposes: leave a strategy that ran and lost, or
/// follow the comparison's challenger. The selector decides whether that may
/// happen before the boundary.
fn host_proposal(book: &Book, losing: bool) -> Step {
    let Some(running) = book.running.as_deref() else {
        return Step::Keep;
    };
    if losing {
        return select_on_loss(
            running,
            &book.results,
            &book.eligible,
            &book.evidence,
            book.session,
            &book.comparison_policy,
        );
    }
    match book
        .evidence
        .recommendation(Some(running), book.session, &book.comparison_policy)
    {
        Step::Rotate(target) if !book.eligible.contains(&target) => {
            Step::hold("comparison_challenger_unavailable")
        }
        step => step,
    }
}

/// The strategy to run now, or why the host kept the one that ran.
fn select_on_loss(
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
                fallback_override(
                    Some(id),
                    evidence,
                    Some(running),
                    true,
                    session,
                    policy_sha256,
                )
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

    fn book(running: &str, evidence: Evidence, results: Vec<StrategySessionResult>) -> Book {
        Book {
            session: session(),
            cutoff_ms: 200,
            now_ms: 200,
            running: Some(running.into()),
            running_blocked: None,
            results,
            eligible: alternatives(&["accepted-x", "accepted-y", "fallback:calm"]),
            evidence,
            comparison_policy: "fixture".into(),
            owner_pinned: false,
            last_switch_session: None,
            session_boundary: false,
            risk_capacity_ok: true,
            capital: Amount::from_integer(100_000),
        }
    }

    #[test]
    fn a_lost_comparison_never_pins_a_losing_cash_strategy() {
        let tmp = tempfile::tempdir().unwrap();
        let library = Library::at(tmp.path().to_path_buf());
        let lost = vec![result("accepted-x", Some("-120"))];
        let switch = Decision::Switch {
            to: "fallback:calm".into(),
            reason: COMPARISON_UNAVAILABLE_FALLBACK.into(),
        };
        let stale = batch(
            "accepted-x",
            ("2026-11-27", "2026-11-30"),
            Some("accepted-y"),
        );
        let refused = Evidence::Refused("strategy_replay_process_stopped".into());
        for (evidence, asks) in [(refused, false), (Evidence::None, true), (stale, true)] {
            let book = book("accepted-x", evidence, lost.clone());
            // Only a comparison that could answer for the incumbent is asked
            // for again; a refused one would only be refused again.
            assert_eq!(book.wants_comparison(), asks);
            let desk = |target| {
                choose(
                    &book,
                    &library,
                    Proposer::Desk {
                        turn_id: "turn-1",
                        target,
                        reason: "flat tape",
                    },
                )
                .decision
            };
            // The desk lane may leave for a fallback or stand down, visibly.
            assert_eq!(desk(Some("fallback:calm")), switch);
            assert_eq!(
                desk(None),
                Decision::StandDown {
                    reason: "flat tape".into()
                }
            );
            // An accepted challenger still needs the comparison.
            assert!(matches!(desk(Some("accepted-y")), Decision::Keep { .. }));
            // The host leaves a losing accepted strategy for the fallback
            // through the same rule, under the override reason.
            let host = choose(&book, &library, Proposer::Host { losing: true });
            assert_eq!(host.proposal, Step::Rotate("fallback:calm".into()));
            assert_eq!(host.decision, switch);
            assert_eq!(host.record.authority, "host");
        }
        // A strategy that is not losing leaves for a fallback without a
        // comparison only when one cannot run.
        for (evidence, decision) in [
            (
                Evidence::None,
                Decision::Keep {
                    reason: "comparison_required".into(),
                    awaiting: Vec::new(),
                },
            ),
            (
                Evidence::Refused("comparison_window_protected".into()),
                switch.clone(),
            ),
        ] {
            let book = book("accepted-x", evidence, Vec::new());
            let desk = choose(
                &book,
                &library,
                Proposer::Desk {
                    turn_id: "turn-1",
                    target: Some("fallback:calm"),
                    reason: "flat tape",
                },
            );
            assert_eq!(desk.decision, decision);
        }
        // A comparison still in flight is waited for, not overridden or asked
        // for twice.
        let book = book(
            "accepted-x",
            Evidence::Pending(vec!["compare-0".into()]),
            lost,
        );
        assert!(!book.wants_comparison());
        let held = Decision::Keep {
            reason: "comparison_pending".into(),
            awaiting: vec!["compare-0".into()],
        };
        let desk = choose(
            &book,
            &library,
            Proposer::Desk {
                turn_id: "turn-1",
                target: Some("fallback:calm"),
                reason: "flat tape",
            },
        );
        assert_eq!(desk.decision, held);
        assert_eq!(desk.record.authority, "lane");
        assert_eq!(
            choose(&book, &library, Proposer::Host { losing: true }).decision,
            held
        );
    }
}
