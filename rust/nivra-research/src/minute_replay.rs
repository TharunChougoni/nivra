//! Fast Explore proxy. A strategy observes completed minutes only. Its orders
//! execute at the first subsequent bar open at or after the latency deadline.
//! The intrabar path is for held protection only, never strategy input.
mod observe;
use crate::option_backtest::Script;
pub use crate::option_backtest::Strategy;
use chrono::NaiveDate;
use nivra_core::{
    book::SleeveId,
    corporate::PriceBasis,
    decision::{
        CONTRACT_REFUSALS, CurrentReceipt, Intent, ReceiptPolicy, SleeveDecision, SleeveMaster,
    },
    execution::{Fill, Instrument, Portfolio, Quote, Scanner},
    finance::{Amount, CostClass, CostStack, Money, Price},
    hash::sha256_hex,
    research::{Evidence, InstrumentSplit, ScenarioScore, SpreadScenario, Tier},
    sleeve::{MisWindow, SizingPolicy, SleevePolicies},
    time::{ist_date, ist_minute},
};
use nivra_luau::luau::action::{ACTION_ABI, ActionBudget, action_runner_sha256, planner_actions};
use nivra_store::market_archive::{self, Bar, BarUnit, BarWindow, Client};
use serde::Serialize;
use std::{collections::BTreeMap, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Quotes = BTreeMap<String, Quote>;
const SLEEVE: SleeveId = SleeveId::CashIntraday;

/// Increment the simulation revision when changing trading semantics.
pub fn evaluator_sha256() -> String {
    sha256_hex(format!("minute_replay\n{ACTION_ABI}\nsimulation=1\nT-1,close,eligible-open,OLHC,outward-bps,mis,forced-flat\n{}",action_runner_sha256()).as_bytes())
}

pub struct Request {
    pub strategy: Strategy,
    pub budget: ActionBudget,
    pub capital: Amount,
    pub fees: CostStack,
    pub sizing: SizingPolicy,
    pub mis: MisWindow,
    pub decision_latency_ms: u64,
    /// Per-side offset, rounded out to the instrument tick.
    pub spread_bps: u32,
    pub universe_size: usize,
    pub instrument_split: Option<(InstrumentSplit, Tier)>,
    /// Pinned cash instrument master, including actual ticks.
    pub instruments: BTreeMap<String, Instrument>,
    /// Earlier batches warm up liquidity only.
    pub from: NaiveDate,
    pub to: NaiveDate,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub proxy: bool,
    pub abi: &'static str,
    pub evidence: Evidence,
    pub fills: Vec<Fill>,
    pub double_spread_fills: Vec<Fill>,
    pub universes: BTreeMap<NaiveDate, Vec<String>>,
}

/// Rank each session's causal top-N liquid universe from the prior session's
/// regular-hours turnover, then read and replay only those selected
/// instruments one session at a time so no Postgres `COPY` stays open during
/// Luau execution. Include at least one prior trading session in `warmup_from`.
pub fn run_stoppable(
    db: &mut Client,
    request: &Request,
    warmup_from: NaiveDate,
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    let mut replay = Replay::new(request)?;
    if preempted() {
        return Err("decision_preempted".into());
    }
    let all_keys: Vec<String> = request.instruments.keys().cloned().collect();
    let daily_turnovers = market_archive::minute_daily_turnover(
        db,
        warmup_from,
        request.to,
        &all_keys,
        Duration::from_secs(120),
    )?;
    let mut prev_turnovers: Option<Vec<(String, i128)>> = None;
    for (day, turnovers) in daily_turnovers {
        if preempted() {
            return Err("decision_preempted".into());
        }
        if day >= request.from {
            let mut ranked: Vec<_> = prev_turnovers
                .take()
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, v)| *v > 0)
                .collect();
            if ranked.is_empty() {
                return Err("minute_replay_liquidity_missing".into());
            }
            ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let selected: Vec<String> = ranked
                .into_iter()
                .take(request.universe_size)
                .map(|(key, _)| key)
                .filter(|key| {
                    request
                        .instrument_split
                        .as_ref()
                        .is_none_or(|(s, t)| s.admits(*t, key))
                })
                .collect();
            replay.start_scored_day(day, selected.clone())?;
            if !selected.is_empty() {
                let window = BarWindow {
                    unit: BarUnit::Minute,
                    from: day,
                    to: day,
                    instruments: Some(selected),
                    price_basis: PriceBasis::Source,
                };
                let mut day_keys: Vec<String> = Vec::new();
                let mut day_batches: Vec<(i64, Vec<Bar>)> = Vec::new();
                market_archive::read_bar_batches(
                    db,
                    &window,
                    Duration::from_secs(60),
                    |at, keys, bars| {
                        if day_keys.is_empty() {
                            day_keys = keys.to_vec();
                        }
                        day_batches.push((at, bars.to_vec()));
                        Ok(())
                    },
                )?;
                for (at, bars) in &day_batches {
                    replay.selected_batch(*at, &day_keys, bars, preempted)?;
                }
            }
        }
        prev_turnovers = Some(turnovers);
    }
    replay.finish()
}

