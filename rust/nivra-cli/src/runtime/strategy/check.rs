//! `nivra strategy-check`: compile a Luau strategy in its sandbox and run it on
//! a synthetic market. An action strategy goes through the observation, the VM
//! and the planner checks of a paper call. The market is made up, so a pass
//! says the script keeps its contract, never that it makes money.
use super::{Market, Observation, Prospect, WorkerConfig, accept};
use crate::runtime::{
    Result,
    options::{SpotQuote, strategy_view::OptionView},
};
use nivra_core::{
    decision::{Intent, Proposer, validate_actions},
    execution::{ExitIntent, Instrument, Portfolio, Quote, Scanner},
    feature_store::FeatureStore,
    finance::{Amount, CostStack, FeeSchedule, Price},
    market::{InstrumentKind, OptionCatalog, OptionContract, Segment},
    replay::digest,
    sleeve::{Allocation, Sleeve, SleeveConfigs},
    strategy::Feature,
    time::ExchangeDate,
};
use nivra_research::archive_bars::ABI as BAR_ABI;
use nivra_sandbox::{
    SandboxConfig,
    luau::{
        BAR_MEMORY_LIMIT, LuauError, LuauLimits, LuauVm,
        action::{ACTION_ENTRYPOINT, ActionVm},
        bar::{
            BAR_ENTRYPOINT, BarDetail, BarExecution, BarPosition, BarSplit, BarVm, BarWorkerBatch,
            BarWorkerInit,
        },
        ranker::{RANKER_ABI, RANKER_ENTRYPOINT, RankerRow, RankerSnapshot, RankerVm},
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

/// The shipped fee schedule and sizing policies.
const EXAMPLE_CONFIG: &str =
    include_str!("../../../../../packaging/rust/paper-current.example.json");
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;
/// 2026-10-16 00:00 IST, a Friday session with the option catalog's expiry on
/// the next Tuesday.
const MIDNIGHT_MS: i64 = 1_792_089_000_000;
const OPEN_MINUTE: i64 = 555;

/// Refusals that only a wrong script causes. The others say what this book
/// could hold or afford.
const CONTRACT_REFUSALS: [&str; 13] = [
    "action_schema",
    "action_allowlist",
    "action_bounds",
    "action_price_tick",
    "action_stop_required",
    "action_strategy_buy_units",
    "action_time_exit_expired",
    "action_sell_units",
    "action_sell_unheld",
    "action_zero_units",
    "action_revise_unheld",
    "action_revise_empty",
    "size_stop_not_below_price",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum Kind {
    Action,
    Bar,
    Ranker,
}

#[derive(clap::Args)]
pub(crate) struct Args {
    /// The `.luau` strategy.
    #[arg(long)]
    source: PathBuf,
    /// Its parameters; the `.params.json` file beside the source when absent.
    #[arg(long)]
    params: Option<PathBuf>,
    /// What the strategy is; its entrypoint says so when absent.
    #[arg(long, value_enum)]
    kind: Option<Kind>,
}

/// What a script that passed did, or where it broke its contract.
type Checked = std::result::Result<Value, Broken>;

struct Broken {
    code: String,
    line: Option<u32>,
    message: String,
}

impl Broken {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            line: None,
            message: message.into(),
        }
    }
}

impl From<LuauError> for Broken {
    fn from(error: LuauError) -> Self {
        Self {
            code: error.code.as_str().into(),
            line: error.line,
            message: error.message,
        }
    }
}

/// The synthetic market could not be built; the script is not at fault.
impl From<String> for Broken {
    fn from(error: String) -> Self {
        Self::new("strategy_check_fixture", error)
    }
}

impl From<Box<dyn std::error::Error>> for Broken {
    fn from(error: Box<dyn std::error::Error>) -> Self {
        Self::new("strategy_check_fixture", error.to_string())
    }
}

/// `{"version":1,"params":{...}}` as shipped, or the bare parameter object.
struct Declared {
    params: Value,
    file: Value,
}

fn declared(args: &Args) -> std::result::Result<Declared, &'static str> {
    let beside = args.source.with_extension("params.json");
    let path = match &args.params {
        Some(path) => path,
        None if beside.is_file() => &beside,
        None => {
            return Ok(Declared {
                params: json!({}),
                file: json!({}),
            });
        }
    };
    let bytes =
        crate::read_bounded(path, 65_536).map_err(|_| "strategy_check_params_unreadable")?;
    let file: Value =
        serde_json::from_slice(&bytes).map_err(|_| "strategy_check_params_invalid")?;
    let params = match file.get("params") {
        Some(params) if params.is_object() => params.clone(),
        _ => file.clone(),
    };
    if !params.is_object() {
        return Err("strategy_check_params_invalid");
    }
    Ok(Declared { params, file })
}

