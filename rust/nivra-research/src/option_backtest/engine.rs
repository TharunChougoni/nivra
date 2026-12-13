//! One spread's run over one session at a time. The book is the options
//! sleeve's cash and its open lots; the clock is every minute with a bar.
use super::Policy;
use super::{
    DrawdownEpisode, Metrics, Result, STRIKES_NEAR, Settings, Spread, TICK_PAISE, Trade,
    YearMetrics, ceil_div,
};
use super::{exit_intent, exit_paise};
use chrono::{Datelike, NaiveDate};
use nivra_core::{
    book::SleeveId,
    decision::{
        ActionBook as PlannerBook, CONTRACT_REFUSALS, HeldLot, Intent, OptionScope, PlanSide,
        Proposer, Verdict,
    },
    execution::Instrument,
    finance::{Amount, CostClass, CostKind, CostOrder, CostStack, Money, Price, Side},
    market::{InstrumentKind, NiftyOptionMandate, OptionContract},
    quant::OptionKind,
    sleeve::HoldingRisk,
    spread::{SpreadModel, SpreadScale},
    time::{ExchangeDate, ist_minute},
};
use nivra_luau::luau::{
    LuauError,
    action::{
        ActionBook, ActionBudget, ActionChainRow, ActionCosts, ActionExitIntent, ActionHeld,
        ActionInstrument, ActionObservation, ActionOptionView, ActionOutput, ActionQuote,
        ActionSizing, ActionSpotBar, ActionVm, planner_actions,
    },
};
use nivra_store::market_archive::research_history::{HistoryOptionBar, OptionSessionData};
use std::collections::{BTreeMap, HashMap};

const MINUTE_MS: i64 = 60_000;
const UNDERLYING_KEY: &str = "NSE_INDEX|Nifty 50";

fn paise(value: i64) -> Amount {
    Amount::from_paise(value)
}

fn floor_paise(amount: Amount) -> Result<i64> {
    Ok(i64::try_from(amount.checked_floor_ratio(paise(1))?)?)
}

fn ceil_paise(amount: Amount) -> Result<i64> {
    let floor = floor_paise(amount)?;
    Ok(if paise(floor) < amount {
        floor + 1
    } else {
        floor
    })
}

fn units(count: u64) -> Amount {
    Amount::from_unsigned(count)
}

fn sell_order(turnover: Money) -> CostOrder {
    // Every lot is bought and sold in the same session.
    CostOrder {
        side: Side::Sell,
        class: CostClass::Option,
        intraday: turnover,
        delivery: Money::ZERO,
    }
}

/// One usable session of one expiry, indexed for the minute clock.
pub(super) struct Session {
    data: OptionSessionData,
    keys: Vec<String>,
    /// Each contract as the planner's option checks read it, by key.
    catalog: BTreeMap<String, OptionContract>,
    trading_day: ExchangeDate,
    /// Each contract's place on the strike ladder.
    ladder: Vec<i64>,
    strikes: Vec<i64>,
    /// Every minute with an option or index bar, in order, with the option
    /// bars of that minute and the count of index bars up to and including it.
    minutes: Vec<Minute>,
    spot_bars: Vec<ActionSpotBar>,
    days_to_expiry: i64,
}

struct Minute {
    at: i64,
    bars: std::ops::Range<usize>,
    /// Index bars through this minute; the last is this minute's when `spot`.
    spot_count: usize,
    spot: bool,
}

