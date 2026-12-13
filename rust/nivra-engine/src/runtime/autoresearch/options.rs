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
}

/// The release a strategy is accepted on, and the earlier release it must
/// also pass out of sample before it registers.
const PRIMARY_RELEASE: &str = "nifty_options_minute";
const OOS_RELEASE: &str = "nifty_options_minute_2017";
/// The host's half-spread for `normal_spread`; `double_spread` doubles it.
const SPREAD_BPS: u32 = 10;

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
/// a whole frozen `research_history` Nifty options minute release at the
/// host's spread. A strategy that passes the options acceptance gate on
/// `nifty_options_minute` and then on `nifty_options_minute_2017` registers
/// in the library, where the desk lane may select it for the options sleeve
/// (paper only).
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
    // Every run covers the whole release at the host's spread, so a
    // registration never rests on a caller-chosen window or cost.
    let request = |release: &str| -> Result<BacktestRequest> {
        Ok(BacktestRequest {
            release: ReleaseRef::active(release),
            underlying: "NIFTY".into(),
            from: NaiveDate::from_ymd_opt(2000, 1, 1).expect("valid date"),
            to: NaiveDate::from_ymd_opt(2100, 1, 1).expect("valid date"),
            strategy: Strategy {
                params: params.clone(),
                source: source.clone(),
            },
            settings: BacktestSettings {
                policy: policy(c, Some(args.slot))?,
                spread: Spread::Bps(SPREAD_BPS),
                spread_model: None,
                budget: crate::runtime::strategy::worker::WorkerConfig::default().budget(),
            },
        })
    };
    let primary = request(&args.release)?;
    let Some(_slot) = crate::runtime::harness::research::compute_slot(c)? else {
        return Ok(json!({
            "status": "busy",
            "research_only": true,
            "execution_authorized": false,
            "note": "Research compute is busy; retry or work on analysis meanwhile.",
        }));
    };
    let mut db = market_archive::open(c)?;
    let report = option_backtest::run(&mut db, &primary)?;
    let acceptance = library_options::option_backtest_accepted(&report);
    // A pass on the primary release runs the same strategy out of sample on
    // the 2017-2020 release; only a pass on both registers it.
    let oos = if acceptance.passed && args.release == PRIMARY_RELEASE {
        let report = option_backtest::run(&mut db, &request(OOS_RELEASE)?)?;
        let acceptance = library_options::option_backtest_accepted(&report);
        Some((report, acceptance))
    } else {
        None
    };
    let metrics = library_options::metrics;
    let oos_view = match &oos {
        Some((report, acceptance)) => json!({
            "release": report.release,
            "sessions": report.sessions,
            "normal_spread": metrics(&report.normal_spread)?,
            "double_spread": metrics(&report.double_spread)?,
            "acceptance": acceptance,
            "runtime_ms": report.runtime_ms,
        }),
        None => Value::Null,
    };
    // An accepted strategy joins the library so the desk lane can select it
    // for the options sleeve.
    let library = match &oos {
        _ if !acceptance.passed => Value::Null,
        None => {
            json!({"status": "not_registered", "reason": "option_backtest_primary_release_required",
            "note": format!("Only a pass on {PRIMARY_RELEASE} followed by a pass on {OOS_RELEASE} registers a strategy.")})
        }
        Some((_, oos)) if !oos.passed => {
            json!({"status": "not_registered", "reason": "option_backtest_oos_not_accepted"})
        }
        Some(_) => {
            let library = Library::at(strategy_library::root(c)?);
            let author = strategy_library::Author {
                lane: "research".into(),
                model: None,
                model_revision: None,
                turn_id: None,
                session: Some(c.session),
            };
            let (entry, status) = library.register_options(
                primary.strategy.source.as_bytes(),
                &primary.strategy.params,
                &report,
                author,
                now,
            )?;
            json!({"status": status, "slot": entry.slot, "strategy_id": entry.strategy_id,
                "select_with": {"sleeve": "options", "slot": entry.slot, "strategy_id": entry.strategy_id}})
        }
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
        "oos_2017": oos_view,
        "library": library,
        "runtime_ms": report.runtime_ms,
    }))
}
