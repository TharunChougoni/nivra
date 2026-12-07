//! Per-sleeve selection: the durable record of which strategy may take new
//! risk on one sleeve, and the deterministic policy that makes the call.
//!
//! Roadmap milestone 4. One record per sleeve carries the decision cutoff, the
//! sleeve's current identity and whether it was still eligible, the
//! challenger the comparable result named, the compared window, the paired
//! after-cost result on the legs' common dates, the cash baseline a
//! stand-down keeps, the decision with a durable reason, and the next session
//! boundary the sleeve is reviewed at.
//!
//! The policy only accepts comparison evidence that was available at the
//! cutoff, and a tie or insufficient evidence keeps the incumbent: the sleeve
//! never switches on partial evidence. Owner precedence is unchanged: a pin
//! outranks every selection, and a challenger that cannot run on this build —
//! an edited source hash, a version with nothing behind it — cannot win by
//! default.
//!
//! Cash replay and paper selection both route through this policy. Before
//! promoting the selector, freeze the policy and compare it against today's rotation with a
//! fixed incumbent and cash (milestone 4 acceptance).
use super::{Evidence, Step};
use crate::runtime::{Config, Result};
use chrono::{NaiveDate, Timelike};
use nivra_core::finance::Amount;
use nivra_core::selection::{LegMetrics, PolicyFilterInput, SelectionPolicy, sleeve_mandate};
use nivra_core::sleeve::Sleeve;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static UPDATES: Mutex<()> = Mutex::new(());

const MAX_RECORD_BYTES: u64 = 64 * 1024;

/// What the selector chose for one sleeve at one cutoff, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Decision {
    /// The incumbent keeps the sleeve.
    Keep {
        reason: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        awaiting: Vec<String>,
    },
    /// No selected strategy takes new risk: the book stays on the configured
    /// fallback or in cash, and existing lots keep their exit protection.
    StandDown { reason: String },
    /// The named strategy takes new risk from the cutoff.
    Switch { to: String, reason: String },
}

/// One sleeve's selection record. The latest record is what the next scan, a
/// restart and the dashboard read; `triggers.ndjson` keeps the history.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SelectionRecord {
    /// The sleeve this selection governs.
    pub sleeve: Sleeve,
    /// The authority that proposed: `host` rotation or an equity `lane` turn.
    pub authority: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// The session boundary this selection was made at.
    pub session: NaiveDate,
    /// The decision cutoff: only evidence submitted before it can win.
    pub cutoff_ms: i64,
    /// The sleeve's identity at the cutoff, when one took risk.
    pub incumbent: Option<String>,
    /// Whether the incumbent could take new risk at the cutoff.
    pub incumbent_eligible: bool,
    /// The challenger the comparable result named, when one was ahead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub challenger: Option<String>,
    /// The window the comparable result covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<Value>,
    /// The paired after-cost result on the legs' common dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparable: Option<Value>,
    /// The cash baseline a stand-down keeps: no new risk, no return.
    pub cash_baseline: Value,
    pub decision: Decision,
    /// The comparison the decision read, when one existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    /// An owner pin holds the sleeve: it outranks every selection.
    pub owner_pinned: bool,
    /// The frozen selection policy digest that governed this decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_sha256: Option<String>,
    /// The most recent session on which this sleeve switched strategies, used
    /// to enforce the frozen cooldown across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_switch_session: Option<NaiveDate>,
    /// The next session boundary the sleeve is reviewed at.
    pub next_review: NaiveDate,
    pub at_ms: i64,
}

