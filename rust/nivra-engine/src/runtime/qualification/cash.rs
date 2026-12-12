//! Cash intraday shadow sessions: each version replayed on the session's
//! recorded quotes through the comparison's tape path, one batch of versions
//! per pass. The scoreboard grades versions frozen before the session, so the
//! comparison's date seals do not apply to it.
use super::{Due, Key, Outcome, transient};
use crate::runtime::harness::research::CandidateStrategySettings;
use crate::runtime::harness::research::backtest::comparison::{self, Data, LegOutcome, Protection};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::acceptance;
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use nivra_core::finance::Amount;
use nivra_core::qualification::{Evidence, ScoreboardRow, bps_of};
use nivra_store::research_memory::Store;
use serde_json::Value;

const SLEEVE: SleeveId = SleeveId::CashIntraday;

/// The replay bounds, when candidate strategy compute is on.
pub(super) fn settings(cfg: &PlannerConfig) -> Option<&CandidateStrategySettings> {
    cfg.research_tools
        .as_ref()?
        .candidate_compute
        .as_ref()
        .filter(|compute| compute.enabled)?
        .strategy
        .as_ref()
        .filter(|strategy| strategy.enabled)
}

/// The cash versions still to score on the session, in roster order. None
/// when the sleeve has no capital, strategies do not run or replays are off.
pub(super) fn due(due: &Due<'_>, store: &Store) -> Result<Vec<String>> {
    if due.c.sleeves.cash_intraday.capital <= Amount::ZERO
        || !due.cfg.runs_strategies()
        || settings(due.cfg).is_none()
    {
        return Ok(Vec::new());
    }
    let resolved = due.library.resolve()?;
    let mut versions = Vec::new();
    for entry in &resolved.entries {
        if !resolved.disabled.contains(&entry.strategy_id)
            && due.library.entry_build_mismatch(entry)?.is_none()
            && due.library.entry_review_mismatch(entry)?.is_none()
        {
            versions.push(((entry.strategy_id.clone(), None), entry.registered_at_ms));
        }
    }
    let running: Vec<Key> = resolved.active.into_iter().map(|id| (id, None)).collect();
    Ok(due
        .unscored(store, SLEEVE, versions, &running)?
        .into_iter()
        .map(|(id, _)| id)
        .collect())
}

/// Replay the first batch of `versions` on the session and record a row for
/// each. A pass the data cannot run records every version inconclusive; a
/// preempted pass or an unreachable archive records nothing and waits.
pub(super) fn score(due: &Due<'_>, store: &mut Store, versions: &[String]) -> Result<Outcome> {
    let settings = settings(due.cfg).ok_or("candidate_strategy_disabled")?;
    let batch: Vec<&String> = versions.iter().take(comparison::MAX_LEGS).collect();
    let mut legs = Vec::with_capacity(batch.len());
    for id in &batch {
        let entry = due.library.get(id)?.ok_or("strategy_not_found")?;
        legs.push(comparison::entry_leg(due.library, &entry)?);
    }
    let data = data(due.c, due.session);
    let mut plan = comparison::plan(due.c, due.cfg, legs, data)?;
    plan.from_ms = Some(nivra_core::time::ist_midnight_ms(due.session));
    plan.to_ms = Some(data.cutoff_ms);
    let preempted = || (due.stop)();
    let stop = comparison::wall_stop(settings, &preempted);
    match comparison::pass_session(due.c, settings, &plan, &Protection::default(), &stop)? {
        Err(code) if code == "strategy_replay_preempted" => {
            return Ok(Outcome::Wait("decision_preempted"));
        }
        Err(code) if transient(&code) => return Ok(Outcome::Wait("scoreboard_data_unavailable")),
        Err(code) => {
            for id in batch {
                store.record_score(&due.inconclusive(&(id.clone(), None), SLEEVE, &code))?;
            }
        }
        Ok(passed) => {
            for (version, outcome) in &passed.outcomes {
                store.record_score(&row(due, version, outcome, plan.capital))?;
            }
        }
    }
    Ok(Outcome::Scored("scoreboard_cash"))
}

