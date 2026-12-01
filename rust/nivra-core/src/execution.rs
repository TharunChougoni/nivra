//! Shared dated simulation engine for paper and chronological replay.
//! No data acquisition, storage, credentials, models or orders.
use crate::finance::{Amount, FeeArithmetic, FeeSchedule, Money, Price, Side};
use crate::market::{MAX_FINANCIAL_AGE_MS, OptionCatalog, Segment};
use crate::sleeve::{Allocation, Sleeve, SleevePolicies};
use chrono::{DateTime, FixedOffset, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Instrument {
    pub key: String,
    pub symbol: String,
    pub series: String,
    pub tick: Price,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub bid: Price,
    pub ask: Price,
    pub bid_units: u64,
    pub ask_units: u64,
    pub source: i64,
    pub receipt: i64,
}
impl Quote {
    pub fn fresh(&self, now: i64, limit: i64) -> bool {
        now.checked_sub(self.source)
            .is_some_and(|age| (0..=limit).contains(&age))
            && now
                .checked_sub(self.receipt)
                .is_some_and(|age| (0..=limit).contains(&age))
    }
}
pub(crate) fn local(now: i64) -> Result<DateTime<FixedOffset>> {
    Ok(DateTime::<Utc>::from_timestamp_millis(now)
        .ok_or("simulation_clock_range")?
        .with_timezone(&FixedOffset::east_opt(19800).ok_or("simulation_offset")?))
}
/// Runtime policy only; never serialized into financial or scanner state.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionSettings {
    pub history_sample_interval_ms: i64,
    pub history_max_samples: usize,
    pub legacy_entry_cutoff_minute: u32,
    pub legacy_liquidation_minute: u32,
    pub legacy_stop_multiplier: Amount,
    pub legacy_target_multiplier: Amount,
    pub session_start_minute: u32,
    pub session_end_minute: u32,
    /// Absent keeps the historical execute/liquidate behaviour byte-for-byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_policy: Option<ExitPolicy>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitMode {
    #[default]
    Review,
    Execute,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HaltMode {
    #[default]
    Freeze,
    Liquidate,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExitPolicy {
    pub target: ExitMode,
    pub time: ExitMode,
    pub stop: ExitMode,
    pub stop_backstop_bps: Option<u32>,
    pub on_halt: HaltMode,
}
impl Default for ExitPolicy {
    fn default() -> Self {
        Self {
            target: ExitMode::Review,
            time: ExitMode::Review,
            stop: ExitMode::Execute,
            stop_backstop_bps: None,
            on_halt: HaltMode::Freeze,
        }
    }
}
impl ExitPolicy {
    pub fn validate(&self) -> Result<()> {
        if self
            .stop_backstop_bps
            .is_some_and(|n| !(1..=10_000).contains(&n))
        {
            return Err("invalid_exit_policy".into());
        }
        Ok(())
    }
}
/// Default NSE cash session close (15:30 local), in minutes after midnight.
pub const DEFAULT_SESSION_END_MINUTE: u32 = 930;
impl Default for ExecutionSettings {
    fn default() -> Self {
        Self {
            history_sample_interval_ms: 30_000,
            history_max_samples: 20,
            legacy_entry_cutoff_minute: 915,
            legacy_liquidation_minute: 915,
            legacy_stop_multiplier: a("0.98"),
            legacy_target_multiplier: a("1.02"),
            session_start_minute: 555,
            session_end_minute: DEFAULT_SESSION_END_MINUTE,
            exit_policy: None,
        }
    }
}
impl ExecutionSettings {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
    pub fn validate(&self) -> Result<()> {
        if self.history_max_samples == 0
            || self.history_sample_interval_ms < 1
            || self.session_start_minute >= self.session_end_minute
            || self.session_end_minute > 1440
            || self.legacy_entry_cutoff_minute >= 1440
            || self.legacy_liquidation_minute >= 1440
            || self.legacy_stop_multiplier <= Amount::ZERO
            || self.legacy_target_multiplier <= Amount::ZERO
        {
            return Err("invalid_execution_settings".into());
        }
        if let Some(policy) = &self.exit_policy {
            policy.validate()?;
        }
        Ok(())
    }
}
/// Minutes elapsed since the configured session open. The open minute comes
/// from `ExecutionSettings.session_start_minute`; there is no compiled constant.
pub fn minutes_since_open(receipt: i64, session_start_minute: u32) -> Option<f64> {
    let t = local(receipt).ok()?;
    let elapsed = t.num_seconds_from_midnight() as f64 / 60.0
        + t.nanosecond() as f64 / 60_000_000_000.0
        - f64::from(session_start_minute);
    (elapsed >= 0.0).then_some(elapsed)
}

pub fn session_vwap(row: &serde_json::Value) -> Option<f64> {
    row["average_price"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 0.0)
}

pub fn book_level(row: &serde_json::Value, side: &str) -> (Option<f64>, Option<u64>) {
    let level = &row["depth"][side][0];
    match (level["price"].as_f64(), level["quantity"].as_u64()) {
        (Some(price), Some(qty)) if price.is_finite() && price > 0.0 && qty > 0 => {
            (Some(price), Some(qty))
        }
        _ => (None, None),
    }
}

pub(crate) fn minute(now: i64) -> Result<u32> {
    let t = local(now)?;
    Ok(t.hour() * 60 + t.minute())
}
pub fn number(v: &serde_json::Value) -> Result<Amount> {
    if !v.is_number() {
        return Err("number_missing".into());
    }
    Ok(Amount::parse(&v.to_string())?)
}
// Keep the ledger/schema identity: v0.4.2 changes only authorized risk thresholds.
pub const POLICY: &str = "wide_cash_momentum_v1_20261016";
pub fn a(s: &str) -> Amount {
    Amount::parse(s).expect("fixed decimal")
}
/// Display cost basis rounded upward to 1e-8 rupees; cash always uses exact fills.
fn combined_entry(old_units: u64, old: Price, units: u64, price: Price) -> Result<(u64, Price)> {
    let total = old_units
        .checked_add(units)
        .ok_or("position_units_overflow")?;
    let cost = old
        .amount()
        .checked_mul(Amount::from_unsigned(old_units))?
        .checked_add(price.amount().checked_mul(Amount::from_unsigned(units))?)?;
    let increment = a("0.00000001");
    let divisor = increment.checked_mul(Amount::from_unsigned(total))?;
    let steps = cost.checked_floor_ratio(divisor)?;
    let mut average = increment.checked_mul(Amount::from_integer(i64::try_from(steps)?))?;
    if average.checked_mul(Amount::from_unsigned(total))? < cost {
        average = average.checked_add(increment)?;
    }
    Ok((total, Price::try_from(average)?))
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct ExitIntent {
    pub target: Option<Price>,
    pub stop: Option<Price>,
    /// Absolute epoch milliseconds.
    pub time: Option<i64>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Position {
    pub instrument: Instrument,
    pub units: u64,
    pub entry: Price,
    pub mark: Price,
    pub marked_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_intent: Option<ExitIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// Run that opened the position. Exit revisions and add-ons preserve it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy_origin: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Fill {
    pub at: i64,
    pub instrument: Instrument,
    pub units: u64,
    pub buy: bool,
    pub price: Price,
    pub fee: Amount,
    /// Original executable ask (buy) or bid (sell).
    pub expected_price: Price,
    /// Adverse signed bps, including tick rounding, rounded to eight decimal places.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slippage_bps: Option<Amount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// Exact policy used for this fill.
    pub costs: FeeArithmetic,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Portfolio {
    #[serde(skip)]
    pub settings: ExecutionSettings,
    /// Runtime-only per-segment fee lookup. Absent means the legacy single
    /// cash `costs` policy; never serialized, so persisted cash books are
    /// byte-identical.
    #[serde(skip)]
    pub fee_schedule: Option<FeeSchedule>,
    /// Runtime-only bounded option catalog for admission, fills and expiry.
    /// Never serialized into the cash book.
    #[serde(skip)]
    pub options: Option<OptionCatalog>,
    /// Runtime-only per-sleeve sizing policy from the paper config.
    #[serde(skip)]
    pub sizing: Option<SleevePolicies>,
    pub policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub costs: Option<FeeArithmetic>,
    #[serde(default)]
    pub model_led: bool,
    pub cash: Amount,
    /// Append-only allocation ledger; each sleeve's cash derives from it.
    pub allocations: Vec<Allocation>,
    pub high_water: Amount,
    pub halted: bool,
    pub stopped: bool,
    pub closed: bool,
    pub positions: BTreeMap<String, Position>,
    pub fills: Vec<Fill>,
    pub health: String,
    /// Set by `protect` for target/time/stop review events. Not financial state.
    #[serde(skip)]
    pub exit_reviews: Vec<ExitReview>,
    #[serde(skip)]
    pub exit_review_at: BTreeMap<String, i64>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitReview {
    pub instrument_key: String,
    pub reason: String,
    pub at_ms: i64,
}
impl Portfolio {
    pub fn new() -> Self {
        Self::with_capital(a("5000"))
    }
    /// A book whose whole capital is the cash-equity sleeve.
    pub fn with_capital(capital: Amount) -> Self {
        Self::with_allocations(vec![Allocation {
            at_ms: 0,
            sleeve: Sleeve::Cash,
            amount: capital,
            reason: "initial".into(),
        }])
    }
    /// A fresh book funded by `allocations`; cash is their sum.
    pub fn with_allocations(allocations: Vec<Allocation>) -> Self {
        let capital = allocations
            .iter()
            .try_fold(Amount::ZERO, |sum, a| sum.checked_add(a.amount))
            .unwrap_or(Amount::ZERO);
        Self {
            settings: ExecutionSettings::default(),
            fee_schedule: None,
            options: None,
            sizing: None,
            policy: POLICY.into(),
            costs: None,
            model_led: false,
            cash: capital,
            allocations,
            high_water: capital,
            halted: false,
            stopped: false,
            closed: false,
            positions: BTreeMap::new(),
            fills: vec![],
            health: "waiting".into(),
            exit_reviews: vec![],
            exit_review_at: BTreeMap::new(),
        }
    }
    pub fn phase(&self) -> crate::book_phase::BookPhase {
        crate::book_phase::BookPhase::from_flags(self.stopped, self.halted, self.closed)
    }
    /// FIFO net realised P&L per fill. Buy fees belong to their lot; partial
    /// allocations round to 1e-8 INR and the final exit consumes the residual.
    /// Reporting errors/unknown opening lots produce None, never a trading error.
    pub fn realised_net_pnl(&self) -> Vec<Option<Amount>> {
        use std::collections::VecDeque;
        let mut lots = BTreeMap::<String, VecDeque<(u64, Amount)>>::new();
        let mut unknown = std::collections::BTreeSet::new();
        self.fills
            .iter()
            .map(|f| {
                if unknown.contains(&f.instrument.key) {
                    return None;
                }
                let result = (|| -> Result<Option<Amount>> {
                    let n = f
                        .price
                        .amount()
                        .checked_mul(Amount::from_unsigned(f.units))?;
                    let queue = lots.entry(f.instrument.key.clone()).or_default();
                    if f.buy {
                        queue.push_back((f.units, n.checked_add(f.fee)?));
                        return Ok(None);
                    }
                    let mut remaining = f.units;
                    let mut cost = Amount::ZERO;
                    while remaining > 0 {
                        let (units, basis) = queue.front_mut().ok_or("unknown_opening_lot")?;
                        let taken = remaining.min(*units);
                        let allocated = if taken == *units {
                            *basis
                        } else {
                            let basis: rust_decimal::Decimal = basis.to_string().parse()?;
                            let value = basis
                                .checked_mul(taken.into())
                                .and_then(|v| v.checked_div((*units).into()))
                                .ok_or("pnl_range")?
                                .round_dp(8);
                            Amount::parse(&value.to_string())?
                        };
                        cost = cost.checked_add(allocated)?;
                        *basis = basis.checked_sub(allocated)?;
                        *units -= taken;
                        remaining -= taken;
                        if *units == 0 {
                            queue.pop_front();
                        }
                    }
                    Ok(Some(n.checked_sub(f.fee)?.checked_sub(cost)?))
                })();
                match result {
                    Ok(value) => value,
                    Err(_) => {
                        unknown.insert(f.instrument.key.clone());
                        None
                    }
                }
            })
            .collect()
    }
    /// Total book capital: the sum of the allocation ledger.
    pub fn allocation(&self) -> Result<Amount> {
        if self.allocations.is_empty() || self.allocations.iter().any(|a| a.amount <= Amount::ZERO)
        {
            return Err("invalid_allocation".into());
        }
        self.allocations
            .iter()
            .try_fold(Amount::ZERO, |sum, a| Ok(sum.checked_add(a.amount)?))
    }
    pub fn sleeve_allocation(&self, sleeve: Sleeve) -> Result<Amount> {
        self.allocations
            .iter()
            .filter(|a| a.sleeve == sleeve)
            .try_fold(Amount::ZERO, |sum, a| Ok(sum.checked_add(a.amount)?))
    }
    /// The sleeve's allocation plus its sells, minus its buys and all their fees.
    pub fn sleeve_cash(&self, sleeve: Sleeve) -> Result<Amount> {
        self.fills
            .iter()
            .filter(|f| Sleeve::of_key(&f.instrument.key) == sleeve)
            .try_fold(self.sleeve_allocation(sleeve)?, |cash, f| {
                let n = f
                    .price
                    .amount()
                    .checked_mul(Amount::from_unsigned(f.units))?;
                Ok(if f.buy {
                    cash.checked_sub(n.checked_add(f.fee)?)?
                } else {
                    cash.checked_add(n.checked_sub(f.fee)?)?
                })
            })
    }
    /// Sleeve cash plus the marks of the sleeve's positions.
    pub fn sleeve_equity(&self, sleeve: Sleeve) -> Result<Amount> {
        self.positions
            .values()
            .filter(|p| Sleeve::of_key(&p.instrument.key) == sleeve)
            .try_fold(self.sleeve_cash(sleeve)?, |v, p| {
                Ok(v.checked_add(
                    p.mark
                        .amount()
                        .checked_mul(Amount::from_unsigned(p.units))?,
                )?)
            })
    }
    pub fn sleeve_positions(&self, sleeve: Sleeve) -> usize {
        self.positions
            .keys()
            .filter(|key| Sleeve::of_key(key) == sleeve)
            .count()
    }
    /// Every sleeve's capital, cash, marked equity and P&L, for reports.
    pub fn sleeve_views(&self) -> Result<Vec<crate::sleeve::SleeveView>> {
        Sleeve::ALL
            .into_iter()
            .map(|sleeve| {
                let capital = self.sleeve_allocation(sleeve)?;
                let equity = self.sleeve_equity(sleeve)?;
                Ok(crate::sleeve::SleeveView {
                    sleeve,
                    capital,
                    cash: self.sleeve_cash(sleeve)?,
                    equity,
                    pnl: equity.checked_sub(capital)?,
                    open_positions: self.sleeve_positions(sleeve),
                })
            })
            .collect()
    }
    /// Exact fee policy for one instrument key. A runtime per-segment schedule
    /// selects `paper_costs` for `NSE_EQ` and the configured `NSE_FO` entry for
    /// options; absent a schedule the legacy single cash policy is used.
    pub fn fee_policy(&self, key: &str) -> Result<FeeArithmetic> {
        if let Some(schedule) = &self.fee_schedule {
            return match Segment::from_key(key) {
                Some(Segment::NseEq) => Ok(schedule.cash().clone()),
                Some(segment) => schedule
                    .for_segment(segment)
                    .cloned()
                    .ok_or_else(|| "paper_fee_schedule_missing".into()),
                None => Err("paper_fee_segment_unknown".into()),
            };
        }
        self.costs
            .clone()
            .ok_or_else(|| "paper_costs_required".into())
    }

    /// Runtime option contract for a key, when this book can trade options.
    pub fn option_contract(&self, key: &str) -> Option<&crate::market::OptionContract> {
        self.options
            .as_ref()
            .and_then(|catalog| catalog.contract(key))
    }

    pub fn reconcile(&self) -> Result<()> {
        if let Some(costs) = &self.costs {
            costs.validate()?;
        }
        if let Some(schedule) = &self.fee_schedule {
            schedule.validate()?;
        }
        if self.policy != POLICY {
            return Err("portfolio_policy_or_bounds".into());
        }
        let mut cash = self.allocation()?;
        let mut sleeves = BTreeMap::new();
        for sleeve in Sleeve::ALL {
            sleeves.insert(sleeve, self.sleeve_allocation(sleeve)?);
        }
        let mut held = BTreeMap::<String, (u64, Price, Instrument)>::new();
        for f in &self.fills {
            let sleeve = sleeves
                .get_mut(&Sleeve::of_key(&f.instrument.key))
                .ok_or("fill_sleeve_unknown")?;
            if f.units == 0 {
                return Err("zero_fill".into());
            }
            let n = f
                .price
                .amount()
                .checked_mul(Amount::from_unsigned(f.units))?;
            f.costs.validate()?;
            let expected_fee = f
                .costs
                .charge(
                    if f.buy { Side::Buy } else { Side::Sell },
                    Money::try_from(n)?,
                )?
                .amount();
            if f.fee != expected_fee {
                return Err("fee_reconciliation".into());
            }
            if f.buy {
                let (units, entry) =
                    if let Some((units, entry, instrument)) = held.get(&f.instrument.key) {
                        if instrument != &f.instrument {
                            return Err("buy_identity_changed".into());
                        }
                        combined_entry(*units, *entry, f.units, f.price)?
                    } else {
                        (f.units, f.price)
                    };
                held.insert(
                    f.instrument.key.clone(),
                    (units, entry, f.instrument.clone()),
                );
                cash = cash.checked_sub(n.checked_add(f.fee)?)?;
                *sleeve = sleeve.checked_sub(n.checked_add(f.fee)?)?;
                if cash < Amount::ZERO {
                    return Err("cash_overdrawn".into());
                }
                // A protective sell may cost more than it returns; only a buy
                // may never spend past its own sleeve.
                if *sleeve < Amount::ZERO {
                    return Err("sleeve_cash_overdrawn".into());
                }
            } else {
                let old = held
                    .remove(&f.instrument.key)
                    .ok_or("sell_without_position")?;
                if old.0 < f.units || old.2 != f.instrument {
                    return Err("sell_identity_or_units".into());
                }
                if old.0 > f.units {
                    held.insert(f.instrument.key.clone(), (old.0 - f.units, old.1, old.2));
                }
                cash = cash.checked_add(n.checked_sub(f.fee)?)?;
                *sleeve = sleeve.checked_add(n.checked_sub(f.fee)?)?;
            }
        }
        let split = sleeves
            .values()
            .try_fold(Amount::ZERO, |sum, v| sum.checked_add(*v))?;
        if cash != self.cash
            || cash < Amount::ZERO
            || split != cash
            || held.len() != self.positions.len()
        {
            return Err("cash_reconciliation".into());
        }
        for (key, p) in &self.positions {
            if held.get(key) != Some(&(p.units, p.entry, p.instrument.clone())) {
                return Err("position_reconciliation".into());
            }
        }
        Ok(())
    }
    /// For a book written before position origins were persisted, recover
    /// the decision on the buy that opened the current lot.
    pub fn opening_decision(&self, key: &str) -> Option<&str> {
        let mut units = self.positions.get(key)?.units;
        for fill in self.fills.iter().rev().filter(|f| f.instrument.key == key) {
            units = if fill.buy {
                units.checked_sub(fill.units)?
            } else {
                units.checked_add(fill.units)?
            };
            if units == 0 {
                return fill.decision_id.as_deref();
            }
        }
        None
    }

    pub fn equity(&self) -> Result<Amount> {
        self.positions.values().try_fold(self.cash, |v, p| {
            Ok(v.checked_add(
                p.mark
                    .amount()
                    .checked_mul(Amount::from_unsigned(p.units))?,
            )?)
        })
    }
    pub fn exposure(&self) -> Result<Amount> {
        self.positions.values().try_fold(Amount::ZERO, |v, p| {
            Ok(v.checked_add(
                p.entry
                    .amount()
                    .checked_mul(Amount::from_unsigned(p.units))?,
            )?)
        })
    }
    pub fn execution_with_costs(
        raw: Price,
        tick: Price,
        buy: bool,
        costs: &FeeArithmetic,
    ) -> Result<Price> {
        costs.validate()?;
        let rate = costs.slippage_bps.amount().checked_mul(a("0.0001"))?;
        let factor = if buy {
            a("1").checked_add(rate)?
        } else {
            a("1").checked_sub(rate)?
        };
        let value = raw.amount().checked_mul(factor)?;
        let count = value.checked_floor_ratio(tick.amount())?;
        let mut rounded = tick
            .amount()
            .checked_mul(Amount::from_integer(i64::try_from(count)?))?;
        if buy && rounded < value {
            rounded = rounded.checked_add(tick.amount())?;
        }
        Ok(Price::try_from(rounded)?)
    }
    fn fill(&mut self, now: i64, i: &Instrument, q: &Quote, buy: bool, units: u64) -> Result<()> {
        let expected_price = if buy { q.ask } else { q.bid };
        let policy = self.fee_policy(&i.key)?;
        let price = Self::execution_with_costs(expected_price, i.tick, buy, &policy)?;
        let slippage_bps = (|| -> Result<Amount> {
            // Reporting only: never feed rounded attribution back into cash or fills.
            let difference = if buy {
                price.amount().checked_sub(expected_price.amount())?
            } else {
                expected_price.amount().checked_sub(price.amount())?
            };
            let numerator: rust_decimal::Decimal = difference.to_string().parse()?;
            let denominator: rust_decimal::Decimal = expected_price.amount().to_string().parse()?;
            let slippage = numerator
                .checked_mul(rust_decimal::Decimal::from(10000))
                .and_then(|v| v.checked_div(denominator))
                .ok_or("slippage_attribution_range")?
                .round_dp(8);
            Ok(Amount::parse(&slippage.to_string())?)
        })()
        .ok();
        let n = price.amount().checked_mul(Amount::from_unsigned(units))?;
        let fee = policy
            .charge(
                if buy { Side::Buy } else { Side::Sell },
                Money::try_from(n)?,
            )?
            .amount();
        self.cash = if buy {
            self.cash.checked_sub(n.checked_add(fee)?)?
        } else {
            self.cash.checked_add(n.checked_sub(fee)?)?
        };
        if buy {
            let (units, price, exit_intent, decision_id, strategy_origin) =
                if let Some(p) = self.positions.get(&i.key) {
                    if p.instrument != *i {
                        return Err("buy_identity_changed".into());
                    }
                    let (units, price) = combined_entry(p.units, p.entry, units, price)?;
                    (
                        units,
                        price,
                        p.exit_intent.clone(),
                        p.decision_id.clone(),
                        p.strategy_origin.clone(),
                    )
                } else {
                    (units, price, None, None, None)
                };
            self.positions.insert(
                i.key.clone(),
                Position {
                    instrument: i.clone(),
                    units,
                    entry: price,
                    mark: q.bid,
                    marked_at: q.source.min(q.receipt),
                    exit_intent,
                    decision_id,
                    strategy_origin,
                },
            );
        } else {
            if let Some(p) = self.positions.get_mut(&i.key) {
                p.units -= units;
                if p.units == 0 {
                    self.positions.remove(&i.key);
                }
            }
        }
        self.fills.push(Fill {
            at: now,
            instrument: i.clone(),
            units,
            buy,
            price,
            fee,
            expected_price,
            slippage_bps,
            // Record the exact policy charged (cash or per-segment F&O), so
            // reconciliation re-derives the same fee for option fills too.
            costs: policy,
            decision_id: None,
        });
        Ok(())
    }
    pub fn protect(&mut self, now: i64, quotes: &BTreeMap<String, Quote>) -> Result<()> {
        if self.stopped || self.closed {
            return Ok(());
        }
        self.exit_reviews.clear();
        for (key, p) in &mut self.positions {
            if let Some(q) = quotes
                .get(key)
                .filter(|q| q.fresh(now, MAX_FINANCIAL_AGE_MS))
            {
                p.mark = q.bid;
                p.marked_at = q.source.min(q.receipt);
            }
        }
        let equity = self.equity()?;
        self.high_water = self.high_water.max(equity);
        let positions = self.positions.clone();
        let policy = self.settings.exit_policy.clone();
        for (key, p) in positions {
            let Some(q) = quotes
                .get(&key)
                .filter(|q| q.fresh(now, MAX_FINANCIAL_AGE_MS))
            else {
                self.health = "held_quote_stale_entries_blocked".into();
                continue;
            };
            let target_hit = p
                .exit_intent
                .as_ref()
                .and_then(|intent| intent.target)
                .is_some_and(|target| q.bid >= target);
            let stop_hit = p
                .exit_intent
                .as_ref()
                .and_then(|intent| intent.stop)
                .is_some_and(|stop| q.bid <= stop);
            let time_hit = p
                .exit_intent
                .as_ref()
                .and_then(|intent| intent.time)
                .is_some_and(|time| now >= time);
            let backstop_hit = policy.as_ref().and_then(|policy| {
                let applies = policy.stop == ExitMode::Review
                    || p.exit_intent
                        .as_ref()
                        .and_then(|intent| intent.stop)
                        .is_none();
                let bps = policy.stop_backstop_bps.filter(|_| applies)?;
                let factor = Amount::from_integer(10_000_i64.checked_sub(i64::from(bps))?)
                    .checked_div(Amount::from_integer(10_000))
                    .ok()?;
                let floor = p.entry.amount().checked_mul(factor).ok()?;
                Some(q.bid.amount() <= floor)
            });
            let execute = if let Some(policy) = &policy {
                if self.halted {
                    match policy.on_halt {
                        HaltMode::Liquidate => true,
                        HaltMode::Freeze => {
                            (policy.stop == ExitMode::Execute && stop_hit)
                                || backstop_hit.unwrap_or(false)
                        }
                    }
                } else {
                    (policy.stop == ExitMode::Execute && stop_hit)
                        || backstop_hit.unwrap_or(false)
                        || (policy.target == ExitMode::Execute && target_hit)
                        || (policy.time == ExitMode::Execute && time_hit)
                }
            } else {
                self.halted
                    || if self.model_led {
                        target_hit || stop_hit || time_hit
                    } else {
                        minute(now)? >= self.settings.legacy_liquidation_minute
                            || q.bid.amount()
                                <= p.entry
                                    .amount()
                                    .checked_mul(self.settings.legacy_stop_multiplier)?
                            || q.bid.amount()
                                >= p.entry
                                    .amount()
                                    .checked_mul(self.settings.legacy_target_multiplier)?
                    }
            };
            if execute {
                if q.bid_units >= p.units {
                    self.fill(now, &p.instrument, q, false, p.units)?;
                    self.fills.last_mut().expect("fill").decision_id = p.decision_id;
                    continue;
                }
                self.health = "held_exit_depth_insufficient".into();
            }
            if let Some(policy) = &policy
                && !self.halted
            {
                let mut reasons = Vec::new();
                if policy.target == ExitMode::Review && target_hit {
                    reasons.push("target_reached");
                }
                if policy.time == ExitMode::Review && time_hit {
                    reasons.push("time_reached");
                }
                if policy.stop == ExitMode::Review && stop_hit {
                    reasons.push("stop_reached");
                }
                for reason in reasons {
                    let stamp = format!("{key}:{reason}");
                    if now.saturating_sub(
                        self.exit_review_at.get(&stamp).copied().unwrap_or(i64::MIN),
                    ) >= 60_000
                    {
                        self.exit_reviews.push(ExitReview {
                            instrument_key: key.clone(),
                            reason: reason.into(),
                            at_ms: now,
                        });
                        self.exit_review_at.insert(stamp, now);
                    }
                }
            }
        }
        Ok(())
    }
    /// Update a held position's exit intent without trading.
    pub fn revise_exit(
        &mut self,
        i: &Instrument,
        intent: &ExitIntent,
        decision: &str,
    ) -> Result<bool> {
        if self.stopped || self.closed || self.halted {
            return Ok(false);
        }
        let Some(position) = self.positions.get_mut(&i.key) else {
            return Ok(false);
        };
        if position.instrument != *i
            || intent
                .target
                .zip(intent.stop)
                .is_some_and(|(target, stop)| target <= stop)
            || intent.time.is_some_and(|time| time <= 0)
            || [intent.target, intent.stop]
                .into_iter()
                .flatten()
                .any(|price| {
                    !price
                        .amount()
                        .is_multiple_of(i.tick.amount())
                        .unwrap_or(false)
                })
        {
            return Ok(false);
        }
        position.exit_intent = Some(intent.clone());
        position.decision_id = Some(decision.into());
        Ok(true)
    }
    /// Deterministic execution gate; caller commits under its ledger lock.
    /// `Ok(Err(refused))` is a refusal that left the book untouched.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_plan(
        &mut self,
        now: i64,
        i: &Instrument,
        q: &Quote,
        buy: bool,
        units: u64,
        max_price: Price,
        exit: ExitIntent,
        decision: &str,
    ) -> Result<std::result::Result<(), Refused>> {
        use Refusal::*;
        let refuse = |reason, facts| Ok(Err(Refused { reason, facts }));
        let units_only = RefusalFacts {
            units: Some(units),
            ..RefusalFacts::default()
        };
        if self.stopped || self.closed {
            return refuse(BookStoppedOrClosed, RefusalFacts::default());
        }
        if buy && self.halted {
            return refuse(Halted, RefusalFacts::default());
        }
        if let Some(time) = exit.time.filter(|time| buy && *time <= now) {
            let facts = RefusalFacts {
                exit_time_ms: Some(time),
                ..RefusalFacts::default()
            };
            return refuse(ExitTimePassed, facts);
        }
        if units == 0 {
            return refuse(ZeroUnits, units_only);
        }
        if !q.fresh(now, MAX_FINANCIAL_AGE_MS) {
            let facts = RefusalFacts {
                quote_age_ms: Some(now.saturating_sub(q.source)),
                receipt_age_ms: Some(now.saturating_sub(q.receipt)),
                max_age_ms: Some(MAX_FINANCIAL_AGE_MS),
                ..RefusalFacts::default()
            };
            return refuse(StaleQuote, facts);
        }
        if q.ask < q.bid {
            let facts = RefusalFacts {
                bid: Some(q.bid.amount().to_string()),
                ask: Some(q.ask.amount().to_string()),
                ..RefusalFacts::default()
            };
            return refuse(CrossedQuote, facts);
        }
        let at_minute = minute(now)?;
        if !(self.settings.session_start_minute..self.settings.session_end_minute)
            .contains(&at_minute)
        {
            let facts = RefusalFacts {
                minute: Some(at_minute),
                session_start_minute: Some(self.settings.session_start_minute),
                session_end_minute: Some(self.settings.session_end_minute),
                ..RefusalFacts::default()
            };
            return refuse(OutsideSession, facts);
        }
        // Option execution gate: a bounded catalog contract must exist, units
        // must be a lot multiple, and no order may hold past expiry. Unknown
        // NSE_FO keys are never treated as cash.
        if Segment::from_key(&i.key) == Some(Segment::NseFo) {
            let Some(catalog) = self.options.as_ref() else {
                return refuse(OptionContractInvalid, units_only);
            };
            let Some(contract) = catalog.contract(&i.key) else {
                return refuse(OptionContractInvalid, units_only);
            };
            if !units.is_multiple_of(contract.lot_size)
                || (buy && contract.expiry <= catalog.session)
                || (!buy && contract.expiry < catalog.session)
            {
                let facts = RefusalFacts {
                    lot_size: Some(contract.lot_size),
                    ..units_only
                };
                return refuse(OptionContractInvalid, facts);
            }
        }
        let policy = self.fee_policy(&i.key)?;
        let price =
            Self::execution_with_costs(if buy { q.ask } else { q.bid }, i.tick, buy, &policy)?;
        if buy {
            if price > max_price {
                let facts = RefusalFacts {
                    ask: Some(q.ask.amount().to_string()),
                    price_with_costs: Some(price.amount().to_string()),
                    max_price: Some(max_price.amount().to_string()),
                    ..RefusalFacts::default()
                };
                return refuse(PriceAboveMax, facts);
            }
            if self
                .positions
                .get(&i.key)
                .is_some_and(|p| p.instrument != *i)
            {
                return refuse(InstrumentMismatch, RefusalFacts::default());
            }
            if units > q.ask_units {
                let facts = RefusalFacts {
                    depth_units: Some(q.ask_units),
                    ..units_only
                };
                return refuse(InsufficientDepth, facts);
            }
            let sleeve_cash = self.sleeve_cash(Sleeve::of_key(&i.key))?;
            let affordable = self.size_with_costs(i, q, sleeve_cash)?;
            if units > affordable {
                let facts = RefusalFacts {
                    affordable_units: Some(affordable),
                    price_with_costs: Some(price.amount().to_string()),
                    cash: Some(sleeve_cash.to_string()),
                    ..units_only
                };
                return refuse(InsufficientCash, facts);
            }
            if let Some(stale) = self
                .positions
                .values()
                .find(|p| now < p.marked_at || now - p.marked_at > MAX_FINANCIAL_AGE_MS)
            {
                let facts = RefusalFacts {
                    mark_age_ms: Some(now.saturating_sub(stale.marked_at)),
                    max_age_ms: Some(MAX_FINANCIAL_AGE_MS),
                    ..RefusalFacts::default()
                };
                return refuse(StalePositionMark, facts);
            }
        } else {
            if units > q.bid_units {
                let facts = RefusalFacts {
                    depth_units: Some(q.bid_units),
                    ..units_only
                };
                return refuse(InsufficientDepth, facts);
            }
            if !self
                .positions
                .get(&i.key)
                .is_some_and(|p| p.instrument == *i && units <= p.units)
            {
                let facts = RefusalFacts {
                    held_units: Some(self.positions.get(&i.key).map_or(0, |p| p.units)),
                    ..units_only
                };
                return refuse(NoHeldUnits, facts);
            }
            let notional = price.amount().checked_mul(Amount::from_unsigned(units))?;
            let charge = policy
                .charge(Side::Sell, Money::try_from(notional)?)?
                .amount();
            let sleeve_cash = self.sleeve_cash(Sleeve::of_key(&i.key))?;
            if sleeve_cash.checked_add(notional)?.checked_sub(charge)? < Amount::ZERO {
                let facts = RefusalFacts {
                    cash: Some(sleeve_cash.to_string()),
                    ..units_only
                };
                return refuse(SellCashNegative, facts);
            }
        }
        let mut next = self.clone();
        next.fill(now, i, q, buy, units)?;
        next.model_led = true;
        next.fills.last_mut().expect("fill").decision_id = Some(decision.into());
        if buy && let Some(p) = next.positions.get_mut(&i.key) {
            if exit != ExitIntent::default() || p.exit_intent.is_none() {
                p.exit_intent = Some(exit);
            }
            p.decision_id = Some(decision.into());
        }
        next.reconcile()?;
        *self = next;
        Ok(Ok(()))
    }
    fn size_with_costs(&self, i: &Instrument, q: &Quote, budget: Amount) -> Result<u64> {
        let policy = self.fee_policy(&i.key)?;
        let price = Self::execution_with_costs(q.ask, i.tick, true, &policy)?;
        Ok(policy.affordable_cash_lots(price, budget, i64::try_from(q.ask_units)?, false, 0)?)
    }
    pub fn enter(&mut self, now: i64, i: &Instrument, q: &Quote) -> Result<bool> {
        if self.halted
            || self.stopped
            || self.closed
            || minute(now)? >= self.settings.legacy_entry_cutoff_minute
            || self.positions.contains_key(&i.key)
            || q.ask < q.bid
            || !q.fresh(now, MAX_FINANCIAL_AGE_MS)
            || self
                .positions
                .values()
                .any(|p| now - p.marked_at > MAX_FINANCIAL_AGE_MS || now < p.marked_at)
        {
            return Ok(false);
        }
        let budget = self.sleeve_cash(Sleeve::of_key(&i.key))?;
        let units = self.size_with_costs(i, q, budget)?;
        if units == 0 {
            return Ok(false);
        }
        self.fill(now, i, q, true, units)?;
        Ok(true)
    }
}
/// Why `Book::execute_plan` declined an order. The code is stable and is
/// stored beside the plan verdict; it never carries quotes or model text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    BookStoppedOrClosed,
    Halted,
    ExitTimePassed,
    ZeroUnits,
    StaleQuote,
    CrossedQuote,
    OutsideSession,
    OptionContractInvalid,
    PriceAboveMax,
    InstrumentMismatch,
    InsufficientDepth,
    InsufficientCash,
    StalePositionMark,
    NoHeldUnits,
    SellCashNegative,
}
impl Refusal {
    pub fn code(self) -> &'static str {
        self.words().0
    }
    /// The reason in plain words, as the decision brief states it.
    pub fn plain(self) -> &'static str {
        self.words().1
    }
    fn words(self) -> (&'static str, &'static str) {
        match self {
            Self::BookStoppedOrClosed => {
                ("book_stopped_or_closed", "the book was stopped or closed")
            }
            Self::Halted => ("halted", "the book is halted, so no new buys"),
            Self::ExitTimePassed => (
                "exit_time_passed",
                "the planned exit time had already passed",
            ),
            Self::ZeroUnits => ("zero_units", "the order had zero units"),
            Self::StaleQuote => (
                "stale_quote",
                "the quote was older than the freshness bound",
            ),
            Self::CrossedQuote => ("crossed_quote", "the quote was crossed (ask below bid)"),
            Self::OutsideSession => ("outside_session", "the time was outside the trading window"),
            Self::OptionContractInvalid => (
                "option_contract_invalid",
                "the option contract, lot size or expiry did not allow it",
            ),
            Self::PriceAboveMax => (
                "price_above_max",
                "the ask with costs was above the plan's max price",
            ),
            Self::InstrumentMismatch => (
                "instrument_mismatch",
                "the held position is a different instrument revision",
            ),
            Self::InsufficientDepth => ("insufficient_depth", "the quote showed too few units"),
            Self::InsufficientCash => (
                "insufficient_cash",
                "the sleeve's cash after costs could not pay for the units",
            ),
            Self::StalePositionMark => (
                "stale_position_mark",
                "a held position's mark was older than the freshness bound",
            ),
            Self::NoHeldUnits => (
                "no_held_units",
                "the book did not hold that many units to sell",
            ),
            Self::SellCashNegative => (
                "sell_cash_negative",
                "the sell's costs would leave cash negative",
            ),
        }
    }
}
/// A refusal with the facts its check used: ages, prices, units and cash as
/// numbers only. No quote payload, credential or model text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub reason: Refusal,
    pub facts: RefusalFacts,
}
impl Refused {
    pub fn code(&self) -> &'static str {
        self.reason.code()
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_age_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_age_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark_age_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_with_costs: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_price: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth_units: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affordable_units: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_units: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minute: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_start_minute: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_end_minute: Option<u32>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Sample {
    /// Average volume from validated prepared daily sessions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_daily_volume: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avg_daily_volume_sessions: Option<u32>,
    /// Optional REST OHLC references for shadow regime diagnostics only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regime_references: Option<(i64, Price, Price)>,
    /// Screening-only connection activity; never an executable quote receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_activity: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_kind: Option<String>,
    /// Latest validated executable touch from REST or the full market feed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<Quote>,
    /// Open interest from the same REST read as `executable`, for F&O keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_interest: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_for_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_fields: Option<MarketFields>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_fields_receipt: Option<i64>,
    #[serde(skip)]
    pub intraday: Option<crate::intraday::Features>,
    /// Restored screening metadata; original receipt remains authoritative.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub metadata_preloaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
    pub history: Vec<Price>,
    pub last: i64,
    pub seen: i64,
    pub reason: String,
}
impl Sample {
    pub fn observe_intraday(&mut self, features: crate::intraday::Features) {
        let clock = features.clock;
        if !clock.same_session(clock.receipt)
            || clock.source <= 0
            || clock.source > clock.receipt
            || self.intraday.as_ref().is_some_and(|old| {
                clock.source < old.clock.source || clock.receipt <= old.clock.receipt
            })
        {
            return;
        }
        self.executable.clone_from(&features.touch);
        self.intraday = Some(features);
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Scanner {
    #[serde(skip)]
    pub settings: ExecutionSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screens: Option<ScreenPolicy>,
    pub samples: BTreeMap<String, Sample>,
    pub cursor: usize,
    pub ranking: Vec<(Amount, String, i64)>,
}
impl Scanner {
    pub fn observe(
        &mut self,
        now: i64,
        i: &Instrument,
        q: &Quote,
        row: &serde_json::Value,
    ) -> Result<()> {
        let sample = self.samples.entry(i.key.clone()).or_default();
        sample.seen = q.receipt;
        sample.reason = "warming".into();
        if !q.fresh(now, MAX_FINANCIAL_AGE_MS) {
            sample.reason = "stale".into();
            return Ok(());
        }
        let fields = MarketFields::from_row(row)?;
        self.observe_fields(now, i, q, &fields)
    }
    pub fn observe_fields(
        &mut self,
        now: i64,
        i: &Instrument,
        q: &Quote,
        fields: &MarketFields,
    ) -> Result<()> {
        let s = self.samples.entry(i.key.clone()).or_default();
        s.scan_activity = None;
        s.seen = q.receipt;
        if s.price_kind.as_deref() != Some("bid") {
            s.price_kind = Some("bid".into());
        }
        s.current = Some(q.bid);
        s.source = Some(q.source);
        s.fresh_for_ms = Some(MAX_FINANCIAL_AGE_MS);
        s.metadata_preloaded = false;
        s.market_fields = Some(fields.clone());
        s.market_fields_receipt = Some(q.receipt);
        s.observe_intraday(crate::intraday::Features::reduce(
            crate::intraday::Receipt::from_fields(
                crate::intraday::Clock {
                    source: q.source,
                    receipt: q.receipt,
                },
                fields,
                Some(q.clone()),
            ),
        ));
        replace_text(&mut s.reason, "warming");
        if !q.fresh(now, MAX_FINANCIAL_AGE_MS) {
            replace_text(&mut s.reason, "stale");
            return Ok(());
        }
        let reason = self
            .screens
            .as_ref()
            .unwrap_or(&ScreenPolicy::default())
            .reason(q.bid.amount(), fields)?;
        replace_text(&mut s.reason, reason);
        self.ranking.retain(|(_, key, _)| key != &i.key);
        if now - s.last < self.settings.history_sample_interval_ms {
            return Ok(());
        }
        s.last = now;
        s.history.push(q.bid);
        if s.history.len() > self.settings.history_max_samples {
            s.history.remove(0);
        }
        Ok(())
    }
}

/// Overwrite `text` in its own buffer; a per-quote scan state allocates nothing.
fn replace_text(text: &mut String, value: &str) {
    if text != value {
        text.clear();
        text.push_str(value);
    }
}

impl Default for Portfolio {
    fn default() -> Self {
        Self::new()
    }
}
impl Portfolio {
    /// Identical clock/data boundary for paper and historical adapters.
    pub fn apply_at(
        &mut self,
        session: NaiveDate,
        now: i64,
        quotes: &BTreeMap<String, Quote>,
        entries: &[Instrument],
    ) -> Result<()> {
        // Commit the in-memory result only after reconciliation; adapters own durability.
        let mut next = self.clone();
        if local(now)?.date_naive() == session
            && (self.settings.session_start_minute..self.settings.session_end_minute)
                .contains(&minute(now)?)
        {
            next.health = "scanning".into();
            next.protect(now, quotes)?;
            for instrument in entries {
                if let Some(quote) = quotes.get(&instrument.key) {
                    next.enter(now, instrument, quote)?;
                }
            }
        }
        next.reconcile()?;
        *self = next;
        Ok(())
    }
}

impl Scanner {
    pub fn ranked(
        &mut self,
        now: i64,
        portfolio: &Portfolio,
        universe: &[Instrument],
    ) -> Vec<Instrument> {
        self.ranking.retain(|(_, _, at)| {
            now.checked_sub(*at)
                .is_some_and(|age| (0..=60000).contains(&age))
        });
        self.ranking
            .sort_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
        self.ranking
            .iter()
            .filter(|(_, key, _)| !portfolio.positions.contains_key(key))
            .take(5)
            .filter_map(|(_, key, _)| universe.iter().find(|i| &i.key == key).cloned())
            .collect()
    }
}

/// Prospect screens only. Held-position protection never uses these gates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScreenPolicy {
    pub min_price: Amount,
    pub min_traded_value: Amount,
    pub min_circuit_distance_bps: Amount,
}
impl Default for ScreenPolicy {
    fn default() -> Self {
        Self {
            min_price: Amount::ZERO,
            min_traded_value: Amount::ZERO,
            min_circuit_distance_bps: Amount::ZERO,
        }
    }
}
impl ScreenPolicy {
    pub fn recommended() -> Self {
        Self {
            min_price: a("10"),
            min_traded_value: a("1000000"),
            min_circuit_distance_bps: a("100"),
        }
    }
    pub fn validate(&self) -> Result<()> {
        if self.min_price < Amount::ZERO
            || self.min_traded_value < Amount::ZERO
            || self.min_circuit_distance_bps < Amount::ZERO
            || self.min_circuit_distance_bps >= a("10000")
        {
            return Err("invalid_screen_policy".into());
        }
        Ok(())
    }
    pub fn reason(&self, price: Amount, fields: &MarketFields) -> Result<&'static str> {
        self.validate()?;
        if price < self.min_price {
            return Ok("below_min_price");
        }
        if fields.volume == 0
            || price.checked_mul(Amount::from_unsigned(fields.volume))? < self.min_traded_value
        {
            return Ok("below_min_traded_value");
        }
        if fields.lower_circuit_limit <= Amount::ZERO
            || fields.upper_circuit_limit <= fields.lower_circuit_limit
        {
            return Ok("invalid_circuit_limits");
        }
        let distance = price.checked_mul(self.min_circuit_distance_bps)?;
        if price <= fields.lower_circuit_limit
            || price
                .checked_sub(fields.lower_circuit_limit)?
                .checked_mul(a("10000"))?
                < distance
        {
            return Ok("near_lower_circuit");
        }
        if price >= fields.upper_circuit_limit
            || fields
                .upper_circuit_limit
                .checked_sub(price)?
                .checked_mul(a("10000"))?
                < distance
        {
            return Ok("near_upper_circuit");
        }
        Ok("eligible_no_signal")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketFields {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_vwap: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_bid: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_bid_qty: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_ask: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_ask_qty: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_buy_quantity: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_sell_quantity: Option<u64>,
    pub lower_circuit_limit: Amount,
    pub upper_circuit_limit: Amount,
    pub volume: u64,
}
impl MarketFields {
    pub fn from_row(row: &serde_json::Value) -> Result<Self> {
        use crate::intraday::json_quantity;
        let (best_bid, best_bid_qty) = book_level(row, "buy");
        let (best_ask, best_ask_qty) = book_level(row, "sell");
        Ok(Self {
            session_vwap: session_vwap(row),
            best_bid,
            best_bid_qty,
            best_ask,
            best_ask_qty,
            total_buy_quantity: json_quantity(&row["total_buy_quantity"]),
            total_sell_quantity: json_quantity(&row["total_sell_quantity"]),
            lower_circuit_limit: number(&row["lower_circuit_limit"])?,
            upper_circuit_limit: number(&row["upper_circuit_limit"])?,
            volume: json_quantity(&row["volume"]).ok_or("volume_missing")?,
        })
    }
}
impl Scanner {
    pub fn market_allows_with_policy(
        now: i64,
        instrument: &Instrument,
        quote: &Quote,
        row: &serde_json::Value,
        policy: &ScreenPolicy,
    ) -> bool {
        let mut check = Self {
            screens: Some(policy.clone()),
            ..Self::default()
        };
        check.observe(now, instrument, quote, row).is_ok()
            && check
                .samples
                .get(&instrument.key)
                .is_some_and(|sample| sample.reason == "eligible_no_signal")
    }
    /// Record a failed observation without moving the last successful receipt.
    #[allow(clippy::too_many_arguments)] // Distinct source/receipt clocks and screening-only fields; never executable depth.
    pub fn observe_price(
        &mut self,
        now: i64,
        key: &str,
        price: Price,
        source: i64,
        receipt: i64,
        stale_ms: i64,
        fields: Option<&MarketFields>,
    ) -> Result<()> {
        let s = self.samples.entry(key.to_owned()).or_default();
        s.scan_activity = None;
        s.seen = receipt;
        s.price_kind = Some("last_price".into());
        s.current = Some(price);
        s.source = Some(source);
        s.fresh_for_ms = Some(stale_ms);
        s.reason = if ![source, receipt].into_iter().all(|at| {
            now.checked_sub(at)
                .is_some_and(|age| (0..=stale_ms).contains(&age))
        }) {
            "stale"
        } else if let Some(fields) = fields {
            self.screens
                .as_ref()
                .unwrap_or(&ScreenPolicy::default())
                .reason(price.amount(), fields)?
        } else {
            "missing_market_fields"
        }
        .into();
        if s.reason == "stale" {
            return Ok(());
        }
        if now - s.last >= self.settings.history_sample_interval_ms || s.history.is_empty() {
            s.last = now;
            s.history.push(price);
            if s.history.len() > self.settings.history_max_samples {
                s.history.remove(0);
            }
        }
        Ok(())
    }
    pub fn missing(&mut self, key: &str, reason: &str) {
        let sample = self.samples.entry(key.to_owned()).or_default();
        sample.reason = reason.into();
        self.ranking.retain(|(_, k, _)| k != key);
    }
    pub fn market_allows_fields(
        now: i64,
        instrument: &Instrument,
        quote: &Quote,
        fields: &MarketFields,
    ) -> bool {
        let mut check = Self::default();
        check.observe_fields(now, instrument, quote, fields).is_ok()
            && check
                .samples
                .get(&instrument.key)
                .is_some_and(|s| s.reason == "eligible_no_signal")
    }
}

#[cfg(test)]
mod execution_settings_tests {
    use super::*;
    #[test]
    fn defaults_and_state_bytes_preserve_original_policy() {
        let mut settings: ExecutionSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, ExecutionSettings::default());
        assert_eq!(
            (
                settings.history_sample_interval_ms,
                settings.history_max_samples
            ),
            (30_000, 20)
        );
        assert_eq!(
            (
                settings.legacy_entry_cutoff_minute,
                settings.legacy_liquidation_minute
            ),
            (915, 915)
        );
        assert_eq!(
            (
                settings.legacy_stop_multiplier,
                settings.legacy_target_multiplier
            ),
            (a("0.98"), a("1.02"))
        );
        assert_eq!(
            (settings.session_start_minute, settings.session_end_minute),
            (555, 930)
        );
        // Minutes since open follow the configured session start, not a
        // leftover compiled 555 constant.
        let open = 1_792_122_300_000_i64; // 2026-10-16T09:15:00+05:30
        assert_eq!(minutes_since_open(open, 555), Some(0.0));
        assert_eq!(minutes_since_open(open + 60_000, 555), Some(1.0));
        assert_eq!(minutes_since_open(open, 600), None);
        assert_eq!(minutes_since_open(open + 45 * 60_000, 600), Some(0.0));
        assert_eq!(minutes_since_open(open - 1, 555), None);
        settings.validate().unwrap();
        settings.session_start_minute = 930;
        assert!(settings.validate().is_err());
        settings.session_start_minute = 931;
        assert!(settings.validate().is_err());
        settings.session_start_minute = 555;
        settings.history_max_samples = 0;
        assert!(settings.validate().is_err());
        settings.history_max_samples = 1;
        settings.validate().unwrap();
        let mut portfolio = Portfolio::new();
        let bytes = serde_json::to_vec(&portfolio).unwrap();
        portfolio.settings = settings.clone();
        assert_eq!(serde_json::to_vec(&portfolio).unwrap(), bytes);
        let mut scanner = Scanner::default();
        let bytes = serde_json::to_vec(&scanner).unwrap();
        scanner.settings = settings;
        assert_eq!(serde_json::to_vec(&scanner).unwrap(), bytes);

        // Model-owned exits: a review target does not sell; a stop still does;
        // a halt freezes instead of liquidating. Absent policy keeps the old sell.
        let now = 1_700_000_000_000_i64;
        let instrument = Instrument {
            key: "NSE_EQ|A".into(),
            symbol: "A".into(),
            series: "EQ".into(),
            tick: Price::try_from(a("0.05")).unwrap(),
        };
        let quote = |bid: &str| Quote {
            bid: Price::try_from(a(bid)).unwrap(),
            ask: Price::try_from(a(bid)).unwrap(),
            bid_units: 10,
            ask_units: 10,
            source: now,
            receipt: now,
        };
        let mut held = Portfolio::new();
        held.model_led = true;
        held.costs = Some(
            serde_json::from_str(include_str!(
                "../../../fixtures/test-legacy-paper-costs.json"
            ))
            .unwrap(),
        );
        held.positions.insert(
            instrument.key.clone(),
            Position {
                instrument: instrument.clone(),
                units: 1,
                entry: Price::try_from(a("100")).unwrap(),
                mark: Price::try_from(a("100")).unwrap(),
                marked_at: now,
                exit_intent: Some(ExitIntent {
                    target: Some(Price::try_from(a("110")).unwrap()),
                    stop: Some(Price::try_from(a("90")).unwrap()),
                    time: None,
                }),
                decision_id: Some("d1".into()),
                strategy_origin: None,
            },
        );
        let quotes = BTreeMap::from([(instrument.key.clone(), quote("120"))]);
        held.settings.exit_policy = Some(ExitPolicy::default());
        held.protect(now, &quotes).unwrap();
        assert_eq!(held.positions.len(), 1, "review target must not sell");
        assert_eq!(held.exit_reviews[0].reason, "target_reached");
        held.halted = true;
        held.protect(now, &quotes).unwrap();
        assert_eq!(held.positions.len(), 1, "freeze keeps the target unsold");
        held.halted = false;
        held.settings.exit_policy = None;
        held.protect(now, &quotes).unwrap();
        assert!(held.positions.is_empty(), "absent policy still executes");
        let revised = {
            let mut book = Portfolio::new();
            book.model_led = true;
            book.positions.insert(
                instrument.key.clone(),
                Position {
                    instrument: instrument.clone(),
                    units: 1,
                    entry: Price::try_from(a("100")).unwrap(),
                    mark: Price::try_from(a("100")).unwrap(),
                    marked_at: now,
                    exit_intent: Some(ExitIntent {
                        target: Some(Price::try_from(a("110")).unwrap()),
                        stop: Some(Price::try_from(a("90")).unwrap()),
                        time: None,
                    }),
                    decision_id: None,
                    strategy_origin: None,
                },
            );
            assert!(
                book.revise_exit(
                    &instrument,
                    &ExitIntent {
                        target: Some(Price::try_from(a("130")).unwrap()),
                        stop: Some(Price::try_from(a("95")).unwrap()),
                        time: None,
                    },
                    "d2",
                )
                .unwrap()
            );
            assert_eq!(book.fills.len(), 0);
            book.positions[&instrument.key]
                .exit_intent
                .as_ref()
                .unwrap()
                .target
        };
        assert_eq!(revised, Some(Price::try_from(a("130")).unwrap()));
    }

    #[test]
    fn adding_to_a_position_without_new_exits_keeps_its_protection() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-16T10:00:00+05:30")
            .unwrap()
            .timestamp_millis();
        let price = |v: &str| Price::try_from(a(v)).unwrap();
        let instrument = Instrument {
            key: "NSE_EQ|A".into(),
            symbol: "A".into(),
            series: "EQ".into(),
            tick: price("0.05"),
        };
        let quote = Quote {
            bid: price("100"),
            ask: price("100"),
            bid_units: 10,
            ask_units: 10,
            source: now,
            receipt: now,
        };
        let mut book = Portfolio::with_capital(a("5000"));
        book.costs = Some(
            serde_json::from_str(include_str!(
                "../../../fixtures/test-legacy-paper-costs.json"
            ))
            .unwrap(),
        );
        let protected = ExitIntent {
            target: Some(price("110")),
            stop: Some(price("90")),
            time: None,
        };
        let buy = |book: &mut Portfolio, exit: ExitIntent, decision: &str| {
            book.execute_plan(
                now,
                &instrument,
                &quote,
                true,
                1,
                price("200"),
                exit,
                decision,
            )
            .unwrap()
            .unwrap()
        };
        buy(&mut book, protected.clone(), "d1");
        buy(&mut book, ExitIntent::default(), "d2");
        let held = &book.positions[&instrument.key];
        assert_eq!(held.units, 2);
        assert_eq!(held.exit_intent, Some(protected));
    }

    #[test]
    fn a_protective_exit_blocked_by_thin_bid_depth_is_reported_every_pass() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-16T10:00:00+05:30").unwrap();
        let session = at.date_naive();
        let now = at.timestamp_millis();
        let price = |v: &str| Price::try_from(a(v)).unwrap();
        let instrument = Instrument {
            key: "NSE_EQ|A".into(),
            symbol: "A".into(),
            series: "EQ".into(),
            tick: price("0.05"),
        };
        let quotes = |at: i64, bid_units: u64| {
            BTreeMap::from([(
                instrument.key.clone(),
                Quote {
                    bid: price("100"),
                    ask: price("100.05"),
                    bid_units,
                    ask_units: 10,
                    source: at,
                    receipt: at,
                },
            )])
        };
        let mut book = Portfolio::with_capital(a("5000"));
        book.model_led = true;
        book.costs = Some(
            serde_json::from_str(include_str!(
                "../../../fixtures/test-legacy-paper-costs.json"
            ))
            .unwrap(),
        );
        book.settings.exit_policy = Some(ExitPolicy {
            on_halt: HaltMode::Liquidate,
            ..ExitPolicy::default()
        });
        book.execute_plan(
            now,
            &instrument,
            &quotes(now, 10)[&instrument.key],
            true,
            5,
            price("200"),
            ExitIntent::default(),
            "d1",
        )
        .unwrap()
        .unwrap();
        book.halted = true;
        for pass in 0..2 {
            let at = now + pass * 1_000;
            book.apply_at(session, at, &quotes(at, 2), &[]).unwrap();
            assert_eq!(book.positions[&instrument.key].units, 5);
            assert_eq!(book.health, "held_exit_depth_insufficient", "pass {pass}");
        }
        let at = now + 2_000;
        book.apply_at(session, at, &quotes(at, 5), &[]).unwrap();
        assert!(book.positions.is_empty(), "full depth liquidates");
        assert_eq!(book.health, "scanning");
    }
}