/// The selector's inputs, frozen at the cutoff.
pub(crate) struct Selection<'a> {
    pub sleeve: Sleeve,
    /// `host` rotation or an equity `lane` turn.
    pub authority: &'static str,
    pub turn_id: Option<&'a str>,
    pub session: NaiveDate,
    /// The decision cutoff: only evidence submitted before it can win.
    pub cutoff_ms: i64,
    /// The sleeve's identity at the cutoff, when one took risk.
    pub incumbent: Option<&'a str>,
    /// Why the incumbent cannot take new risk here, when it cannot.
    pub incumbent_blocked: Option<&'a str>,
    /// The strategies that may take new risk at the cutoff.
    pub eligible: &'a [String],
    /// What this session's comparisons say about the incumbent.
    pub evidence: &'a Evidence,
    /// The comparison policy the evidence must be frozen under.
    pub policy_sha256: &'a str,
    /// Frozen selection policy (margin, switch cost, cooldown, risk limits).
    pub selection_policy: &'a SelectionPolicy,
    /// Frozen filter inputs (mandate, hashes, coverage, risk capacity, boundary).
    pub filters: PolicyFilterInput,
    /// An owner pin holds the sleeve: it outranks every selection.
    pub owner_pinned: bool,
    /// What the rotation rule proposed: keep, hold, or rotate to a target.
    pub proposal: Step,
    /// A stand-down proposal and its reason, when the lane stood down.
    pub stand_down: Option<&'a str>,
    pub now_ms: i64,
}

/// True when `now` falls at a fixed session boundary (before session open or at/after close).
pub(crate) fn is_session_boundary(c: &Config, now: i64) -> bool {
    let local = crate::runtime::local(now);
    let minute = local.hour() * 60 + local.minute();
    minute < c.execution.session_start_minute || minute >= c.execution.session_end_minute
}

/// Resolve a challenger's mandate and whether its hashes/build are current.
pub(crate) fn target_mandate_and_hashes(
    library: &crate::runtime::strategy_library::Library,
    target: Option<&str>,
) -> (Option<nivra_core::market::PaperMandate>, bool) {
    let Some(id) = target else {
        return (None, true);
    };
    if id.starts_with("fallback:") {
        return (Some(nivra_core::market::PaperMandate::CashEquity), true);
    }
    match library.get(id) {
        Ok(Some(entry)) => {
            let current = matches!(library.entry_build_mismatch(&entry), Ok(None));
            (entry.metadata.mandate, current)
        }
        _ => (None, false),
    }
}

/// True when the comparison evidence reports fresh quote coverage (or when no
/// finished batch is governing an initial selection).
pub(crate) fn evidence_fresh_coverage(evidence: &Evidence) -> bool {
    match evidence {
        Evidence::Finished { result, .. } => {
            let Some(legs) = result["legs"].as_array() else {
                return false;
            };
            !legs.is_empty()
                && legs.iter().all(|leg| {
                    let tape = &leg["tape"];
                    tape["observation_coverage"]["calls_with_fresh_quote"]
                        .as_u64()
                        .or_else(|| tape["strategy_calls"].as_u64())
                        .unwrap_or(0)
                        > 0
                })
        }
        _ => true,
    }
}

