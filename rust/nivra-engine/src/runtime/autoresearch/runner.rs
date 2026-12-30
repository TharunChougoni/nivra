//! What scores a frozen candidate in one arena and tier. The protocol in
//! [`super::arena`] never reads market data itself: it asks an
//! [`ArenaRunner`] for [`Evidence`], so the engines stay behind one seam.
//!
//! | Arena | Explore | Validate |
//! | --- | --- | --- |
//! | `cash_swing` | `archive_bars` on the 70% split and the explore range | `archive_bars` on the 30% split and the validate block |
//! | `cash_intraday` | `minute_replay` proxy on the 70% split | `quote_replay` on recorded quotes at the frozen latency, plus a stress run |
//! | `options:*` | `option_backtest` on the explore block, normal and double spread | the recent block and the pinned 2017–2020 challenge |
use super::settings::{ArenaSettings, OPTIONS_PRIMARY_RELEASE};
use crate::runtime::harness::research::{self as harness, CandidateComputeSettings};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::{Config, Result};
use chrono::{Datelike, Months, NaiveDate};
use nivra_core::finance::{Amount, Money};
use nivra_core::market::Segment;
use nivra_core::research::{
    ArenaId, DateRange, Evidence, Gates, PartitionSpec, SpreadScenario, Tier,
};
use nivra_core::time::ist_midnight_ms;
use nivra_research::{archive_bars, minute_replay, option_backtest};
use nivra_store::market_archive::{self, BarUnit, BarWindow, ReleaseRef};
use nivra_store::research_jobs::BacktestWindows;
use serde_json::{Value, json};
use std::time::Duration;

/// One frozen run: the candidate's code and params on the partition's data
/// for `tier`. Nothing here is chosen by the model.
pub(crate) struct Run<'a> {
    pub arena: ArenaId,
    pub tier: Tier,
    pub spec: &'a PartitionSpec,
    pub settings: &'a ArenaSettings,
    pub gates: &'a Gates,
    pub source: &'a str,
    pub params: &'a Value,
}

/// What a run produced. `report` and `summary` are what the library
/// registers a promoted version from.
pub(crate) struct Ran {
    pub evidence: Evidence,
    pub diagnostics: Value,
    pub report: Option<Vec<u8>>,
    pub summary: Value,
}

pub(crate) trait ArenaRunner {
    /// The evaluator identity explore and validate evaluations are keyed by.
    fn engine_sha256(&self, arena: ArenaId) -> String;
    /// Latest session date actually present in this arena's primary data source.
    /// `None` keeps the calendar's `last_sealed`.
    fn data_max_date(
        &self,
        _c: &Config,
        _arena: ArenaId,
        _settings: &ArenaSettings,
    ) -> Result<Option<NaiveDate>> {
        Ok(None)
    }
    fn run(
        &self,
        c: &Config,
        cfg: &PlannerConfig,
        run: &Run<'_>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Ran>;
}

/// The production engines over the market archive.
pub(crate) struct Archive;

impl ArenaRunner for Archive {
    fn engine_sha256(&self, arena: ArenaId) -> String {
        match arena {
            ArenaId::CashSwing => archive_bars::evaluator_sha256(),
            ArenaId::CashIntraday => minute_replay::evaluator_sha256(),
            _ => option_backtest::evaluator_sha256(),
        }
    }

    fn data_max_date(
        &self,
        c: &Config,
        arena: ArenaId,
        settings: &ArenaSettings,
    ) -> Result<Option<NaiveDate>> {
        let Some(archive) = c.market_archive.as_ref() else {
            return Ok(None);
        };
        let mut db = crate::runtime::market_archive::connect(archive)
            .map_err(|_| "archive_connection_failed")?;
        let find_pinned = |name: &str| {
            settings
                .release_refs
                .iter()
                .find(|r| r.name == name)
                .map(|r| ReleaseRef::pinned(r.name.clone(), r.manifest_sha256.clone()))
        };
        match arena {
            ArenaId::CashSwing => match find_pinned("nse_daily") {
                Some(release) => market_archive::release_max_date(&mut db, &release),
                None => market_archive::last_daily_bar_day(&mut db),
            },
            ArenaId::CashIntraday => market_archive::last_minute_bar_day(&mut db),
            _ => {
                let release = find_pinned(OPTIONS_PRIMARY_RELEASE)
                    .unwrap_or_else(|| ReleaseRef::active(OPTIONS_PRIMARY_RELEASE));
                market_archive::release_max_date(&mut db, &release)
            }
        }
    }

