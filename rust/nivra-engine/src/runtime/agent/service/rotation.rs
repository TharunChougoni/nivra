//! The host's sleeve rotation on each scan. Cash: choose with
//! [`strategy_rotation::choose`], queue the comparison the decision needs,
//! and apply or record the result. Options: the comparison-free rule
//! [`SelectionPolicy::options_rotation`].
use super::coordinator::{Coordinator, Pass};
use super::{append, record_selection};
use crate::runtime::Result;
use crate::runtime::agent::Lane;
use crate::runtime::agent::triggers::{Phase, Trigger, TriggerKind};
use crate::runtime::strategy_library::{self, Library, choice};
use crate::runtime::strategy_library::{choice::Running, reference::FALLBACK_PREFIX};
use crate::runtime::strategy_rotation;
use crate::runtime::strategy_rotation::selection::Decision;
use crate::runtime::strategy_rotation::selection::SelectionRecord;
use crate::runtime::strategy_rotation::{Book, Choice, Moment, Proposer, Step};
use nivra_core::book::SleeveId;
use nivra_core::selection::{OptionsRotation, SelectionPolicy};
use serde_json::json;

/// How often a running accepted options version is checked for a session loss.
const OPTIONS_LOSS_CHECK_MS: i64 = 60_000;

impl Coordinator {
    /// Evaluate the cash rotation before dispatching a model turn: on a loss
    /// trigger, once per session boundary, and on every scan while a hold
    /// waits on this session's comparison, so a comparison that finishes
    /// intraday can rotate a losing strategy before the close.
    pub(super) fn rotate(
        &mut self,
        pass: &Pass<'_>,
        phase: Phase,
        fired: &[Trigger],
        running: Option<&str>,
    ) -> Result<()> {
        let c = pass.c;
        let session_boundary = !phase.trading();
        let after_close = phase == Phase::Sealed || pass.s.minute >= c.execution.session_end_minute;
        let losing = fired.iter().any(|trigger| {
            trigger.kind == TriggerKind::StrategyHealth && trigger.reason == "losing"
        });
        let record = SelectionRecord::read(c, nivra_core::book::SleeveId::CashIntraday)?;
        let boundary_due = session_boundary
            && record
                .as_ref()
                .is_none_or(|record| record.next_review <= c.session);
        let awaiting = record.as_ref().is_some_and(|record| {
            record.session == c.session
                && matches!(&record.decision, Decision::Keep { awaiting, .. } if !awaiting.is_empty())
        });
        let (true, Some(running), Ok(policy)) = (
            losing || boundary_due || awaiting,
            running,
            pass.cfg.strategy_policy(),
        ) else {
            return Ok(());
        };
        let library = Library::at(strategy_library::root(c)?);
        let results = crate::runtime::decision_journal::strategy_results(
            pass.book,
            c,
            &pass.s.portfolio,
            Some(running),
            pass.s.now,
        )?;
        let mut book = Book::read(
            c,
            &policy,
            &library,
            Moment {
                results,
                cutoff_ms: pass.s.now,
                now_ms: pass.s.now,
                session_boundary,
                book_open: !(pass.s.portfolio.halted || pass.s.portfolio.stopped),
            },
        )?;
        // Before the session has a tape there is nothing to compare, so a
        // boundary review without a comparison waits for the close.
        if !losing && !after_close && matches!(book.evidence, strategy_rotation::Evidence::None) {
            return Ok(());
        }
        let mut choice = strategy_rotation::choose(&book, &library, Proposer::Host { losing });
        if !matches!(choice.decision, Decision::Switch { .. })
            && (losing || after_close)
            && book.wants_comparison(losing)
            && self.queue_comparison(pass, running, losing)?
        {
            book.evidence = strategy_rotation::latest_comparison(c);
            choice = strategy_rotation::choose(&book, &library, Proposer::Host { losing });
        }
        self.apply_rotation(pass, &book, &library, &policy, running, choice)
    }

