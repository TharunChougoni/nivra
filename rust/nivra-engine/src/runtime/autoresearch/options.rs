use crate::runtime::{
    Config, Result, market_archive,
    planner::PlannerConfig,
    strategy_library::{self, Library, options as library_options},
};
use chrono::NaiveDate;
use nivra_core::{book::SessionSlot, market::Segment};
use nivra_research::option_backtest::{
    self, Policy, Request as BacktestRequest, Settings as BacktestSettings, Spread, Strategy,
};
use nivra_store::market_archive::research_history::ReleaseRef;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BacktestArgs {
    pub source_path: String,
    pub params: String,
    pub release: String,
    pub slot: SessionSlot,
    pub from: Option<String>,
    pub to: Option<String>,
    pub spread_bps: Option<u32>,
}

pub(in crate::runtime) fn policy(c: &Config, slot: Option<SessionSlot>) -> Result<Policy> {
    if c.sleeves.options.capital <= nivra_core::finance::Amount::ZERO {
        return Err("option_sleeve_capital_required".into());
    }
    Ok(Policy {
        fees: c
            .paper_costs_by_segment
            .get(&Segment::NseFo)
            .ok_or("option_costs_unavailable")?
            .clone(),
        sizing: c.sleeves.options.sizing.clone(),
        capital: c.sleeves.options.capital,
        session_start_minute: c.execution.session_start_minute,
        session_end_minute: c.execution.session_end_minute,
        slot: slot.map(|s| c.sleeves.options.slot_schedule.window(s)),
    })
}

/// Run a self-contained Luau options strategy (`strategy_actions_luau_v1`) over
/// a frozen `research_history` Nifty options minute release. A run that passes
/// the options acceptance gate registers the strategy in the library, where
/// the desk lane may select it for the options sleeve (paper only).
pub(super) fn backtest(
    c: &Config,
    cfg: &PlannerConfig,
    args: &BacktestArgs,
    now: i64,
) -> Result<Value> {
    if !c.nifty_options.enabled {
        return Ok(json!({
            "status": "disabled",
            "reason": "nifty_options_disabled",
            "research_only": true,
            "execution_authorized": false,
        }));
    }
    let source = super::jobs::read_script(c, cfg, &args.source_path)?;
    if source.len() > 262_144
        || crate::runtime::transcript::redact(&json!(source)).as_str() != Some(source.as_str())
    {
        return Err("option_backtest_strategy_invalid".into());
    }
    let file: Value =
        serde_json::from_str(&args.params).map_err(|_| "option_backtest_params_invalid")?;
    if file.get("sleeve").is_some_and(|sleeve| sleeve != "options") {
        return Err("option_backtest_strategy_not_options".into());
    }
    let params = match file.get("params") {
        Some(params) => params.clone(),
        None => file,
    };
    if !params.is_object() {
        return Err("option_backtest_params_invalid".into());
    }
    let parse_date = |raw: Option<&str>, fallback: NaiveDate| -> Result<NaiveDate> {
        match raw {
            Some(text) => NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .map_err(|_| "option_backtest_window_invalid".into()),
            None => Ok(fallback),
        }
    };
    let from = parse_date(
        args.from.as_deref(),
        NaiveDate::from_ymd_opt(2000, 1, 1).expect("valid date"),
    )?;
    let to = parse_date(
        args.to.as_deref(),
        NaiveDate::from_ymd_opt(2100, 1, 1).expect("valid date"),
    )?;
    let spread_bps = args.spread_bps.unwrap_or(10);
    if !(1..=100).contains(&spread_bps) {
        return Err("option_backtest_spread_invalid".into());
    }
    let request = BacktestRequest {
        release: ReleaseRef::active(&args.release),
        underlying: "NIFTY".into(),
        from,
        to,
        strategy: Strategy { params, source },
        settings: BacktestSettings {
            policy: policy(c, Some(args.slot))?,
            spread: Spread::Bps(spread_bps),
            spread_model: None,
            budget: crate::runtime::strategy::worker::WorkerConfig::default().budget(),
        },
    };
    let Some(_slot) = crate::runtime::harness::research::compute_slot(c)? else {
        return Ok(json!({
            "status": "busy",
            "research_only": true,
            "execution_authorized": false,
            "note": "Research compute is busy; retry or work on analysis meanwhile.",
        }));
    };
    let mut db = market_archive::open(c)?;
    let report = option_backtest::run(&mut db, &request)?;
    let acceptance = library_options::option_backtest_accepted(&report);
    // An accepted strategy joins the library so the desk lane can select it
    // for the options sleeve.
    let library = if acceptance.passed {
        let library = Library::at(strategy_library::root(c)?);
        let author = strategy_library::Author {
            lane: "research".into(),
            model: None,
            model_revision: None,
            turn_id: None,
            session: Some(c.session),
        };
        let (entry, status) = library.register_options(
            request.strategy.source.as_bytes(),
            &request.strategy.params,
            &report,
            author,
            now,
        )?;
        json!({"status": status, "slot": entry.slot, "strategy_id": entry.strategy_id,
            "select_with": {"sleeve": "options", "slot": entry.slot, "strategy_id": entry.strategy_id}})
    } else {
        Value::Null
    };
    let metrics = library_options::metrics;
    Ok(json!({
        "research_only": report.research_only,
        "execution_authorized": false,
        "source_path": args.source_path,
        "release": report.release,
        "slot": report.slot,
        "strategy": report.strategy,
        "capital": report.capital,
        "sessions": report.sessions,
        "normal_spread": metrics(&report.normal_spread)?,
        "double_spread": metrics(&report.double_spread)?,
        "acceptance": acceptance,
        "library": library,
        "runtime_ms": report.runtime_ms,
    }))
}