impl Session {
    /// `Err` names why the session cannot run.
    pub(super) fn new(data: OptionSessionData) -> std::result::Result<Self, &'static str> {
        if data.index_bars.is_empty() {
            return Err("index_bars_missing");
        }
        if data.bars.is_empty() || data.contracts.is_empty() {
            return Err("option_bars_missing");
        }
        if data.lot_size == 0 {
            return Err("lot_size_invalid");
        }
        let mut strikes: Vec<i64> = data.contracts.iter().map(|c| c.strike_paise).collect();
        strikes.sort_unstable();
        strikes.dedup();
        let ladder: Vec<i64> = data
            .contracts
            .iter()
            .map(|c| strikes.binary_search(&c.strike_paise).unwrap_or(0) as i64)
            .collect();
        let expiry = data.session.expiry.format("%Y%m%d");
        let keys: Vec<String> = data
            .contracts
            .iter()
            .map(|c| {
                let kind = match c.kind {
                    OptionKind::Call => "CE",
                    OptionKind::Put => "PE",
                };
                format!(
                    "NSE_FO|{}{expiry}{}{kind}",
                    data.underlying,
                    c.strike_paise / 100
                )
            })
            .collect();
        const INVALID: &str = "option_contracts_invalid";
        let expiry_day = ExchangeDate::from_date(data.session.expiry).map_err(|_| INVALID)?;
        let tick = Price::try_from(Amount::from_paise(TICK_PAISE)).map_err(|_| INVALID)?;
        let catalog = keys
            .iter()
            .zip(&data.contracts)
            .map(|(key, c)| {
                let (option, kind) = match c.kind {
                    OptionKind::Call => (InstrumentKind::Call, "CE"),
                    OptionKind::Put => (InstrumentKind::Put, "PE"),
                };
                let contract = OptionContract {
                    key: key.clone(),
                    symbol: format!("{} {} {kind}", data.underlying, c.strike_paise / 100),
                    underlying_key: UNDERLYING_KEY.into(),
                    underlying_symbol: data.underlying.clone(),
                    expiry: expiry_day,
                    strike: Price::try_from(Amount::from_paise(c.strike_paise))
                        .map_err(|_| INVALID)?,
                    option,
                    lot_size: u64::from(data.lot_size),
                    tick,
                    freeze_quantity: None,
                    weekly: true,
                };
                Ok((key.clone(), contract))
            })
            .collect::<std::result::Result<_, &'static str>>()?;
        let trading_day = ExchangeDate::from_date(data.session.session).map_err(|_| INVALID)?;
        let mut times: Vec<i64> = data
            .bars
            .iter()
            .map(|b| b.bar_ms)
            .chain(data.index_bars.iter().map(|b| b.bar_ms))
            .collect();
        times.sort_unstable();
        times.dedup();
        let (mut bar, mut spot) = (0, 0);
        let minutes: Vec<Minute> = times
            .into_iter()
            .map(|at| {
                let start = bar;
                while bar < data.bars.len() && data.bars[bar].bar_ms == at {
                    bar += 1;
                }
                let here = spot < data.index_bars.len() && data.index_bars[spot].bar_ms == at;
                spot += usize::from(here);
                Minute {
                    at,
                    bars: start..bar,
                    spot_count: spot,
                    spot: here,
                }
            })
            .collect();
        let spot_bars: Vec<ActionSpotBar> = data
            .index_bars
            .iter()
            .map(|b| ActionSpotBar {
                minute: ist_minute(b.bar_ms).into(),
                open_paise: b.open,
                high_paise: b.high,
                low_paise: b.low,
                close_paise: b.close,
            })
            .collect();
        let days_to_expiry = (data.session.expiry - data.session.session).num_days();
        Ok(Self {
            data,
            keys,
            catalog,
            trading_day,
            ladder,
            strikes,
            minutes,
            spot_bars,
            days_to_expiry,
        })
    }

    fn bar(&self, minute: &Minute, contract: usize) -> Option<&HistoryOptionBar> {
        let bars = &self.data.bars[minute.bars.clone()];
        bars.binary_search_by_key(&contract, |b| b.contract)
            .ok()
            .map(|i| &bars[i])
    }

    fn lot(&self) -> u64 {
        u64::from(self.data.lot_size)
    }

    pub(super) fn session_date(&self) -> NaiveDate {
        self.data.session.session
    }

    fn atm_at(&self, spot_count: usize) -> i64 {
        let idx = spot_count
            .saturating_sub(1)
            .min(self.spot_bars.len().saturating_sub(1));
        let spot = self.spot_bars[idx].close_paise;
        self.strikes
            .iter()
            .enumerate()
            .min_by_key(|(_, strike)| (*strike - spot).abs())
            .map_or(0, |(i, _)| i as i64)
    }

    fn strike_offset(&self, spot_count: usize, contract: usize) -> i64 {
        self.ladder[contract] - self.atm_at(spot_count)
    }
}

/// How one run prices buy/sell spread offsets: either a flat `Spread` or a
/// versioned recorded [`SpreadModel`] at `1x` or `2x` scale.
#[derive(Clone)]
pub(super) enum SpreadPricing {
    Flat(Spread),
    Model {
        model: Box<SpreadModel>,
        scale: SpreadScale,
    },
}

impl SpreadPricing {
    fn scale(&self) -> Option<SpreadScale> {
        match self {
            Self::Flat(_) => None,
            Self::Model { scale, .. } => Some(*scale),
        }
    }

    fn buy(&self, price_paise: i64, strike_offset: i64, dte: i64) -> i64 {
        match self {
            Self::Flat(spread) => spread.buy(price_paise),
            Self::Model { model, scale } => {
                let half_bps =
                    model.option_half_spread_bps(price_paise, strike_offset, dte, *scale);
                let offset = ((price_paise as f64) * half_bps / 10_000.0).ceil() as i64;
                let offset = offset.max(1);
                ceil_div(price_paise + offset, TICK_PAISE) * TICK_PAISE
            }
        }
    }

    fn sell(&self, price_paise: i64, strike_offset: i64, dte: i64) -> i64 {
        match self {
            Self::Flat(spread) => spread.sell(price_paise),
            Self::Model { model, scale } => {
                let half_bps =
                    model.option_half_spread_bps(price_paise, strike_offset, dte, *scale);
                let offset = ((price_paise as f64) * half_bps / 10_000.0).ceil() as i64;
                let offset = offset.max(1);
                ((price_paise - offset).div_euclid(TICK_PAISE) * TICK_PAISE).max(TICK_PAISE)
            }
        }
    }
}