/// Same streaming path for an already pinned, ordered minute tape.
pub fn replay(
    request: &Request,
    keys: &[String],
    batches: &[(i64, Vec<Bar>)],
    preempted: &dyn Fn() -> bool,
) -> Result<Report> {
    let mut replay = Replay::new(request)?;
    for (at, bars) in batches {
        replay.batch(*at, keys, bars, preempted)?;
    }
    replay.finish()
}

struct Replay<'a> {
    request: &'a Request,
    last: Option<i64>,
    turnover: BTreeMap<String, i128>,
    universes: BTreeMap<NaiveDate, Vec<String>>,
    selected: Vec<String>,
    depth: BTreeMap<String, u64>,
    lanes: [Lane; 2],
}

impl<'a> Replay<'a> {
    fn new(r: &'a Request) -> Result<Self> {
        r.fees.validate()?;
        r.sizing.validate()?;
        let rates = r
            .fees
            .stt
            .get(&CostClass::Equity)
            .ok_or("minute_replay_mis_required")?;
        if !rates.intraday_buy_bps.is_zero()
            || rates.intraday_sell_bps.amount() != Amount::parse("2.5")?
            || r.fees.stamp_duty_buy_bps.amount() != Amount::parse("0.3")?
        {
            return Err("minute_replay_mis_required".into());
        }
        if r.capital <= Amount::ZERO
            || r.from > r.to
            || r.universe_size == 0
            || r.instruments.is_empty()
            || !r.strategy.params.is_object()
            || r.mis.entry_cutoff_minute > r.mis.square_off_minute
            || !(556..930).contains(&r.mis.square_off_minute)
            || r.decision_latency_ms > 60_000
            || !(1..5000).contains(&r.spread_bps)
            || r.instrument_split
                .as_ref()
                .is_some_and(|(s, _)| !(1..10).contains(&s.explore_mod))
            || r.instruments.iter().any(|(key, i)| {
                key != &i.key
                    || !key.starts_with("NSE_EQ|")
                    || i.etf
                    || i.series != "EQ"
                    || Money::try_from(i.tick.amount())
                        .ok()
                        .and_then(|m| m.to_paise())
                        .is_none_or(|n| n <= 0)
            })
        {
            return Err("minute_replay_request_invalid".into());
        }
        Ok(Self {
            request: r,
            last: None,
            turnover: BTreeMap::new(),
            universes: BTreeMap::new(),
            selected: Vec::new(),
            depth: BTreeMap::new(),
            lanes: [Lane::new(r, 1)?, Lane::new(r, 2)?],
        })
    }
    fn start_scored_day(&mut self, day: NaiveDate, selected: Vec<String>) -> Result<()> {
        self.selected = selected;
        self.universes.insert(day, self.selected.clone());
        self.depth.clear();
        for lane in &mut self.lanes {
            lane.start_day(self.request)?;
        }
        Ok(())
    }
    fn selected_batch(
        &mut self,
        at: i64,
        keys: &[String],
        bars: &[Bar],
        stop: &dyn Fn() -> bool,
    ) -> Result<()> {
        if stop() {
            return Err("decision_preempted".into());
        }
        let r = self.request;
        if ist_date(at) > r.to {
            return Ok(());
        }
        if at % 60_000 != 0 || self.last.is_some_and(|t| t >= at) {
            return Err("minute_replay_clock_invalid".into());
        }
        if !(555..930).contains(&ist_minute(at)) {
            return Ok(());
        }
        self.last = Some(at);
        let mut rows = BTreeMap::new();
        for bar in bars {
            let key = keys
                .get(bar.instrument)
                .ok_or("minute_replay_key_missing")?;
            if !r.instruments.contains_key(key) {
                continue;
            }
            if bar.low <= 0
                || bar.low > bar.open.min(bar.close)
                || bar.high < bar.open.max(bar.close)
                || bar.volume < 0
                || rows.insert(key.as_str(), bar).is_some()
            {
                return Err("minute_replay_bar_invalid".into());
            }
        }
        if ist_minute(at) > r.mis.square_off_minute {
            return Ok(());
        }
        let visible: Vec<_> = self
            .selected
            .iter()
            .filter_map(|key| {
                Some((
                    &r.instruments[key],
                    *rows.get(key.as_str())?,
                    self.depth.get(key).copied().unwrap_or_default(),
                ))
            })
            .collect();
        for lane in &mut self.lanes {
            lane.minute(r, at, &visible)?;
        }
        for (i, b, _) in visible {
            self.depth.insert(i.key.clone(), b.volume as u64);
        }
        Ok(())
    }
    fn batch(
        &mut self,
        at: i64,
        keys: &[String],
        bars: &[Bar],
        stop: &dyn Fn() -> bool,
    ) -> Result<()> {
        if stop() {
            return Err("decision_preempted".into());
        }
        let r = self.request;
        let day = ist_date(at);
        if day > r.to {
            return Ok(());
        }
        if at % 60_000 != 0 || self.last.is_some_and(|t| t >= at) {
            return Err("minute_replay_clock_invalid".into());
        }
        if !(555..930).contains(&ist_minute(at)) {
            return Ok(());
        }
        let new_day = self.last.replace(at).is_none_or(|t| ist_date(t) != day);
        if new_day {
            let mut ranked: Vec<_> = std::mem::take(&mut self.turnover)
                .into_iter()
                .filter(|(_, v)| *v > 0)
                .collect();
            if day >= r.from {
                if ranked.is_empty() {
                    return Err("minute_replay_liquidity_missing".into());
                }
                ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                self.selected = ranked
                    .into_iter()
                    .take(r.universe_size)
                    .map(|(key, _)| key)
                    .filter(|key| {
                        r.instrument_split
                            .as_ref()
                            .is_none_or(|(s, t)| s.admits(*t, key))
                    })
                    .collect();
                self.universes.insert(day, self.selected.clone());
                self.depth.clear();
                for lane in &mut self.lanes {
                    lane.start_day(r)?;
                }
            }
        }
        let mut rows = BTreeMap::new();
        for bar in bars {
            let key = keys
                .get(bar.instrument)
                .ok_or("minute_replay_key_missing")?;
            if !r.instruments.contains_key(key) {
                continue;
            }
            if bar.low <= 0
                || bar.low > bar.open.min(bar.close)
                || bar.high < bar.open.max(bar.close)
                || bar.volume < 0
                || rows.insert(key.as_str(), bar).is_some()
            {
                return Err("minute_replay_bar_invalid".into());
            }
            let value = self.turnover.entry(key.clone()).or_default();
            *value = value
                .checked_add(i128::from(bar.close) * i128::from(bar.volume))
                .ok_or("minute_replay_turnover_overflow")?;
        }
        if day < r.from || ist_minute(at) > r.mis.square_off_minute {
            return Ok(());
        }
        let visible: Vec<_> = self
            .selected
            .iter()
            .filter_map(|key| {
                Some((
                    &r.instruments[key],
                    *rows.get(key.as_str())?,
                    self.depth.get(key).copied().unwrap_or_default(),
                ))
            })
            .collect();
        for lane in &mut self.lanes {
            lane.minute(r, at, &visible)?;
        }
        for (i, b, _) in visible {
            self.depth.insert(i.key.clone(), b.volume as u64);
        }
        Ok(())
    }
    fn finish(self) -> Result<Report> {
        let dates: Vec<_> = self.universes.keys().copied().collect();
        let [normal, double] = self.lanes;
        let (mut evidence, fills) = normal.finish(self.request, &dates)?;
        let (stress, double_spread_fills) = double.finish(self.request, &dates)?;
        evidence
            .scenarios
            .push((SpreadScenario::Double, stress.scenarios[0].1.clone()));
        Ok(Report {
            proxy: true,
            abi: ACTION_ABI,
            evidence,
            fills,
            double_spread_fills,
            universes: self.universes,
        })
    }
}