/// The selection policy. Deterministic: the same inputs frozen at the same
/// cutoff always choose the same way, whatever a model turn would have said.
pub(crate) fn select(selection: &Selection<'_>) -> Decision {
    // Owner precedence: the pin is the authority; the selector only records
    // why the sleeve ignores every other proposal.
    if selection.owner_pinned {
        return Decision::Keep {
            reason: "selection_owner_pinned".into(),
            awaiting: Vec::new(),
        };
    }
    match selection.proposal.clone() {
        // Nothing proposed: the incumbent stays, or the sleeve stands down
        // when nothing eligible can take new risk.
        Step::Keep => match selection.stand_down {
            Some(reason) => Decision::StandDown {
                reason: reason.into(),
            },
            None => match (selection.incumbent, selection.incumbent_blocked) {
                (Some(_), None) => Decision::Keep {
                    reason: "selection_incumbent_retained".into(),
                    awaiting: Vec::new(),
                },
                (_, Some(blocked)) => Decision::StandDown {
                    reason: blocked.into(),
                },
                (None, None) => Decision::StandDown {
                    reason: "selection_no_incumbent".into(),
                },
            },
        },
        // Pending, refused, stale, inconclusive or mismatched evidence keeps
        // the incumbent with its durable reason: the sleeve never switches on
        // partial evidence.
        Step::Hold { reason, awaiting } => Decision::Keep { reason, awaiting },
        Step::Rotate(target) => {
            // No usable comparison cannot hold a cash sleeve on its
            // incumbent: a configured fallback may still take it, visibly.
            if super::fallback_override(
                Some(&target),
                selection.evidence,
                selection.incumbent,
                selection.session,
                selection.policy_sha256,
            ) {
                if !selection.eligible.contains(&target) {
                    return ineligible(selection, "selection_challenger_ineligible");
                }
                return Decision::Switch {
                    to: target,
                    reason: super::COMPARISON_UNAVAILABLE_FALLBACK.into(),
                };
            }
            match selection.evidence.recommendation(
                selection.incumbent,
                selection.session,
                selection.policy_sha256,
            ) {
                // The evidence names another winner: the proposal cannot
                // stand.
                Step::Rotate(named) if named != target => {
                    return ineligible(selection, "selection_challenger_mismatch");
                }
                // Evidence that cannot name a winner governs the proposal: a
                // runnable incumbent keeps the sleeve with its reason, and a
                // sleeve without one stands down.
                Step::Hold { reason, awaiting } => {
                    return match (selection.incumbent, selection.incumbent_blocked) {
                        (Some(_), None) => Decision::Keep { reason, awaiting },
                        _ => Decision::StandDown { reason },
                    };
                }
                Step::Keep if selection.incumbent.is_some() => {
                    return ineligible(selection, "comparison_required");
                }
                _ => {}
            }
            // A challenger that cannot run on this build cannot win.
            if !selection.eligible.contains(&target) {
                return ineligible(selection, "selection_challenger_ineligible");
            }
            // Only evidence available at the cutoff can switch the sleeve.
            if let Evidence::Finished { result, .. } = selection.evidence {
                if result["data"]["cutoff_ms"]
                    .as_i64()
                    .is_none_or(|at| at > selection.cutoff_ms)
                {
                    return ineligible(selection, "selection_evidence_after_cutoff");
                }
                let Some((inc_metrics, ch_metrics)) = selection
                    .incumbent
                    .and_then(|inc| paired_leg_metrics(result, inc, &target))
                else {
                    return ineligible(selection, "comparison_summary_malformed");
                };
                if let Err(code) = selection.selection_policy.evaluate_switch(
                    &selection.filters,
                    &inc_metrics,
                    &ch_metrics,
                ) {
                    return ineligible(selection, code);
                }
            } else {
                // Initial selection with no incumbent still enforces frozen filters.
                if !selection.filters.session_boundary {
                    return ineligible(selection, "selection_not_at_session_boundary");
                }
                if selection.filters.challenger_mandate != Some(sleeve_mandate(selection.sleeve)) {
                    return ineligible(selection, "selection_mandate_incompatible");
                }
                if !selection.filters.current_hashes {
                    return ineligible(selection, "selection_hashes_not_current");
                }
                if !selection.filters.fresh_coverage {
                    return ineligible(selection, "selection_coverage_stale");
                }
                if !selection.filters.risk_capacity_ok {
                    return ineligible(selection, "selection_risk_capacity_unavailable");
                }
            }
            let reason = match selection.evidence {
                Evidence::Finished { .. } => "selection_challenger_ahead",
                _ => "selection_initial",
            };
            Decision::Switch {
                to: target,
                reason: reason.into(),
            }
        }
    }
}

/// A refused switch keeps an eligible incumbent and stands down without one:
/// new risk stays with the configured fallback or in cash, and existing lots
/// keep their exit protection.
fn ineligible(selection: &Selection<'_>, reason: &str) -> Decision {
    if selection.incumbent.is_some() && selection.incumbent_blocked.is_none() {
        Decision::Keep {
            reason: reason.into(),
            awaiting: Vec::new(),
        }
    } else {
        Decision::StandDown {
            reason: reason.into(),
        }
    }
}

