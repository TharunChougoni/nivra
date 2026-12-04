//! `strategy_actions_luau_v1`: a Luau strategy (`on_observation(obs)`). Live and
//! shadow calls run in a persistent hardened worker process; a replay runs the
//! same VM in its own process. Deterministic code validates returned planner
//! actions with the planner's checks and executes them through
//! `Portfolio::execute_plan`, exactly as it executes a model plan. A strategy
//! owns no cash, fill or protection logic.
use super::Result;
pub(crate) use nivra_core::decision::ActionResult;
use nivra_core::{
    execution::{Instrument, Scanner},
    finance::Amount,
    market::MAX_FINANCIAL_AGE_MS,
    strategy::{Feature, StrategySpec, extract_features_with_lookback, rank},
};
use nivra_sandbox::luau::{
    LuauError, LuauErrorCode,
    action::{ActionExitIntent, ActionOutput},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap, io::Write, os::unix::fs::OpenOptionsExt, path::Path, process::ExitCode,
};

pub(crate) mod check;
pub(crate) mod host;
mod observation;
pub(crate) mod replay;
pub(crate) mod selection;
pub(crate) mod worker;

pub(crate) use nivra_sandbox::luau::action::{
    ACTION_ABI as ABI, MAX_ACTIONS, action_runner_sha256 as runner_sha256,
};
pub(crate) use observation::{Market, Observation};
pub(crate) use worker::{Worker, WorkerConfig, WorkerKey};

pub(crate) const MAX_PROSPECTS: usize = 50;

/// One ranked prospect, best first, with the features the scan holds for it.
#[derive(Clone, Debug)]
pub(crate) struct Prospect {
    pub key: String,
    pub rank: usize,
    pub score: f64,
    pub features: BTreeMap<Feature, f64>,
}

/// The built-in ranking of the scanner at `now`, best first, as one
/// observation carries it. The replay and the paper controller share it.
pub(crate) fn prospects(scanner: &Scanner, now: i64, top_n: usize) -> Result<Vec<Prospect>> {
    let spec = StrategySpec::default();
    let snapshot = extract_features_with_lookback(
        scanner,
        now,
        MAX_FINANCIAL_AGE_MS,
        MAX_FINANCIAL_AGE_MS,
        spec.lookback_samples,
    )?;
    Ok(rank(&spec, snapshot)?
        .into_iter()
        .filter_map(|row| row.score.map(|score| (row.key, score, row.features)))
        .take(top_n)
        .enumerate()
        .map(|(rank, (key, score, features))| Prospect {
            key,
            rank: rank + 1,
            score,
            features,
        })
        .collect())
}

/// Why a call produced no actions: a stable code, and the script's own error
/// with its line when there was one.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Failure {
    pub code: &'static str,
    pub message: String,
}

impl From<&'static str> for Failure {
    fn from(code: &'static str) -> Self {
        Self {
            code,
            message: String::new(),
        }
    }
}

impl From<LuauError> for Failure {
    fn from(error: LuauError) -> Self {
        Self {
            code: match error.code {
                LuauErrorCode::WallDeadline | LuauErrorCode::InstructionLimit => {
                    "strategy_wall_timeout"
                }
                LuauErrorCode::EntrypointMissing => "strategy_missing_on_observation",
                LuauErrorCode::OutputInvalid => "strategy_output_invalid",
                LuauErrorCode::InputInvalid
                | LuauErrorCode::LimitsInvalid
                | LuauErrorCode::SourceTooLarge => "strategy_input_limit",
                LuauErrorCode::Syntax | LuauErrorCode::Runtime | LuauErrorCode::MemoryLimit => {
                    "strategy_exit"
                }
            },
            message: error.to_string(),
        }
    }
}

/// Turn a script's actions into the planner actions the decision cycle judges.
/// A worker ran untrusted code, so what the VM checked is checked again here.
pub(crate) fn accept(
    outputs: Vec<ActionOutput>,
    instruments: &[Instrument],
) -> std::result::Result<Vec<Value>, &'static str> {
    if outputs.len() > MAX_ACTIONS {
        return Err("strategy_too_many_actions");
    }
    if outputs
        .iter()
        .any(|action| !instruments.iter().any(|i| i.key == action.instrument_key))
    {
        return Err("strategy_unknown_instrument");
    }
    let price = |paise: Option<i64>| paise.map(|paise| Amount::from_paise(paise).to_string());
    Ok(outputs
        .into_iter()
        .map(|action| {
            let ActionExitIntent {
                target_paise,
                stop_paise,
                time_ms,
            } = action.exit_intent;
            json!({
                "instrument_key": action.instrument_key,
                "side": action.side.as_str(),
                "units": action.units,
                "conviction": action.conviction.map(|value| value.to_string()),
                "max_price": price(action.limit_price_paise),
                "rationale": action.rationale,
                "exit_intent": {
                    "target": price(target_paise),
                    "stop": price(stop_paise),
                    "time": time_ms,
                },
            })
        })
        .collect())
}

/// `nivra strategy-lab replay-strategy`: replay the source over the tape with
/// the default sandbox limits and write the canonical report to a new file.
pub(crate) fn replay_entry(
    source: &Path,
    parameters: &Path,
    manifest: &Path,
    events: &Path,
    output: &Path,
) -> ExitCode {
    let result = (|| -> Result<Value> {
        let read = |path: &Path, limit: u64| {
            crate::read_bounded(path, limit).map_err(|_| "strategy_replay_input_unreadable")
        };
        let parameters: replay::Parameters = serde_json::from_slice(&read(parameters, 65_536)?)
            .map_err(|_| "strategy_replay_parameters_invalid")?;
        let events = read(
            events,
            nivra_cli::strategy_archive::MAX_EXECUTION_TAPE_BYTES as u64,
        )?;
        let report = replay::run(
            &WorkerConfig::default(),
            &read(source, 262_144)?,
            &parameters,
            &read(manifest, 512 * 1024)?,
            replay::EventSource::journal(&events),
            &|| None,
        )?
        .map_err(|stopped| stopped.reason)?;
        let bytes = nivra_cli::canonical_json::bytes(&report)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(output)
            .map_err(|_| "strategy_replay_output_unwritable")?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(json!({
            "report_sha256": nivra_core::replay::digest(&bytes),
            "summary": report["summary"],
            "tape": report["tape"],
            "strategy_failures": report["strategy_failures"],
        }))
    })();
    match result {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!(
                "strategy_replay_failed: {}",
                super::failure_code(error.as_ref())
            );
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