fn read(args: &Args) -> std::result::Result<(String, Declared), &'static str> {
    let source = crate::read_bounded(&args.source, 262_144)
        .map_err(|_| "strategy_check_source_unreadable")?;
    let source = String::from_utf8(source).map_err(|_| "strategy_check_source_not_utf8")?;
    Ok((source, declared(args)?))
}

pub(crate) fn entry(args: &Args) -> ExitCode {
    let (source, declared) = match read(args) {
        Ok(read) => read,
        Err(code) => {
            eprintln!("{code}");
            return ExitCode::FAILURE;
        }
    };
    let outcome = check(&source, &declared, args.kind);
    println!("{:#}", report(&args.source, &source, &outcome));
    if outcome.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn report(path: &Path, source: &str, outcome: &Checked) -> Value {
    let mut report = match outcome {
        Ok(details) => {
            let mut report = json!({"status":"ok"});
            for (name, value) in details.as_object().into_iter().flatten() {
                report[name] = value.clone();
            }
            report
        }
        Err(broken) => json!({
            "status": "failed",
            "code": broken.code,
            "message": broken.message,
            "line": broken.line,
            "location": broken.line.map(|line| format!("{}:{line}", path.display())),
        }),
    };
    report["source_sha256"] = json!(digest(source.as_bytes()));
    report
}

fn check(source: &str, declared: &Declared, kind: Option<Kind>) -> Checked {
    let kind = match kind {
        Some(kind) => kind,
        None => kind_of(source)?,
    };
    match kind {
        Kind::Action if declared.file["sleeve"] == "options" => options(source, &declared.params),
        Kind::Action => cash(source, &declared.params),
        Kind::Bar => bars(source, declared),
        Kind::Ranker => ranker(source, &declared.params),
    }
}

/// Which entrypoint the script defines. Its own check then runs it under the
/// limits of its kind.
fn kind_of(source: &str) -> std::result::Result<Kind, Broken> {
    let vm = LuauVm::new(&LuauLimits {
        memory_limit_bytes: BAR_MEMORY_LIMIT,
        ..LuauLimits::default()
    })?;
    vm.load(source)?;
    let defined: Vec<Kind> = [
        (ACTION_ENTRYPOINT, Kind::Action),
        (BAR_ENTRYPOINT, Kind::Bar),
        (RANKER_ENTRYPOINT, Kind::Ranker),
    ]
    .into_iter()
    .filter(|(name, _)| vm.has_function(name))
    .map(|(_, kind)| kind)
    .collect();
    match defined[..] {
        [kind] => Ok(kind),
        _ => Err(Broken::new(
            "entrypoint_missing",
            format!(
                "define one of {ACTION_ENTRYPOINT}, {BAR_ENTRYPOINT} and {RANKER_ENTRYPOINT}, \
                 or name the --kind"
            ),
        )),
    }
}

// ---- Action strategies ----

fn costs(value: &Value) -> Result<CostStack> {
    Ok(serde_json::from_value(value.clone())?)
}

/// A flat book that funds `sleeve` alone.
fn book(sleeve: Sleeve, capital: i64) -> Result<Portfolio> {
    let example: Value = serde_json::from_str(EXAMPLE_CONFIG)?;
    let cash = costs(&example["paper_costs"])?;
    let options = costs(&example["paper_costs_by_segment"]["NSE_FO"])?;
    let mut portfolio = Portfolio::with_allocations(vec![Allocation {
        at_ms: 0,
        sleeve,
        amount: Amount::from_integer(capital),
        reason: "initial".into(),
    }]);
    portfolio.model_led = true;
    portfolio.costs = Some(cash.clone());
    portfolio.fee_schedule = Some(FeeSchedule::new(cash).with_segment(Segment::NseFo, options));
    let sleeves: SleeveConfigs = serde_json::from_value(example["sleeves"].clone())?;
    portfolio.sizing = Some(sleeves.policies());
    Ok(portfolio)
}

fn price(paise: i64) -> Result<Price> {
    Ok(Price::try_from(Amount::from_paise(paise))?)
}

fn depth(bid_paise: i64, spread_paise: i64, units: u64, at_ms: i64) -> Result<Quote> {
    Ok(Quote {
        bid: price(bid_paise)?,
        ask: price(bid_paise + spread_paise)?,
        bid_units: units,
        deeper_bids: Vec::new(),
        ask_units: units,
        source: at_ms,
        receipt: at_ms,
    })
}

/// One script over a run of synthetic observations.
struct ActionRun {
    vm: ActionVm,
    calls: usize,
    actions: usize,
    refused: BTreeMap<String, usize>,
}

impl ActionRun {
    fn new(source: &str, params: &Value) -> std::result::Result<Self, Broken> {
        let budget = WorkerConfig::default().budget();
        Ok(Self {
            vm: ActionVm::load(source, &params.to_string(), budget)?,
            calls: 0,
            actions: 0,
            refused: BTreeMap::new(),
        })
    }

    fn call(
        &mut self,
        market: Market<'_>,
        quotes: &BTreeMap<String, Quote>,
        portfolio: &Portfolio,
        universe: &BTreeMap<String, Instrument>,
        at_ms: i64,
    ) -> std::result::Result<(), Broken> {
        let segment = match market {
            Market::Cash(_) => Segment::NseEq,
            Market::Options(_) => Segment::NseFo,
        };
        let fees = portfolio
            .segment_fees(segment)
            .map_err(|error| Broken::new("strategy_check_fixture", error.to_string()))?;
        let fixture = |code: &'static str| Broken::new("strategy_check_fixture", code);
        let observation =
            Observation::new(at_ms, market, quotes, portfolio, universe, &fees).map_err(fixture)?;
        self.calls += 1;
        let outputs = self.vm.on_observation(&observation.input)?;
        let instruments = observation.instruments();
        let actions = accept(outputs, &instruments).map_err(|code| Broken::new(code, ""))?;
        self.actions += actions.len();
        let shown = json!(actions);
        let verdicts = validate_actions(
            actions.into_iter().map(Intent::from).collect(),
            portfolio,
            &instruments,
            at_ms,
            Proposer::Strategy,
            &|key| quotes.get(key).map(|quote| quote.ask_units),
        )?;
        for verdict in verdicts.iter().filter(|v| v.action.is_none()) {
            if CONTRACT_REFUSALS.contains(&verdict.reason.as_str()) {
                return Err(Broken::new(
                    &verdict.reason,
                    format!(
                        "on call {} the planner refused action {}: {}",
                        self.calls,
                        verdict.index + 1,
                        shown[verdict.index]
                    ),
                ));
            }
            *self.refused.entry(verdict.reason.clone()).or_default() += 1;
        }
        Ok(())
    }

    fn report(self, sleeve: Sleeve) -> Value {
        json!({
            "kind": "action",
            "abi": super::ABI,
            "sleeve": sleeve.as_str(),
            "calls": self.calls,
            "actions": self.actions,
            "refused_by_book": self.refused,
        })
    }
}

/// Twelve names, from falling to rising, at several times of the session.
fn cash(source: &str, params: &Value) -> Checked {
    const NAMES: i64 = 12;
    let mut run = ActionRun::new(source, params)?;
    let instruments: Vec<Instrument> = (0..NAMES)
        .map(|n| {
            Ok(Instrument {
                key: format!("NSE_EQ|CHECK{n:02}"),
                symbol: format!("CHECK{n:02}"),
                series: "EQ".into(),
                tick: price(5)?,
                etf: false,
            })
        })
        .collect::<Result<_>>()?;
    let universe: BTreeMap<String, Instrument> = instruments
        .iter()
        .map(|i| (i.key.clone(), i.clone()))
        .collect();
    let flat = book(Sleeve::Cash, 500_000)?;
    for minute in [556, 575, 600, 660, 720, 780, 840, 900, 914, 925] {
        let at = MIDNIGHT_MS + minute * MINUTE_MS;
        for (direction, holding) in [(1.0, false), (-1.0, false), (1.0, true)] {
            let mut quotes = BTreeMap::new();
            let mut prospects = Vec::new();
            for (n, instrument) in instruments.iter().enumerate() {
                let strength = direction * (n as f64 / (NAMES - 1) as f64 * 2.0 - 1.0);
                let bid = 10_000 + 5_000 * n as i64;
                let quote = depth(bid, 5, 5_000, at - 100)?;
                quotes.insert(instrument.key.clone(), quote);
                prospects.push(Prospect {
                    key: instrument.key.clone(),
                    rank: n + 1,
                    score: (NAMES as f64 - n as f64) / NAMES as f64,
                    features: features(bid, strength, minute - OPEN_MINUTE),
                });
            }
            let mut portfolio = flat.clone();
            if holding {
                let held = &instruments[0];
                let quote = &quotes[&held.key];
                let exit = ExitIntent {
                    target: Some(price(10_500)?),
                    stop: Some(price(9_800)?),
                    time: Some(at + 30 * MINUTE_MS),
                };
                portfolio
                    .execute_plan(at, held, quote, true, 100, price(10_050)?, exit, "fixture")?
                    .map_err(|_| Broken::new("strategy_check_fixture", "holding refused"))?;
                prospects.remove(0);
            }
            let market = Market::Cash(&prospects);
            run.call(market, &quotes, &portfolio, &universe, at)?;
        }
        // A quiet scan ranks nothing and quotes nothing.
        run.call(Market::Cash(&[]), &BTreeMap::new(), &flat, &universe, at)?;
    }
    Ok(run.report(Sleeve::Cash))
}

/// Every scanner feature, for a name `strength` strong in -1 to 1.
fn features(bid_paise: i64, strength: f64, minutes: i64) -> BTreeMap<Feature, f64> {
    let bid = bid_paise as f64 / 100.0;
    let ask = bid + 0.05;
    let move_bps = 150.0 * strength;
    BTreeMap::from([
        (Feature::Price, ask),
        (Feature::MoveBps, move_bps),
        (Feature::AbsoluteMoveBps, move_bps.abs()),
        (Feature::MarketRelativeBps, move_bps),
        (Feature::AbsoluteMarketRelativeBps, move_bps.abs()),
        (Feature::TradedValue, 5e8),
        (Feature::CircuitDistanceBps, 900.0 - move_bps.abs()),
        (Feature::VolatilityBps, 12.0),
        (Feature::RangePosition, (1.0 + strength) / 2.0),
        (Feature::BestBid, bid),
        (Feature::BestAsk, ask),
        (Feature::BestBidQty, 5_000.0 * (1.0 + strength)),
        (Feature::BestAskQty, 5_000.0 * (1.0 - strength)),
        (Feature::SpreadFraction, (ask - bid) / bid),
        (Feature::BookImbalance, (1.0 + strength) / 2.0),
        (Feature::SessionVwap, ask * (1.0 - 0.004 * strength)),
        (Feature::MinutesSinceOpen, minutes as f64),
        (Feature::RelVolumeTod, 1.0 + 2.0 * strength.abs()),
    ])
}

/// Spot in bps from its open, by minute: a quiet range, a steady move out of
/// it, a small pullback and the move again.
fn spot_bps(minute: i64) -> f64 {
    let m = minute as f64;
    match minute {
        0..20 => 5.0 * (m / 3.0).sin(),
        20..45 => 1.5 * (m - 20.0),
        45..50 => 37.5 - 2.5 * (m - 45.0),
        _ => 25.0 + 1.2 * (m - 50.0),
    }
}

fn catalog() -> Result<OptionCatalog> {
    let expiry = ExchangeDate::parse("2026-10-20")?;
    let contracts = (0..21).flat_map(|n| {
        [(InstrumentKind::Call, "CE"), (InstrumentKind::Put, "PE")]
            .map(|(option, side)| (25_500 + 50 * n, option, side))
    });
    let contracts = contracts
        .map(|(strike, option, side)| {
            Ok(OptionContract {
                key: format!("NSE_FO|CHECK{strike}{side}"),
                symbol: format!("NIFTY {strike} {side}"),
                underlying_key: "NSE_INDEX|Nifty 50".into(),
                underlying_symbol: "NIFTY".into(),
                expiry,
                strike: price(strike * 100)?,
                option,
                lot_size: 65,
                tick: price(5)?,
                freeze_quantity: Some(1_800),
                weekly: true,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(OptionCatalog::try_new(
        ExchangeDate::parse("2026-10-16")?,
        "NSE_INDEX|Nifty 50",
        "NIFTY",
        expiry,
        price(2_600_000)?,
        contracts,
    )?)
}

/// A call every minute of the first 100, once with spot rising and once with
/// it falling.
fn options(source: &str, params: &Value) -> Checked {
    let mut run = ActionRun::new(source, params)?;
    let mut portfolio = book(Sleeve::Options, 100_000)?;
    let catalog = catalog()?;
    portfolio.options = Some(catalog.clone());
    let universe: BTreeMap<String, Instrument> = catalog
        .contracts
        .values()
        .map(|contract| {
            let instrument = Instrument {
                key: contract.key.clone(),
                symbol: contract.symbol.clone(),
                series: "FO".into(),
                tick: contract.tick,
                etf: false,
            };
            (contract.key.clone(), instrument)
        })
        .collect();
    for direction in [1.0, -1.0] {
        let mut bars = FeatureStore::new(Default::default())?;
        for minute in 0..100 {
            let level = |minute: i64| {
                (26_000.0 * (1.0 + direction * spot_bps(minute) / 1e4) * 20.0).round() * 5.0
            };
            let (open, close) = (level(minute), level(minute + 1));
            let start = MIDNIGHT_MS + (OPEN_MINUTE + minute) * MINUTE_MS;
            bars.observe("NSE_INDEX|Nifty 50", open / 100.0, start + 1_000)?;
            bars.observe("NSE_INDEX|Nifty 50", close / 100.0, start + 58_000)?;
            let at = start + 59_000;
            let spot = SpotQuote {
                key: "NSE_INDEX|Nifty 50".into(),
                price: price(close as i64)?,
                source_at: at - 200,
                received_at: at - 200,
            };
            let mut scan = Scanner::default();
            let mut quotes = BTreeMap::new();
            for contract in catalog.contracts.values() {
                let sign = if contract.option == InstrumentKind::Call {
                    1.0
                } else {
                    -1.0
                };
                let money = sign * (close / 100.0 - contract.strike.amount().to_f64());
                let rupees = money.max(0.0) + 100.0 * (-money.abs() / 400.0).exp();
                let bid = (rupees * 20.0).round() as i64 * 5;
                let quote = depth(bid, 10, 1_300, at - 100)?;
                let sample = scan.samples.entry(contract.key.clone()).or_default();
                sample.executable = Some(quote.clone());
                sample.open_interest = Some(1_000_000);
                quotes.insert(contract.key.clone(), quote);
            }
            let view = OptionView::capture(&catalog, &scan, &portfolio, &spot, &bars, at)?;
            run.call(Market::Options(&view), &quotes, &portfolio, &universe, at)?;
        }
    }
    Ok(run.report(Sleeve::Options))
}

// ---- Bar strategies ----

/// Eight names on daily bars over 400 days, or on minute bars over four
/// sessions. Targets fill at the close that set them.
fn bars(source: &str, declared: &Declared) -> Checked {
    const NAMES: usize = 8;
    const CASH_PAISE: i64 = 100_000_000;
    let minutes = declared.file["unit"] == "minute";
    let times: Vec<i64> = if minutes {
        (0..4)
            .flat_map(|day| (0..375).map(move |minute| (day, OPEN_MINUTE + minute)))
            .map(|(day, minute)| MIDNIGHT_MS + day * DAY_MS + minute * MINUTE_MS)
            .collect()
    } else {
        (0..400).map(|day| MIDNIGHT_MS + day * DAY_MS).collect()
    };
    let sandbox = SandboxConfig::default();
    let mut vm = BarVm::new(&BarWorkerInit {
        source: source.into(),
        params_json: declared.params.to_string(),
        memory_limit: (sandbox.memory_mb * 1024 * 1024).min(BAR_MEMORY_LIMIT as u64),
        wall_ms: sandbox.wall_ms,
    })?;
    // Each name drifts by its own rate around its own cycle.
    let close = |name: usize, step: usize| {
        let (n, t) = (name as f64, step as f64);
        let trend = (n - 3.5) * 0.0004 * t;
        let cycle = 0.06 * (t / (9.0 + 4.0 * n)).sin() + 0.02 * (t * 1.7 + n).sin();
        (20_000.0 * (n + 1.0) * (1.0 + trend + cycle).max(0.1)) as i64
    };
    let test_from = times.len() / 2;
    let mut targets = 0;
    let mut cash_paise = CASH_PAISE;
    let mut held: BTreeMap<i64, BarPosition> = BTreeMap::new();
    for (step, &at_ms) in times.iter().enumerate() {
        let reset = step == 0 || step == test_from;
        if reset {
            cash_paise = CASH_PAISE;
            held.clear();
        }
        let closes: Vec<i64> = (0..NAMES).map(|name| close(name, step)).collect();
        let opens: Vec<i64> = (0..NAMES)
            .map(|name| close(name, step.saturating_sub(1)))
            .collect();
        let pairs = || closes.iter().zip(&opens);
        let batch = BarWorkerBatch {
            at_ms,
            split: if step < test_from {
                BarSplit::Training
            } else {
                BarSplit::Test
            },
            ids: (1..=NAMES as i64).collect(),
            detail: Some(BarDetail {
                high_paise: pairs().map(|(c, o)| c.max(o) * 1_005 / 1_000).collect(),
                low_paise: pairs().map(|(c, o)| c.min(o) * 995 / 1_000).collect(),
                volume: (0..NAMES)
                    .map(|name| 1_000_000 * (1 + ((step + name) % 11 == 0) as i64 * 4))
                    .collect(),
                open_paise: opens,
            }),
            execution: Some(BarExecution {
                reset,
                cash_paise,
                positions: held.values().copied().collect(),
            }),
            close_paise: closes.clone(),
        };
        for (row, units) in vm.on_bars(&batch)? {
            targets += 1;
            let (id, entry_paise) = (batch.ids[row], closes[row]);
            let before = held.remove(&id).map_or(0, |position| position.units);
            cash_paise += (before as i64 - units as i64) * entry_paise;
            if units > 0 {
                held.insert(
                    id,
                    BarPosition {
                        id,
                        units,
                        entry_paise,
                    },
                );
            }
        }
    }
    Ok(json!({
        "kind": "bar",
        "abi": BAR_ABI,
        "unit": if minutes { "minute" } else { "day" },
        "batches": times.len(),
        "targets": targets,
    }))
}

// ---- Rankers ----

/// One snapshot under `ranker_luau_v1`: 12 synthetic names from falling to rising.
fn ranker(source: &str, params: &Value) -> Checked {
    const NAMES: i64 = 12;
    let mut vm = RankerVm::load(
        source,
        &params.to_string(),
        Duration::from_millis(SandboxConfig::default().wall_ms),
    )?;
    let rows = (0..NAMES)
        .map(|n| {
            let strength = n as f64 / (NAMES - 1) as f64 * 2.0 - 1.0;
            let row_features = features(10_000 + 5_000 * n, strength, 60)
                .into_iter()
                .map(|(feature, value)| (feature.as_str().to_owned(), value))
                .collect();
            RankerRow {
                key: format!("NSE_EQ|CHECK{n:02}"),
                features: row_features,
            }
        })
        .collect();
    let scores = vm.score(&RankerSnapshot { rows })?;
    if scores.is_empty() {
        return Err(Broken::new("output_invalid", "no name was scored"));
    }
    Ok(json!({
        "kind": "ranker",
        "abi": RANKER_ABI,
        "scored": scores.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::strategy_library::reference;

    #[test]
    fn strategy_check_passes_shipped_strategies_and_names_what_a_broken_one_did() {
        let file = |path: &str| {
            let found = reference::FILES.iter().find(|(name, _)| *name == path);
            std::str::from_utf8(found.unwrap().1).unwrap()
        };
        let run = |source: &str, file: Value, kind| {
            let params = file.get("params").cloned().unwrap_or_else(|| json!({}));
            let outcome = check(source, &Declared { params, file }, kind);
            report(Path::new("s.luau"), source, &outcome)
        };
        // A script reads each feature by the name the archive records.
        for feature in features(10_000, 0.5, 60).keys() {
            assert_eq!(json!(feature), feature.as_str());
        }
        for (name, kind, traded) in [
            ("order_book_imbalance", "action", "actions"),
            ("nifty_option_orb_vwap", "action", "actions"),
            ("minute_opening_range_breakout", "bar", "targets"),
        ] {
            let params = serde_json::from_str(file(&format!("{name}.params.json"))).unwrap();
            let report = run(file(&format!("{name}.luau")), params, None);
            assert_eq!(
                (&report["status"], &report["kind"]),
                (&json!("ok"), &json!(kind))
            );
            assert!(report[traded].as_u64() > Some(0), "{report}");
        }
        let ranker_report = run(
            r#"function score(snapshot)
                assert(snapshot.abi == "ranker_luau_v1")
                assert(snapshot.features["NSE_EQ|MISSING"] == nil)
                local out = {}
                for _, row in snapshot.rows do
                    if row.features.move_bps and row.features.move_bps > 0 then
                        out[row.key] = row.features.move_bps * (rawget(snapshot.params, "scale") or 1)
                    end
                end
                return out
            end"#,
            json!({"params": {"scale": 2}}),
            Some(Kind::Ranker),
        );
        assert_eq!(
            (
                &ranker_report["status"],
                &ranker_report["kind"],
                &ranker_report["abi"],
            ),
            (&json!("ok"), &json!("ranker"), &json!(RANKER_ABI))
        );
        assert!(
            ranker_report["scored"].as_u64() > Some(0),
            "{ranker_report}"
        );

        let buy = |price: &str, exit: &str| {
            format!(
                "function on_observation(obs) for _, p in obs.prospects do
                    local ask = obs.quotes[p.key].ask_paise
                    return {{ {{ instrument_key = p.key, side = 'buy', rationale = '',
                        max_price_paise = {price}, exit_intent = {{ {exit} }} }} }}
                end return {{}} end"
            )
        };
        for (source, code, location, message) in [
            (
                "function on_observation(obs)\nreturn obs.qoutes end".to_owned(),
                "runtime_error",
                json!("s.luau:2"),
                "unknown field: qoutes",
            ),
            (
                "local x =\n".into(),
                "syntax_error",
                json!("s.luau:2"),
                "Expected identifier",
            ),
            ("x = 1".into(), "entrypoint_missing", json!(null), "on_bars"),
            (
                buy("ask + 1", "stop_paise = ask - 100"),
                "action_price_tick",
                json!(null),
                "refused action 1",
            ),
            (
                buy("ask", ""),
                "action_stop_required",
                json!(null),
                "call 1",
            ),
            (
                buy("0 / 0", "stop_paise = 5"),
                "output_invalid",
                json!(null),
                "must be finite",
            ),
            (
                "function score(s) return { ['NSE_EQ|X'] = 1 } end".into(),
                "output_invalid",
                json!(null),
                "not in snapshot.rows",
            ),
            (
                "function score(s) return {} end".into(),
                "output_invalid",
                json!(null),
                "no name was scored",
            ),
        ] {
            let report = run(&source, json!({}), None);
            assert_eq!(report["status"], "failed", "{source}");
            assert_eq!(report["code"], code, "{report}");
            assert_eq!(report["location"], location, "{report}");
            let said = report["message"].as_str().unwrap();
            assert!(said.contains(message), "{report}");
        }
    }
}
