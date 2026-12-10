//! `minute_backtest`: a bounded, research-only screen of an
//! `archive_bars_luau_v1` script over the archive's one-minute equity bars.
//! It spends no trial and is not a verdict; the frozen daily campaign is.
use super::jobs;
use crate::runtime::harness::research as harness;
use crate::runtime::{Config, Result, planner::PlannerConfig};
use chrono::NaiveDate;
use nivra_core::finance::Amount;
use nivra_core::time::ist_midnight_ms;
use nivra_research::archive_bars;
use nivra_store::market_archive::{self, BarSnapshot, BarUnit, BarWindow};
use nivra_store::research_jobs::BacktestWindows;
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Calendar days one run may span, both ends included.
const MAX_DAYS: i64 = 90;
const MAX_TOP_LIQUID: u32 = 200;
const DEFAULT_TOP_LIQUID: u32 = 50;
/// The wall limit of one run, below the candidate's own when that is smaller.
const MAX_WALL: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Args {
    pub source_path: String,
    pub params: String,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub top_liquid: Option<u32>,
}

impl Args {
    pub(crate) fn valid(&self) -> bool {
        !self.source_path.trim().is_empty()
            && self.source_path.len() <= 256
            && self.params.len() <= 65_536
            && self.from <= self.to
            && (self.to - self.from).num_days() < MAX_DAYS
            && self
                .top_liquid
                .is_none_or(|n| (1..=MAX_TOP_LIQUID).contains(&n))
    }
}

#[derive(Deserialize)]
struct Split {
    qualification_net_pnl: Option<Amount>,
    max_drawdown_bps: i64,
    closed_trades: u64,
    fills: u64,
    fees: Amount,
    open_positions: usize,
}

#[derive(Deserialize)]
struct Report {
    bar_snapshot: BarSnapshot,
    training: Split,
    test: Split,
}

fn not_dispatched(reason: &str) -> Value {
    json!({"status":"not_dispatched","reason":reason,"research_only":true,"trial_spent":false})
}

pub(super) fn backtest(
    c: &Config,
    cfg: &PlannerConfig,
    args: &Args,
    preempted: &dyn Fn() -> bool,
) -> Result<Value> {
    let candidate = jobs::candidate_settings(cfg)?;
    let source = jobs::read_script(c, cfg, &args.source_path)?;
    if source.len() > candidate.max_source_bytes as usize
        || crate::runtime::transcript::redact(&json!(source)).as_str() != Some(source.as_str())
    {
        return Ok(not_dispatched("candidate_source_invalid"));
    }
    let params: Value =
        serde_json::from_str(&args.params).map_err(|_| "candidate_params_invalid")?;
    if !params.is_object() || args.params.len() > candidate.max_params_bytes as usize {
        return Ok(not_dispatched("candidate_params_invalid"));
    }
    // The first half of the sessions is one fresh book, the second another:
    // an in-sample and an out-of-sample read of the same script.
    let sessions = super::qualification::exchange_dates(c, args.from, args.to)?;
    if sessions.len() < 2 {
        return Ok(not_dispatched("minute_backtest_sessions_too_few"));
    }
    let selection_from = sessions[sessions.len() / 2];
    let end = args.to.succ_opt().ok_or("minute_backtest_window_invalid")?;
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let costs = c.paper_costs.clone().ok_or("paper_costs_required")?;
    let Some(_slot) = harness::compute_slot(c)? else {
        return Ok(
            json!({"status":"busy","research_only":true,"trial_spent":false,
            "note":"Research compute is busy; retry or work on analysis meanwhile."}),
        );
    };
    let started = Instant::now();
    let mut db = crate::runtime::market_archive::connect(archive)
        .map_err(|_| "archive_connection_failed")?;
    let universe = market_archive::equity_keys(&mut db)?;
    let universe: Vec<&str> = universe.iter().map(String::as_str).collect();
    let top_liquid = args.top_liquid.unwrap_or(DEFAULT_TOP_LIQUID);
    let keys = if universe.is_empty() {
        Vec::new()
    } else {
        market_archive::top_liquid_keys(&mut db, &universe, top_liquid as usize)?
    };
    if keys.is_empty() {
        return Ok(not_dispatched("minute_backtest_universe_empty"));
    }
    let instruments = keys.len();
    let window = BarWindow {
        unit: BarUnit::Minute,
        from: args.from,
        to: args.to,
        instruments: Some(keys),
        price_basis: Default::default(),
    };
    let splits = BacktestWindows {
        training_from_ms: ist_midnight_ms(args.from),
        training_to_ms: ist_midnight_ms(selection_from) - 1,
        selection_from_ms: ist_midnight_ms(selection_from),
        selection_to_ms: ist_midnight_ms(end) - 1,
    };
    let request = harness::bar_request(
        archive,
        window,
        splits,
        c.sleeves.cash_intraday.capital,
        costs,
        params,
        &candidate,
    )
    .ok_or("candidate_archive_bars_invalid")?;
    let budget = Duration::from_millis(candidate.wall_millis.into()).min(MAX_WALL);
    let report = match archive_bars::run_stoppable(
        &request,
        &source,
        &harness::worker_program()?,
        &mut db,
        budget,
        preempted,
    ) {
        Ok(report) => report,
        Err(_) if preempted() => return Err("decision_preempted".into()),
        Err(error) => {
            return Ok(json!({"status":"invalid","reason":error.to_string(),
                "research_only":true,"trial_spent":false,
                "runtime_ms":started.elapsed().as_millis() as u64}));
        }
    };
    let parsed: Report =
        serde_json::from_slice(&report).map_err(|_| "archive_bars_report_invalid")?;
    let worst = archive_bars::report_diagnostics(&report)?.worst_drawdown;
    let net = |split: &Split| split.qualification_net_pnl.unwrap_or(Amount::ZERO);
    let half = |split: &Split| {
        json!({"net_pnl":net(split),"max_drawdown_bps":split.max_drawdown_bps,
            "trades":split.closed_trades,"fills":split.fills,"fees":split.fees,
            "open_positions":split.open_positions})
    };
    Ok(json!({
        "status": "ok",
        "research_only": true,
        "execution_authorized": false,
        "trial_spent": false,
        "source_path": args.source_path,
        "from": args.from,
        "to": args.to,
        "selection_from": selection_from,
        "capital": c.sleeves.cash_intraday.capital,
        "net_pnl": net(&parsed.training).checked_add(net(&parsed.test))?,
        "max_drawdown_bps": parsed.training.max_drawdown_bps.max(parsed.test.max_drawdown_bps),
        "trades": parsed.training.closed_trades + parsed.test.closed_trades,
        "sessions": parsed.bar_snapshot.dates.len(),
        "instruments": instruments,
        "worst_drawdown": worst,
        "in_sample": half(&parsed.training),
        "out_of_sample": half(&parsed.test),
        "universe": format!("top {top_liquid} NSE_EQ keys by turnover over the archive's latest 90 daily sessions; older windows carry that look-ahead"),
        "costs": "paper NSE_EQ delivery costs and slippage; fills at the next minute's open",
        "runtime_ms": started.elapsed().as_millis() as u64,
    }))
}