/// The strategy in this process. A failed call drops its globals, as it ends
/// a paper worker, and the next call loads the script again.
pub(crate) struct Script {
    source: String,
    params_json: String,
    budget: ActionBudget,
    vm: Option<ActionVm>,
}

impl Script {
    pub(crate) fn new(source: &str, params_json: &str, budget: ActionBudget) -> Self {
        Self {
            source: source.to_owned(),
            params_json: params_json.to_owned(),
            budget,
            vm: None,
        }
    }

    pub(crate) fn call(
        &mut self,
        obs: &ActionObservation<'_>,
    ) -> std::result::Result<Vec<ActionOutput>, LuauError> {
        let mut vm = match self.vm.take() {
            Some(vm) => vm,
            None => ActionVm::load(&self.source, &self.params_json, self.budget)?,
        };
        let actions = vm.on_observation(obs)?;
        self.vm = Some(vm);
        Ok(actions)
    }
}

#[derive(Clone, Copy)]
struct Held {
    units: u64,
    entry_paise: i64,
    entry_ms: i64,
    /// Turnover plus the buy fee.
    cost: Amount,
    buy_fee: Amount,
    mark: i64,
    marked_at: i64,
    exit: ActionExitIntent,
}

/// One sale: when, at what price in paise, and why.
#[derive(Clone, Copy)]
struct Fill {
    at: i64,
    price: i64,
    reason: &'static str,
}

impl Fill {
    fn at(at: i64, price: i64, reason: &'static str) -> Self {
        Self { at, price, reason }
    }
}

/// What one strategy call was shown and decided on.
struct Called {
    shown: Vec<Instrument>,
    /// Each shown contract's bid, ask and depth.
    depth: BTreeMap<usize, (i64, i64, u64)>,
    equity: Amount,
    at_ms: i64,
    clock: u32,
}

struct PendingEntry {
    contract: usize,
    units: u64,
    max_price: i64,
    exit: ActionExitIntent,
    fill_at: i64,
}

/// Session-scoped book state.
struct Day {
    held: BTreeMap<usize, Held>,
    entries: Vec<PendingEntry>,
    /// Strategy sells waiting for the contract's next bar, with their units.
    exits: Vec<(usize, u64)>,
    entries_today: u64,
    last_exit_at_ms: Option<i64>,
    realised_today: Amount,
}

impl Default for Day {
    fn default() -> Self {
        Self {
            held: BTreeMap::new(),
            entries: Vec::new(),
            exits: Vec::new(),
            entries_today: 0,
            last_exit_at_ms: None,
            realised_today: Amount::ZERO,
        }
    }
}

/// What one lot bought at an ask needs in cash, and its round trip's fees in
/// basis points of the turnover.
#[derive(Clone, Copy)]
struct LotCost {
    lot_cash_paise: i64,
    fee_bps: f64,
}

/// `observe` prices every near strike's lot each minute, with the costs fixed
/// for the run and the cash fixed between fills, so each answer is kept.
#[derive(Default)]
struct LotCosts {
    by_ask: HashMap<(i64, u64), LotCost>,
    /// Lots affordable with `cash`; emptied when the cash changes.
    affordable: HashMap<(i64, u64), u64>,
    cash: Option<Amount>,
}

/// One spread's run across every session.
pub(super) struct Run {
    pricing: SpreadPricing,
    script: Script,
    costs: CostStack,
    lot_costs: LotCosts,
    capital: Amount,
    cash: Amount,
    peak: Amount,
    /// The session that set `peak`: the first session run while the peak is
    /// still the capital.
    peak_session: Option<NaiveDate>,
    /// The highest equity of the current year, starting at its opening equity.
    year_peak: Amount,
    /// The session being run.
    session: Option<NaiveDate>,
    metrics: Metrics,
}

/// `drawdown` in whole basis points of `peak`, rounded down.
fn drawdown_bps(drawdown: Amount, peak: Amount) -> Result<u64> {
    Ok(u64::try_from(
        drawdown
            .checked_mul(Amount::from_integer(10_000))?
            .checked_floor_ratio(peak)?,
    )?)
}

fn bump(map: &mut BTreeMap<String, u64>, code: &str) {
    *map.entry(code.to_owned()).or_default() += 1;
}