    fn run(
        &self,
        c: &Config,
        cfg: &PlannerConfig,
        run: &Run<'_>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Ran> {
        match (run.arena, run.tier) {
            (ArenaId::CashSwing, _) => swing(c, cfg, run, stop),
            (ArenaId::CashIntraday, Tier::Explore) => minute(c, cfg, run, stop),
            (ArenaId::CashIntraday, Tier::Validate) => quotes(c, cfg, run, stop),
            _ => options(c, run, stop),
        }
    }
}

/// The candidate compute limits every loop evaluation runs under.
pub(crate) fn candidate_settings(cfg: &PlannerConfig) -> Result<CandidateComputeSettings> {
    cfg.research_tools
        .as_ref()
        .ok_or("autoresearch_research_tools_missing")?
        .candidate_compute
        .clone()
        .filter(|candidate| candidate.enabled)
        .ok_or_else(|| "candidate_compute_disabled".into())
}

/// The tier's single scored range: explore, or the non-historical validate block.
fn scored_range(run: &Run<'_>) -> Result<DateRange> {
    match run.tier {
        Tier::Explore => Ok(run.spec.explore),
        Tier::Validate => run
            .spec
            .validate
            .iter()
            .copied()
            .find(|r| !run.spec.historical_challenge(*r))
            .ok_or_else(|| "partition_validate_missing".into()),
    }
}

fn months_before(day: NaiveDate, months: u32) -> Result<NaiveDate> {
    day.checked_sub_months(Months::new(months))
        .ok_or_else(|| "partition_range_invalid".into())
}

fn end_ms(day: NaiveDate) -> Result<i64> {
    Ok(ist_midnight_ms(day.succ_opt().ok_or("partition_range_invalid")?) - 1)
}

fn pinned(settings: &PartitionSpec, name: &str) -> Option<ReleaseRef> {
    settings
        .release_refs
        .iter()
        .find(|r| r.name == name)
        .map(|r| ReleaseRef::pinned(r.name.clone(), r.manifest_sha256.clone()))
}

/// `archive_bars` on official daily bars. Both explore and validate warm up on
/// the twelve months before their scored block so 137–200 session indicators
/// are live on day one; explore scores three folds and validate scores one
/// independent book with normal and adverse-slippage stress.
fn swing(c: &Config, cfg: &PlannerConfig, run: &Run<'_>, stop: &dyn Fn() -> bool) -> Result<Ran> {
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let range = scored_range(run)?;
    let (from, selection_from) = match run.tier {
        Tier::Explore => (
            range.from,
            range
                .from
                .checked_add_months(Months::new(12))
                .ok_or("partition_range_invalid")?,
        ),
        Tier::Validate => (months_before(range.from, 12)?, range.from),
    };
    if selection_from >= range.to {
        return Err("partition_range_too_short".into());
    }
    let capital = c.sleeves.cash_swing.capital;
    if capital <= Amount::ZERO {
        return Err("cash_sleeve_capital_required".into());
    }
    let window = BarWindow {
        unit: BarUnit::Day,
        from,
        to: range.to,
        instruments: None,
        price_basis: Default::default(),
    };
    let splits = BacktestWindows {
        training_from_ms: ist_midnight_ms(from),
        training_to_ms: ist_midnight_ms(selection_from) - 1,
        selection_from_ms: ist_midnight_ms(selection_from),
        selection_to_ms: end_ms(range.to)?,
    };
    let span = (splits.selection_to_ms - splits.selection_from_ms) / 3;
    let folds = [
        splits.selection_from_ms + span,
        splits.selection_from_ms + 2 * span,
    ];
    let mut db = crate::runtime::market_archive::connect(archive)
        .map_err(|_| "archive_connection_failed")?;
    let release = pinned(run.spec, "nse_daily");
    let (release, tape) =
        archive_bars::prepare_tape(&mut db, release.as_ref(), &window, SNAPSHOT_BUDGET)
            .map_err(|_| "archive_bars_snapshot_unavailable")?;
    let candidate = candidate_settings(cfg)?;
    let mut request = harness::bar_request(
        archive,
        window,
        splits,
        capital,
        c.paper_costs.clone().ok_or("paper_costs_required")?,
        run.params.clone(),
        &candidate,
    )
    .ok_or("candidate_archive_bars_invalid")?;
    request.release = release;
    request.instrument_split = run.spec.instrument_split.clone().map(|s| (s, run.tier));
    request.qualification = Some(archive_bars::Qualification {
        snapshot: tape.snapshot.clone(),
        fold_boundaries_ms: (run.tier == Tier::Explore).then_some(folds),
        embargo_sessions: 1,
    });
    let wall = match candidate.unit_wall_millis {
        0 => candidate.wall_millis,
        unit => candidate.wall_millis.min(unit),
    };
    let budget = Duration::from_millis(wall.into()).min(Duration::from_secs(600));
    let Some(_slot) = harness::compute_slot(c)? else {
        return Err("research_compute_busy".into());
    };
    let worker = harness::worker_program()?;
    let report =
        archive_bars::run_prepared(&request, run.source, &worker, &tape, &mut db, budget, stop)?;
    let evidence = archive_bars::report_evidence(&report)?;
    let diagnostics = archive_bars::report_diagnostics(&report)
        .map(|d| json!(d))
        .unwrap_or(Value::Null);
    Ok(Ran {
        evidence,
        summary: diagnostics.clone(),
        diagnostics,
        report: Some(report),
    })
}

/// How long one snapshot read of a run window may take.
const SNAPSHOT_BUDGET: Duration = Duration::from_secs(20);

/// The trading session before `day`, so a minute replay has one session of
/// liquidity to rank its first universe by.
fn previous_session(c: &Config, day: NaiveDate) -> Result<NaiveDate> {
    let mut at = day;
    for _ in 0..15 {
        at = at.pred_opt().ok_or("partition_range_invalid")?;
        if c.is_trading_day(at)? {
            return Ok(at);
        }
    }
    Err("calendar_session_missing".into())
}

/// The causal `minute_replay` engine. Explore runs on the 70% instrument split;
/// Validate falls back here on the held-out 30% split + Validate dates when
/// fewer than 8 ISO weeks of recorded `quote_obs` cover the Validate window.
fn minute(c: &Config, cfg: &PlannerConfig, run: &Run<'_>, stop: &dyn Fn() -> bool) -> Result<Ran> {
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let range = scored_range(run)?;
    let fees = c.paper_costs.clone().ok_or("paper_costs_required")?;
    let warmup = previous_session(c, range.from)?;
    let Some(_slot) = harness::compute_slot(c)? else {
        return Err("research_compute_busy".into());
    };
    let mut db = crate::runtime::market_archive::connect(archive)
        .map_err(|_| "archive_connection_failed")?;
    let raw_instruments = match crate::runtime::wide::history_instruments(c) {
        Ok(instruments) => instruments,
        Err(err) => {
            if let Ok(Some((_, instruments))) = market_archive::latest_session_universe(&mut db) {
                instruments
            } else {
                return Err(err);
            }
        }
    };
    // `minute_replay` models equity MIS costs only; exclude NSE ETFs (`INF*`).
    let instruments = raw_instruments
        .into_iter()
        .filter(|i| !i.etf && !i.key.starts_with("NSE_EQ|INF"))
        .map(|i| (i.key.clone(), i))
        .collect();
    let request = minute_replay::Request {
        strategy: option_backtest::Strategy {
            source: run.source.to_owned(),
            params: run.params.clone(),
        },
        budget: crate::runtime::strategy::worker::WorkerConfig::default().budget(),
        capital: c.sleeves.cash_intraday.capital,
        fees: fees.clone(),
        sizing: c.sleeves.cash_intraday.sizing.clone(),
        mis: c.sleeves.mis_window(),
        decision_latency_ms: run.settings.decision_latency_ms,
        spread_bps: run.settings.spread_bps,
        universe_size: run.settings.universe_size,
        instrument_split: run.spec.instrument_split.clone().map(|s| (s, run.tier)),
        instruments,
        from: range.from,
        to: range.to,
    };
    let report = minute_replay::run_stoppable(&mut db, &request, warmup, stop)?;
    let diagnostics = json!({
        "proxy": report.proxy,
        "calls": report.normal.calls,
        "buy_signals": report.normal.buy_signals,
        "superseded_exits": report.normal.superseded_exits,
        "strategy_failures": report.normal.strategy_failures,
        "entry_rejections": report.normal.entry_rejections,
        "double_spread": report.double,
        "fills": report.fills.len(),
        "double_spread_fills": report.double_spread_fills.len(),
        "sessions": report.universes.len(),
        "mode": if run.tier == Tier::Validate { "minute_replay_validate" } else { "minute_replay_explore" },
    });
    let registration_report = if run.tier == Tier::Validate {
        let dates: Vec<String> = report
            .evidence
            .daily
            .iter()
            .map(|(d, _)| d.to_string())
            .collect();
        let manifest_sha256 = nivra_core::replay::digest(&crate::canonical_json::bytes(&json!({
            "kind": "minute_replay_validate",
            "from": range.from,
            "to": range.to,
            "universes": report.universes,
        }))?);
        let events_sha256 =
            nivra_core::replay::digest(&crate::canonical_json::bytes(&report.fills)?);
        let normal = report.evidence.scenario(SpreadScenario::Normal);
        let mut params_block = json!({
            "params": run.params,
            "decision_latency_ms": i64::try_from(run.settings.decision_latency_ms)?,
        });
        if let Some(risk) = c.risk_policy_with_sleeves(cfg) {
            params_block["risk_policy"] = serde_json::to_value(risk)?;
        }
        let value = json!({
            "abi": crate::runtime::strategy::ABI,
            "report_version": 1,
            "paper_only": true,
            "evidence": "minute_replay_validate",
            "source_sha256": nivra_core::replay::digest(run.source.as_bytes()),
            "manifest_sha256": manifest_sha256,
            "events_sha256": events_sha256,
            "engine_sha256": nivra_core::replay::engine_fingerprint(),
            "adapter_sha256": crate::runtime::strategy::replay::adapter_sha256(),
            "capital": c.sleeves.cash_intraday.capital,
            "costs": fees,
            "parameters": params_block,
            "tape": {
                "dates": dates,
            },
            "summary": {
                "net_pnl": normal.map_or(Amount::ZERO, |s| s.net_pnl),
                "trades": report.evidence.trades,
                "open_positions": report.evidence.open_positions,
                "max_drawdown_bps": report.evidence.max_drawdown_bps,
            },
            "fills": report.fills,
        });
        Some(crate::canonical_json::bytes(&value)?)
    } else {
        None
    };
    Ok(Ran {
        evidence: report.evidence,
        summary: diagnostics.clone(),
        diagnostics,
        report: registration_report,
    })
}

/// Recorded-quote replay of the validate block at the frozen latency, then a
/// stress run at double latency and double slippage. When recorded `quote_obs`
/// does not yet cover the full validate block with at least 8 ISO weeks, falls
/// back to `minute_replay` on the held-out 30% instrument split and validate
/// dates so `cash_intraday` can still validate and enter forward paper testing.
fn quotes(c: &Config, cfg: &PlannerConfig, run: &Run<'_>, stop: &dyn Fn() -> bool) -> Result<Ran> {
    let range = scored_range(run)?;
    let mut sessions = Vec::new();
    let mut day = range.from;
    while day <= range.to {
        if c.is_trading_day(day)? {
            sessions.push(day);
        }
        day = day.succ_opt().ok_or("partition_range_invalid")?;
    }
    let (first, last) = (
        *sessions.first().ok_or("quote_tape_sessions_missing")?,
        *sessions.last().ok_or("quote_tape_sessions_missing")?,
    );
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let (receipt_id, quote_ready) = {
        let mut db = crate::runtime::market_archive::connect(archive)
            .map_err(|_| "archive_connection_failed")?;
        let wm =
            market_archive::quote_watermark(&mut db).map_err(|_| "archive_quote_read_failed")?;
        if wm == 0 {
            (0, false)
        } else {
            let covered = market_archive::quote_obs_sessions_in(&mut db, &sessions, wm)
                .map_err(|_| "archive_quote_read_failed")?;
            let weeks: std::collections::BTreeSet<_> =
                covered.iter().map(|d| d.iso_week()).collect();
            (wm, covered.len() == sessions.len() && weeks.len() >= 8)
        }
    };
    if !quote_ready {
        return minute(c, cfg, run, stop);
    }
    let candidate = candidate_settings(cfg)?;
    let worker = cfg.effective_strategy_worker();
    let risk_policy = c.risk_policy_with_sleeves(cfg);
    let replay = |latency_ms: u64, slippage: Option<Money>| -> Result<(Vec<u8>, Value)> {
        let Some(slot) = harness::compute_slot(c)? else {
            return Err("research_compute_busy".into());
        };
        let mut book = c.clone();
        if let (Some(costs), Some(slippage)) = (book.paper_costs.as_mut(), slippage) {
            costs.slippage_bps = slippage;
        }
        let args = harness::BacktestArgs {
            task_key: format!(
                "arena-{}",
                &nivra_core::replay::digest(run.source.as_bytes())[..16]
            ),
            strategy: None,
            hypothesis: "arena validation".into(),
            source: run.source.to_owned(),
            params: run.params.clone(),
            dataset_id: harness::RECENT_ARCHIVE_DATASET_ID.into(),
            training_from_ms: ist_midnight_ms(first) - 2,
            training_to_ms: ist_midnight_ms(first) - 1,
            selection_from_ms: ist_midnight_ms(first),
            selection_to_ms: end_ms(last)?,
            archive_daily_window: None,
            as_of_receipt_id: Some(receipt_id),
            archive_bars: None,
        };
        let mut report = None;
        let value = harness::strategy_backtest(
            &book,
            cfg,
            &candidate,
            &args,
            crate::runtime::millis(),
            stop,
            Some(harness::ReplayGate {
                validation_split: run.spec.instrument_split.clone(),
                replay_universe_size: run.settings.universe_size,
                decision_latency_ms: latency_ms,
                sessions: &sessions,
                parent: None,
                max_drawdown_bps: 10_000,
                sizing: &c.sleeves.cash_intraday.sizing,
                exit_policy: &cfg.exit_policy,
                risk_policy: &risk_policy,
                worker: &worker,
                slot: &slot,
                report: &mut report,
            }),
            None,
        )?;
        if value["status"] != "completed" {
            return Err(value["reason"]
                .as_str()
                .unwrap_or("quote_replay_not_completed")
                .to_owned()
                .into());
        }
        Ok((report.ok_or("strategy_replay_report_unreadable")?, value))
    };
    let latency = run.settings.decision_latency_ms;
    let (report, value) = replay(latency, None)?;
    let mut evidence = nivra_research::quote_replay::report_evidence(&report)?;
    let base = c
        .paper_costs
        .as_ref()
        .ok_or("paper_costs_required")?
        .slippage_bps;
    let stressed = Money::try_from(
        base.amount()
            .checked_add(base.amount())?
            .max(Amount::from_integer(i64::from(run.settings.spread_bps))),
    )?;
    let (stress, _) = replay(latency.saturating_mul(2).max(1), Some(stressed))?;
    let stress = nivra_research::quote_replay::report_evidence(&stress)?;
    let score = stress
        .scenarios
        .into_iter()
        .find(|s| s.0 == SpreadScenario::Normal)
        .map(|s| s.1)
        .ok_or("quote_replay_stress_missing")?;
    evidence.scenarios.push((SpreadScenario::Double, score));
    let summary = value["summary"].clone();
    Ok(Ran {
        evidence,
        diagnostics: json!({"sessions":sessions.len(),"latency_ms":latency,
            "instrument_split":run.spec.instrument_split}),
        report: Some(report),
        summary,
    })
}

/// The options book for one slot: the sleeve's costs, sizing and capital.
pub(crate) fn option_policy(
    c: &Config,
    slot: Option<nivra_core::book::SessionSlot>,
) -> Result<option_backtest::Policy> {
    if c.sleeves.options.capital <= Amount::ZERO {
        return Err("option_sleeve_capital_required".into());
    }
    Ok(option_backtest::Policy {
        fees: c
            .paper_costs_by_segment
            .get(&Segment::NseFo)
            .ok_or("option_costs_unavailable")?
            .clone(),
        sizing: c.sleeves.options.sizing.clone(),
        capital: c.sleeves.options.capital,
        loss_bps: Some(c.sleeves.options.loss_bps),
        session_start_minute: c.execution.session_start_minute,
        session_end_minute: c.execution.session_end_minute,
        slot: slot.map(|s| c.sleeves.options.slot_schedule.window(s)),
    })
}

/// `option_backtest` at the host's spread, normal and double. Explore runs
/// the explore block; validate runs the recent block and then the pinned
/// 2017–2020 challenge as an independent book.
fn options(c: &Config, run: &Run<'_>, stop: &dyn Fn() -> bool) -> Result<Ran> {
    if !c.nifty_options.enabled {
        return Err("nifty_options_disabled".into());
    }
    let policy = option_policy(c, run.arena.slot())?;
    let primary = pinned(run.spec, OPTIONS_PRIMARY_RELEASE)
        .unwrap_or_else(|| ReleaseRef::active(OPTIONS_PRIMARY_RELEASE));
    let fail_fast_double_spread =
        (run.tier == Tier::Explore).then(|| option_backtest::DoubleSpreadGate {
            min_trades: run.gates.min_trades,
            min_active_sessions: run.gates.min_active_sessions,
            max_drawdown_bps: u64::try_from(run.gates.max_drawdown_bps.max(0)).unwrap_or(u64::MAX),
        });
    let request = |release: ReleaseRef, range: DateRange| option_backtest::Request {
        release,
        underlying: "NIFTY".into(),
        from: range.from,
        to: range.to,
        strategy: option_backtest::Strategy {
            source: run.source.to_owned(),
            params: run.params.clone(),
        },
        settings: option_backtest::Settings {
            policy: policy.clone(),
            spread: option_backtest::Spread::Bps(run.settings.spread_bps),
            spread_model: None,
            budget: crate::runtime::strategy::worker::WorkerConfig::default().budget(),
            fail_fast_double_spread,
        },
    };
    let mut requests = vec![request(primary, scored_range(run)?)];
    if run.tier == Tier::Validate {
        let challenge = pinned(run.spec, super::settings::OPTIONS_CHALLENGE_RELEASE)
            .ok_or("options_challenge_unpinned")?;
        let range = run
            .spec
            .validate
            .iter()
            .copied()
            .find(|r| run.spec.historical_challenge(*r))
            .ok_or("options_challenge_unpinned")?;
        requests.push(request(challenge, range));
    }
    let Some(_slot) = harness::compute_slot(c)? else {
        return Err("research_compute_busy".into());
    };
    let mut db = crate::runtime::market_archive::open(c)?;
    let multi = option_backtest::run_blocks(&mut db, &requests, stop)?;
    let primary = &multi.blocks[0];
    let summary = crate::runtime::strategy_library::options::summary(&primary.report)?;
    Ok(Ran {
        diagnostics: json!({"blocks":multi.blocks.iter().map(|b| json!({
            "release":b.report.release,"sessions":b.report.sessions,"acceptance":b.acceptance}))
            .collect::<Vec<_>>()}),
        report: Some(serde_json::to_vec(&primary.report)?),
        summary,
        evidence: multi.evidence,
    })
}
