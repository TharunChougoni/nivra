//! Trusted historical bar simulation. Only the Python strategy receives batches.
use crate::worker::{AnalysisResult, Launch};
use nivra_core::{
    execution::Portfolio,
    finance::{Amount, CostClass, CostOrder, CostStack, Money, Price, Side},
};
use nivra_sandbox::{SandboxConfig, stream::Stream};
use nivra_store::{
    market_archive::{self, ArchiveClient, Bar, BarSnapshot, BarSnapshotBuilder, BarWindow},
    research_jobs::{BacktestWindows, SpecCapability},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod translation;
pub use translation::{Probe, translation_probes};

pub const ABI: &str = "archive_bars_v1";
pub const EVIDENCE: &str = "bar_level";
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub window: BarWindow,
    pub splits: BacktestWindows,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification: Option<Qualification>,
    pub capital: Amount,
    pub costs: CostStack,
    pub params: Value,
    pub sandbox: SandboxConfig,
    pub archive_url: String,
    pub archive_password_file: PathBuf,
}

/// The first two fold boundaries in epoch milliseconds. A holdout uses no
/// boundaries and starts one independent cash book after causal warm-up.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Qualification {
    pub snapshot: BarSnapshot,
    pub fold_boundaries_ms: Option<[i64; 2]>,
    pub embargo_sessions: u32,
}

impl Qualification {
    fn embargoed_dates(
        &self,
        splits: &BacktestWindows,
    ) -> std::collections::BTreeSet<chrono::NaiveDate> {
        let first = std::iter::once(splits.selection_from_ms);
        first
            .chain(self.fold_boundaries_ms.into_iter().flatten())
            .flat_map(|boundary| {
                let date = nivra_core::autoresearch::ist_day(boundary);
                let end = self.snapshot.dates.partition_point(|day| *day < date);
                self.snapshot.dates[end.saturating_sub(self.embargo_sessions as usize)..end]
                    .iter()
                    .copied()
            })
            .collect()
    }
}

pub fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Split {
    Training,
    Test,
}

impl Request {
    pub fn valid(&self) -> bool {
        self.window.validate()
            && self.splits.training_from_ms >= 0
            && self.splits.training_from_ms <= self.splits.training_to_ms
            && self.splits.training_to_ms < self.splits.selection_from_ms
            && self.splits.selection_from_ms <= self.splits.selection_to_ms
            && self.qualification.as_ref().is_none_or(|q| {
                q.embargo_sessions <= 20
                    && q.fold_boundaries_ms.is_none_or(|[second, third]| {
                        self.splits.selection_from_ms < second
                            && second < third
                            && third <= self.splits.selection_to_ms
                    })
            })
            && self.capital > Amount::ZERO
            && self.costs.validate().is_ok()
            && self.params.is_object()
            && self.sandbox.validate().is_ok()
            && !self.sandbox.network
    }

    fn split(&self, at: i64) -> Option<Split> {
        if (self.splits.training_from_ms..=self.splits.training_to_ms).contains(&at) {
            Some(Split::Training)
        } else if (self.splits.selection_from_ms..=self.splits.selection_to_ms).contains(&at) {
            Some(Split::Test)
        } else {
            None
        }
    }

    fn connect(&self) -> Result<ArchiveClient> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.archive_password_file)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.mode() & 0o777 != 0o600
            || meta.nlink() != 1
            || meta.len() > 32768
            || meta.uid() != std::fs::metadata("/proc/self")?.uid()
        {
            return Err("archive_password_file_invalid".into());
        }
        let mut secret = String::new();
        file.read_to_string(&mut secret)?;
        let password = secret.trim_end_matches(['\r', '\n']);
        if password.contains(['\r', '\n', '\0']) {
            return Err("archive_password_invalid".into());
        }
        market_archive::connect(&self.archive_url, password)
    }
}

#[derive(Clone, Copy)]
struct Pending {
    at: i64,
    units: u64,
}

#[derive(Clone)]
struct Position {
    key: String,
    units: u64,
    paid: Amount,
    mark: i64,
    /// The fill that created this holding. A position cannot exist without
    /// one; the report repeats this evidence per holding.
    entry_paise: i64,
    fill_bar_ms: i64,
}

/// One requested start of a fresh execution book. The strategy is told to
/// drop its simulated book at the same boundary, so neither side carries a
/// position the other has reset.
#[derive(Serialize)]
struct BookReset {
    at_ms: i64,
    split: Split,
    fold: usize,
}

#[derive(Serialize)]
struct Holding {
    key: String,
    units: u64,
    entry_paise: i64,
    mark_paise: i64,
    fill_bar_ms: i64,
}