impl Run {
    pub(super) fn new(
        source: &str,
        params_json: &str,
        spread: Spread,
        pricing: SpreadPricing,
        settings: &Settings,
    ) -> Self {
        let capital = settings.policy.capital;
        let spread_scale = pricing.scale();
        Self {
            pricing,
            script: Script::new(source, params_json, settings.budget),
            costs: settings.policy.fees.clone(),
            lot_costs: LotCosts::default(),
            capital,
            cash: capital,
            peak: capital,
            peak_session: None,
            year_peak: capital,
            session: None,
            metrics: Metrics {
                spread,
                spread_scale,
                observations: 0,
                unaffordable_observations: 0,
                empty_chain_observations: 0,
                strategy_failures: BTreeMap::new(),
                buy_signals: 0,
                entries: 0,
                trades: 0,
                wins: 0,
                losses: 0,
                exits: BTreeMap::new(),
                affordability_rejections: 0,
                price_limit_rejections: 0,
                entry_rejections: BTreeMap::new(),
                ambiguous_bars: 0,
                starting_cash: capital,
                ending_cash: capital,
                gross_pnl: Amount::ZERO,
                fees: Amount::ZERO,
                net_pnl: Amount::ZERO,
                return_bps: 0,
                max_drawdown: Amount::ZERO,
                max_drawdown_bps: 0,
                yearly: Vec::new(),
                worst_drawdown: None,
                trade_log: Vec::new(),
            },
        }
    }

    pub(super) fn finish(mut self) -> Result<Metrics> {
        let m = &mut self.metrics;
        m.ending_cash = self.cash;
        m.net_pnl = self.cash.checked_sub(self.capital)?;
        m.return_bps = i64::try_from(
            m.net_pnl
                .checked_mul(Amount::from_integer(10_000))?
                .checked_floor_ratio(self.capital)?,
        )?;
        Ok(self.metrics)
    }

    /// A refusal only a wrong script causes is the strategy's failure; any
    /// other is the book's refusal of the action.
    fn reject(&mut self, code: &str) {
        if CONTRACT_REFUSALS.contains(&code) {
            bump(&mut self.metrics.strategy_failures, code);
            return;
        }
        bump(&mut self.metrics.entry_rejections, code);
        match code {
            "price_above_limit" => self.metrics.price_limit_rejections += 1,
            "sleeve_cash_insufficient"
            | "size_below_lot"
            | "size_below_min_order"
            | "sizing_policy_exceeded" => self.metrics.affordability_rejections += 1,
            _ => {}
        }
    }

    fn lot_cost(&mut self, ask: i64, lot: u64) -> Result<LotCost> {
        if let Some(&cost) = self.lot_costs.by_ask.get(&(ask, lot)) {
            return Ok(cost);
        }
        let turnover = Money::try_from(paise(ask).checked_mul(units(lot))?)?;
        let lot_cash = self.costs.cash_requirement(
            turnover,
            CostKind::delivery(CostClass::Option),
            false,
            0,
        )?;
        let round_trip = self.costs.cash_requirement(
            turnover,
            CostKind::delivery(CostClass::Option),
            true,
            2,
        )?;
        let turnover_value = turnover.amount().to_f64();
        let cost = LotCost {
            lot_cash_paise: ceil_paise(lot_cash.amount())?,
            fee_bps: (round_trip.amount().to_f64() - turnover_value) / turnover_value * 1e4,
        };
        self.lot_costs.by_ask.insert((ask, lot), cost);
        Ok(cost)
    }

    fn affordable_lots(&mut self, ask: i64, lot: u64) -> Result<u64> {
        let cache = &mut self.lot_costs;
        if cache.cash != Some(self.cash) {
            cache.affordable.clear();
            cache.cash = Some(self.cash);
        }
        if let Some(&lots) = cache.affordable.get(&(ask, lot)) {
            return Ok(lots);
        }
        let lots = self.costs.affordable_cash_lots(
            Price::try_from(paise(ask).checked_mul(units(lot))?)?,
            self.cash,
            i64::MAX,
            CostKind::delivery(CostClass::Option),
            false,
            0,
        )?;
        cache.affordable.insert((ask, lot), lots);
        Ok(lots)
    }

    fn equity(&self, day: &Day) -> Result<Amount> {
        day.held.values().try_fold(self.cash, |sum, h| {
            Ok(sum.checked_add(paise(h.mark).checked_mul(units(h.units))?)?)
        })
    }

    fn mark_drawdown(&mut self, day: &Day) -> Result<()> {
        let equity = self.equity(day)?;
        let session = self.session.ok_or("option_backtest_session_missing")?;
        if equity > self.peak {
            self.peak = equity;
            self.peak_session = Some(session);
        }
        let drawdown = self.peak.checked_sub(equity)?;
        if drawdown > self.metrics.max_drawdown {
            let drawdown_bps = drawdown_bps(drawdown, self.peak)?;
            self.metrics.max_drawdown = drawdown;
            self.metrics.max_drawdown_bps = drawdown_bps;
            self.metrics.worst_drawdown = Some(DrawdownEpisode {
                peak_session: self.peak_session.unwrap_or(session),
                trough_session: session,
                drawdown_bps,
            });
        }
        if equity > self.year_peak {
            self.year_peak = equity;
        }
        let year_drawdown = drawdown_bps(self.year_peak.checked_sub(equity)?, self.year_peak)?;
        let year = self.year()?;
        year.max_drawdown_bps = year.max_drawdown_bps.max(year_drawdown);
        Ok(())
    }

