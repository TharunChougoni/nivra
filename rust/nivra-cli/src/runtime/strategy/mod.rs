//! `strategy_actions_v1`: a persistent Python strategy worker (`on_observation(obs)`)
//! hardened with empty env, private cwd, OS rlimits, Landlock, and seccomp.
//! Deterministic code validates returned planner actions with the planner's
//! checks and executes them through `Portfolio::execute_plan`, exactly as it
//! executes a model plan. A strategy owns no cash, fill or protection logic.
use super::{Result, options::strategy_view::OptionView};
#[cfg(test)]
use crate::runtime::strategy_library::review;
pub(crate) use nivra_core::decision::ActionResult;
#[cfg(test)]
use nivra_core::replay::digest;
use nivra_core::{
    execution::{ExitIntent, Instrument, Portfolio, Quote, Scanner},
    finance::{Amount, CostStack, Price},
    market::{MAX_FINANCIAL_AGE_MS, Segment},
    sleeve::{SizingPolicy, Sleeve},
    strategy::{Feature, StrategySpec, extract_features_with_lookback, rank},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap, io::Write, os::unix::fs::OpenOptionsExt, path::Path, process::ExitCode,
};

pub(crate) mod host;
mod pickle;
pub(crate) mod replay;
pub(crate) mod selection;
pub(crate) mod worker;

pub(crate) use worker::{Worker, WorkerConfig, WorkerKey, runner_sha256};

pub(crate) const ABI: &str = "strategy_actions_v1";
/// Actions one call may return; more refuses the whole output.
pub(crate) const MAX_ACTIONS: usize = 32;
pub(crate) const MAX_PROSPECTS: usize = 50;

/// One ranked prospect, best first, with the features the scan holds for it.
#[derive(Clone, Debug, Serialize)]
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

#[derive(Debug, Serialize)]
struct Held<'a> {
    units: u64,
    entry: Price,
    mark: Price,
    marked_at_ms: i64,
    exit_intent: &'a ExitIntent,
}

/// What one sleeve's strategy may buy: ranked cash prospects, or the Nifty
/// chain near the money. The sleeve decides the book, policy and segment.
#[derive(Clone, Copy)]
pub(crate) enum Market<'a> {
    Cash(&'a [Prospect]),
    Options(&'a OptionView),
}

impl Market<'_> {
    fn sleeve(self) -> Sleeve {
        match self {
            Self::Cash(_) => Sleeve::Cash,
            Self::Options(_) => Sleeve::Options,
        }
    }
}

/// The sleeve a strategy trades from, as one call sees it.
#[derive(Debug, Serialize)]
pub(crate) struct Book {
    sleeve: Sleeve,
    equity: Amount,
    cash: Amount,
    open_positions: usize,
    max_positions: u32,
    /// Net realised P&L of the sleeve's sells on the call's IST date.
    realised_today: Amount,
    /// How far sleeve equity is below the sleeve's allocated capital.
    drawdown_bps: u64,
}

const IST_MS: i64 = 19_800_000;
const DAY_MS: i64 = 86_400_000;

impl Book {
    fn new(
        portfolio: &Portfolio,
        sleeve: Sleeve,
        policy: &SizingPolicy,
        at_ms: i64,
    ) -> Result<Self> {
        let equity = portfolio.sleeve_equity(sleeve)?;
        let allocated = portfolio.sleeve_allocation(sleeve)?;
        let day = |ms: i64| (ms + IST_MS).div_euclid(DAY_MS);
        let realised_today = portfolio
            .fills
            .iter()
            .zip(portfolio.realised_net_pnl())
            .filter(|(f, _)| Sleeve::of_key(&f.instrument.key) == sleeve && day(f.at) == day(at_ms))
            .filter_map(|(_, pnl)| pnl)
            .try_fold(Amount::ZERO, |sum, pnl| sum.checked_add(pnl))?;
        let drawdown_bps = if allocated > Amount::ZERO && equity < allocated {
            u64::try_from(
                allocated
                    .checked_sub(equity)?
                    .checked_mul(Amount::from_integer(10_000))?
                    .checked_floor_ratio(allocated)?,
            )?
        } else {
            0
        };
        Ok(Self {
            sleeve,
            equity,
            // Spendable cash: delivered sale proceeds settle in a later session.
            cash: portfolio.sleeve_spendable_cash(sleeve, at_ms)?,
            open_positions: portfolio.sleeve_positions(sleeve),
            max_positions: policy.max_positions,
            realised_today,
            drawdown_bps,
        })
    }
}

/// The frozen input of one call. Prices and rupee amounts are exact decimal strings,
/// times are epoch milliseconds, and only the keys in `instruments` may appear
/// in the output.
#[derive(Debug, Serialize)]
pub(crate) struct Observation<'a> {
    abi: &'static str,
    at_ms: i64,
    params: &'a Value,
    prospects: &'a [Prospect],
    /// Depth quotes no more than two seconds old at `at_ms`.
    quotes: BTreeMap<&'a str, &'a Quote>,
    positions: BTreeMap<&'a str, Held<'a>>,
    instruments: BTreeMap<&'a str, &'a Instrument>,
    book: Book,
    /// The Nifty chain, for an options strategy only.
    #[serde(skip_serializing_if = "Option::is_none")]
    options: Option<&'a OptionView>,
    /// The sleeve's policy. Rust sizes every buy with it.
    sizing: &'a SizingPolicy,
    costs: &'a CostStack,
}

