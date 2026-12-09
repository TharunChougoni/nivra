//! The host's cash rotation on each scan: choose with
//! [`strategy_rotation::choose`], queue the comparison the decision needs,
//! and apply or record the result.
use super::*;
use crate::runtime::strategy_rotation::selection::Decision;
use crate::runtime::strategy_rotation::{Book, Choice, Moment, Proposer, Step};

impl LaneService {
    /// Evaluate the cash rotation before dispatching a model turn: on a loss
    /// trigger, once per session boundary, and on every scan while a hold
    /// waits on this session's comparison, so a comparison that finishes
    /// intraday can rotate a losing strategy before the close.
    pub(super) fn rotate(
        &mut self,
        cycle: &Cycle<'_>,
        db: &Connection,
        phase: Phase,
        fired: &[Trigger],
        running: Option<&str>,
    ) -> Result<()> {
        let c = cycle.c;
        let session_boundary = !phase.trading();
        let after_close = phase == Phase::Sealed || cycle.minute >= c.execution.session_end_minute;
        let losing = fired.iter().any(|trigger| {
            trigger.kind == TriggerKind::StrategyHealth && trigger.reason == "losing"
        });
        let record = SelectionRecord::read(c, nivra_core::sleeve::Sleeve::Cash)?;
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
            cycle.cfg.strategy_policy(),
        ) else {
            return Ok(());
        };
        let library = Library::at(strategy_library::root(c)?);
        let results = crate::runtime::decision_journal::strategy_results(
            db,
            c,
            cycle.portfolio,
            Some(running),
            cycle.now,
        )?;
        let mut book = Book::read(
            c,
            &policy,
            &library,
            Moment {
                results,
                cutoff_ms: cycle.now,
                now_ms: cycle.now,
                session_boundary,
                book_open: !(cycle.portfolio.halted || cycle.portfolio.stopped),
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
            && self.queue_comparison(cycle, running, losing)?
        {
            book.evidence = strategy_rotation::latest_comparison(c);
            choice = strategy_rotation::choose(&book, &library, Proposer::Host { losing });
        }
        self.apply_rotation(cycle, &book, &library, &policy, running, choice)
    }

    /// Queue the host's comparison for `running`. While the incumbent keeps
    /// losing intraday, refreshes once every `INTRADAY_COMPARISON_REFRESH_MS`
    /// instead of pinning the whole session to the first morning comparison.
    fn queue_comparison(&mut self, cycle: &Cycle<'_>, running: &str, losing: bool) -> Result<bool> {
        if let Some((asked_session, asked_running, asked_at)) = self.comparison_asked.as_ref()
            && *asked_session == cycle.c.session
            && asked_running == running
            && (!losing
                || cycle.now.saturating_sub(*asked_at)
                    < strategy_rotation::INTRADAY_COMPARISON_REFRESH_MS)
        {
            return Ok(false);
        }
        self.comparison_asked = Some((cycle.c.session, running.to_owned(), cycle.now));
        let answer = crate::runtime::harness::research::queue_comparison(
            cycle.c,
            cycle.cfg,
            cycle.now,
        )
        .unwrap_or_else(|error| {
            json!({"status":"not_dispatched","reason":crate::runtime::failure_code(error.as_ref())})
        });
        append(
            cycle.c,
            "triggers.ndjson",
            &json!({"event":"comparison_queued","lane":Lane::Desk,"at_ms":cycle.now,
                "running":running,"status":answer["status"],"task_id":answer["task_id"],
                "reason":answer["reason"]}),
        )?;
        Ok(true)
    }

    fn apply_rotation(
        &self,
        cycle: &Cycle<'_>,
        book: &Book,
        library: &Library,
        policy: &choice::ChoicePolicy,
        running: &str,
        choice: Choice,
    ) -> Result<()> {
        let c = cycle.c;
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
                    &json!({"event":"rotation_held","lane":Lane::Desk,"at_ms":cycle.now,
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
        match library.select_by_lane(Some(to), policy, &text, None, cycle.now) {
            Ok(resolved) => {
                record_selection(c, &record)?;
                append(
                    c,
                    "triggers.ndjson",
                    &json!({"event":"rotation","lane":Lane::Desk,"at_ms":cycle.now,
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
                    &json!({"event":"rotation_refused","lane":Lane::Desk,"at_ms":cycle.now,
                        "from":running,"to":to,"error":code}),
                )
            }
        }
    }
}