    /// Rotate each options session slot (`open`, `midday`, `afternoon`) by
    /// [`SelectionPolicy::options_rotation`]: a running accepted version that
    /// lost this session leaves for the first fallback, checked at most once a
    /// minute; a running fallback yields to the newest accepted version for
    /// that slot once per session boundary.
    pub(super) fn rotate_options(&mut self, pass: &Pass<'_>, phase: Phase) -> Result<()> {
        let c = pass.c;
        if !pass.cfg.runs_options(c) {
            return Ok(());
        }
        let session_boundary = !phase.trading();
        let loss_due = phase.trading()
            && pass.s.now.saturating_sub(self.options_rotation_at) >= OPTIONS_LOSS_CHECK_MS;
        let base_policy = pass.cfg.sleeve_policy(SleeveId::Options)?;
        let library = Library::at(strategy_library::root(c)?);
        let mut checked = false;
        for slot in nivra_core::book::SessionSlot::ALL {
            let prior = SelectionRecord::read_slot(c, SleeveId::Options, Some(slot))?;
            let boundary_due = session_boundary
                && prior
                    .as_ref()
                    .is_none_or(|record| record.next_review <= c.session);
            if !boundary_due && !loss_due {
                continue;
            }
            let policy = base_policy.with_slot(Some(slot));
            let Some(running) = choice::choose(&library, &policy)?.running else {
                continue;
            };
            let running_accepted = matches!(running, Running::OptionsAccepted(_));
            if !boundary_due && !running_accepted {
                continue;
            }
            checked = true;
            let running = running.run_id();
            let running_lost = running_accepted
                && crate::runtime::decision_journal::strategy_results(
                    pass.book,
                    c,
                    &pass.s.portfolio,
                    Some(&running),
                    pass.s.now,
                )?
                .iter()
                .any(|result| result.strategy_id == running && result.lost_this_session);
            let accepted: Vec<String> = library
                .selectable_options(Some(slot))?
                .into_iter()
                .map(|entry| entry.strategy_id)
                .collect();
            let fallbacks: Vec<String> = policy
                .fallback
                .iter()
                .map(|name| format!("{FALLBACK_PREFIX}{name}"))
                .collect();
            let selection_policy = SelectionPolicy::frozen();
            let last_switch_session = prior.as_ref().and_then(|record| record.last_switch_session);
            let decision = selection_policy.options_rotation(&OptionsRotation {
                session: c.session,
                running: Some(&running),
                running_accepted,
                running_lost,
                accepted: &accepted,
                fallbacks: &fallbacks,
                session_boundary,
                risk_capacity_ok: !(pass.s.portfolio.halted || pass.s.portfolio.stopped)
                    && c.sleeves.options.capital > nivra_core::finance::Amount::ZERO,
                last_switch_session,
            });
            let mut record = SelectionRecord {
                sleeve: SleeveId::Options,
                slot: Some(slot),
                authority: "host".into(),
                turn_id: None,
                session: c.session,
                cutoff_ms: pass.s.now,
                incumbent: Some(running.clone()),
                incumbent_eligible: true,
                challenger: decision.as_ref().ok().map(|(to, _)| to.clone()),
                window: None,
                comparable: None,
                cash_baseline: json!({"new_risk":"none","net_pnl_after_costs":"0"}),
                decision: match &decision {
                    Ok((to, reason)) => Decision::Switch {
                        to: to.clone(),
                        reason: (*reason).into(),
                    },
                    Err(reason) => Decision::Keep {
                        reason: (*reason).into(),
                        awaiting: Vec::new(),
                    },
                },
                evidence: None,
                owner_pinned: false,
                policy_sha256: Some(selection_policy.sha256()),
                last_switch_session: if decision.is_ok() {
                    Some(c.session)
                } else {
                    last_switch_session
                },
                next_review: if session_boundary {
                    c.session.succ_opt().unwrap_or(c.session)
                } else {
                    c.session
                },
                at_ms: pass.s.now,
            };
            let Ok((to, reason)) = decision else {
                if boundary_due {
                    record_selection(c, &record)?;
                }
                continue;
            };
            let text = format!(
                "host options rotation ({}): {running} to {to} ({reason})",
                slot.as_str()
            );
            match library.select_by_lane(Some(&to), &policy, &text, None, pass.s.now) {
                Ok(resolved) => {
                    record_selection(c, &record)?;
                    append(
                        c,
                        "triggers.ndjson",
                        &json!({"event":"rotation","lane":Lane::Desk,"sleeve":SleeveId::Options,
                            "slot":slot,"at_ms":pass.s.now,"from":running,"to":to,"reason":text,
                            "active":resolved.lane_selection.and_then(|s| s.strategy_id)}),
                    )?;
                }
                Err(error) => {
                    let code = crate::runtime::failure_code(error.as_ref());
                    record.decision = Decision::Keep {
                        reason: code.to_owned(),
                        awaiting: Vec::new(),
                    };
                    record.challenger = None;
                    record.last_switch_session = last_switch_session;
                    record_selection(c, &record)?;
                    append(
                        c,
                        "triggers.ndjson",
                        &json!({"event":"rotation_refused","lane":Lane::Desk,"sleeve":SleeveId::Options,
                            "slot":slot,"at_ms":pass.s.now,"from":running,"to":to,"error":code}),
                    )?;
                }
            }
        }
        if checked {
            self.options_rotation_at = pass.s.now;
        }
        Ok(())
    }