/// Book-wide fills reconcile to round trips and still-open holdings. A
/// non-zero `unmatched_fills` would mean a holding without a recorded fill.
#[derive(Serialize)]
struct Reconciliation {
    book_fills: u64,
    book_round_trip_fills: u64,
    open_position_fills: usize,
    unmatched_fills: i64,
}

#[derive(Serialize)]
struct Fill {
    key: String,
    signal_bar_ms: i64,
    fill_bar_ms: i64,
    side: Side,
    units: u64,
    open_paise: i64,
    price: Price,
    fee: Money,
}

#[derive(Serialize)]
struct Summary {
    bars: usize,
    batches: usize,
    first_bar_ms: i64,
    last_bar_ms: i64,
    signals: u64,
    unfilled_signals: usize,
    rejected_signals: u64,
    fills: u64,
    closed_trades: u64,
    open_positions: usize,
    qualification_net_pnl: Option<Amount>,
    daily_equity: Vec<(chrono::NaiveDate, Amount)>,
    traded_notional: Amount,
    fees: Amount,
    realized_net_pnl: Amount,
    mark_to_market_pnl: Amount,
    /// Largest marked equity fall from the running peak at any batch.
    max_drawdown_bps: i64,
    peak_exposure_bps: i64,
    /// Change in marked equity per IST date, flat dates included.
    daily_net_pnl: Vec<(chrono::NaiveDate, Amount)>,
    fill_sample: Vec<Fill>,
    /// Every open holding carries the fill that created it. A bounded sample
    /// keeps a wide book inside the report limit; `holdings_total` counts all.
    holdings: Vec<Holding>,
    holdings_total: usize,
    reconciliation: Reconciliation,
}

/// Per-split series kept beside the report for offline benches. It is not
/// serialized, so the report bytes and hash do not depend on it.
pub struct Trace {
    /// Mark-to-market equity after the last batch of each IST date, oldest first.
    pub daily_equity: Vec<(chrono::NaiveDate, Amount)>,
    /// Sum of filled notional on both sides.
    pub traded_notional: Amount,
}

struct Book<'a> {
    costs: &'a CostStack,
    capital: Amount,
    /// Marked equity at the start of this reporting interval. It equals
    /// `capital` at a split start and the carried equity at a fold boundary.
    opening_equity: Amount,
    cash: Amount,
    peak_equity: Amount,
    pending: BTreeMap<usize, Pending>,
    held: BTreeMap<usize, Position>,
    total_fills: u64,
    total_closed_trades: u64,
    summary: Summary,
    trace: Trace,
}

fn inr(paise: i64) -> Result<Amount> {
    Ok(Amount::from_integer(paise).checked_mul(Amount::parse("0.01")?)?)
}

impl<'a> Book<'a> {
    fn new(capital: Amount, costs: &'a CostStack) -> Self {
        Self {
            costs,
            capital,
            opening_equity: capital,
            cash: capital,
            peak_equity: capital,
            pending: BTreeMap::new(),
            held: BTreeMap::new(),
            total_fills: 0,
            total_closed_trades: 0,
            summary: Summary {
                bars: 0,
                batches: 0,
                first_bar_ms: 0,
                last_bar_ms: 0,
                signals: 0,
                unfilled_signals: 0,
                rejected_signals: 0,
                fills: 0,
                closed_trades: 0,
                open_positions: 0,
                qualification_net_pnl: None,
                daily_equity: Vec::new(),
                traded_notional: Amount::ZERO,
                fees: Amount::ZERO,
                realized_net_pnl: Amount::ZERO,
                mark_to_market_pnl: Amount::ZERO,
                max_drawdown_bps: 0,
                peak_exposure_bps: 0,
                daily_net_pnl: Vec::new(),
                fill_sample: Vec::new(),
                holdings: Vec::new(),
                holdings_total: 0,
                reconciliation: Reconciliation {
                    book_fills: 0,
                    book_round_trip_fills: 0,
                    open_position_fills: 0,
                    unmatched_fills: 0,
                },
            },
            trace: Trace {
                daily_equity: Vec::new(),
                traded_notional: Amount::ZERO,
            },
        }
    }

    fn equity(&self) -> Result<Amount> {
        self.held.values().try_fold(self.cash, |value, p| {
            Ok(value.checked_add(inr(p.mark)?.checked_mul(Amount::from_unsigned(p.units))?)?)
        })
    }

