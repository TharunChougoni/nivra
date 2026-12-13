//! The research night's funnel as the loop writes it: goal turns, backtests of
//! every kind, verdicts, registrations, runnable library versions and the
//! first reason the night was blocked. A night is named by the sealed session
//! that opened it, like the stall notice's night.
use crate::runtime::strategy_library::{self, Library};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_store::research_memory::{FunnelCount, FunnelNight, Runnable, Store};
use serde_json::{Value, json};

/// Which research tool produced an answer the funnel reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tool {
    /// `backtest`: the frozen experiment submit.
    Experiment,
    Minute,
    Option,
}

/// Waits the schedule explains. They never name a night's blocker.
fn scheduled(reason: &str) -> bool {
    matches!(
        reason,
        "waiting_for_seal"
            | "waiting_for_close_delay"
            | "lease_held"
            | "decision_preempted"
            | "research_compute_busy"
    )
}

/// Keep `reason` as the night's blocker unless the schedule explains it.
pub(super) fn block(store: &Store, night: NaiveDate, reason: &str, now: i64) -> Result<()> {
    if !scheduled(reason) {
        store.funnel_block(night, reason, now)?;
    }
    Ok(())
}

/// What one tool answer adds to the night. A refusal is the night's blocker
/// when it is the first one; a busy slot or a duplicate adds nothing.
pub(super) fn record_answer(
    store: &Store,
    night: NaiveDate,
    tool: Tool,
    answer: &Value,
    now: i64,
) -> Result<()> {
    match answer["status"].as_str() {
        Some("not_dispatched") => {
            let reason = answer["reason"]
                .as_str()
                .unwrap_or("backtest_not_dispatched");
            return block(store, night, reason, now);
        }
        Some("busy" | "duplicate") => return Ok(()),
        _ => {}
    }
    let mut counts = Vec::new();
    match tool {
        Tool::Experiment => {
            let experiment = &answer["experiment"];
            record_quote_acceptance(store, night, answer, now)?;
            counts.push(match experiment["stage"].as_str() {
                Some("quote_replay") => FunnelCount::QuoteReplayBacktest,
                _ => FunnelCount::BarBacktest,
            });
            if !experiment["verdict"].is_null() {
                counts.push(FunnelCount::Verdict);
            }
        }
        Tool::Minute => counts.push(FunnelCount::MinuteBacktest),
        Tool::Option => {
            // An options pass is not a held-out confirmation; only its
            // registration, after the out-of-sample release, counts.
            counts.push(FunnelCount::OptionBacktest);
            if !answer["acceptance"].is_null() {
                counts.push(FunnelCount::Verdict);
            }
            if matches!(
                answer["library"]["status"].as_str(),
                Some("registered" | "reaccepted")
            ) {
                counts.push(FunnelCount::Registration);
            }
        }
    }
    for count in counts {
        store.funnel_count(night, count, now)?;
    }
    Ok(())
}

/// A replay can pass the held-out window while its library write fails.
pub(super) fn record_quote_acceptance(
    store: &Store,
    night: NaiveDate,
    answer: &Value,
    now: i64,
) -> Result<()> {
    if answer["acceptance"]["verdict"] == "accepted" {
        store.funnel_count(night, FunnelCount::PassedHoldout, now)?;
        if matches!(
            answer["acceptance"]["registration"].as_str(),
            Some("registered" | "reaccepted")
        ) {
            store.funnel_count(night, FunnelCount::Registration, now)?;
        }
    }
    Ok(())
}

/// Library versions each sleeve could run on this build now.
pub(super) fn runnable(c: &Config) -> Result<Runnable> {
    let library = Library::at(strategy_library::root(c)?);
    let resolved = library.resolve()?;
    let mut cash_intraday = 0;
    for entry in resolved.eligible() {
        if library.entry_build_mismatch(entry)?.is_none()
            && library.entry_review_mismatch(entry)?.is_none()
        {
            cash_intraday += 1;
        }
    }
    let mut cash_swing = 0;
    for entry in library.swing_entries()? {
        if library.runnable_swing(&entry.strategy_id)?.is_ok() {
            cash_swing += 1;
        }
    }
    Ok(Runnable {
        cash_intraday,
        options: library.selectable_options(None)?.len() as u32,
        cash_swing,
    })
}

/// The no-progress notice a finished night earns: goal turns ran and no
/// backtest of any kind or registration came out of them. Findings alone do
/// not count, since they can audit the lane's own records forever.
pub(crate) fn idle_notice(night: &FunnelNight) -> Option<Value> {
    (night.goal_turns > 0 && !night.progressed() && night.alerted_at_ms.is_none()).then(|| {
        json!({
            "night": night.night.to_string(),
            "goal_turns": night.goal_turns,
            "blocking_reason": night.blocking_reason,
            "plan_state": night.plan_state,
        })
    })
}

/// The funnel the dashboard shows: tonight and the nights before it.
pub(super) fn view(store: &Store, night: NaiveDate) -> Result<Value> {
    let row = |n: &FunnelNight| {
        json!({
            "night": n.night.to_string(),
            "plan_state": n.plan_state,
            "goal_turns": n.goal_turns,
            "backtests": {
                "bars": n.bar_backtests,
                "quote_replay": n.quote_replay_backtests,
                "minute": n.minute_backtests,
                "option": n.option_backtests,
                "total": n.backtests(),
            },
            "verdicts": n.verdicts,
            "registrations": n.registrations,
            "runnable": n.runnable,
            "blocking_reason": n.blocking_reason,
            "progressed": n.progressed(),
        })
    };
    Ok(json!({
        "tonight": store.funnel(night)?.as_ref().map(row),
        "previous": store.funnel_before(night, 6)?.iter().map(row).collect::<Vec<_>>(),
    }))
}
