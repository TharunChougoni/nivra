use crate::runtime::{
    Config, Result, digest, market_archive,
    planner::PlannerConfig,
    strategy_library::{self, Library, options as library_options},
};
use chrono::NaiveDate;
use nivra_core::{autoresearch::Stage, market::Segment};
use nivra_research::{
    option_backtest::{
        self, Request as BacktestRequest, Settings as BacktestSettings, Spread, Strategy,
    },
    option_replay::{self as replay, Policy, Ranking, TAPE_UNAVAILABLE},
};
use nivra_store::{
    market_archive::{
        options::{option_coverage, option_watermark},
        research_history::ReleaseRef,
    },
    research_memory::{OptionStage, Store},
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompareArgs {
    pub ranking: Ranking,
    pub hypothesis: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BacktestArgs {
    pub source_path: String,
    pub params: String,
    pub release: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub spread_bps: Option<u32>,
}

pub(in crate::runtime) fn policy(c: &Config) -> Result<Policy> {
    if c.sleeves.options.capital <= nivra_core::finance::Amount::ZERO {
        return Err("option_sleeve_capital_required".into());
    }
    Ok(Policy {
        fees: c
            .paper_costs_by_segment
            .get(&Segment::NseFo)
            .ok_or("option_replay_costs_unavailable")?
            .clone(),
        sizing: c.sleeves.options.policy(),
        capital: c.sleeves.options.capital,
        session_start_minute: c.execution.session_start_minute,
        session_end_minute: c.execution.session_end_minute,
    })
}

fn unavailable(session: NaiveDate) -> Value {
    json!({
        "stage":Stage::OptionReplay, "session":session, "status":"waiting",
        "reason":TAPE_UNAVAILABLE, "execution_authorized":false,
    })
}

/// The controller and timer publish this under the existing loop lease.
pub(super) fn refresh(
    c: &Config,
    store: &Store,
    session: NaiveDate,
    now: i64,
    stop: &dyn Fn() -> bool,
) -> Result<()> {
    if !c.nifty_options.enabled
        || store.option_stage(session)?.is_some_and(|stage| {
            stage.cohort_digest.is_some() || now.saturating_sub(stage.checked_ms) < 60_000
        })
    {
        return Ok(());
    }
    let mut stage = OptionStage {
        session,
        checked_ms: now,
        proposed_ms: None,
        cohort_digest: None,
        body: unavailable(session),
    };
    let result = (|| -> Result<()> {
        let mut archive = market_archive::open(c)?;
        let coverage = option_coverage(&mut archive, session)?;
        let has_rows = coverage.gates > 0 && coverage.quotes > 0 && coverage.masters > 0;
        stage.body["coverage"] = serde_json::to_value(coverage)?;
        if !has_rows {
            return Ok(());
        }
        let policy = policy(c)?;
        let watermark = option_watermark(&mut archive, session)?;
        let cohort = replay::read(&mut archive, session, watermark, stop)?;
        stage.body["cohort_observations"] = json!(cohort.observations());
        stage.body["cohort_dropped"] = json!(cohort.dropped());
        stage.body["cohort_cap"] =
            json!(nivra_store::market_archive::options::MAX_GATE_OBSERVATIONS);
        let baseline = replay::compare(&policy, &cohort, Ranking::Gate)?;
        stage.body["observations"] = json!(baseline.observations);
        if baseline.reason.is_none() {
            stage.cohort_digest = Some(digest(&serde_json::to_vec(&cohort)?));
            stage.body["status"] = json!("ready");
            stage.body["reason"] = Value::Null;
            stage.body["policy"] = serde_json::to_value(policy)?;
            stage.body["watermark"] = json!(watermark);
        }
        Ok(())
    })();
    if let Err(error) = result {
        stage.body["detail"] = json!(crate::runtime::harness::failure_reason(error.as_ref()));
    }
    Ok(store.record_option_stage(&stage)?)
}

pub(super) fn status(c: &Config, store: &Store) -> Result<Value> {
    if !c.nifty_options.enabled {
        return Ok(json!({"stage":Stage::OptionReplay,"status":"disabled"}));
    }
    let Some(mut stage) = store.latest_option_stage()? else {
        return Ok(unavailable(c.previous_session));
    };
    if let Some(obj) = stage.body.as_object_mut() {
        obj.remove("policy");
    }
    if let Some(report) = store.latest_option_comparison(stage.session)? {
        stage.body["latest_comparison"] = json!({
            "status":report["status"], "reason":report["reason"], "ranking":report["ranking"],
            "hypothetical_difference":report["hypothetical_difference"],
            "cohort_sha256":report["cohort_sha256"],
        });
    }
    Ok(stage.body)
}

pub(super) fn compare(
    c: &Config,
    store: &Store,
    args: &CompareArgs,
    now: i64,
    stop: &dyn Fn() -> bool,
) -> Result<Value> {
    if !c.nifty_options.enabled {
        return Ok(unavailable(c.previous_session));
    }
    let stage = match store.latest_option_stage()? {
        Some(stage) => stage,
        None => {
            let session = super::cli::calendar(c, now).2;
            let stage = OptionStage {
                session,
                checked_ms: 0,
                proposed_ms: None,
                cohort_digest: None,
                body: unavailable(session),
            };
            store.record_option_stage(&stage)?;
            stage
        }
    };
    let ranking = serde_json::to_value(args.ranking)?;
    let ranking = ranking.as_str().ok_or("option_ranking_invalid")?;
    if let Some(report) = store.option_hypothesis(stage.session, ranking, &args.hypothesis)? {
        return Ok(report);
    }
    let Some(cohort_digest) = stage.cohort_digest else {
        return status(c, store);
    };
    // The stage seals the cohort and the fee and sleeve policies before any
    // proposed ranking is evaluated. Verify the digest again on every run.
    let mut archive = market_archive::open(c)?;
    let watermark = stage.body["watermark"]
        .as_i64()
        .ok_or("option_replay_watermark_missing")?;
    let cohort = replay::read(&mut archive, stage.session, watermark, stop)?;
    if digest(&serde_json::to_vec(&cohort)?) != cohort_digest {
        return Ok(unavailable(stage.session));
    }
    let policy: Policy = serde_json::from_value(stage.body["policy"].clone())?;
    let mut output = serde_json::to_value(replay::compare(&policy, &cohort, args.ranking)?)?;
    output["stage"] = json!(Stage::OptionReplay);
    output["cohort_sha256"] = json!(cohort_digest);
    output["recorded_ms"] = json!(now);
    output["status"] = json!(if output["reason"].is_null() {
        "compared"
    } else {
        "waiting"
    });
    Ok(store.finish_option_comparison(stage.session, ranking, &output)?)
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
            policy: policy(c)?,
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
        json!({"status": status, "strategy_id": entry.strategy_id,
            "select_with": {"sleeve": "options", "strategy_id": entry.strategy_id}})
    } else {
        Value::Null
    };
    let metrics = library_options::metrics;
    Ok(json!({
        "research_only": report.research_only,
        "execution_authorized": false,
        "source_path": args.source_path,
        "release": report.release,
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

#[cfg(test)]
mod tests;