    fn year(&mut self) -> Result<&mut YearMetrics> {
        Ok(self
            .metrics
            .yearly
            .last_mut()
            .ok_or("option_backtest_session_missing")?)
    }

    /// Run one session. Nothing is held across sessions.
    pub(super) fn session(&mut self, s: &Session, policy: &Policy) -> Result<()> {
        let date = s.session_date();
        self.session = Some(date);
        // The capital is the first peak, held from the first session run.
        self.peak_session.get_or_insert(date);
        if self.metrics.yearly.last().map(|y| y.year) != Some(date.year()) {
            self.metrics.yearly.push(YearMetrics {
                year: date.year(),
                sessions: 0,
                trades: 0,
                wins: 0,
                losses: 0,
                net_pnl: Amount::ZERO,
                max_drawdown_bps: 0,
            });
            self.year_peak = self.cash;
        }
        self.year()?.sessions += 1;
        let mut day = Day::default();
        let start = i64::from(
            policy
                .slot
                .map_or(policy.session_start_minute, |s| s.entry_from),
        );
        let end = i64::from(
            policy
                .slot
                .map_or(policy.session_end_minute, |s| s.flatten_at),
        );
        for minute in &s.minutes {
            let clock = ist_minute(minute.at);
            self.fill_entries(s, minute, &mut day, policy, clock)?;
            self.protect(s, minute, &mut day, policy, clock)?;
            self.mark_drawdown(&day)?;
            let clock_i64 = i64::from(clock);
            if minute.spot && (start..end).contains(&clock_i64) {
                self.observe(s, minute, &mut day, policy, clock)?;
            }
        }
        for _ in day.entries.drain(..) {
            bump(&mut self.metrics.entry_rejections, "session_ended");
        }
        let held: Vec<_> = day.held.keys().copied().collect();
        let last = s.minutes.last().map_or(0, |m| m.at);
        let final_spot_count = s.spot_bars.len();
        for contract in held {
            let Held { mark, units, .. } = day.held[&contract];
            let offset = s.strike_offset(final_spot_count, contract);
            let price = self.pricing.sell(mark, offset, s.days_to_expiry);
            let fill = Fill::at(last, price, "session_close");
            self.exit(s, &mut day, contract, units, fill)?;
        }
        self.mark_drawdown(&day)
    }

    /// Fill the entries decided one minute ago at this minute's opens.
    fn fill_entries(
        &mut self,
        s: &Session,
        minute: &Minute,
        day: &mut Day,
        policy: &Policy,
        clock: u32,
    ) -> Result<()> {
        let due: Vec<_> = {
            let (due, later) = std::mem::take(&mut day.entries)
                .into_iter()
                .partition(|e| e.fill_at <= minute.at);
            day.entries = later;
            due
        };
        for entry in due {
            if let Some(slot) = policy.slot
                && !(slot.entry_from..slot.entry_until).contains(&clock)
            {
                self.reject("options_slot_closed");
                continue;
            }
            let Some(bar) = s
                .bar(minute, entry.contract)
                .filter(|_| entry.fill_at == minute.at)
            else {
                self.reject("quote_unavailable");
                continue;
            };
            let offset = s.strike_offset(minute.spot_count, entry.contract);
            let price = self.pricing.buy(bar.open, offset, s.days_to_expiry);
            if price > entry.max_price {
                self.reject("price_above_limit");
                continue;
            }
            let turnover = paise(price).checked_mul(units(entry.units))?;
            let fee = self
                .costs
                .charge(CostOrder::delivery(
                    Side::Buy,
                    CostClass::Option,
                    Money::try_from(turnover)?,
                ))?
                .amount();
            let cost = turnover.checked_add(fee)?;
            if cost > self.cash {
                self.reject("sleeve_cash_insufficient");
                continue;
            }
            self.cash = self.cash.checked_sub(cost)?;
            self.metrics.entries += 1;
            day.entries_today += 1;
            let held = day.held.entry(entry.contract).or_insert(Held {
                units: 0,
                entry_paise: price,
                entry_ms: minute.at,
                cost: Amount::ZERO,
                buy_fee: Amount::ZERO,
                mark: bar.close,
                marked_at: minute.at,
                exit: entry.exit,
            });
            held.units += entry.units;
            held.cost = held.cost.checked_add(cost)?;
            held.buy_fee = held.buy_fee.checked_add(fee)?;
            held.exit = entry.exit;
            held.entry_paise = ceil_paise(
                held.cost
                    .checked_sub(held.buy_fee)?
                    .checked_div(units(held.units))?,
            )?;
        }
        Ok(())
    }