/// The session's data identity: its whole trading day. A book still on that
/// session bounds its own journal; any session bounds the archive by its
/// receipt watermark.
pub(super) fn data(c: &Config, session: NaiveDate) -> Data {
    let live = session == c.session;
    Data {
        session,
        previous_session: if live {
            c.previous_session
        } else {
            previous_trading_day(c, session)
        },
        cutoff_ms: nivra_core::time::ist_midnight_ms(session)
            + i64::from(c.execution.session_end_minute) * 60_000,
        max_tick_id: live
            .then(|| crate::runtime::paper_replay::journal_watermark(&c.directory).ok())
            .flatten()
            .flatten(),
        max_receipt_id: c.market_archive.as_ref().and_then(|archive| {
            let mut db = crate::runtime::market_archive::connect(archive).ok()?;
            nivra_store::market_archive::quote_watermark(&mut db).ok()
        }),
    }
}

/// The trading day before `day`, or the calendar day before it when the
/// calendar cannot say.
pub(super) fn previous_trading_day(c: &Config, day: NaiveDate) -> NaiveDate {
    let mut cursor = day;
    for _ in 0..15 {
        let Some(previous) = cursor.pred_opt() else {
            break;
        };
        cursor = previous;
        if c.is_trading_day(cursor).unwrap_or(false) {
            return cursor;
        }
    }
    day.pred_opt().unwrap_or(day)
}

/// One leg's outcome as a scoreboard row. A refused leg, a report that cannot
/// be read, or a run that never saw a fresh quote is inconclusive.
fn row(due: &Due<'_>, version: &str, outcome: &LegOutcome, capital: Amount) -> ScoreboardRow {
    let (sha256, report) = match outcome {
        LegOutcome::Refused(reason) => {
            return due.inconclusive(&(version.to_owned(), None), SLEEVE, reason);
        }
        LegOutcome::Report { sha256, report } => (sha256, report),
    };
    let (actions, refusals) = nivra_core::qualification::replay_actions(
        report["action_outcomes"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(outcome, n)| Some((outcome.as_str(), n.as_u64()?))),
    );
    let tape = &report["tape"];
    let calls = tape["strategy_calls"].as_u64().unwrap_or(0);
    let fresh = tape["observation_coverage"]["calls_with_fresh_quote"]
        .as_u64()
        .unwrap_or(0);
    let events = tape["events"].as_u64().unwrap_or(0);
    let failures: u64 = report["strategy_failures"]
        .as_object()
        .map_or(0, |f| f.values().filter_map(Value::as_u64).sum());
    let net = comparison::net_with_open_marks(report);
    let trades = report["fills"]
        .as_array()
        .and_then(|fills| acceptance::derived(fills).ok())
        .map(|derived| derived.round_trips);
    let drawdown =
        serde_json::from_value::<Amount>(report["summary"]["worst_drawdown"].clone()).ok();
    let reason = if net.is_none() || trades.is_none() || drawdown.is_none() {
        Some("shadow_report_malformed")
    } else if events == 0 || calls == 0 || fresh == 0 {
        Some("shadow_zero_evidence")
    } else {
        None
    };
    ScoreboardRow {
        version: version.to_owned(),
        sleeve: SLEEVE,
        slot: None,
        session: due.session,
        evidence: Evidence::QuoteReplay,
        net_pnl: net.unwrap_or(Amount::ZERO),
        trades: trades.unwrap_or(0),
        drawdown_bps: drawdown.map_or(0, |d| bps_of(d, capital)),
        actions,
        refusals,
        calls,
        failures,
        regime_tags: due.tags.clone(),
        inconclusive: reason.map(str::to_owned),
        report_sha256: Some(sha256.clone()),
        recorded_at_ms: due.now,
    }
}