impl SelectionRecord {
    /// The record of one decision: what ran, what the comparison said on
    /// comparable evidence, what was chosen and when it is reviewed again.
    pub(crate) fn of(selection: &Selection<'_>, decision: &Decision) -> Self {
        let finished = match selection.evidence {
            Evidence::Finished { result, .. } => Some(result),
            _ => None,
        };
        let challenger = match decision {
            Decision::Switch { to, .. } => Some(to.clone()),
            _ => finished.and_then(|result| {
                result["retention"]["challenger"]
                    .as_str()
                    .map(str::to_owned)
            }),
        };
        Self {
            sleeve: selection.sleeve,
            authority: selection.authority.to_owned(),
            turn_id: selection.turn_id.map(str::to_owned),
            session: selection.session,
            cutoff_ms: selection.cutoff_ms,
            incumbent: selection.incumbent.map(str::to_owned),
            incumbent_eligible: selection.incumbent.is_some()
                && selection.incumbent_blocked.is_none(),
            challenger: challenger.clone(),
            window: finished
                .map(|result| result["window"].clone())
                .filter(|window| window.is_object()),
            comparable: finished
                .and_then(|result| paired(result, selection.incumbent, challenger.as_deref())),
            cash_baseline: json!({"new_risk":"none","net_pnl_after_costs":"0"}),
            decision: decision.clone(),
            evidence: identity(selection.evidence),
            owner_pinned: selection.owner_pinned,
            policy_sha256: Some(selection.selection_policy.sha256()),
            last_switch_session: match decision {
                Decision::Switch { .. } => Some(selection.session),
                _ => selection.filters.last_switch_session,
            },
            // Only advance `next_review` to tomorrow once a session-boundary
            // review has actually run; an intraday refusal must not suppress
            // the same day's post-close boundary review.
            next_review: if selection.filters.session_boundary {
                selection.session.succ_opt().unwrap_or(selection.session)
            } else {
                selection.session
            },
            at_ms: selection.now_ms,
        }
    }

    fn path(sessions: &Path, sleeve: Sleeve) -> PathBuf {
        sessions
            .join("strategy-rotation")
            .join("selection")
            .join(format!("{}.json", sleeve.as_str()))
    }

    /// The sleeve's latest selection record, if one was recorded.
    pub(crate) fn read(c: &Config, sleeve: Sleeve) -> Result<Option<Self>> {
        Self::read_at(&crate::runtime::rollover::root(c)?, sleeve)
    }

    pub(crate) fn read_at(sessions: &Path, sleeve: Sleeve) -> Result<Option<Self>> {
        let path = Self::path(sessions, sleeve);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err("strategy_selection_unreadable".into()),
        }
        let bytes = crate::read_bounded(&path, MAX_RECORD_BYTES)
            .map_err(|_| "strategy_selection_unreadable")?;
        let record: Self = serde_json::from_slice(&bytes)?;
        if record.sleeve != sleeve {
            return Err("strategy_selection_sleeve_mismatch".into());
        }
        Ok(Some(record))
    }

    /// Record the decision, and say whether it changed. A scan that reaches
    /// the same decision for the same incumbent does not write the same
    /// record again.
    pub(crate) fn write(c: &Config, record: &Self) -> Result<bool> {
        let _update = UPDATES.lock().map_err(|_| "strategy_selection_lock")?;
        if Self::read(c, record.sleeve)?.is_some_and(|prior| {
            prior.session == record.session
                && prior.authority == record.authority
                && prior.turn_id == record.turn_id
                && prior.incumbent == record.incumbent
                && prior.challenger == record.challenger
                && prior.decision == record.decision
        }) {
            return Ok(false);
        }
        let path = Self::path(&crate::runtime::rollover::root(c)?, record.sleeve);
        let directory = path.parent().ok_or("strategy_selection_path_invalid")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        crate::runtime::rollover::atomic(&path, &serde_json::to_value(record)?)?;
        Ok(true)
    }
}

/// The legs' paired after-cost nets on the dates they share. A batch whose
/// legs did not all report has no comparable evidence at all.
fn paired(result: &Value, incumbent: Option<&str>, challenger: Option<&str>) -> Option<Value> {
    let legs = result["legs"].as_array()?;
    if legs.iter().any(|leg| leg["status"] != "reported") {
        return None;
    }
    let metrics = |id: Option<&str>| {
        let summary = legs
            .iter()
            .find(|leg| leg["run_id"].as_str() == id)
            .map(|leg| &leg["summary"])
            .unwrap_or(&Value::Null);
        json!({
            "run_id": id, "net_pnl_after_costs": summary["net_pnl"],
            "worst_drawdown": summary["worst_drawdown"], "fees": summary["fees"]
        })
    };
    let days = legs.first()?["tape"]["dates"].as_array()?;
    if days.is_empty()
        || legs
            .iter()
            .any(|leg| leg["tape"]["dates"].as_array() != Some(days))
    {
        return None;
    }
    Some(json!({
        "incumbent": metrics(incumbent),
        "challenger": metrics(challenger),
        "common_dates": days.len(),
    }))
}