const NO_EXIT: ExitIntent = ExitIntent {
    target: None,
    stop: None,
    time: None,
};

impl<'a> Observation<'a> {
    pub(crate) fn new(
        at_ms: i64,
        params: &'a Value,
        market: Market<'a>,
        quotes: &'a BTreeMap<String, Quote>,
        portfolio: &'a Portfolio,
        universe: &'a BTreeMap<String, Instrument>,
        costs: &'a CostStack,
    ) -> std::result::Result<Self, &'static str> {
        let sleeve = market.sleeve();
        let (prospects, options) = match market {
            Market::Cash(prospects) => (prospects, None),
            Market::Options(view) => (&[][..], Some(view)),
        };
        // The sleeve must be funded and carry its policy; either missing ends
        // the call.
        let sizing = portfolio
            .sizing
            .as_ref()
            .ok_or("strategy_sizing_policy_missing")?
            .get(sleeve)
            .ok_or("strategy_sizing_policy_missing")?;
        let book =
            Book::new(portfolio, sleeve, sizing, at_ms).map_err(|_| "strategy_book_invalid")?;
        let mut instruments = BTreeMap::new();
        for key in prospects
            .iter()
            .map(|p| &p.key)
            .chain(quotes.keys())
            .filter_map(|key| universe.get(key))
            .filter(|i| Segment::from_key(&i.key) == Some(sleeve.segment()))
        {
            instruments.insert(key.key.as_str(), key);
        }
        let positions = portfolio
            .positions
            .iter()
            .filter(|(key, _)| Segment::from_key(key) == Some(sleeve.segment()))
            .map(|(key, p)| {
                instruments.insert(key.as_str(), &p.instrument);
                (
                    key.as_str(),
                    Held {
                        units: p.units,
                        entry: p.entry,
                        mark: p.mark,
                        marked_at_ms: p.marked_at,
                        exit_intent: p.exit_intent.as_ref().unwrap_or(&NO_EXIT),
                    },
                )
            })
            .collect();
        let quotes = quotes
            .iter()
            .filter(|(key, _)| instruments.contains_key(key.as_str()))
            .map(|(key, quote)| (key.as_str(), quote))
            .collect();
        Ok(Self {
            abi: ABI,
            at_ms,
            params,
            prospects,
            quotes,
            positions,
            instruments,
            book,
            options,
            sizing,
            costs,
        })
    }

    /// The only instruments the call's actions may name.
    pub(crate) fn instruments(&self) -> impl Iterator<Item = &Instrument> {
        self.instruments.values().copied()
    }
}

/// Run the strategy once through a persistent `Worker` (used by one-off tests).
/// `Err` is the explicit reason the whole call produced no actions; `Ok` holds
/// raw actions for the decision cycle.
#[cfg(test)]
pub(crate) fn call(
    config: &WorkerConfig,
    source: &[u8],
    observation: &Observation<'_>,
) -> std::result::Result<Vec<Value>, &'static str> {
    review::static_check(&config.python_path, source, config.env_dir.is_some())
        .map_err(|_| "strategy_review_unsafe")?;
    let input = serde_json::to_vec(observation).map_err(|_| "strategy_input_limit")?;
    let params_bytes =
        serde_json::to_vec(observation.params).map_err(|_| "strategy_input_limit")?;
    let key = WorkerKey {
        source_sha256: digest(source),
        params_sha256: digest(&params_bytes),
    };
    let mut worker = Worker::start(
        key,
        source.to_vec(),
        observation.params.clone(),
        config.clone(),
        observation.at_ms,
        None,
    )?;
    let bytes = worker.call_sync(&input, observation.at_ms)?;
    parse(&bytes, |key| observation.instruments.contains_key(key))
}

pub(crate) fn parse_actions(
    bytes: &[u8],
    instruments: &[Instrument],
) -> std::result::Result<Vec<Value>, &'static str> {
    parse(bytes, |key| instruments.iter().any(|i| i.key == key))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    actions: Vec<Value>,
}

fn parse(
    bytes: &[u8],
    has_instrument: impl Fn(&str) -> bool,
) -> std::result::Result<Vec<Value>, &'static str> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| {
        // Python's json module prints these bare tokens for non-finite floats.
        let text = String::from_utf8_lossy(bytes);
        if ["NaN", "Infinity"].iter().any(|token| text.contains(token)) {
            "strategy_output_non_finite"
        } else {
            "strategy_output_invalid"
        }
    })?;
    let Output { actions } = serde_json::from_value(value).map_err(|_| "strategy_output_schema")?;
    if actions.len() > MAX_ACTIONS {
        return Err("strategy_too_many_actions");
    }
    if actions.iter().any(|action| {
        action["instrument_key"]
            .as_str()
            .is_some_and(|key| !has_instrument(key))
    }) {
        return Err("strategy_unknown_instrument");
    }
    Ok(actions)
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
        Ok(serde_json::json!({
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
