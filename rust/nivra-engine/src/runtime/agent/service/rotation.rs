//! Host decisions use the same mailbox as desk choices. Performance is evidence only.
use super::coordinator::{Coordinator, Pass};
use crate::runtime::{
    Result,
    agent::{
        jobs, mailbox,
        triggers::{Phase, Trigger},
    },
    strategy_library::{self, Library, choice},
};
use nivra_core::{
    book::{SessionSlot, SleeveId, SlotPhase},
    finance::Amount,
};
use nivra_store::research_memory::{DecisionState, NewDeskDecision};

/// How long a refused failing handover waits before the host posts it again.
const FAILING_RETRY_MS: i64 = 60_000;
/// A failing handover's turn: `host-failing-{generation}-{failed run id}`.
const FAILING_TURN: &str = "host-failing-";

/// The run id a failing handover's turn names.
fn failed_in(turn: &str) -> Option<&str> {
    turn.strip_prefix(FAILING_TURN)?
        .split_once('-')
        .map(|(_, failed)| failed)
}

impl Coordinator {
    pub(super) fn rotate(
        &mut self,
        pass: &Pass<'_>,
        phase: Phase,
        fired: &[Trigger],
        running: Option<&str>,
    ) -> Result<()> {
        let now = pass.s.now;
        if !pass.cfg.runs_strategies() || pass.s.sealed {
            return Ok(());
        }
        if running.is_some() && fired.iter().any(|t| t.reason == "losing") {
            let answer = crate::runtime::harness::research::queue_comparison(pass.c, pass.cfg, now)
                .unwrap_or_else(|error| {
                    let reason = crate::runtime::failure_code(error.as_ref());
                    serde_json::json!({"status":"not_dispatched", "reason":reason})
                });
            super::append(
                pass.c,
                "triggers.ndjson",
                &serde_json::json!({"event":"comparison_queued","at_ms":now,"status":answer["status"],"reason":answer["reason"]}),
            )?;
        }
        if now.saturating_sub(self.checked_at) < 1000 {
            return Ok(());
        }
        let c = pass.c;
        let mut due = Vec::new();
        for job in self.store(now)?.session_jobs(c.session)? {
            if job.lane != "desk" || job.deadline_ms > now {
                continue;
            }
            let Some(trigger) = jobs::trigger(&job) else {
                continue;
            };
            for (sleeve, slot) in targets(pass, &trigger.reason) {
                due.push((sleeve, slot, Some(job.id), None));
            }
        }
        if phase.trading() {
            let limits = &self.engine.settings().desk.strategy_health;
            for (sleeve, health) in [
                (SleeveId::CashIntraday, &pass.s.strategy_health),
                (SleeveId::Options, &pass.s.options_health),
            ] {
                let Some(h) = health else { continue };
                if let Some(id) = h.active_strategy_id.as_deref()
                    && (h.completed_calls >= u64::from(limits.min_calls)
                        && h.failed_calls * 100
                            >= h.completed_calls * u64::from(limits.failure_rate_pct)
                        || h.blocked_reason.is_some_and(|code| {
                            matches!(
                                code,
                                "strategy_worker_setup"
                                    | "strategy_worker_unavailable"
                                    | "strategy_worker_build_changed"
                                    | "strategy_exit"
                            )
                        }))
                {
                    let slot = if sleeve == SleeveId::Options {
                        let SlotPhase::Entry(slot) =
                            c.sleeves.options.slot_schedule.at(pass.s.minute)
                        else {
                            continue;
                        };
                        Some(slot)
                    } else {
                        None
                    };
                    due.push((sleeve, slot, None, Some(id)));
                }
            }
        }
        if !due.is_empty() {
            let decisions = self.store(now)?.session_decisions(c.session)?;
            let library = Library::at(strategy_library::root(c)?);
            for (sleeve, slot, job_id, failed) in due {
                let generation = nivra_store::sleeve_writer::generation(pass.book, sleeve)?;
                let turn = match job_id {
                    Some(id) => format!("host-deadline-{id}"),
                    None => format!("{FAILING_TURN}{generation}-{}", failed.unwrap_or_default()),
                };
                // A deadline is answered once. A failing handover the book
                // refused is posted again after a pause, so one busy book or
                // closed window does not leave a failing strategy running.
                // One the book applied answers nothing once the failed
                // strategy is the incumbent again: the desk put it back.
                let answered = |d: &nivra_store::research_memory::DeskDecision| match d.state {
                    DecisionState::Refused if job_id.is_none() => {
                        d.settled_ms.unwrap_or(d.created_ms) + FAILING_RETRY_MS > now
                    }
                    DecisionState::Applied if job_id.is_none() => false,
                    _ => true,
                };
                if decisions.iter().any(|d| {
                    d.sleeve == sleeve.as_str()
                        && d.slot.as_deref() == slot.map(SessionSlot::as_str)
                        && (d.turn_id == turn && answered(d)
                            || job_id.is_some()
                                && d.job_id >= job_id
                                && d.state == DecisionState::Applied)
                }) {
                    continue;
                }
                let policy = pass.cfg.sleeve_policy(sleeve)?.with_slot(slot);
                let current = choice::choose(&library, &policy)?;
                let incumbent = current.running.map(|r| r.run_id());
                if failed.is_some() && failed != incumbent.as_deref() {
                    continue;
                }
                // Never hand the sleeve to a fallback that already failed in it
                // this session: with every fallback failed, it stands down.
                let failed_today: Vec<&str> = decisions
                    .iter()
                    .filter(|d| {
                        d.sleeve == sleeve.as_str()
                            && d.slot.as_deref() == slot.map(SessionSlot::as_str)
                    })
                    .filter_map(|d| failed_in(&d.turn_id))
                    .collect();
                let fallback_ids: Vec<String> = if sleeve == SleeveId::Options && slot.is_some() {
                    crate::runtime::strategy_library::reference::ranked_options_fallbacks(
                        &policy.fallback,
                        slot,
                        c.sleeves.options.slot_schedule,
                    )
                    .into_iter()
                    .map(|r| r.run_id())
                    .collect()
                } else {
                    policy
                        .fallback
                        .iter()
                        .map(|name| format!("fallback:{name}"))
                        .collect()
                };
                let fallback = fallback_ids.into_iter().find(|id| {
                    Some(id.as_str()) != failed
                        && !failed_today.contains(&id.as_str())
                        && library.check_lane_choice(Some(id), &policy).is_ok()
                });
                let (target, reason) = if failed.is_some() {
                    (fallback, "failing")
                } else if incumbent.is_some()
                    && library
                        .check_lane_choice(incumbent.as_deref(), &policy)
                        .is_ok()
                {
                    (incumbent.clone(), "deadline_keep")
                } else if fallback.is_some() {
                    (fallback, "deadline_fallback")
                } else {
                    (None, "deadline_stand_down")
                };
                self.store(now)?.post_decision(&NewDeskDecision {
                    session: c.session,
                    sleeve: sleeve.as_str(),
                    slot: slot.map(SessionSlot::as_str),
                    job_id,
                    turn_id: &turn,
                    trigger: if failed.is_some() {
                        "host_failing"
                    } else {
                        "host_deadline"
                    },
                    menu_sha256: None,
                    choice: target.as_deref(),
                    rationale: reason,
                    expected_outcome: None,
                    generation,
                    incumbent: incumbent.as_deref(),
                    valid_until_ms: now + 60_000,
                    now_ms: now,
                })?;
                self.shared.decision_posted();
            }
        }
        self.checked_at = now;
        Ok(())
    }
}

pub(super) fn targets(pass: &Pass<'_>, trigger: &str) -> Vec<(SleeveId, Option<SessionSlot>)> {
    let mut targets = Vec::new();
    for sleeve in SleeveId::ALL {
        if sleeve == SleeveId::Options && !pass.cfg.runs_options(pass.c)
            || sleeve == SleeveId::CashSwing && pass.c.sleeves.cash_swing.capital <= Amount::ZERO
        {
            continue;
        }
        let slot = if sleeve == SleeveId::Options {
            Some(trigger.parse().unwrap_or(SessionSlot::Open))
        } else {
            None
        };
        if mailbox::allows(trigger, sleeve, slot) {
            targets.push((sleeve, slot));
        }
    }
    targets
}