/// Extract paired metrics for incumbent and challenger from a completed
/// comparison batch, requiring identical date arrays and valid risk/cost
/// summary fields (failing closed as `None` on missing/malformed metrics).
fn paired_leg_metrics(
    result: &Value,
    incumbent_id: &str,
    challenger_id: &str,
) -> Option<(LegMetrics, LegMetrics)> {
    let legs = result["legs"].as_array()?;
    let find = |id: &str| {
        legs.iter()
            .find(|leg| leg["run_id"].as_str() == Some(id) && leg["status"] == "reported")
    };
    let inc_leg = find(incumbent_id)?;
    let ch_leg = find(challenger_id)?;
    let inc_dates = inc_leg["tape"]["dates"].as_array()?;
    let ch_dates = ch_leg["tape"]["dates"].as_array()?;
    if inc_dates.is_empty() || inc_dates != ch_dates {
        return None;
    }
    let parse = |leg: &Value, run_id: &str| -> Option<LegMetrics> {
        let summary = &leg["summary"];
        let tape = &leg["tape"];
        let common_dates = u32::try_from(inc_dates.len()).ok()?;
        let observations = tape["observation_coverage"]["calls_with_fresh_quote"]
            .as_u64()
            .or_else(|| tape["strategy_calls"].as_u64())
            .unwrap_or(0);
        let amount = |value: &Value| serde_json::from_value::<Amount>(value.clone()).ok();
        let net_pnl = amount(&summary["net_pnl"])?;
        let worst_drawdown = amount(&summary["worst_drawdown"])?;
        let worst_session_pnl = summary.get("worst_session_pnl").and_then(amount);
        let fees = amount(&summary["fees"])?;
        let turnover = amount(&summary["turnover"])?;
        let shadow_inconclusive = leg["shadow_inconclusive"].as_bool().unwrap_or(false);
        Some(LegMetrics {
            run_id: run_id.to_owned(),
            common_dates,
            observations,
            net_pnl,
            worst_drawdown,
            worst_session_pnl,
            fees,
            turnover,
            shadow_inconclusive,
        })
    };
    Some((parse(inc_leg, incumbent_id)?, parse(ch_leg, challenger_id)?))
}