    fn fill(&mut self, key: &str, bar: &Bar, at: i64, order: Pending) -> Result<()> {
        if order.at >= at {
            return Err("archive_bars_noncausal_fill".into());
        }
        if [bar.open, bar.high, bar.low, bar.close]
            .iter()
            .any(|price| *price <= 0)
        {
            return Err(market_archive::ZERO_PRICE_BAR.into());
        }
        let buy = order.units != 0;
        let side = if buy { Side::Buy } else { Side::Sell };
        let units = match (buy, self.held.get(&bar.instrument)) {
            (true, None) => order.units,
            (false, Some(position)) => position.units,
            _ => {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
        };
        let tick = Price::try_from(inr(1)?)?;
        let raw = Price::try_from(inr(bar.open)?)?;
        // Apply at least one paise adverse allowance, even on a zero-slippage
        // paper schedule. This is a precision unit, not an exchange tick.
        let price = if buy {
            Portfolio::execution_with_costs(raw, tick, true, self.costs)?
                .amount()
                .max(raw.amount().checked_add(tick.amount())?)
        } else {
            // A costed price can round to zero. Such a fill has no valid price.
            let allowance = raw.amount().checked_sub(tick.amount())?;
            if allowance == Amount::ZERO {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
            match Portfolio::execution_with_costs(raw, tick, false, self.costs) {
                Ok(price) => price.amount().min(allowance),
                Err(_) => {
                    self.summary.rejected_signals += 1;
                    return Ok(());
                }
            }
        };
        let price = Price::try_from(price)?;
        let notional = Money::try_from(price.amount().checked_mul(Amount::from_unsigned(units))?)?;
        let fee = self
            .costs
            .charge(CostOrder::delivery(side, CostClass::Equity, notional))?;
        if buy {
            let paid = notional.amount().checked_add(fee.amount())?;
            if paid > self.cash {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
            self.cash = self.cash.checked_sub(paid)?;
            let entry_paise =
                i64::try_from(price.amount().checked_floor_ratio(Amount::from_paise(1))?)?;
            self.held.insert(
                bar.instrument,
                Position {
                    key: key.to_owned(),
                    units,
                    paid,
                    mark: bar.close,
                    entry_paise,
                    fill_bar_ms: at,
                },
            );
        } else {
            let proceeds = notional.amount().checked_sub(fee.amount())?;
            if self.cash.checked_add(proceeds)? < Amount::ZERO {
                self.summary.rejected_signals += 1;
                return Ok(());
            }
            let position = self
                .held
                .remove(&bar.instrument)
                .ok_or("archive_bars_position_missing")?;
            self.cash = self.cash.checked_add(proceeds)?;
            self.summary.closed_trades += 1;
            self.total_closed_trades += 1;
            self.summary.realized_net_pnl = self
                .summary
                .realized_net_pnl
                .checked_add(proceeds.checked_sub(position.paid)?)?;
        }
        self.trace.traded_notional = self.trace.traded_notional.checked_add(notional.amount())?;
        self.summary.fills += 1;
        self.total_fills += 1;
        self.summary.fees = self.summary.fees.checked_add(fee.amount())?;
        if self.summary.fill_sample.len() < 8 {
            self.summary.fill_sample.push(Fill {
                key: key.to_owned(),
                signal_bar_ms: order.at,
                fill_bar_ms: at,
                side,
                units,
                open_paise: bar.open,
                price,
                fee,
            });
        }
        Ok(())
    }

    /// The trusted book the strategy sizes against. Every holding names the
    /// fill that opened it; a refused buy never appears here.
    fn execution(&self, reset: bool, keys: &[String]) -> Result<Value> {
        let cash_paise = i64::try_from(self.cash.checked_floor_ratio(Amount::from_paise(1))?)
            .map_err(|_| "archive_bars_cash_out_of_range")?;
        let mut held = BTreeMap::new();
        let mut entry = BTreeMap::new();
        for (instrument, position) in &self.held {
            let key = keys
                .get(*instrument)
                .ok_or("archive_bars_instrument_missing")?;
            held.insert(key.clone(), position.units);
            entry.insert(key.clone(), position.entry_paise);
        }
        Ok(json!({
            "reset": reset,
            "cash_paise": cash_paise,
            "held": held,
            "entry_paise": entry,
        }))
    }

    fn on_open(&mut self, at: i64, keys: &[String], bars: &[Bar]) -> Result<()> {
        if bars.iter().any(|bar| {
            [bar.open, bar.high, bar.low, bar.close]
                .iter()
                .any(|price| *price <= 0)
        }) {
            return Err(market_archive::ZERO_PRICE_BAR.into());
        }
        if self.summary.batches == 0 {
            self.summary.first_bar_ms = at;
        }
        self.summary.batches += 1;
        self.summary.bars += bars.len();
        self.summary.last_bar_ms = at;
        for bar in bars {
            if let Some(order) = self.pending.remove(&bar.instrument) {
                self.fill(&keys[bar.instrument], bar, at, order)?;
            }
            if let Some(position) = self.held.get_mut(&bar.instrument) {
                position.mark = bar.close;
            }
        }
        let day = chrono::DateTime::from_timestamp_millis(at + 19_800_000)
            .ok_or("archive_bars_time_invalid")?
            .date_naive();
        let equity = self.equity()?;
        let bps = |amount: Amount| -> Result<i64> {
            let value = amount
                .checked_mul(Amount::from_integer(10_000))?
                .checked_floor_ratio(self.capital)?;
            Ok(i64::try_from(value).unwrap_or(i64::MAX))
        };
        self.peak_equity = self.peak_equity.max(equity);
        self.summary.max_drawdown_bps =
            self.summary
                .max_drawdown_bps
                .max(bps(self.peak_equity.checked_sub(equity)?)?);
        self.summary.peak_exposure_bps = self
            .summary
            .peak_exposure_bps
            .max(bps(equity.checked_sub(self.cash)?)?);
        match self.trace.daily_equity.last_mut() {
            Some((last, value)) if *last == day => *value = equity,
            _ => self.trace.daily_equity.push((day, equity)),
        }
        Ok(())
    }

    fn orders(&mut self, at: i64, bars: &[Bar], mut actions: Vec<(usize, u64)>) -> Result<()> {
        actions.sort_unstable_by_key(|order| order.0);
        if actions.len() > bars.len() || actions.windows(2).any(|pair| pair[0].0 == pair[1].0) {
            return Err("archive_bars_actions_invalid".into());
        }
        for (row, units) in actions {
            let bar = bars.get(row).ok_or("archive_bars_actions_invalid")?;
            if units > 1_000_000 {
                return Err("archive_bars_actions_invalid".into());
            }
            self.pending.insert(bar.instrument, Pending { at, units });
            self.summary.signals += 1;
        }
        Ok(())
    }

    /// Continue the book in a new reporting interval without resetting cash,
    /// holdings or pending orders. The prior interval ends where this one
    /// starts, so its P&L is the equity change over its own dates.
    fn carry(&mut self) -> Result<Book<'a>> {
        let opening_equity = self.equity()?;
        let mut next = Book::new(self.capital, self.costs);
        next.opening_equity = opening_equity;
        next.cash = self.cash;
        next.peak_equity = self.peak_equity;
        next.pending = self.pending.clone();
        next.held = self
            .held
            .iter()
            .map(|(instrument, position)| (*instrument, position.clone()))
            .collect();
        next.total_fills = self.total_fills;
        next.total_closed_trades = self.total_closed_trades;
        Ok(next)
    }

    fn finish(mut self) -> Result<(Summary, Trace)> {
        self.summary.unfilled_signals = self.pending.len();
        self.summary.open_positions = self.held.len();
        self.summary.holdings_total = self.held.len();
        self.summary.holdings = self
            .held
            .values()
            .take(32)
            .map(|position| Holding {
                key: position.key.clone(),
                units: position.units,
                entry_paise: position.entry_paise,
                mark_paise: position.mark,
                fill_bar_ms: position.fill_bar_ms,
            })
            .collect();
        let round_trip_fills = self.total_closed_trades.saturating_mul(2);
        let open_position_fills = self.held.len();
        self.summary.reconciliation = Reconciliation {
            book_fills: self.total_fills,
            book_round_trip_fills: round_trip_fills,
            open_position_fills,
            unmatched_fills: self.total_fills as i64
                - round_trip_fills as i64
                - open_position_fills as i64,
        };
        self.summary.mark_to_market_pnl = self.equity()?.checked_sub(self.opening_equity)?;
        let mut previous = self.opening_equity;
        for &(day, equity) in &self.trace.daily_equity {
            self.summary
                .daily_net_pnl
                .push((day, equity.checked_sub(previous)?));
            previous = equity;
        }
        // A bar book has no executable exit at the last observed close. Value
        // the remaining holdings there, keep the open count in the report and
        // score the marked change, as the design's terminal policy allows.
        self.summary.qualification_net_pnl = Some(self.summary.mark_to_market_pnl);
        self.summary
            .daily_equity
            .clone_from(&self.trace.daily_equity);
        self.summary.traded_notional = self.trace.traded_notional;
        Ok((self.summary, self.trace))
    }
}

#[derive(Serialize)]
struct Report<'a> {
    abi: &'static str,
    evidence: &'static str,
    paper_only: bool,
    fill_rule: &'static str,
    unit: market_archive::BarUnit,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
    requested_instruments: Option<usize>,
    instrument_filter_sha256: String,
    splits: &'a BacktestWindows,
    source_sha256: String,
    params_sha256: String,
    input_bars_sha256: String,
    bar_snapshot: BarSnapshot,
    /// What the read used, what it rejected and which days it could not use.
    coverage: market_archive::BarCoverage,
    book_policy: &'static str,
    book_resets: Vec<BookReset>,
    terminal_policy: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    folds: Vec<Summary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    adverse_slippage_folds: Vec<StressFold>,
    adverse_slippage_bps: Option<Amount>,
    capital: Amount,
    costs: &'a CostStack,
    training: Summary,
    test: Summary,
}

#[derive(Serialize)]
struct StressFold {
    net_pnl: Option<Amount>,
    max_drawdown_bps: i64,
    open_positions: usize,
}

pub fn run(
    request: &Request,
    source: &str,
    db: &mut ArchiveClient,
    budget: Duration,
) -> Result<Vec<u8>> {
    Ok(run_traced(request, source, db, budget)?.0)
}

/// [`run`] plus the training and test [`Trace`]s, for `nivra-tools bar-bench`.
pub fn run_traced(
    request: &Request,
    source: &str,
    db: &mut ArchiveClient,
    budget: Duration,
) -> Result<(Vec<u8>, [Trace; 2])> {
    run_with_trace(request, source, db, budget, &|| false)
}

pub fn run_stoppable(
    request: &Request,
    source: &str,
    db: &mut ArchiveClient,
    budget: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>> {
    Ok(run_with_trace(request, source, db, budget, stop)?.0)
}

fn run_with_trace(
    request: &Request,
    source: &str,
    db: &mut ArchiveClient,
    budget: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<(Vec<u8>, [Trace; 2])> {
    if !request.valid() || budget.is_zero() || budget > Duration::from_secs(600) {
        return Err("archive_bars_request_invalid".into());
    }
    if stop() {
        return Err("decision_preempted".into());
    }
    let started = Instant::now();
    let mut stream = Stream::start(
        &request.sandbox,
        include_bytes!("bar_strategy.py"),
        &serde_json::to_vec(&json!({"params":request.params,"source":source}))?,
        budget.as_secs().clamp(1, 600),
    )
    .map_err(|_| "archive_bars_strategy_start_failed")?;
    let mut training = Book::new(request.capital, &request.costs);
    let mut test = Book::new(request.capital, &request.costs);
    let boundaries = request
        .qualification
        .as_ref()
        .and_then(|q| q.fold_boundaries_ms);
    let embargoed = request
        .qualification
        .as_ref()
        .map_or_else(std::collections::BTreeSet::new, |q| {
            q.embargoed_dates(&request.splits)
        });
    let mut stress_costs = request.costs.clone();
    stress_costs.slippage_bps = Money::try_from(
        stress_costs
            .slippage_bps
            .amount()
            .checked_add(Amount::from_integer(10))?
            .min(Amount::parse("9999.99")?)
            .max(request.costs.slippage_bps.amount()),
    )?;
    let mut stress = boundaries.map(|_| Book::new(request.capital, &stress_costs));
    let mut stress_folds = Vec::new();
    let mut snapshot = BarSnapshotBuilder::default();
    let mut input = Vec::new();
    let mut response = Vec::new();
    let mut book_resets = Vec::new();
    let mut training_started = false;
    let mut test_started = false;
    let mut last_fold: Option<usize> = None;
    let mut test_first: Option<Summary> = None;
    let mut folds = Vec::new();
    let mut test_trace = Trace {
        daily_equity: Vec::new(),
        traded_notional: Amount::ZERO,
    };
    let coverage =
        market_archive::read_bar_batches(db, &request.window, budget, |at, keys, bars| {
            if stop() {
                return Err("decision_preempted".into());
            }
            if started.elapsed() >= budget {
                return Err("archive_bars_wall_budget".into());
            }
            snapshot.push(at, keys, bars);
            let Some(split) = request.split(at) else {
                return Ok(());
            };
            let fold = match boundaries {
                Some([_, third]) if at >= third => 2,
                Some([second, _]) if at >= second => 1,
                _ => 0,
            };
            let reset = match split {
                Split::Training => {
                    let reset = !training_started;
                    training_started = true;
                    if reset {
                        book_resets.push(BookReset {
                            at_ms: at,
                            split,
                            fold: 0,
                        });
                    }
                    training.on_open(at, keys, bars)?;
                    reset
                }
                Split::Test => {
                    let reset = !test_started;
                    test_started = true;
                    if reset {
                        book_resets.push(BookReset {
                            at_ms: at,
                            split,
                            fold: 0,
                        });
                    }
                    if last_fold.is_none() && fold != 0 {
                        return Err("archive_bars_split_empty".into());
                    }
                    if let Some(previous) = last_fold.filter(|previous| *previous != fold) {
                        let next = test.carry()?;
                        let (summary, trace) = std::mem::replace(&mut test, next).finish()?;
                        test_trace.daily_equity.extend(trace.daily_equity);
                        test_trace.traded_notional = test_trace
                            .traded_notional
                            .checked_add(trace.traded_notional)?;
                        if previous == 0 {
                            test_first = Some(summary);
                        } else {
                            folds.push(summary);
                        }
                        if let Some(mut book) = stress.take() {
                            let next = book.carry()?;
                            let (summary, _) = std::mem::replace(&mut book, next).finish()?;
                            stress_folds.push(StressFold {
                                net_pnl: summary.qualification_net_pnl,
                                max_drawdown_bps: summary.max_drawdown_bps,
                                open_positions: summary.open_positions,
                            });
                            stress = Some(book);
                        }
                    }
                    last_fold = Some(fold);
                    test.on_open(at, keys, bars)?;
                    if let Some(book) = stress.as_mut() {
                        book.on_open(at, keys, bars)?;
                    }
                    reset
                }
            };
            let book = match split {
                Split::Training => &mut training,
                Split::Test => &mut test,
            };
            if embargoed.contains(&nivra_core::autoresearch::ist_day(at)) {
                return Ok(());
            }
            input.clear();
            let batch: Vec<_> = bars
                .iter()
                .map(|bar| {
                    (
                        keys[bar.instrument].as_str(),
                        bar.open,
                        bar.high,
                        bar.low,
                        bar.close,
                        bar.volume,
                    )
                })
                .collect();
            let execution = book.execution(reset, keys)?;
            serde_json::to_writer(&mut input, &(at, split, batch, execution))?;
            input.push(b'\n');
            stream
                .exchange_within(
                    &input,
                    &mut response,
                    budget
                        .saturating_sub(started.elapsed())
                        .min(Duration::from_millis(request.sandbox.wall_ms)),
                )
                .map_err(|_| "archive_bars_strategy_exchange_failed")?;
            let (reported_at, orders): (i64, Vec<(usize, u64)>) =
                serde_json::from_slice(&response)?;
            if reported_at != at {
                return Err("archive_bars_actions_invalid".into());
            }
            if let Some(book) = stress.as_mut() {
                book.orders(at, bars, orders.clone())?;
            }
            book.orders(at, bars, orders)
        })?;
    stream
        .finish()
        .map_err(|_| "archive_bars_strategy_exit_failed")?;
    let snapshot = snapshot.finish();
    if request
        .qualification
        .as_ref()
        .is_some_and(|q| q.snapshot != snapshot)
    {
        return Ok((
            serde_json::to_vec(&json!({"status":"unreproducible",
            "reason":"archive_bars_snapshot_changed","bar_snapshot":snapshot}))?,
            [
                Trace {
                    daily_equity: Vec::new(),
                    traded_notional: Amount::ZERO,
                },
                Trace {
                    daily_equity: Vec::new(),
                    traded_notional: Amount::ZERO,
                },
            ],
        ));
    }
    if training.summary.batches == 0 {
        return Err("archive_bars_split_empty".into());
    }
    if started.elapsed() >= budget {
        return Err("archive_bars_wall_budget".into());
    }
    let (training, training_trace) = training.finish()?;
    let (last_test, last_trace) = test.finish()?;
    test_trace.daily_equity.extend(last_trace.daily_equity);
    test_trace.traded_notional = test_trace
        .traded_notional
        .checked_add(last_trace.traded_notional)?;
    let (test, test_trace) = if boundaries.is_some() {
        let first = test_first.ok_or("archive_bars_split_empty")?;
        if first.batches == 0 {
            return Err("archive_bars_split_empty".into());
        }
        folds.push(last_test);
        if folds.len() != 2 || folds.iter().any(|fold| fold.batches == 0) {
            return Err("archive_bars_split_empty".into());
        }
        (first, test_trace)
    } else {
        (last_test, test_trace)
    };
    let mut adverse_slippage_folds = stress_folds;
    if let Some(book) = stress {
        let (fold, _) = book.finish()?;
        adverse_slippage_folds.push(StressFold {
            net_pnl: fold.qualification_net_pnl,
            max_drawdown_bps: fold.max_drawdown_bps,
            open_positions: fold.open_positions,
        });
    }
    let report = serde_json::to_vec(&Report {
        abi: ABI,
        evidence: EVIDENCE,
        paper_only: true,
        fill_rule: "next observed open in the same split, paper slippage with at least one paise adverse, plus paper fees",
        unit: request.window.unit,
        from: request.window.from,
        to: request.window.to,
        requested_instruments: request.window.instruments.as_ref().map(Vec::len),
        instrument_filter_sha256: sha256(&serde_json::to_vec(&request.window.instruments)?),
        splits: &request.splits,
        source_sha256: sha256(source.as_bytes()),
        params_sha256: sha256(&serde_json::to_vec(&request.params)?),
        input_bars_sha256: snapshot.ordered_sha256.clone(),
        bar_snapshot: snapshot,
        coverage,
        book_policy: "fresh_book_per_split; folds_share_one_test_book; strategy_book_replaced_by_trusted_fills_each_batch",
        book_resets,
        terminal_policy: "mark_open_positions_at_final_close_discard_terminal_orders",
        folds,
        adverse_slippage_folds,
        adverse_slippage_bps: boundaries.map(|_| stress_costs.slippage_bps.amount()),
        capital: request.capital,
        costs: &request.costs,
        training,
        test,
    })?;
    Ok((report, [training_trace, test_trace]))
}

/// Stage-local worker entry. Only this trusted process sees the archive settings.
pub fn worker_entry(stage: &Path) -> Result<()> {
    let launch: Launch = serde_json::from_slice(&std::fs::read(stage.join("launch.json"))?)?;
    let code = std::fs::read_to_string(stage.join("code"))?;
    let raw = std::fs::read(stage.join("input"))?;
    if launch.spec.capability != SpecCapability::ArchiveBars
        || sha256(code.as_bytes()) != launch.spec.script_hash
        || sha256(&raw) != launch.spec.input_hash
    {
        return Err("archive_bars_input_changed".into());
    }
    let request: Request = serde_json::from_slice(&raw)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let remaining = launch.deadline_ms.saturating_sub(now).max(0) as u64;
    let deadline = Instant::now() + Duration::from_millis(remaining);
    let mut db = request.connect()?;
    let report = run(
        &request,
        &code,
        &mut db,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let mut observations = vec![sha256(&report)];
    let mut text = std::str::from_utf8(&report)?;
    while !text.is_empty() {
        let end = text.floor_char_boundary(text.len().min(1000));
        observations.push(text[..end].to_owned());
        text = &text[end..];
    }
    if observations.len() > 32 {
        return Err("archive_bars_report_limit".into());
    }
    let result = serde_json::to_vec(&AnalysisResult {
        identity: launch.identity,
        script_hash: launch.spec.script_hash,
        runtime_hash: launch.spec.runtime_hash,
        input_hash: launch.spec.input_hash,
        metrics: Vec::new(),
        observations,
    })?;
    if result.len() as u64 > launch.spec.output_bytes {
        return Err("archive_bars_report_limit".into());
    }
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(stage.join("outputs/result.json"))?
        .write_all(&result)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_open_terminal_position_is_marked_at_its_last_close() -> Result<()> {
        let costs = serde_json::from_value(
            json!({"brokerage_per_order": "2", "brokerage_bps": "0", "exchange_bps": "0", "sebi_bps": "0", "stamp_duty_buy_bps": "0", "gst_bps": "0", "dp_charge_per_sell": "0", "stt": {"equity": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}}, "stt_rounding": "exact", "slippage_bps": "0", "rounding_increment": "0.01"}),
        )?;
        let mut book = Book::new(Amount::from_integer(5000), &costs);
        let keys = ["NSE_EQ|fixture".to_owned()];
        let bar = Bar {
            instrument: 0,
            open: 10_000,
            high: 30_000,
            low: 10_000,
            close: 29_000,
            volume: 100,
        };
        book.on_open(1, &keys, &[bar])?;
        assert_eq!(book.execution(true, &keys)?["held"], json!({}));
        book.orders(1, &[bar], vec![(0, 1)])?;
        book.on_open(2, &keys, &[bar])?;
        let execution = book.execution(false, &keys)?;
        assert_eq!(execution["held"], json!({"NSE_EQ|fixture": 1}));
        assert_eq!(execution["entry_paise"], json!({"NSE_EQ|fixture": 10_001}));
        assert_eq!(execution["cash_paise"], json!(489_799));
        let (summary, _) = book.finish()?;
        assert!(summary.mark_to_market_pnl > Amount::ZERO);
        assert!(summary.realized_net_pnl < Amount::ZERO || summary.open_positions > 0);
        assert_eq!(summary.open_positions, 1);
        assert_eq!(summary.holdings_total, 1);
        assert_eq!(summary.holdings[0].fill_bar_ms, 2);
        assert_eq!(summary.holdings[0].mark_paise, 29_000);
        assert_eq!(summary.reconciliation.unmatched_fills, 0);
        assert_eq!(
            summary.qualification_net_pnl,
            Some(summary.mark_to_market_pnl)
        );

        // A fold boundary continues the same book: the prior interval reports
        // its ending holding, and the carried book starts with it instead of
        // a fresh portfolio.
        let mut continued = Book::new(Amount::from_integer(5000), &costs);
        continued.on_open(1, &keys, &[bar])?;
        continued.orders(1, &[bar], vec![(0, 1)])?;
        continued.on_open(2, &keys, &[bar])?;
        let mut carried = continued.carry()?;
        let (first, _) = continued.finish()?;
        assert_eq!(first.open_positions, 1);
        assert_eq!(first.holdings_total, 1);
        assert_eq!(
            carried.execution(false, &keys)?["held"],
            json!({"NSE_EQ|fixture": 1})
        );
        let mut next_bar = bar;
        next_bar.close = 30_000;
        carried.on_open(3, &keys, &[next_bar])?;
        let (second, _) = carried.finish()?;
        assert_eq!(second.fills, 0);
        assert_eq!(second.open_positions, 1);
        assert!(second.mark_to_market_pnl > Amount::ZERO);
        assert_eq!(second.reconciliation.book_fills, 1);
        assert_eq!(second.reconciliation.unmatched_fills, 0);
        Ok(())
    }

    #[test]
    fn bar_signal_fills_only_at_next_open_and_pays_both_legs() -> Result<()> {
        let costs = serde_json::from_value(
            json!({"brokerage_per_order": "2", "brokerage_bps": "0", "exchange_bps": "0", "sebi_bps": "0", "stamp_duty_buy_bps": "0", "gst_bps": "0", "dp_charge_per_sell": "0", "stt": {"equity": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}}, "stt_rounding": "exact", "slippage_bps": "100", "rounding_increment": "0.01"}),
        )?;
        let mut book = Book::new(Amount::from_integer(5000), &costs);
        let keys = ["NSE_EQ|fixture".to_owned()];
        let mut bar = Bar {
            instrument: 0,
            open: 9_000,
            high: 19_000,
            low: 8_000,
            close: 18_000,
            volume: 100,
        };
        book.on_open(1, &keys, &[bar])?;
        book.orders(1, &[bar], vec![(0, 1)])?;
        assert_eq!(book.summary.fills, 0);
        bar.open = 10_000;
        book.on_open(2, &keys, &[bar])?;
        book.orders(2, &[bar], vec![(0, 0)])?;
        bar.open = 12_000;
        book.on_open(3, &keys, &[bar])?;
        book.orders(3, &[bar], vec![(0, 1)])?;
        let (summary, trace) = book.finish()?;
        assert_eq!(trace.traded_notional, Amount::parse("219.8")?);
        assert_eq!(summary.unfilled_signals, 1);
        assert_eq!(summary.closed_trades, 1);
        assert_eq!(summary.fees, Amount::from_integer(4));
        assert_eq!(summary.realized_net_pnl, Amount::parse("13.8")?);
        // One IST date: its net change is the whole book's change.
        let net: Amount = summary
            .daily_net_pnl
            .iter()
            .try_fold(Amount::ZERO, |sum, (_, pnl)| sum.checked_add(*pnl))?;
        assert_eq!(net, summary.mark_to_market_pnl);
        assert_eq!(summary.daily_net_pnl.len(), 1);
        assert_eq!(
            summary.fill_sample[0].price.amount(),
            Amount::from_integer(101)
        );
        assert_eq!(
            summary.fill_sample[1].price.amount(),
            Amount::parse("118.8")?
        );

        // A buy the book cannot afford never becomes a holding or a mark.
        let mut refused = Book::new(Amount::from_paise(5_000), &costs);
        refused.on_open(1, &keys, &[bar])?;
        refused.orders(1, &[bar], vec![(0, 1)])?;
        refused.on_open(2, &keys, &[bar])?;
        let (refused, _) = refused.finish()?;
        assert_eq!(refused.rejected_signals, 1);
        assert_eq!(refused.fills, 0);
        assert_eq!(refused.holdings_total, 0);
        assert_eq!(refused.mark_to_market_pnl, Amount::ZERO);

        // A sell of a position that never filled is refused, not invented.
        let mut phantom = Book::new(Amount::from_paise(50_000), &costs);
        phantom.on_open(1, &keys, &[bar])?;
        phantom.orders(1, &[bar], vec![(0, 0)])?;
        phantom.on_open(2, &keys, &[bar])?;
        let (phantom, _) = phantom.finish()?;
        assert_eq!(phantom.rejected_signals, 1);
        assert_eq!(phantom.fills, 0);
        assert_eq!(phantom.holdings_total, 0);

        // A zero-price row cannot fill or mark even if it reaches the book.
        let zero = Bar {
            instrument: 0,
            open: 0,
            high: 0,
            low: 0,
            close: 0,
            volume: 1,
        };
        let mut guarded = Book::new(Amount::from_paise(50_000), &costs);
        let error = guarded
            .fill("NSE_EQ|fixture", &zero, 2, Pending { at: 1, units: 1 })
            .unwrap_err();
        assert_eq!(error.to_string(), market_archive::ZERO_PRICE_BAR);
        assert!(guarded.held.is_empty());
        let error = guarded
            .on_open(2, &keys, &[zero])
            .expect_err("a zero bar cannot be a mark");
        assert_eq!(error.to_string(), market_archive::ZERO_PRICE_BAR);
        assert!(guarded.held.is_empty());
        Ok(())
    }
}