struct Pending {
    due: i64,
    instruments: Vec<Instrument>,
    intents: Vec<Intent>,
}
struct Lane {
    spread: u32,
    script: Script,
    run: String,
    book: Portfolio,
    scanner: Scanner,
    pending: Option<Pending>,
    peak: Amount,
    drawdown: Amount,
    failures: u64,
    fills: Vec<Fill>,
    trades: Vec<(NaiveDate, Amount)>,
}

fn book(r: &Request, cash: Amount) -> Result<Portfolio> {
    let mut book = Portfolio::with_capital(cash);
    book.model_led = true;
    book.mis = r.mis;
    book.costs = Some(r.fees.clone());
    book.sizing = Some(SleevePolicies::funded(&book, |s| {
        (s == SLEEVE).then(|| r.sizing.clone())
    })?);
    Ok(book)
}

type Row<'a> = (&'a Instrument, &'a Bar, u64);

impl Lane {
    fn new(r: &Request, scale: u32) -> Result<Self> {
        Ok(Self {
            spread: r.spread_bps * scale,
            script: Script::new(&r.strategy.source, &r.strategy.params.to_string(), r.budget),
            run: sha256_hex(r.strategy.source.as_bytes()),
            book: book(r, r.capital)?,
            scanner: Scanner::default(),
            pending: None,
            peak: r.capital,
            drawdown: Amount::ZERO,
            failures: 0,
            fills: Vec::new(),
            trades: Vec::new(),
        })
    }
    fn start_day(&mut self, r: &Request) -> Result<()> {
        self.close_day()?;
        self.book = book(r, self.book.cash)?;
        self.scanner = Scanner::default();
        self.pending = None;
        Ok(())
    }
    fn close_day(&mut self) -> Result<()> {
        if !self.book.positions.is_empty() {
            return Err("minute_replay_square_off_missing".into());
        }
        self.book.reconcile()?;
        for (f, pnl) in self.book.fills.iter().zip(self.book.realised_net_pnl()) {
            if !f.buy {
                self.trades
                    .push((ist_date(f.at), pnl.ok_or("minute_replay_pnl_missing")?));
            }
        }
        self.fills.append(&mut self.book.fills);
        Ok(())
    }
    fn mark(&mut self) -> Result<()> {
        let equity = self.book.equity()?;
        self.peak = self.peak.max(equity);
        self.drawdown = self.drawdown.max(self.peak.checked_sub(equity)?);
        Ok(())
    }
    fn minute(&mut self, r: &Request, at: i64, rows: &[Row<'_>]) -> Result<()> {
        // Never price an open from that minute's eventual volume. Use only
        // the preceding completed bar's depth until this minute closes.
        let square = ist_minute(at) == r.mis.square_off_minute;
        let due = self.pending.as_ref().is_some_and(|p| p.due <= at);
        if !self.book.positions.is_empty() || due {
            let mut open = self.quotes(rows, at, |b| b.open, false)?;
            self.protect(at, &mut open)?;
            if square && !self.book.positions.is_empty() {
                return Err("minute_replay_square_off_missing".into());
            }
            if due && !square {
                self.execute(at, open)?;
            }
        }
        if square {
            return Ok(());
        }
        // Fixed low-before-high path, independent of the close. A stop
        // always precedes a target if both would fire within one minute.
        for (offset, price) in [
            (20_000, (|b: &Bar| b.low) as fn(&Bar) -> i64),
            (40_000, |b: &Bar| b.high),
        ] {
            if self.book.positions.is_empty() {
                break;
            }
            let mut q = self.quotes(rows, at + offset, price, false)?;
            self.protect(at + offset, &mut q)?;
        }
        let end = at + 60_000;
        let close = self.quotes(rows, end, |b| b.close, true)?;
        // Mark the last print just before the boundary. Square-off uses
        // the next minute's opening receipt, never a carried close.
        if !self.book.positions.is_empty() {
            let mut last = self.quotes(rows, end - 1, |b| b.close, true)?;
            self.protect(end - 1, &mut last)?;
        }
        if self.pending.is_none() && !close.is_empty() && ist_minute(end) < r.mis.square_off_minute
        {
            self.observe(r, end, rows, &close)?;
        }
        Ok(())
    }
    fn protect(&mut self, at: i64, quotes: &mut Quotes) -> Result<()> {
        let first = self.book.fills.len();
        self.book.protect(at, quotes)?;
        for f in &self.book.fills[first..] {
            quotes
                .get_mut(&f.instrument.key)
                .ok_or("minute_replay_quote_missing")?
                .consume(f);
        }
        self.mark()
    }
    fn execute(&mut self, at: i64, quotes: Quotes) -> Result<()> {
        let pending = self.pending.take().ok_or("minute_replay_pending_missing")?;
        let master = SleeveMaster::at(SLEEVE, at, &pending.instruments)?;
        let outcome = SleeveDecision {
            book: std::mem::take(&mut self.book),
            master,
            observed_quotes: quotes.clone(),
            intents: pending.intents,
            run: &self.run,
            buy_gate: None,
            decision_at_ms: at,
            receipt_policy: ReceiptPolicy::replay(),
        }
        .evaluate(
            |key| {
                quotes.get(key).map(|quote| CurrentReceipt {
                    quote,
                    available_at_ms: at,
                })
            },
            &|| at,
        )?;
        self.failures += outcome
            .actions
            .iter()
            .filter(|a| CONTRACT_REFUSALS.contains(&a.outcome.as_str()))
            .count() as u64;
        self.book = outcome.book;
        self.mark()
    }
    fn quotes(
        &self,
        rows: &[Row<'_>],
        at: i64,
        price: fn(&Bar) -> i64,
        completed: bool,
    ) -> Result<Quotes> {
        let mut quotes = Quotes::new();
        for &(i, b, previous) in rows {
            let units = if completed { b.volume as u64 } else { previous };
            if units == 0 {
                continue;
            }
            let tick = i.tick.amount().checked_floor_ratio(Amount::from_paise(1))?;
            let p = i128::from(price(b));
            let grid = 10_000 * tick;
            let offset = i128::from(self.spread);
            let bid = (p * (10_000 - offset) / grid).max(1) * tick;
            let ask = ((p * (10_000 + offset) + grid - 1) / grid) * tick;
            let as_price = |v| -> Result<Price> {
                Ok(Price::try_from(Amount::from_paise(i64::try_from(v)?))?)
            };
            quotes.insert(
                i.key.clone(),
                Quote {
                    bid: as_price(bid)?,
                    ask: as_price(ask)?,
                    bid_units: units,
                    ask_units: units,
                    deeper_bids: vec![],
                    source: at,
                    receipt: at,
                },
            );
        }
        Ok(quotes)
    }
    fn finish(mut self, r: &Request, dates: &[NaiveDate]) -> Result<(Evidence, Vec<Fill>)> {
        self.close_day()?;
        let normal = ScenarioScore {
            net_pnl: self.book.cash.checked_sub(r.capital)?,
            max_drawdown_bps: i64::try_from(
                self.drawdown
                    .checked_mul(Amount::from_integer(10_000))?
                    .checked_floor_ratio(r.capital)?,
            )?,
            trades: self.trades.len() as u64,
            active_sessions: 0,
            failures: self.failures,
        };
        Ok((
            crate::evidence::intraday(r.capital, dates, self.trades, normal, 0)?,
            self.fills,
        ))
    }
}