    /// Strategy sells, then slot-end flattens, then time exits at the open,
    /// then the stop before the target inside the bar, then the mark.
    fn protect(
        &mut self,
        s: &Session,
        minute: &Minute,
        day: &mut Day,
        policy: &Policy,
        clock: u32,
    ) -> Result<()> {
        let slot_flatten = policy.slot.is_some_and(|slot| clock >= slot.flatten_at);
        let held: Vec<_> = day.held.keys().copied().collect();
        for contract in held {
            let Some(bar) = s.bar(minute, contract) else {
                continue;
            };
            let h = day.held[&contract];
            let offset = s.strike_offset(minute.spot_count, contract);
            let sell = |price| self.pricing.sell(price, offset, s.days_to_expiry);
            if let Some(i) = day.exits.iter().position(|&(c, _)| c == contract) {
                let (_, count) = day.exits.swap_remove(i);
                let fill = Fill::at(minute.at, sell(bar.open), "strategy_sell");
                self.exit(s, day, contract, count, fill)?;
                continue;
            }
            if slot_flatten {
                let fill = Fill::at(minute.at, sell(bar.open), "slot_end");
                self.exit(s, day, contract, h.units, fill)?;
                continue;
            }
            if h.exit.time_ms.is_some_and(|time| time <= minute.at) {
                let fill = Fill::at(minute.at, sell(bar.open), "time");
                self.exit(s, day, contract, h.units, fill)?;
                continue;
            }
            let stop = h.exit.stop_paise.filter(|&stop| bar.low <= stop);
            let target = h.exit.target_paise.filter(|&target| bar.high >= target);
            if let Some(stop) = stop {
                if target.is_some() {
                    self.metrics.ambiguous_bars += 1;
                }
                let fill = Fill::at(minute.at, sell(bar.open.min(stop)), "stop");
                self.exit(s, day, contract, h.units, fill)?;
            } else if let Some(target) = target {
                let fill = Fill::at(minute.at, sell(bar.open.max(target)), "target");
                self.exit(s, day, contract, h.units, fill)?;
            } else if let Some(h) = day.held.get_mut(&contract) {
                h.mark = bar.close;
                h.marked_at = minute.at;
            }
        }
        Ok(())
    }

    /// Sell `count` units of a held contract; a part sale takes its share
    /// of the lot's cost.
    fn exit(
        &mut self,
        s: &Session,
        day: &mut Day,
        contract: usize,
        count: u64,
        fill: Fill,
    ) -> Result<()> {
        let Fill { at, price, reason } = fill;
        let Some(held) = day.held.get_mut(&contract) else {
            return Ok(());
        };
        let count = count.min(held.units);
        let share = |amount: Amount| -> Result<Amount> {
            Ok(amount
                .checked_mul(units(count))?
                .checked_div(units(held.units))?)
        };
        let (cost, buy_fee) = (share(held.cost)?, share(held.buy_fee)?);
        held.units -= count;
        held.cost = held.cost.checked_sub(cost)?;
        held.buy_fee = held.buy_fee.checked_sub(buy_fee)?;
        let h = *held;
        if h.units == 0 {
            day.held.remove(&contract);
            day.exits.retain(|&(c, _)| c != contract);
        }
        let proceeds = paise(price).checked_mul(units(count))?;
        let fee = self
            .costs
            .charge(sell_order(Money::try_from(proceeds)?))?
            .amount();
        self.cash = self.cash.checked_add(proceeds)?.checked_sub(fee)?;
        let net = proceeds.checked_sub(fee)?.checked_sub(cost)?;
        let fees = fee.checked_add(buy_fee)?;
        let year = self.year()?;
        year.trades += 1;
        year.net_pnl = year.net_pnl.checked_add(net)?;
        if net > Amount::ZERO {
            year.wins += 1;
        } else {
            year.losses += 1;
        }
        let m = &mut self.metrics;
        m.trades += 1;
        if net > Amount::ZERO {
            m.wins += 1;
        } else {
            m.losses += 1;
        }
        *m.exits.entry(reason).or_default() += 1;
        m.fees = m.fees.checked_add(fees)?;
        m.gross_pnl = m.gross_pnl.checked_add(net.checked_add(fees)?)?;
        day.last_exit_at_ms = Some(at);
        day.realised_today = day.realised_today.checked_add(net)?;
        m.trade_log.push(Trade {
            session: s.session_date(),
            expiry: s.data.session.expiry,
            instrument_key: s.keys[contract].clone(),
            lot_size: s.data.lot_size,
            units: count,
            entry_ms: h.entry_ms,
            entry_paise: h.entry_paise,
            exit_ms: at,
            exit_paise: price,
            exit_reason: reason,
            fees,
            net_pnl: net,
        });
        Ok(())
    }