    /// Queue the host's comparison for `running`. While the incumbent keeps
    /// losing intraday, refreshes once every `INTRADAY_COMPARISON_REFRESH_MS`
    /// instead of pinning the whole session to the first morning comparison.
    fn queue_comparison(&mut self, pass: &Pass<'_>, running: &str, losing: bool) -> Result<bool> {
        if let Some((asked_session, asked_running, asked_at)) = self.comparison_asked.as_ref()
            && *asked_session == pass.c.session
            && asked_running == running
            && (!losing
                || pass.s.now.saturating_sub(*asked_at)
                    < strategy_rotation::INTRADAY_COMPARISON_REFRESH_MS)
        {
            return Ok(false);
        }
        self.comparison_asked = Some((pass.c.session, running.to_owned(), pass.s.now));
        let answer = crate::runtime::harness::research::queue_comparison(
            pass.c,
            pass.cfg,
            pass.s.now,
        )
        .unwrap_or_else(|error| {
            json!({"status":"not_dispatched","reason":crate::runtime::failure_code(error.as_ref())})
        });
        append(
            pass.c,
            "triggers.ndjson",
            &json!({"event":"comparison_queued","lane":Lane::Desk,"at_ms":pass.s.now,
                "running":running,"status":answer["status"],"task_id":answer["task_id"],
                "reason":answer["reason"]}),
        )?;
        Ok(true)
    }

    fn apply_rotation(
        &self,
        pass: &Pass<'_>,
        book: &Book,
        library: &Library,
        policy: &choice::ChoicePolicy,
        running: &str,
        choice: Choice,
    ) -> Result<()> {
        let c = pass.c;
        let Choice {
            proposal,
            decision,
            record,
        } = choice;
        let Decision::Switch { to, reason } = &decision else {
            // The selector kept the incumbent or stood down: the record
            // carries the reason. A held proposal is journalled once.
            if record_selection(c, &record)?
                && let Step::Hold { reason, awaiting } = &proposal
            {
                append(
                    c,
                    "triggers.ndjson",
                    &json!({"event":"rotation_held","lane":Lane::Desk,"at_ms":pass.s.now,
                        "running":running,"reason":reason,"awaiting":awaiting}),
                )?;
            }
            return Ok(());
        };
        let text = if reason == strategy_rotation::COMPARISON_UNAVAILABLE_FALLBACK {
            format!(
                "host rotation: {running} lost this session with no usable comparison; {to} carries the sleeve ({reason})"
            )
        } else {
            let comparison = record
                .evidence
                .as_ref()
                .and_then(|evidence| evidence["plan_sha256"].as_str())
                .unwrap_or_default();
            format!("host rotation: {to} led {running} after costs in comparison {comparison}")
        };
        // Persist the switch record only after the library commits it, so a
        // failed switch never arms the cooldown or advances review.
        match library.select_by_lane(Some(to), policy, &text, None, pass.s.now) {
            Ok(resolved) => {
                record_selection(c, &record)?;
                append(
                    c,
                    "triggers.ndjson",
                    &json!({"event":"rotation","lane":Lane::Desk,"at_ms":pass.s.now,
                        "from":running,"to":to,"reason":text,"active":resolved.active}),
                )
            }
            Err(error) => {
                let code = crate::runtime::failure_code(error.as_ref());
                record_selection(
                    c,
                    &SelectionRecord {
                        decision: Decision::Keep {
                            reason: code.to_owned(),
                            awaiting: Vec::new(),
                        },
                        last_switch_session: book.last_switch_session,
                        ..record
                    },
                )?;
                append(
                    c,
                    "triggers.ndjson",
                    &json!({"event":"rotation_refused","lane":Lane::Desk,"at_ms":pass.s.now,
                        "from":running,"to":to,"error":code}),
                )
            }
        }
    }
}