/// Which comparison the decision read. `None` when no comparison governs.
fn identity(evidence: &Evidence) -> Option<Value> {
    match evidence {
        Evidence::None => None,
        Evidence::Pending(awaiting) => Some(json!({"status":"pending","awaiting":awaiting})),
        Evidence::Refused(reason) => Some(json!({"status":"refused","reason":reason})),
        Evidence::Finished {
            policy_sha256,
            result,
            ..
        } => Some(json!({
            "status": result["status"],
            "plan_sha256": result["plan_sha256"],
            "policy_sha256": policy_sha256,
            "cutoff_ms": result["data"]["cutoff_ms"],
            "reason": result["retention"]["reason"],
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> NaiveDate {
        "2026-12-01".parse().unwrap()
    }

    fn runnable_ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    /// A finished comparison over two sessions' tape. `challenger` is the leg
    /// ahead of the incumbent, or `None` for a tie the batch refused to name.
    fn finished(incumbent: &str, challenger: Option<&str>, cutoff_ms: i64) -> Evidence {
        let ahead = challenger.is_some();
        Evidence::Finished {
            incumbent: incumbent.into(),
            policy_sha256: "policy".into(),
            result: json!({
                "status":"completed",
                "plan_sha256":"plan",
                "window":{"from_day":"2026-11-30","to_day":"2026-12-01","from_ms":0,"to_ms":1},
                "data":{"cutoff_ms":cutoff_ms},
                "legs":[
                    {"run_id":incumbent,"status":"reported","summary":{"net_pnl":"-120","worst_drawdown":"40","fees":"1.50","turnover":"15000"},"tape":{"dates":["2026-11-30","2026-12-01"],"strategy_calls":10}},
                    {"run_id":"fallback:fresh","status":"reported","summary":{"net_pnl":"400","worst_drawdown":"15","fees":"1.10","turnover":"20000"},"tape":{"dates":["2026-11-30","2026-12-01"],"strategy_calls":10}}
                ],
                "retention":{"keep":incumbent,"challenger":challenger,
                    "reason": if ahead {"challenger_ahead"} else {"incumbent_best"}}
            }),
        }
    }

    fn frozen_policy() -> &'static SelectionPolicy {
        static POLICY: std::sync::OnceLock<SelectionPolicy> = std::sync::OnceLock::new();
        POLICY.get_or_init(SelectionPolicy::frozen)
    }

    fn input<'a>(
        incumbent: Option<&'a str>,
        eligible: &'a [String],
        evidence: &'a Evidence,
        proposal: Step,
    ) -> Selection<'a> {
        Selection {
            sleeve: Sleeve::Cash,
            authority: "host",
            turn_id: None,
            session: session(),
            cutoff_ms: 200,
            incumbent,
            incumbent_blocked: None,
            eligible,
            evidence,
            policy_sha256: "policy",
            selection_policy: frozen_policy(),
            filters: PolicyFilterInput {
                sleeve: Sleeve::Cash,
                challenger_mandate: Some(sleeve_mandate(Sleeve::Cash)),
                current_hashes: true,
                fresh_coverage: true,
                risk_capacity_ok: true,
                session: session(),
                session_boundary: true,
                last_switch_session: None,
                capital: Amount::from_integer(100_000),
            },
            owner_pinned: false,
            proposal,
            stand_down: None,
            now_ms: 200,
        }
    }

    fn keep(reason: &str) -> Decision {
        Decision::Keep {
            reason: reason.into(),
            awaiting: Vec::new(),
        }
    }

    #[test]
    fn a_pin_outranks_every_proposal() {
        let evidence = finished("fallback:lost", Some("fallback:fresh"), 100);
        let eligible = runnable_ids(&["fallback:lost", "fallback:fresh"]);
        let mut selection = input(
            Some("fallback:lost"),
            &eligible,
            &evidence,
            Step::Rotate("fallback:fresh".into()),
        );
        selection.owner_pinned = true;
        assert_eq!(select(&selection), keep("selection_owner_pinned"));
        // The record shows the pin held the sleeve even against a comparable
        // challenger.
        let record = SelectionRecord::of(&selection, &select(&selection));
        assert!(record.owner_pinned);
        assert_eq!(record.challenger, Some("fallback:fresh".into()));
        assert!(record.incumbent_eligible);
    }

    #[test]
    fn only_evidence_available_at_the_cutoff_switches() {
        let eligible = runnable_ids(&["fallback:lost", "fallback:fresh"]);
        let rotate = Step::Rotate("fallback:fresh".into());
        // The batch froze its data before the decision cutoff, so its winner
        // may take the sleeve.
        let evidence = finished("fallback:lost", Some("fallback:fresh"), 100);
        let selection = input(Some("fallback:lost"), &eligible, &evidence, rotate.clone());
        let decision = Decision::Switch {
            to: "fallback:fresh".into(),
            reason: "selection_challenger_ahead".into(),
        };
        assert_eq!(select(&selection), decision);
        let record = SelectionRecord::of(&selection, &decision);
        assert_eq!(record.sleeve, Sleeve::Cash);
        assert_eq!(record.challenger, Some("fallback:fresh".into()));
        assert_eq!(record.next_review, "2026-12-02".parse().unwrap());
        assert_eq!(
            record.window,
            Some(json!({"from_day":"2026-11-30","to_day":"2026-12-01","from_ms":0,"to_ms":1}))
        );
        assert_eq!(
            record.comparable,
            Some(json!({
                "incumbent": {"run_id":"fallback:lost","net_pnl_after_costs":"-120","worst_drawdown":"40","fees":"1.50"},
                "challenger": {"run_id":"fallback:fresh","net_pnl_after_costs":"400","worst_drawdown":"15","fees":"1.10"},
                "common_dates": 2
            }))
        );
        assert_eq!(
            record.evidence,
            Some(
                json!({"status":"completed","plan_sha256":"plan","policy_sha256":"policy",
                    "cutoff_ms":100,"reason":"challenger_ahead"})
            )
        );
        // Evidence frozen after the decision cutoff was not available then:
        // the incumbent keeps the sleeve.
        let late = finished("fallback:lost", Some("fallback:fresh"), 300);
        let selection = input(Some("fallback:lost"), &eligible, &late, rotate);
        assert_eq!(select(&selection), keep("selection_evidence_after_cutoff"));
    }

    #[test]
    fn a_tie_or_partial_evidence_keeps_the_incumbent_with_its_reason() {
        let eligible = runnable_ids(&["fallback:lost", "fallback:fresh"]);
        let rotate = Step::Rotate("fallback:fresh".into());
        // A tie names no challenger, so a proposal it does not back keeps the
        // incumbent with the comparison's own reason.
        let tie = finished("fallback:lost", None, 100);
        let selection = input(Some("fallback:lost"), &eligible, &tie, rotate);
        assert_eq!(select(&selection), keep("incumbent_best"));
        // A comparison still in flight keeps the incumbent and names what it
        // waits for.
        let pending = Evidence::Pending(vec!["compare-0".into()]);
        let selection = input(
            Some("fallback:lost"),
            &eligible,
            &pending,
            Step::Hold {
                reason: "comparison_pending".into(),
                awaiting: vec!["compare-0".into()],
            },
        );
        assert_eq!(
            select(&selection),
            Decision::Keep {
                reason: "comparison_pending".into(),
                awaiting: vec!["compare-0".into()]
            }
        );
    }

    #[test]
    fn a_lost_comparison_never_pins_a_losing_cash_strategy() {
        use super::super::{COMPARISON_UNAVAILABLE_FALLBACK, lane_switch, select_on_loss};
        let lost = crate::runtime::decision_journal::StrategySessionResult {
            strategy_id: "accepted-x".into(),
            selected_at_ms: Some(1),
            selected_reason: None,
            outcomes: Default::default(),
            evaluations: 1,
            applied_actions: 1,
            refused_actions: 0,
            fills: 1,
            net_pnl_after_costs: Some("-120".into()),
            ran: true,
            lost_this_session: true,
        };
        let eligible = runnable_ids(&["accepted-x", "accepted-y", "fallback:calm"]);
        let mut stale = finished("accepted-x", Some("accepted-y"), 100);
        if let Evidence::Finished { result, .. } = &mut stale {
            result["window"] = json!({"from_day":"2026-11-27","to_day":"2026-11-30"});
        }
        let refused = Evidence::Refused("strategy_replay_process_stopped".into());
        for evidence in [&refused, &Evidence::None, &stale] {
            let lane =
                |target| lane_switch(evidence, Some("accepted-x"), target, session(), "policy");
            // The lane may leave for a fallback or stand down, visibly.
            assert_eq!(
                lane(Some("fallback:calm")),
                Ok(Some(COMPARISON_UNAVAILABLE_FALLBACK))
            );
            assert_eq!(lane(None), Ok(Some(COMPARISON_UNAVAILABLE_FALLBACK)));
            // An accepted challenger still needs the comparison.
            assert!(lane(Some("accepted-y")).is_err());
            // The host leaves a losing accepted strategy for the fallback,
            // and the selector ratifies it under the override reason.
            let step = select_on_loss(
                "accepted-x",
                std::slice::from_ref(&lost),
                &eligible,
                evidence,
                session(),
                "policy",
            );
            assert_eq!(step, Step::Rotate("fallback:calm".into()));
            let mut selection = input(Some("accepted-x"), &eligible, evidence, step);
            selection.filters.session_boundary = false;
            assert_eq!(
                select(&selection),
                Decision::Switch {
                    to: "fallback:calm".into(),
                    reason: COMPARISON_UNAVAILABLE_FALLBACK.into()
                }
            );
        }
        // A comparison still in flight is waited for, not overridden.
        let pending = Evidence::Pending(vec!["compare-0".into()]);
        assert!(
            lane_switch(
                &pending,
                Some("accepted-x"),
                Some("fallback:calm"),
                session(),
                "policy"
            )
            .is_err()
        );
    }

    #[test]
    fn a_challenger_that_cannot_run_here_cannot_win() {
        let evidence = finished("fallback:lost", Some("fallback:fresh"), 100);
        // Not in the runnable set: an edited source hash or a build the book
        // cannot run.
        let eligible = runnable_ids(&["fallback:lost"]);
        let selection = input(
            Some("fallback:lost"),
            &eligible,
            &evidence,
            Step::Rotate("fallback:fresh".into()),
        );
        assert_eq!(select(&selection), keep("selection_challenger_ineligible"));
        // Without an incumbent the sleeve stands down: new risk stays with
        // the configured fallback or in cash.
        let selection = input(
            None,
            &eligible,
            &evidence,
            Step::Rotate("fallback:fresh".into()),
        );
        assert_eq!(
            select(&selection),
            Decision::StandDown {
                reason: "comparison_incumbent_mismatch".into()
            }
        );
        // Evidence that names a different winner refuses the proposal.
        let runnable = runnable_ids(&["fallback:lost", "fallback:other"]);
        let selection = input(
            Some("fallback:lost"),
            &runnable,
            &evidence,
            Step::Rotate("fallback:other".into()),
        );
        assert_eq!(select(&selection), keep("selection_challenger_mismatch"));
    }

    #[test]
    fn without_an_eligible_incumbent_the_sleeve_stands_down() {
        let none = Evidence::None;
        let eligible = runnable_ids(&["fallback:fresh"]);
        // Nothing ran and nothing was proposed.
        let selection = input(None, &eligible, &none, Step::Keep);
        assert_eq!(
            select(&selection),
            Decision::StandDown {
                reason: "selection_no_incumbent".into()
            }
        );
        // An incumbent that cannot take new risk here stands the sleeve down
        // with its own reason.
        let mut selection = input(Some("fallback:lost"), &eligible, &none, Step::Keep);
        selection.incumbent_blocked = Some("strategy_engine_changed");
        assert_eq!(
            select(&selection),
            Decision::StandDown {
                reason: "strategy_engine_changed".into()
            }
        );
        // A lane stand-down is honored when no comparison governs.
        let mut selection = input(Some("fallback:lost"), &eligible, &none, Step::Keep);
        selection.stand_down = Some("flat session");
        assert_eq!(
            select(&selection),
            Decision::StandDown {
                reason: "flat session".into()
            }
        );
        // A runnable incumbent with nothing proposed keeps the sleeve.
        let selection = input(Some("fallback:lost"), &eligible, &none, Step::Keep);
        assert_eq!(select(&selection), keep("selection_incumbent_retained"));
    }

    #[test]
    fn a_record_is_written_once_and_read_back() {
        let tmp = tempfile::tempdir().unwrap();
        let mut c = crate::runtime::tests::config(tmp.path());
        c.session = session();
        let evidence = finished("fallback:lost", Some("fallback:fresh"), 100);
        let eligible = runnable_ids(&["fallback:lost", "fallback:fresh"]);
        let selection = input(
            Some("fallback:lost"),
            &eligible,
            &evidence,
            Step::Rotate("fallback:fresh".into()),
        );
        let record = SelectionRecord::of(&selection, &select(&selection));
        assert_eq!(SelectionRecord::read(&c, Sleeve::Cash).unwrap(), None);
        assert!(
            SelectionRecord::write(&c, &record).unwrap(),
            "the first write lands"
        );
        assert_eq!(
            SelectionRecord::read(&c, Sleeve::Cash).unwrap(),
            Some(record.clone())
        );
        assert!(
            !SelectionRecord::write(
                &c,
                &SelectionRecord {
                    at_ms: 999,
                    ..record.clone()
                }
            )
            .unwrap(),
            "the same decision is not written again"
        );
        // A different decision replaces the record.
        let held = SelectionRecord::of(
            &input(
                Some("fallback:lost"),
                &eligible,
                &evidence,
                Step::Hold {
                    reason: "comparison_pending".into(),
                    awaiting: Vec::new(),
                },
            ),
            &keep("comparison_pending"),
        );
        assert!(SelectionRecord::write(&c, &held).unwrap());
        let mut options = Selection {
            sleeve: Sleeve::Options,
            ..selection
        };
        options.filters.sleeve = Sleeve::Options;
        options.filters.challenger_mandate = Some(sleeve_mandate(Sleeve::Options));
        let options = SelectionRecord::of(&options, &select(&options));
        assert!(SelectionRecord::write(&c, &options).unwrap());
        assert_eq!(
            SelectionRecord::read(&c, Sleeve::Options).unwrap(),
            Some(options)
        );
        assert_eq!(SelectionRecord::read(&c, Sleeve::Cash).unwrap(), Some(held));
    }
}