    fn observe(
        &mut self,
        s: &Session,
        minute: &Minute,
        day: &mut Day,
        policy: &Policy,
        clock: u32,
    ) -> Result<()> {
        // The last instant of the minute: live, that bar is still forming and
        // spot is its latest tick, so the minute's own bar is the forming bar.
        let at_ms = minute.at + MINUTE_MS - 1;
        let spot = s.spot_bars[minute.spot_count - 1].close_paise;
        let atm = s
            .strikes
            .iter()
            .enumerate()
            .min_by_key(|(_, strike)| (*strike - spot).abs())
            .map_or(0, |(i, _)| i as i64);
        let lot = s.lot();
        let mut rows = Vec::new();
        let mut quotes = Vec::new();
        let mut depth = BTreeMap::new();
        for (contract, c) in s.data.contracts.iter().enumerate() {
            let offset = s.ladder[contract] - atm;
            let held = day.held.contains_key(&contract);
            if offset.abs() > STRIKES_NEAR && !held {
                continue;
            }
            let Some(bar) = s.bar(minute, contract) else {
                continue;
            };
            let (bid, ask) = (
                self.pricing.sell(bar.close, offset, s.days_to_expiry),
                self.pricing.buy(bar.close, offset, s.days_to_expiry),
            );
            let volume = u64::try_from(bar.volume).unwrap_or(0);
            let key = s.keys[contract].as_str();
            quotes.push((
                key,
                ActionQuote {
                    bid_paise: Some(bid),
                    ask_paise: Some(ask),
                    last_paise: None,
                    bid_units: volume,
                    ask_units: volume,
                    at_ms,
                },
            ));
            depth.insert(contract, (bid, ask, volume));
            if offset.abs() > STRIKES_NEAR {
                continue;
            }
            let LotCost {
                lot_cash_paise,
                fee_bps,
            } = self.lot_cost(ask, lot)?;
            let affordable_lots = self.affordable_lots(ask, lot)?;
            let mid = (bid + ask) as f64 / 2.0;
            rows.push(ActionChainRow {
                instrument_key: key,
                option: c.kind,
                strike_paise: c.strike_paise,
                offset,
                lot_size: lot,
                bid_paise: bid,
                ask_paise: ask,
                spread_ticks: ((ask - bid) / TICK_PAISE) as u64,
                depth_lots: volume / lot,
                quote_age_ms: 0,
                open_interest: bar.oi.and_then(|oi| u64::try_from(oi).ok()),
                lot_cash_paise,
                affordable_lots,
                round_trip_cost_bps: ((fee_bps + (ask - bid) as f64 / mid * 1e4) * 100.0).round()
                    / 100.0,
            });
        }
        let kind_order = |kind: OptionKind| matches!(kind, OptionKind::Put);
        rows.sort_by_key(|row| (row.offset, kind_order(row.option)));
        self.metrics.observations += 1;
        if rows.is_empty() {
            self.metrics.empty_chain_observations += 1;
        } else if rows.iter().all(|row| row.affordable_lots == 0) {
            self.metrics.unaffordable_observations += 1;
        }
        let equity = self.equity(day)?;
        let drawdown_bps = if equity < self.capital {
            u64::try_from(
                self.capital
                    .checked_sub(equity)?
                    .checked_mul(Amount::from_integer(10_000))?
                    .checked_floor_ratio(self.capital)?,
            )?
        } else {
            0
        };
        let sizing = &policy.sizing;
        let instruments = quotes
            .iter()
            .map(|(key, _)| ActionInstrument {
                key,
                tick_paise: TICK_PAISE,
                lot_size: lot,
            })
            .collect();
        let positions = day
            .held
            .iter()
            .map(|(&contract, h)| {
                (
                    s.keys[contract].as_str(),
                    ActionHeld {
                        units: h.units,
                        entry_paise: h.entry_paise,
                        mark_paise: h.mark,
                        marked_at_ms: h.marked_at,
                        exit_intent: h.exit,
                    },
                )
            })
            .collect();
        let costs = &self.costs;
        let bps = |rate: Money| rate.amount().to_f64();
        let obs = ActionObservation {
            at_ms,
            prospects: Vec::new(),
            quotes,
            positions,
            instruments,
            book: ActionBook {
                sleeve: SleeveId::Options,
                equity_paise: floor_paise(equity)?,
                cash_paise: floor_paise(self.cash)?,
                open_positions: day.held.len() as u64,
                max_positions: sizing.max_positions.into(),
                realised_today_paise: floor_paise(day.realised_today)?,
                drawdown_bps,
            },
            options: Some(ActionOptionView {
                underlying_key: UNDERLYING_KEY,
                spot_paise: spot,
                spot_age_ms: 0,
                expiry: s.data.session.expiry.to_string(),
                days_to_expiry: s.days_to_expiry,
                expiry_day: s.days_to_expiry == 0,
                atm_strike_paise: s.strikes[atm as usize],
                open_minute: i64::from(policy.session_start_minute),
                entries_today: day.entries_today,
                last_exit_at_ms: day.last_exit_at_ms,
                spot_bars: s.spot_bars[..minute.spot_count].to_vec(),
                rows,
            }),
            sizing: ActionSizing {
                risk_per_trade_bps: sizing.risk_per_trade_bps.into(),
                max_position_bps: sizing.max_position_bps.into(),
                max_positions: sizing.max_positions.into(),
            },
            costs: ActionCosts {
                slippage_bps: bps(costs.slippage_bps),
                brokerage_bps: bps(costs.brokerage_bps),
                exchange_bps: bps(costs.exchange_bps),
                sebi_bps: bps(costs.sebi_bps),
                stamp_duty_buy_bps: bps(costs.stamp_duty_buy_bps),
                gst_bps: bps(costs.gst_bps),
                buy_bps: 0.0,
                sell_bps: 0.0,
            },
        };
        let outputs = match self.script.call(&obs) {
            Ok(actions) => actions,
            Err(error) => {
                bump(&mut self.metrics.strategy_failures, error.code.as_str());
                return Ok(());
            }
        };
        let shown: Vec<Instrument> = depth
            .keys()
            .map(|&contract| {
                let c = &s.catalog[&s.keys[contract]];
                Instrument {
                    key: c.key.clone(),
                    symbol: c.symbol.clone(),
                    series: "FO".into(),
                    tick: c.tick,
                    etf: false,
                }
            })
            .collect();
        self.act(
            s,
            day,
            policy,
            outputs,
            Called {
                shown,
                depth,
                equity,
                at_ms,
                clock,
            },
        )
    }

    /// Judge one call's actions with the live planner's checks, then queue
    /// each accepted one for the contract's next bar.
    fn act(
        &mut self,
        s: &Session,
        day: &mut Day,
        policy: &Policy,
        outputs: Vec<ActionOutput>,
        called: Called,
    ) -> Result<()> {
        let Called {
            shown,
            depth,
            equity,
            at_ms,
            clock,
        } = called;
        self.metrics.buy_signals += outputs
            .iter()
            .filter(|action| action.side.as_str() == "buy")
            .count() as u64;
        let intents = match planner_actions(outputs, &shown) {
            Ok(values) => values.into_iter().map(Intent::from).collect(),
            Err(code) => {
                bump(&mut self.metrics.strategy_failures, code);
                return Ok(());
            }
        };
        let by_key: BTreeMap<&str, usize> = depth
            .keys()
            .map(|&contract| (s.keys[contract].as_str(), contract))
            .collect();
        let book = PlannerBook {
            sleeve: SleeveId::Options,
            cash: self.cash,
            equity,
            // The backtest keeps no daily loss latch, so no room caps a buy.
            loss_room: None,
            sizing: Ok(&policy.sizing),
            fees: Some(self.costs.clone()),
            options: Some(OptionScope {
                session: s.trading_day,
                mandate: NiftyOptionMandate {
                    underlying_key: UNDERLYING_KEY,
                    underlying_symbol: &s.data.underlying,
                },
                contracts: &s.catalog,
            }),
            recorded: BTreeMap::new(),
            held: day
                .held
                .iter()
                .map(|(&contract, h)| {
                    let lot = HeldLot {
                        sleeve: SleeveId::Options,
                        product: SleeveId::Options.entry_product(),
                        risk: HoldingRisk {
                            units: h.units,
                            cost: h.cost,
                        },
                        exit: exit_intent(h.exit)?,
                        exiting: false,
                    };
                    Ok((s.keys[contract].clone(), lot))
                })
                .collect::<Result<_>>()?,
        };
        let verdicts = book.check(intents, &shown, at_ms, Proposer::Strategy, &|key| {
            by_key.get(key).map(|contract| depth[contract].2)
        });
        for Verdict {
            action,
            units,
            reason,
            ..
        } in verdicts
        {
            let Some(action) = action else {
                self.reject(&reason);
                continue;
            };
            let contract = by_key[action.instrument_key.as_str()];
            let held = day.held.get(&contract).map(|h| h.exit);
            let exit = held
                .map(exit_intent)
                .transpose()?
                .unwrap_or_default()
                .merged(&action.exit_intent);
            match action.side {
                PlanSide::Buy => {
                    if let Some(slot) = policy.slot
                        && !(slot.entry_from..slot.entry_until).contains(&clock)
                    {
                        self.reject("options_slot_closed");
                        continue;
                    }
                    let max_price = action.max_price.ok_or("option_backtest_max_price")?;
                    day.entries.push(PendingEntry {
                        contract,
                        units,
                        max_price: floor_paise(max_price.amount())?,
                        exit: exit_paise(&exit)?,
                        fill_at: at_ms + 1,
                    });
                }
                PlanSide::Sell => day.exits.push((contract, units)),
                PlanSide::ReviseExit => {
                    if let Some(h) = day.held.get_mut(&contract) {
                        h.exit = exit_paise(&exit)?;
                    }
                }
            }
        }
        Ok(())
    }
}
