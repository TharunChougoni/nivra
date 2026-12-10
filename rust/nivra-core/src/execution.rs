//! Shared dated simulation engine for paper and chronological replay.
use crate::book::{OptionsAuthority, Product, SessionSlot, SleeveId, SlotSchedule};
use crate::finance::{
    Amount, CostClass, CostKind, CostOrder, CostStack, FeeSchedule, Money, Price, Side,
};
use crate::market::{MAX_FINANCIAL_AGE_MS, OptionCatalog, OptionContract, Segment};
use crate::sleeve::{Allocation, HoldingRisk, MisWindow, SleevePolicies};
use chrono::{DateTime, FixedOffset, NaiveDate, Timelike};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
mod sells;
pub use sells::{ExpectedFee, fee_expectations};
mod settle;
pub use settle::intrinsic_value;
mod risk;
pub use risk::BookEquity;
use risk::revision_action;

pub(crate) const SOURCES: &[&[u8]] = &[
    include_bytes!("execution.rs"),
    include_bytes!("execution/sells.rs"),
    include_bytes!("execution/risk.rs"),
    include_bytes!("execution/settle.rs"),
];

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Instrument {
    pub key: String,
    pub symbol: String,
    pub series: String,
    pub tick: Price,
    /// An exchange traded fund, whose STT table is its own. Absent in rows
    /// written before the class existed, and never inferred from the series.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub etf: bool,
}

impl Instrument {
    /// The statutory class whose STT table applies to this instrument.
    pub fn cost_class(&self) -> CostClass {
        if Segment::from_key(&self.key) == Some(Segment::NseFo) {
            CostClass::Option
        } else if self.etf {
            CostClass::Etf
        } else {
            CostClass::Equity
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub bid: Price,
    pub ask: Price,
    pub bid_units: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deeper_bids: Vec<BidLevel>,
    pub ask_units: u64,
    pub source: i64,
    pub receipt: i64,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BidLevel {
    pub price: Price,
    pub units: u64,
}

impl Quote {
    fn bids(&self) -> impl Iterator<Item = BidLevel> + '_ {
        std::iter::once(BidLevel {
            price: self.bid,
            units: self.bid_units,
        })
        .chain(self.deeper_bids.iter().copied())
        .filter(|level| level.units > 0)
    }

    pub fn valid_deeper_bids(&self, tick: Price) -> bool {
        self.deeper_bids.len() <= 4
            && self
                .deeper_bids
                .first()
                .is_none_or(|level| level.price <= self.bid)
            && self
                .deeper_bids
                .windows(2)
                .all(|levels| levels[0].price >= levels[1].price)
            && self
                .deeper_bids
                .iter()
                .all(|level| level.price.is_multiple_of(tick).unwrap_or(false))
    }

    pub fn consume(&mut self, fill: &Fill) {
        let unmatched = self.consume_up_to(fill);
        debug_assert_eq!(unmatched, 0);
    }

    fn consume_up_to(&mut self, fill: &Fill) -> u64 {
        if fill.buy {
            let used = self.ask_units.min(fill.units);
            self.ask_units -= used;
            return fill.units - used;
        }
        let mut remaining = fill.units;
        if fill.expected_price == self.bid {
            let used = self.bid_units.min(remaining);
            self.bid_units -= used;
            remaining -= used;
        }
        for level in &mut self.deeper_bids {
            if level.price == fill.expected_price {
                let used = level.units.min(remaining);
                level.units -= used;
                remaining -= used;
            }
        }
        remaining
    }

    /// The quote's own clocks. A REST row or an archived row carries no frame
    /// arrival order, so those compare on the two clocks alone.
    pub fn clock(&self) -> crate::intraday::Clock {
        crate::intraday::Clock::at(self.source, self.receipt)
    }

    /// The older of the quote's two clocks. A held mark records the same
    /// value, so comparing the two compares like with like.
    pub fn oldest_clock(&self) -> i64 {
        self.source.min(self.receipt)
    }

    pub fn fresh(&self, now: i64, limit: i64) -> bool {
        now.checked_sub(self.source)
            .is_some_and(|age| (0..=limit).contains(&age))
            && now
                .checked_sub(self.receipt)
                .is_some_and(|age| (0..=limit).contains(&age))
    }
}
pub(crate) fn local(now: i64) -> Result<DateTime<FixedOffset>> {
    Ok(crate::time::ist_datetime(now).ok_or("simulation_clock_range")?)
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

/// A provider price parsed exactly from the decimal text it printed.
///
/// The provider sends prices as JSON floats. Parsing the shortest text the
/// float round-trips to keeps `99.23` exactly 99.23; reading the f64 bits
/// carries binary noise into every feature and into the archive. A zero, a
/// negative, a non-number or a value that is not decimal notation is absent,
/// never zero and never rounded up. The archive quantizes to whole paise at
/// its own write boundary, so a live reading, its receipt and the replay of
/// that receipt agree whenever the provider prints paise.
pub fn price_value(value: &serde_json::Value) -> Option<Price> {
    Price::try_from(Amount::parse(&value.to_string()).ok()?).ok()
}

pub fn session_vwap(row: &serde_json::Value) -> Option<Price> {
    price_value(&row["average_price"])
}

pub fn book_level(row: &serde_json::Value, side: &str) -> (Option<Price>, Option<u64>) {
    let level = &row["depth"][side][0];
    match (price_value(&level["price"]), level["quantity"].as_u64()) {
        (Some(price), Some(qty)) if qty > 0 => (Some(price), Some(qty)),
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
pub(crate) fn allocate_basis(basis: Amount, taken: u64, units: u64) -> Result<Amount> {
    if taken == units {
        return Ok(basis);
    }
    let basis: rust_decimal::Decimal = basis.to_string().parse()?;
    let value = basis
        .checked_mul(taken.into())
        .and_then(|v| v.checked_div(units.into()))
        .ok_or("pnl_range")?
        .round_dp(8);
    Ok(Amount::parse(&value.to_string())?)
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
impl ExitIntent {
    pub fn merged(&self, patch: &Self) -> Self {
        Self {
            target: patch.target.or(self.target),
            stop: patch.stop.or(self.stop),
            time: patch.time.or(self.time),
        }
    }

    pub fn valid_for(&self, tick: Price) -> bool {
        self.target
            .zip(self.stop)
            .is_none_or(|(target, stop)| target > stop)
            && self.time.is_none_or(|time| time > 0)
            && [self.target, self.stop]
                .into_iter()
                .flatten()
                .all(|price| price.is_multiple_of(tick).unwrap_or(false))
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Stop,
    Target,
    Time,
    Backstop,
    Halt,
    Expiry,
    /// An MIS lot sold at the cash intraday square-off.
    MisSquareOff,
    /// An MIS lot carried as CNC, sold at the next session's first fresh bid.
    ConversionUnwind,
    /// An options lot sold when its session slot reaches flatten_at / handoff.
    SlotEnd,
    /// A CNC swing lot exited by the nightly rebalance plan at the open.
    SwingExit,
}

impl ExitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Target => "target",
            Self::Time => "time",
            Self::Backstop => "backstop",
            Self::Halt => "halt",
            Self::Expiry => "expiry",
            Self::MisSquareOff => "mis_square_off",
            Self::ConversionUnwind => "conversion_unwind",
            Self::SlotEnd => "slot_end",
            Self::SwingExit => "swing_exit",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Position {
    pub instrument: Instrument,
    /// The sleeve whose cash bought this lot. Only that sleeve's orders may
    /// add to or sell it.
    pub sleeve: SleeveId,
    /// The broker product the lot is held under. An MIS lot left open at the
    /// session close converts to CNC.
    pub product: Product,
    pub units: u64,
    pub entry: Price,
    pub mark: Price,
    pub marked_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_intent: Option<ExitIntent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_trigger: Option<ExitReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// Run that opened the position. Exit revisions and add-ons preserve it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strategy_origin: Option<String>,
    /// The contract identity the entry traded, recorded from the catalog. It
    /// survives a restart and a rebuilt shortlist, so expiry, settlement and
    /// selling still have the strike, expiry and lot the entry used. Absent on
    /// a legacy option lot that never recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<OptionContract>,
    /// The options session slot that opened this lot, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SessionSlot>,
}
impl Position {
    /// A quote may move this mark or trigger protection only when it is not
    /// older than the clock the mark already holds. A delayed REST read, or an
    /// update the provider sent before a price the book already has, would
    /// otherwise price a stop the newer quote had already superseded.
    fn accepts_mark(&self, quote: &Quote) -> bool {
        quote.oldest_clock() >= self.marked_at
    }
}
/// A held mark older than the executable freshness bound. A decision that
/// sizes, prices or risks this sleeve reads that mark, so entries wait for it;
/// a mark in the other sleeve never blocks them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaleMark {
    pub instrument_key: String,
    pub sleeve: SleeveId,
    pub age_ms: i64,
}
/// A sell that fills across several displayed bid levels is one order: the
/// fixed per-order charge and the upward rounding step apply once, to the
/// order's whole executed turnover.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SweepFee {
    /// This fill's position in the order, 0 for the best bid.
    pub level: u32,
    /// Bid levels the order filled.
    pub levels: u32,
    /// The order's whole executed turnover.
    pub turnover: Amount,
    /// The order's whole fee, charged once.
    pub fee: Amount,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Fill {
    pub at: i64,
    pub instrument: Instrument,
    /// The sleeve whose cash this fill moved.
    pub sleeve: SleeveId,
    /// The product of the lot this fill opened, added to or sold.
    pub product: Product,
    pub units: u64,
    pub buy: bool,
    pub price: Price,
    pub fee: Amount,
    /// For an option whose fees exceed its sale value, charge only the proceeds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fee_capped_at_proceeds: bool,
    /// A sell that filled at several bid levels records the one order fee it
    /// shared, so a reloaded book proves what the sweep paid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sweep: Option<SweepFee>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_reason: Option<ExitReason>,
    /// Original executable ask (buy) or bid (sell).
    pub expected_price: Price,
    /// Original receipt identity for recovering consumed depth after reload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_clock: Option<crate::intraday::Clock>,
    /// Adverse signed bps, including tick rounding, rounded to eight decimal places.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slippage_bps: Option<Amount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// Exact policy used for this fill.
    pub costs: CostStack,
    /// Units of this fill charged at the intraday STT rate: every unit of an
    /// MIS purchase, and the units of a sale that close a lot bought in the
    /// same session, whose proceeds settle at once.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub intraday_units: u64,
    /// The options session slot active when this fill executed, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<SessionSlot>,
}

/// A long option that reached expiry is cash-settled at the recorded contract's
/// intrinsic value. It is not a trade: there is no executable quote and no bid
/// to walk, so it is recorded beside the fills instead of as one. `intrinsic`
/// is zero for an out-of-the-money lot; the fee is the fee schedule's sell
/// charge on that turnover, capped at the proceeds for a worthless lot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OptionSettlement {
    pub at: i64,
    pub instrument: Instrument,
    /// The contract the entry recorded; never re-derived from a symbol.
    pub contract: OptionContract,
    pub units: u64,
    /// Weighted entry price of the settled lot, for the report.
    pub entry: Price,
    /// The expiry day this settlement belongs to.
    pub expiry: crate::time::ExchangeDate,
    /// Recorded underlying observation that priced the settlement.
    pub underlying: Price,
    pub underlying_receipt: i64,
    /// Cash value of one unit: `max(underlying - strike, 0)`, or the mirror
    /// for a put. Zero means the lot expired worthless.
    pub intrinsic: Amount,
    /// `intrinsic * units`, before the sell charges.
    pub turnover: Amount,
    pub fee: Amount,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fee_capped_at_proceeds: bool,
    /// Net cash credited: `turnover - fee`.
    pub cash: Amount,
    /// Exact policy charged for the settlement.
    pub costs: CostStack,
}
/// An MIS lot that had no fresh bid to square off at the session close and
/// was carried as delivery instead. It moves no cash and invents no price:
/// the lot keeps its units and entry, and only its product changes.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Conversion {
    pub at: i64,
    pub instrument_key: String,
    pub sleeve: SleeveId,
    pub from: Product,
    pub to: Product,
    pub units: u64,
}

/// One corporate action applied to a held CNC lot at session rollover
/// (`Split`, `Bonus`, or ex-date `Dividend` labeled as a paper simplification).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CorporateAdjustment {
    pub at: i64,
    pub action_id: String,
    pub instrument_key: String,
    pub sleeve: SleeveId,
    pub product: Product,
    pub units_before: u64,
    pub units_after: u64,
    pub entry_after: Price,
    pub cash_delta: Amount,
    /// Explicit label (`paper_simplification:ex_date_credit` for dividends).
    pub note: String,
}

/// One lot as `Portfolio::reconcile` replays it.
#[derive(Clone, Debug, PartialEq)]
struct Held {
    units: u64,
    entry: Price,
    instrument: Instrument,
    sleeve: SleeveId,
    product: Product,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Portfolio {
    #[serde(skip)]
    pub settings: ExecutionSettings,
    /// Runtime-only per-segment statutory fee lookup. Absent falls back to the
    /// single cash `costs` stack.
    #[serde(skip)]
    pub fee_schedule: Option<FeeSchedule>,
    /// Runtime-only bounded option catalog for admission, fills and expiry.
    /// Never serialized into the cash book.
    #[serde(skip)]
    pub options: Option<OptionCatalog>,
    /// Runtime-only per-sleeve sizing policy from the paper config.
    #[serde(skip)]
    pub sizing: Option<SleevePolicies>,
    /// Runtime-only MIS entry cutoff and square-off of the cash intraday
    /// sleeve, from the paper config.
    #[serde(skip)]
    pub mis: MisWindow,
    /// Runtime-only options session slot schedule from the paper config.
    #[serde(skip)]
    pub slot_schedule: SlotSchedule,
    /// Runtime-only options slot authority, synced with `BookStore` when
    /// options slots are active. `None` leaves legacy unit tests unrestricted.
    #[serde(skip)]
    pub options_authority: Option<OptionsAuthority>,
    /// Runtime-only same-day CNC sale credit in bps for `cash_swing`
    /// (default 8000 = 80%; remainder settles on D+1).
    #[serde(skip)]
    pub swing_sale_credit_bps: u32,
    /// Runtime-only risk policy. `None` is the legacy gate with no risk limits,
    /// which is what a historical replay declares when it names none. A policy
    /// is always attached with [`Portfolio::attach_risk`], which also opens
    /// `risk`, so the two are present together or absent together.
    #[serde(skip)]
    pub risk_policy: Option<crate::risk::RiskPolicy>,
    /// Durable risk state, committed with the book and never a second halt
    /// flag. Absent on a legacy journal or while no policy is attached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<crate::risk::RiskState>,
    /// The last risk evaluation, for status and the dashboard. Runtime only.
    #[serde(skip)]
    pub risk_report: Option<crate::risk::RiskReport>,
    pub policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// The cash stack this book charges. Every fill also records the exact
    /// stack it paid, so a reloaded book recomputes its own fees.
    pub costs: Option<CostStack>,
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
    /// Deterministic expiry settlements. Not fills: no executable quote priced
    /// them. Append-only, and always after the fills that opened their lots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settlements: Vec<OptionSettlement>,
    /// MIS lots carried as CNC because no fresh bid squared them off.
    /// Append-only, and always after the fills that opened their lots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conversions: Vec<Conversion>,
    /// Corporate actions (`Split`, `Bonus`, ex-date `Dividend`) applied to held
    /// CNC lots at rollover. Append-only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub corporate_adjustments: Vec<CorporateAdjustment>,
    pub health: String,
    /// Set by `protect` for target/time/stop review events. Not financial state.
    #[serde(skip)]
    pub exit_reviews: Vec<ExitReview>,
    #[serde(skip)]
    pub exit_review_at: BTreeMap<String, i64>,
}
/// FIFO opening lots for the reporting paths. A reporting error never fails a
/// trade: an unknown opening lot turns that key's later results into `None`.
#[derive(Default)]
struct OpenLots {
    queues: BTreeMap<String, std::collections::VecDeque<(u64, Amount)>>,
    unknown: std::collections::BTreeSet<String>,
}

impl OpenLots {
    /// Apply one buy or sell priced per unit. A buy opens a lot and reports
    /// nothing; a sell consumes FIFO lots and reports its net P&L.
    fn apply(
        &mut self,
        price: Amount,
        units: u64,
        buy: bool,
        fee: Amount,
        key: &str,
    ) -> Option<Amount> {
        if self.unknown.contains(key) {
            return None;
        }
        let notional = price.checked_mul(Amount::from_unsigned(units)).ok()?;
        if buy {
            self.queues
                .entry(key.to_owned())
                .or_default()
                .push_back((units, notional.checked_add(fee).ok()?));
            return None;
        }
        match self.consume(units, key) {
            Ok(cost) => notional.checked_sub(fee).ok()?.checked_sub(cost).ok(),
            Err(_) => {
                self.unknown.insert(key.to_owned());
                None
            }
        }
    }

    /// Apply one settlement's net cash against its opening lots.
    fn settle(&mut self, cash: Amount, units: u64, key: &str) -> Option<Amount> {
        if self.unknown.contains(key) {
            return None;
        }
        match self.consume(units, key) {
            Ok(cost) => cash.checked_sub(cost).ok(),
            Err(_) => {
                self.unknown.insert(key.to_owned());
                None
            }
        }
    }

    fn consume(&mut self, units: u64, key: &str) -> Result<Amount> {
        let queue = self.queues.entry(key.to_owned()).or_default();
        let mut remaining = units;
        let mut cost = Amount::ZERO;
        while remaining > 0 {
            let (open, basis) = queue.front_mut().ok_or("unknown_opening_lot")?;
            let taken = remaining.min(*open);
            let allocated = allocate_basis(*basis, taken, *open)?;
            cost = cost.checked_add(allocated)?;
            *basis = basis.checked_sub(allocated)?;
            *open -= taken;
            remaining -= taken;
            if *open == 0 {
                queue.pop_front();
            }
        }
        Ok(cost)
    }
}

/// The lot one fill trades: its instrument and the sleeve and product that
/// hold it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Lot<'a> {
    pub instrument: &'a Instrument,
    pub sleeve: SleeveId,
    pub product: Product,
}

/// One order a plan asks the execution gate for. `sleeve` is the sleeve
/// whose cash a buy spends and whose lot a sell reduces.
#[derive(Clone, Debug, PartialEq)]
pub struct PlanOrder<'a> {
    pub sleeve: SleeveId,
    pub buy: bool,
    pub units: u64,
    /// The worst fill price: a buy's ceiling, a sell's floor.
    pub max_price: Price,
    pub exit: ExitIntent,
    pub decision: &'a str,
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
            sleeve: SleeveId::CashIntraday,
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
            mis: MisWindow::NSE,
            slot_schedule: SlotSchedule::NSE,
            options_authority: None,
            swing_sale_credit_bps: 8_000,
            risk_policy: None,
            risk: None,
            risk_report: None,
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
            settlements: vec![],
            conversions: vec![],
            corporate_adjustments: vec![],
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
        let mut lots = OpenLots::default();
        self.fills
            .iter()
            .map(|f| lots.apply(f.price.amount(), f.units, f.buy, f.fee, &f.instrument.key))
            .collect()
    }
    /// FIFO net realised P&L per settlement, in settlement order, after
    /// replaying every earlier fill. A settlement consumes its opening lots
    /// exactly as the sell it replaces would have.
    pub fn realised_net_pnl_by_settlement(&self) -> Vec<Option<Amount>> {
        let mut lots = OpenLots::default();
        let mut results = vec![None; self.settlements.len()];
        let mut events = self
            .fills
            .iter()
            .enumerate()
            .map(|(index, fill)| (fill.at, 0, index))
            .chain(
                self.settlements
                    .iter()
                    .enumerate()
                    .map(|(index, settlement)| (settlement.at, 1, index)),
            )
            .collect::<Vec<_>>();
        events.sort_by_key(|(at, kind, _)| (*at, *kind));
        for (_, kind, index) in events {
            if kind == 0 {
                let fill = &self.fills[index];
                lots.apply(
                    fill.price.amount(),
                    fill.units,
                    fill.buy,
                    fill.fee,
                    &fill.instrument.key,
                );
            } else {
                let settlement = &self.settlements[index];
                results[index] = lots.settle(
                    settlement.cash,
                    settlement.units,
                    &settlement.instrument.key,
                );
            }
        }
        results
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
    pub fn sleeve_allocation(&self, sleeve: SleeveId) -> Result<Amount> {
        self.allocations
            .iter()
            .filter(|a| a.sleeve == sleeve)
            .try_fold(Amount::ZERO, |sum, a| Ok(sum.checked_add(a.amount)?))
    }
    /// The sleeve's allocation plus its sells and settlements, minus its buys
    /// and all their fees.
    pub fn sleeve_cash(&self, sleeve: SleeveId) -> Result<Amount> {
        let from_fills: Amount = self.fills.iter().filter(|f| f.sleeve == sleeve).try_fold(
            self.sleeve_allocation(sleeve)?,
            |cash, f| {
                let n = f
                    .price
                    .amount()
                    .checked_mul(Amount::from_unsigned(f.units))?;
                Ok::<Amount, Box<dyn std::error::Error>>(if f.buy {
                    cash.checked_sub(n.checked_add(f.fee)?)?
                } else {
                    cash.checked_add(n.checked_sub(f.fee)?)?
                })
            },
        )?;
        let after_settlements = self
            .settlements
            .iter()
            .filter(|_| sleeve == SleeveId::Options)
            .try_fold(from_fills, |cash, s| {
                Ok::<Amount, Box<dyn std::error::Error>>(cash.checked_add(s.cash)?)
            })?;
        self.corporate_adjustments
            .iter()
            .filter(|adj| adj.sleeve == sleeve)
            .try_fold(after_settlements, |cash, adj| {
                Ok(cash.checked_add(adj.cash_delta)?)
            })
    }
    /// The sleeve's spendable cash: its allocation, every buy and its fee, and
    /// the net proceeds of sales that have settled. For `cash_swing`, NSE T+1
    /// delivery CNC sales credit `swing_sale_credit_bps` (default 80%) on the
    /// same session as buy-only cash scoped strictly to `cash_swing`, settling
    /// the remainder on the next session date.
    pub fn sleeve_spendable_cash(&self, sleeve: SleeveId, now: i64) -> Result<Amount> {
        let today = crate::time::Timestamp::from_epoch_millis(now)?.ist_date();
        let from_fills = self
            .fills
            .iter()
            .filter(|fill| fill.sleeve == sleeve)
            .try_fold(self.sleeve_allocation(sleeve)?, |cash, fill| {
                let n = fill
                    .price
                    .amount()
                    .checked_mul(Amount::from_unsigned(fill.units))?;
                Ok::<Amount, Box<dyn std::error::Error>>(if fill.buy {
                    cash.checked_sub(n.checked_add(fill.fee)?)?
                } else {
                    let net = n.checked_sub(fill.fee)?;
                    if fill.settled(today)? {
                        cash.checked_add(net)?
                    } else if sleeve == SleeveId::CashSwing
                        && net > Amount::ZERO
                        && self.swing_sale_credit_bps > 0
                    {
                        let net_paise =
                            i64::try_from(net.checked_floor_ratio(Amount::from_paise(1))?)?;
                        let credit_paise = net_paise
                            .saturating_mul(i64::from(self.swing_sale_credit_bps))
                            / 10_000;
                        cash.checked_add(Amount::from_paise(credit_paise))?
                    } else {
                        cash
                    }
                })
            })?;
        self.corporate_adjustments
            .iter()
            .filter(|adj| adj.sleeve == sleeve)
            .try_fold(
                from_fills,
                |cash, adj| Ok(cash.checked_add(adj.cash_delta)?),
            )
    }

    /// Sale proceeds of the sleeve that have not settled at `now`.
    pub fn sleeve_unsettled_cash(&self, sleeve: SleeveId, now: i64) -> Result<Amount> {
        Ok(self
            .sleeve_cash(sleeve)?
            .checked_sub(self.sleeve_spendable_cash(sleeve, now)?)?)
    }

    /// Sleeve cash plus the marks of the sleeve's positions.
    pub fn sleeve_equity(&self, sleeve: SleeveId) -> Result<Amount> {
        self.positions
            .values()
            .filter(|p| p.sleeve == sleeve)
            .try_fold(self.sleeve_cash(sleeve)?, |v, p| {
                Ok(v.checked_add(
                    p.mark
                        .amount()
                        .checked_mul(Amount::from_unsigned(p.units))?,
                )?)
            })
    }
    /// Sleeve cash plus the entry prices of the sleeve's positions: the
    /// sleeve's exact ledger equity, needing no mark.
    pub fn sleeve_realised_equity(&self, sleeve: SleeveId) -> Result<Amount> {
        Ok(self
            .sleeve_cash(sleeve)?
            .checked_add(self.sleeve_exposure(sleeve)?)?)
    }
    /// The sleeve's holdings at their entry prices.
    pub fn sleeve_exposure(&self, sleeve: SleeveId) -> Result<Amount> {
        self.positions
            .values()
            .filter(|p| p.sleeve == sleeve)
            .try_fold(Amount::ZERO, |v, p| {
                Ok(v.checked_add(
                    p.entry
                        .amount()
                        .checked_mul(Amount::from_unsigned(p.units))?,
                )?)
            })
    }
    /// Held marks older than the executable freshness bound, in key order.
    pub fn stale_marks(&self, now: i64) -> Vec<StaleMark> {
        self.positions
            .values()
            .filter_map(|p| Self::stale_mark(p, now))
            .collect()
    }
    /// The subset of [`Self::stale_marks`] that a decision for `sleeve` reads.
    pub fn stale_marks_in(&self, now: i64, sleeve: SleeveId) -> Vec<StaleMark> {
        self.stale_marks(now)
            .into_iter()
            .filter(|mark| mark.sleeve == sleeve)
            .collect()
    }
    fn stale_mark(position: &Position, now: i64) -> Option<StaleMark> {
        let age_ms = now.saturating_sub(position.marked_at);
        (now < position.marked_at || age_ms > MAX_FINANCIAL_AGE_MS).then(|| StaleMark {
            instrument_key: position.instrument.key.clone(),
            sleeve: position.sleeve,
            age_ms,
        })
    }
    pub fn sleeve_positions(&self, sleeve: SleeveId) -> usize {
        self.positions
            .values()
            .filter(|position| position.sleeve == sleeve)
            .count()
    }
    /// The sleeve holds positions and has no room for another buy: every
    /// slot is taken, or its spendable cash is below the minimum order.
    pub fn sleeve_deployed(&self, sleeve: SleeveId, now: i64) -> Result<bool> {
        let open = self.sleeve_positions(sleeve);
        let Some(policy) = self.sizing.as_ref().and_then(|sizing| sizing.get(sleeve)) else {
            return Ok(false);
        };
        Ok(open > 0
            && (open >= usize::try_from(policy.max_positions)?
                || self.sleeve_spendable_cash(sleeve, now)? < policy.min_order_rupees))
    }
    /// Every sleeve's capital, cash, marked equity and P&L, for reports.
    pub fn sleeve_views(&self) -> Result<Vec<crate::sleeve::SleeveView>> {
        SleeveId::ALL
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
                    exposure: self.sleeve_exposure(sleeve)?,
                    open_positions: self.sleeve_positions(sleeve),
                })
            })
            .collect()
    }
    /// One sleeve's held-mark ages at `now`, for the dashboard's sleeve row.
    /// The oldest mark is what an entry or exit decision there reads.
    pub fn sleeve_evidence(&self, sleeve: SleeveId, now: i64) -> crate::sleeve::SleeveEvidence {
        let mut open_positions = 0;
        let mut oldest_mark_age_ms: Option<i64> = None;
        let mut stale_marks = 0;
        for position in self.positions.values().filter(|p| p.sleeve == sleeve) {
            open_positions += 1;
            let age_ms = now.saturating_sub(position.marked_at);
            oldest_mark_age_ms =
                Some(oldest_mark_age_ms.map_or(age_ms, |oldest| oldest.max(age_ms)));
            if now < position.marked_at || age_ms > MAX_FINANCIAL_AGE_MS {
                stale_marks += 1;
            }
        }
        crate::sleeve::SleeveEvidence {
            sleeve,
            open_positions,
            oldest_mark_age_ms,
            stale_marks,
            max_age_ms: MAX_FINANCIAL_AGE_MS,
        }
    }
    /// Exact fee policy for one instrument key. A runtime per-segment schedule
    /// selects `paper_costs` for `NSE_EQ` and the configured `NSE_FO` entry for
    /// options; absent a schedule the legacy single cash policy is used.
    pub fn fee_policy(&self, key: &str) -> Result<CostStack> {
        if self.fee_schedule.is_none() {
            return self.legacy_costs();
        }
        self.segment_fees(Segment::from_key(key).ok_or("paper_fee_segment_unknown")?)
    }

    /// The fee policy of one tradeable segment.
    pub fn segment_fees(&self, segment: Segment) -> Result<CostStack> {
        match (&self.fee_schedule, segment) {
            (None, _) => self.legacy_costs(),
            (Some(schedule), Segment::NseEq) => Ok(schedule.cash().clone()),
            (Some(schedule), segment) => schedule
                .for_segment(segment)
                .cloned()
                .ok_or_else(|| "paper_fee_schedule_missing".into()),
        }
    }

    fn legacy_costs(&self) -> Result<CostStack> {
        self.costs
            .clone()
            .ok_or_else(|| "paper_costs_required".into())
    }

    /// Effective exchange session date for option expiry validation: when a
    /// live catalog is attached, never earlier than `catalog.session` nor
    /// earlier than `now`'s IST date.
    pub(super) fn option_session(&self, now: i64) -> Result<crate::time::ExchangeDate> {
        let today = crate::time::Timestamp::from_epoch_millis(now)?.ist_date();
        Ok(self
            .options
            .as_ref()
            .map_or(today, |catalog| catalog.session.max(today)))
    }

    /// Runtime option contract for a key. The entry's own recorded contract
    /// comes first: it is what the position was opened with and it survives a
    /// restart, when the process has no catalog yet.
    pub fn option_contract(&self, key: &str) -> Option<&OptionContract> {
        self.positions
            .get(key)
            .and_then(|position| position.contract.as_ref())
            .or_else(|| {
                self.options
                    .as_ref()
                    .and_then(|catalog| catalog.contract(key))
            })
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
        for sleeve in SleeveId::ALL {
            sleeves.insert(sleeve, self.sleeve_allocation(sleeve)?);
        }
        let mut held = BTreeMap::<String, Held>::new();
        let expected = fee_expectations(&self.fills)?;
        // Fills and settlements replay together in time order: a settlement
        // always closes a lot an earlier buy opened, even across a carried
        // book, and a later buy of the same key never absorbs an old one.
        let mut events = self
            .fills
            .iter()
            .enumerate()
            .map(|(index, fill)| (fill.at, 0, index))
            .chain(
                self.settlements
                    .iter()
                    .enumerate()
                    .map(|(index, settlement)| (settlement.at, 1, index)),
            )
            .chain(
                self.conversions
                    .iter()
                    .enumerate()
                    .map(|(index, conversion)| (conversion.at, 2, index)),
            )
            .chain(
                self.corporate_adjustments
                    .iter()
                    .enumerate()
                    .map(|(index, adj)| (adj.at, 3, index)),
            )
            .collect::<Vec<_>>();
        events.sort_by_key(|(at, kind, _)| (*at, *kind));
        for (_, kind, index) in events {
            if kind == 3 {
                let adj = &self.corporate_adjustments[index];
                let lot = held
                    .get_mut(&adj.instrument_key)
                    .ok_or("corporate_adjustment_without_position")?;
                if lot.sleeve != adj.sleeve
                    || lot.product != adj.product
                    || lot.units != adj.units_before
                    || adj.units_after == 0
                {
                    return Err("corporate_adjustment_reconciliation".into());
                }
                lot.units = adj.units_after;
                lot.entry = adj.entry_after;
                cash = cash.checked_add(adj.cash_delta)?;
                let sleeve = sleeves
                    .get_mut(&adj.sleeve)
                    .ok_or("corporate_adjustment_sleeve_unknown")?;
                *sleeve = sleeve.checked_add(adj.cash_delta)?;
                continue;
            }
            if kind == 2 {
                let c = &self.conversions[index];
                let lot = held
                    .get_mut(&c.instrument_key)
                    .ok_or("conversion_without_position")?;
                if (c.from, c.to) != (Product::Mis, Product::Cnc)
                    || c.sleeve != SleeveId::CashIntraday
                    || lot.sleeve != c.sleeve
                    || lot.product != c.from
                    || lot.units != c.units
                {
                    return Err("conversion_reconciliation".into());
                }
                lot.product = c.to;
                continue;
            }
            if kind == 0 {
                let f = &self.fills[index];
                let sleeve = sleeves.get_mut(&f.sleeve).ok_or("fill_sleeve_unknown")?;
                if f.units == 0 {
                    return Err("zero_fill".into());
                }
                if f.quote_clock
                    .is_some_and(|clock| !clock.fresh(f.at, MAX_FINANCIAL_AGE_MS))
                {
                    return Err("fill_quote_clock_invalid".into());
                }
                let n = f
                    .price
                    .amount()
                    .checked_mul(Amount::from_unsigned(f.units))?;
                let mis_buy = f.buy && f.product == Product::Mis;
                if f.intraday_units > f.units
                    || (f.buy && f.intraday_units != if mis_buy { f.units } else { 0 })
                {
                    return Err("fill_intraday_units".into());
                }
                let expected = &expected[index];
                if f.fee != expected.fee || f.fee_capped_at_proceeds != expected.capped {
                    return Err("fee_reconciliation".into());
                }
                if f.buy {
                    if f.product != f.sleeve.entry_product() {
                        return Err("buy_product_invalid".into());
                    }
                    let (units, entry) = if let Some(lot) = held.get(&f.instrument.key) {
                        if lot.instrument != f.instrument
                            || lot.sleeve != f.sleeve
                            || lot.product != f.product
                        {
                            return Err("buy_identity_changed".into());
                        }
                        combined_entry(lot.units, lot.entry, f.units, f.price)?
                    } else {
                        (f.units, f.price)
                    };
                    held.insert(
                        f.instrument.key.clone(),
                        Held {
                            units,
                            entry,
                            instrument: f.instrument.clone(),
                            sleeve: f.sleeve,
                            product: f.product,
                        },
                    );
                    cash = cash.checked_sub(n.checked_add(f.fee)?)?;
                    *sleeve = sleeve.checked_sub(n.checked_add(f.fee)?)?;
                    if cash < Amount::ZERO {
                        return Err("cash_overdrawn".into());
                    }
                    // A protective sell may cost more than it returns; only a
                    // buy may never spend past its own sleeve.
                    if *sleeve < Amount::ZERO {
                        return Err("sleeve_cash_overdrawn".into());
                    }
                } else {
                    let old = held
                        .remove(&f.instrument.key)
                        .ok_or("sell_without_position")?;
                    if old.units < f.units
                        || old.instrument != f.instrument
                        || old.sleeve != f.sleeve
                        || old.product != f.product
                    {
                        return Err("sell_identity_or_units".into());
                    }
                    if old.units > f.units {
                        held.insert(
                            f.instrument.key.clone(),
                            Held {
                                units: old.units - f.units,
                                ..old
                            },
                        );
                    }
                    cash = cash.checked_add(n.checked_sub(f.fee)?)?;
                    *sleeve = sleeve.checked_add(n.checked_sub(f.fee)?)?;
                }
                continue;
            }
            // A settlement is deterministic: the recorded contract, the
            // recorded underlying observation and the fee schedule prove its
            // cash exactly. It closes a lot a buy opened, and never another
            // kind of position.
            let s = &self.settlements[index];
            let sleeve = sleeves
                .get_mut(&SleeveId::Options)
                .ok_or("settlement_sleeve_unknown")?;
            s.contract.validate()?;
            s.costs.validate()?;
            if s.contract.key != s.instrument.key
                || s.contract.tick != s.instrument.tick
                || s.expiry != s.contract.expiry
                || s.underlying_receipt <= 0
                || s.units == 0
                || !s.units.is_multiple_of(s.contract.lot_size)
                || s.intrinsic != intrinsic_value(&s.contract, s.underlying)
                || s.turnover != s.intrinsic.checked_mul(Amount::from_unsigned(s.units))?
            {
                return Err("settlement_reconciliation".into());
            }
            let (fee, capped) =
                settle::settlement_fee(&s.costs, s.instrument.cost_class(), s.turnover)?;
            if s.fee != fee
                || s.fee_capped_at_proceeds != capped
                || s.cash != s.turnover.checked_sub(s.fee)?
            {
                return Err("settlement_fee_reconciliation".into());
            }
            let old = held
                .remove(&s.instrument.key)
                .ok_or("settlement_without_position")?;
            if old.units != s.units
                || old.instrument != s.instrument
                || old.sleeve != SleeveId::Options
            {
                return Err("settlement_identity_or_units".into());
            }
            cash = cash.checked_add(s.cash)?;
            *sleeve = sleeve.checked_add(s.cash)?;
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
            if held.get(key)
                != Some(&Held {
                    units: p.units,
                    entry: p.entry,
                    instrument: p.instrument.clone(),
                    sleeve: p.sleeve,
                    product: p.product,
                })
            {
                return Err("position_reconciliation".into());
            }
            if let Some(contract) = &p.contract {
                contract.validate()?;
                if contract.key != p.instrument.key || contract.tick != p.instrument.tick {
                    return Err("position_contract_identity".into());
                }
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
        costs: &CostStack,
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
        Ok(Price::try_from(rounded.max(tick.amount()))?)
    }
    fn buy(
        &mut self,
        now: i64,
        i: &Instrument,
        q: &Quote,
        units: u64,
        sleeve: SleeveId,
    ) -> Result<()> {
        let product = sleeve.entry_product();
        let mut fill = Fill::priced(
            now,
            Lot {
                instrument: i,
                sleeve,
                product,
            },
            q.ask,
            true,
            units,
            self.fee_policy(&i.key)?,
            q.clock(),
        )?;
        // An MIS purchase is intraday turnover in full.
        if product.is_intraday_buy() {
            fill.intraday_units = units;
        }
        let slot = if sleeve == SleeveId::Options {
            self.options_authority.and_then(|auth| auth.slot())
        } else {
            None
        };
        fill.slot = slot;
        fill.charge_alone()?;
        let cash = self
            .cash
            .checked_sub(fill.notional()?.checked_add(fill.fee)?)?;
        // Only the catalog knows an option's strike, expiry and lot. A legacy
        // cash-only entry has none, and a legacy option path may trade before
        // a catalog exists; neither invents contract terms.
        let contract = self
            .options
            .as_ref()
            .and_then(|c| c.contract(&i.key))
            .cloned();
        let position = if let Some(p) = self.positions.get(&i.key) {
            if p.instrument != *i
                || p.sleeve != sleeve
                || p.product != product
                || (p.contract.is_some() && p.contract != contract)
            {
                return Err("buy_identity_changed".into());
            }
            let (units, entry) = combined_entry(p.units, p.entry, units, fill.price)?;
            Position {
                units,
                entry,
                mark: q.bid,
                marked_at: q.oldest_clock(),
                ..p.clone()
            }
        } else {
            Position {
                instrument: i.clone(),
                sleeve,
                product,
                units,
                entry: fill.price,
                mark: q.bid,
                marked_at: q.oldest_clock(),
                exit_intent: None,
                exit_trigger: None,
                decision_id: None,
                strategy_origin: None,
                contract,
                slot,
            }
        };
        self.cash = cash;
        self.positions.insert(i.key.clone(), position);
        self.fills.push(fill);
        Ok(())
    }

    /// Subtract this book's recorded fills from a newly acquired raw quote.
    pub fn restore_quote_depth(&self, key: &str, quote: &mut Quote) {
        let clock = Some(quote.clock());
        for fill in self
            .fills
            .iter()
            .filter(|fill| fill.quote_clock == clock && fill.instrument.key == key)
        {
            quote.consume_up_to(fill);
        }
    }
    pub fn protect(&mut self, now: i64, quotes: &BTreeMap<String, Quote>) -> Result<()> {
        if self.stopped || self.closed {
            return Ok(());
        }
        self.exit_reviews.clear();
        for (key, p) in &mut self.positions {
            let current = quotes
                .get(key)
                .filter(|q| q.fresh(now, MAX_FINANCIAL_AGE_MS) && q.bid <= q.ask)
                .filter(|q| p.accepts_mark(q));
            if let Some(q) = current {
                p.mark = q.bid;
                p.marked_at = q.oldest_clock();
            }
        }
        match self.equity() {
            Ok(equity) => self.high_water = self.high_water.max(equity),
            Err(_) => self.health = "held_mark_value_invalid".into(),
        }
        self.trail_stops(now, quotes)?;
        self.risk_evaluate(now)?;
        let positions = self.positions.clone();
        let policy = self.settings.exit_policy.clone();
        let at_minute = minute(now)?;
        for (key, p) in positions {
            // The cash intraday and options sleeves' session rules come before
            // any plan: MIS squares off at 15:15, carried CNC unwinds at open,
            // and options in handoff/stuck flatten at slot end.
            let session_exit = match p.product {
                Product::Mis if at_minute >= self.mis.square_off_minute => {
                    Some(ExitReason::MisSquareOff)
                }
                Product::Cnc if p.sleeve == SleeveId::CashIntraday => {
                    Some(ExitReason::ConversionUnwind)
                }
                Product::Nrml
                    if p.sleeve == SleeveId::Options
                        && self
                            .options_authority
                            .is_some_and(|auth| auth.exit_due().is_some()) =>
                {
                    Some(ExitReason::SlotEnd)
                }
                _ => None,
            };
            let quote = quotes
                .get(&key)
                .filter(|q| q.fresh(now, MAX_FINANCIAL_AGE_MS) && q.bid <= q.ask)
                .filter(|q| p.accepts_mark(q));
            let intent = p.exit_intent.as_ref();
            let target_hit = quote
                .zip(intent.and_then(|intent| intent.target))
                .is_some_and(|(q, target)| q.bid >= target);
            let stop_hit = quote
                .zip(intent.and_then(|intent| intent.stop))
                .is_some_and(|(q, stop)| q.bid <= stop);
            let time_hit = intent
                .and_then(|intent| intent.time)
                .is_some_and(|time| now >= time);
            let legacy_triggers = || -> Result<Option<ExitReason>> {
                if minute(now)? >= self.settings.legacy_liquidation_minute {
                    return Ok(Some(ExitReason::Time));
                }
                let Some(q) = quote else { return Ok(None) };
                if q.bid.amount()
                    <= p.entry
                        .amount()
                        .checked_mul(self.settings.legacy_stop_multiplier)?
                {
                    return Ok(Some(ExitReason::Stop));
                }
                if q.bid.amount()
                    >= p.entry
                        .amount()
                        .checked_mul(self.settings.legacy_target_multiplier)?
                {
                    return Ok(Some(ExitReason::Target));
                }
                Ok(None)
            };
            use ExitReason::*;
            let reason = (|| -> Result<Option<ExitReason>> {
                if p.exit_trigger.is_some() {
                    return Ok(p.exit_trigger);
                }
                if session_exit.is_some() {
                    return Ok(session_exit);
                }
                if let Some(policy) = &policy {
                    if self.halted && policy.on_halt == HaltMode::Liquidate {
                        return Ok(Some(Halt));
                    }
                    if policy.stop == ExitMode::Execute && stop_hit {
                        return Ok(Some(Stop));
                    }
                    if let Some((q, bps)) = quote.zip(policy.stop_backstop_bps)
                        && (policy.stop == ExitMode::Review
                            || intent.and_then(|i| i.stop).is_none())
                    {
                        let factor = Amount::from_unsigned(u64::from(
                            10_000u32.checked_sub(bps).ok_or("invalid_exit_policy")?,
                        ))
                        .checked_mul(a("0.0001"))?;
                        if q.bid.amount() <= p.entry.amount().checked_mul(factor)? {
                            return Ok(Some(Backstop));
                        }
                    }
                    return Ok((!self.halted)
                        .then(|| {
                            (policy.target == ExitMode::Execute && target_hit)
                                .then_some(Target)
                                .or((policy.time == ExitMode::Execute && time_hit).then_some(Time))
                        })
                        .flatten());
                }
                if self.halted {
                    Ok(Some(Halt))
                } else if self.model_led {
                    Ok(stop_hit
                        .then_some(Stop)
                        .or(target_hit.then_some(Target))
                        .or(time_hit.then_some(Time)))
                } else {
                    legacy_triggers()
                }
            })();
            let reason = match reason {
                Ok(reason) => reason,
                Err(_) => {
                    self.health = "held_exit_execution_failed".into();
                    continue;
                }
            };
            if let Some(reason) = reason {
                self.positions
                    .get_mut(&key)
                    .expect("held position")
                    .exit_trigger = Some(reason);
            }
            let Some(q) = quote else {
                // A receipt for another key leaves this position's mark in place.
                if quotes.contains_key(&key) || Self::stale_mark(&p, now).is_some() {
                    self.health = "held_quote_stale".into();
                }
                continue;
            };
            if let Some(reason) = reason {
                match self.sell_protected(now, &key, q, reason, p.decision_id.as_deref()) {
                    Ok(true) => {}
                    Ok(false) => self.health = "held_exit_depth_insufficient".into(),
                    Err(_) => self.health = "held_exit_execution_failed".into(),
                }
                continue;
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
    /// Carry every MIS lot still open at the session close as CNC. A lot
    /// that reached this point had no fresh bid to square off at, so no
    /// price is invented: the lot keeps its units and entry, only its
    /// product changes, and it is marked to unwind at the next session's
    /// first fresh bid. Returns the conversions it recorded.
    pub fn carry_open_mis(&mut self, now: i64) -> Result<Vec<Conversion>> {
        let mut next = self.clone();
        let mut recorded = Vec::new();
        for (key, position) in next.positions.iter_mut() {
            if position.product != Product::Mis {
                continue;
            }
            let conversion = Conversion {
                at: now,
                instrument_key: key.clone(),
                sleeve: position.sleeve,
                from: Product::Mis,
                to: Product::Cnc,
                units: position.units,
            };
            position.product = Product::Cnc;
            position.exit_trigger = Some(ExitReason::ConversionUnwind);
            recorded.push(conversion);
        }
        next.conversions.extend(recorded.iter().cloned());
        next.reconcile()?;
        *self = next;
        Ok(recorded)
    }

    /// Apply one official corporate action (`Split`, `Bonus`, or ex-date
    /// `Dividend`) to any held CNC lot matching `action.event.symbol()`.
    /// Splits and bonuses scale units and divide entry cost without moving
    /// cash; dividends credit cash on the ex-date with an explicit
    /// `paper_simplification:ex_date_credit` label to match back-adjusted bars.
    pub fn apply_corporate_action(
        &mut self,
        now: i64,
        action: &crate::book::CorporateAction,
    ) -> Result<Option<CorporateAdjustment>> {
        use crate::book::PositionEvent;
        let symbol = action.event.symbol();
        let Some(existing) = self.positions.get(symbol) else {
            return Ok(None);
        };
        if existing.product != Product::Cnc {
            return Ok(None);
        }
        let mut next = self.clone();
        let position = next
            .positions
            .get_mut(symbol)
            .ok_or("corporate_adjustment_without_position")?;
        let units_before = position.units;
        let (units_after, entry_after, cash_delta, note) = match &action.event {
            PositionEvent::Split {
                from_units,
                to_units,
                ..
            } => {
                if *from_units == 0 || *to_units == 0 {
                    return Err("corporate_action_invalid".into());
                }
                let scaled = u128::from(units_before)
                    .checked_mul(u128::from(*to_units))
                    .ok_or("corporate_action_overflow")?;
                if !scaled.is_multiple_of(u128::from(*from_units)) {
                    return Err("corporate_action_fractional_units".into());
                }
                let new_units = u64::try_from(scaled / u128::from(*from_units))?;
                let total_cost = position
                    .entry
                    .amount()
                    .checked_mul(Amount::from_unsigned(units_before))?;
                let new_entry =
                    Price::try_from(total_cost.checked_div(Amount::from_unsigned(new_units))?)?;
                (
                    new_units,
                    new_entry,
                    Amount::ZERO,
                    format!("split:{from_units}:{to_units}"),
                )
            }
            PositionEvent::Bonus { held, bonus, .. } => {
                if *held == 0 || *bonus == 0 {
                    return Err("corporate_action_invalid".into());
                }
                let added = u128::from(units_before)
                    .checked_mul(u128::from(*bonus))
                    .ok_or("corporate_action_overflow")?;
                if !added.is_multiple_of(u128::from(*held)) {
                    return Err("corporate_action_fractional_units".into());
                }
                let new_units = units_before
                    .checked_add(u64::try_from(added / u128::from(*held))?)
                    .ok_or("corporate_action_overflow")?;
                let total_cost = position
                    .entry
                    .amount()
                    .checked_mul(Amount::from_unsigned(units_before))?;
                let new_entry =
                    Price::try_from(total_cost.checked_div(Amount::from_unsigned(new_units))?)?;
                (
                    new_units,
                    new_entry,
                    Amount::ZERO,
                    format!("bonus:{held}:{bonus}"),
                )
            }
            PositionEvent::Dividend { per_unit_paise, .. } => {
                if *per_unit_paise <= 0 {
                    return Err("corporate_action_invalid".into());
                }
                let credit_paise = i64::try_from(
                    i128::from(units_before)
                        .checked_mul(i128::from(*per_unit_paise))
                        .ok_or("corporate_action_overflow")?,
                )?;
                (
                    units_before,
                    position.entry,
                    Amount::from_paise(credit_paise),
                    "paper_simplification:ex_date_credit".into(),
                )
            }
            _ => return Err("corporate_action_invalid".into()),
        };
        let adj = CorporateAdjustment {
            at: now,
            action_id: action.action_id.clone(),
            instrument_key: symbol.to_owned(),
            sleeve: position.sleeve,
            product: position.product,
            units_before,
            units_after,
            entry_after,
            cash_delta,
            note,
        };
        position.units = units_after;
        position.entry = entry_after;
        next.cash = next.cash.checked_add(cash_delta)?;
        next.corporate_adjustments.push(adj.clone());
        next.reconcile()?;
        *self = next;
        Ok(Some(adj))
    }

    /// FIFO leaves the most recent buy units in the book.
    pub fn holding_risk(&self, position: &Position) -> Result<HoldingRisk> {
        let mut remaining = position.units;
        let mut cost = Amount::ZERO;
        for fill in self
            .fills
            .iter()
            .rev()
            .filter(|fill| fill.buy && fill.instrument.key == position.instrument.key)
        {
            let taken = remaining.min(fill.units);
            let basis = fill.notional()?.checked_add(fill.fee)?;
            cost = cost.checked_add(allocate_basis(basis, taken, fill.units)?)?;
            remaining -= taken;
            if remaining == 0 {
                return Ok(HoldingRisk {
                    units: position.units,
                    cost,
                });
            }
        }
        Err("unknown_opening_lot".into())
    }

    fn add_on_risk_fits(
        &self,
        position: &Position,
        stop: Price,
        added_cost: Amount,
        added_units: u64,
        conviction: Amount,
    ) -> Result<bool> {
        let sleeve = position.sleeve;
        let Some(policy) = self.sizing.as_ref().and_then(|p| p.get(sleeve)) else {
            return Ok(false);
        };
        let costs = self.fee_policy(&position.instrument.key)?;
        let stop_fill = Self::execution_with_costs(stop, position.instrument.tick, false, &costs)?;
        self.holding_risk(position)?
            .add(added_units, added_cost)?
            .fits_stop(
                policy,
                self.sleeve_equity(sleeve)?,
                conviction,
                stop_fill,
                &costs,
                CostKind {
                    class: position.instrument.cost_class(),
                    settlement: position.product.settlement(),
                },
            )
    }

    /// Update a held position's exit intent without trading. Only an actual
    /// risk-increasing revision (a wider stop or a later exit) reaches the
    /// risk gate, so a tighter stop is never throttled or refused.
    pub fn revise_exit(
        &mut self,
        now: i64,
        i: &Instrument,
        intent: &ExitIntent,
        decision: &str,
    ) -> Result<bool> {
        if self.stopped || self.closed || self.halted {
            return Ok(false);
        }
        let Some(position) = self.positions.get(&i.key) else {
            return Ok(false);
        };
        let previous = position.exit_intent.clone().unwrap_or_default();
        let merged = previous.merged(intent);
        if position.instrument != *i || position.exit_trigger.is_some() || !merged.valid_for(i.tick)
        {
            return Ok(false);
        }
        if let Some((old, stop)) = previous.stop.zip(merged.stop)
            && stop < old
            && !self.add_on_risk_fits(position, stop, Amount::ZERO, 0, a("1"))?
        {
            return Ok(false);
        }
        let action = revision_action(position.sleeve, &i.key, &previous, &merged, position.mark);
        if let Some(action) = &action
            && matches!(self.risk_admit(action, now)?, Some(Err(_)))
        {
            return Ok(false);
        }
        let position = self.positions.get_mut(&i.key).expect("held position");
        position.exit_intent = Some(merged);
        position.decision_id = Some(decision.into());
        if let Some(action) = &action {
            self.risk_record(action, now)?;
        }
        Ok(true)
    }
    /// Deterministic execution gate; caller commits under its ledger lock.
    /// `Ok(Err(refused))` is a refusal that left the book untouched.
    pub fn execute_plan(
        &mut self,
        now: i64,
        i: &Instrument,
        q: &Quote,
        order: PlanOrder<'_>,
    ) -> Result<std::result::Result<(), Refused>> {
        use Refusal::*;
        let PlanOrder {
            sleeve,
            buy,
            units,
            max_price,
            exit,
            decision,
        } = order;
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
        if Segment::from_key(&i.key) != Some(sleeve.segment()) {
            return refuse(SleeveSegmentMismatch, units_only);
        }
        if let Some(held) = self.positions.get(&i.key)
            && held.sleeve != sleeve
        {
            let reason = if buy { HeldByOtherSleeve } else { NoHeldUnits };
            return refuse(reason, units_only);
        }
        if buy && sleeve == SleeveId::CashIntraday && at_minute >= self.mis.entry_cutoff_minute {
            let facts = RefusalFacts {
                minute: Some(at_minute),
                session_end_minute: Some(self.mis.entry_cutoff_minute),
                ..units_only
            };
            return refuse(MisEntryCutoffReached, facts);
        }
        if buy
            && sleeve == SleeveId::Options
            && let Some(auth) = self.options_authority
            && auth.may_enter(&self.slot_schedule, at_minute).is_none()
        {
            let reason = match auth {
                OptionsAuthority::Stuck { .. } => OptionsSlotStuck,
                OptionsAuthority::Handoff { .. } => OptionsSlotHandoff,
                OptionsAuthority::Active { .. } | OptionsAuthority::Idle { .. } => {
                    OptionsSlotClosed
                }
            };
            let facts = RefusalFacts {
                minute: Some(at_minute),
                ..units_only
            };
            return refuse(reason, facts);
        }
        // Option execution gate: buys require the fresh bounded catalog, while
        // sells of a held lot may use the contract the entry recorded before a
        // catalog exists. Units must be a lot multiple, and no order may hold
        // past expiry. Unknown NSE_FO keys are never treated as cash.
        if Segment::from_key(&i.key) == Some(Segment::NseFo) {
            let session = self.option_session(now)?;
            let contract = if buy {
                self.options
                    .as_ref()
                    .and_then(|catalog| catalog.contract(&i.key))
            } else {
                self.option_contract(&i.key)
            };
            let Some(contract) = contract else {
                return refuse(OptionContractInvalid, units_only);
            };
            if contract.validate().is_err()
                || contract.key != i.key
                || contract.tick != i.tick
                || !units.is_multiple_of(contract.lot_size)
                || (buy && contract.expiry <= session)
                || (!buy && contract.expiry < session)
            {
                let facts = RefusalFacts {
                    lot_size: Some(contract.lot_size),
                    ..units_only
                };
                return refuse(OptionContractInvalid, facts);
            }
            if let Some(freeze) = contract.freeze_quantity.filter(|freeze| units > *freeze) {
                let facts = RefusalFacts {
                    freeze_quantity: Some(freeze),
                    ..units_only
                };
                return refuse(OptionFreezeQuantity, facts);
            }
        }
        if !buy {
            return match self.sell_planned(now, i, q, units, max_price, decision) {
                Ok(outcome) => Ok(outcome),
                Err(_) => refuse(SellExecutionFailed, units_only),
            };
        }
        let product = sleeve.entry_product();
        let exit = if let Some(held) = self.positions.get(&i.key) {
            if held.exit_trigger.is_some() {
                return refuse(ProtectiveExitPending, units_only);
            }
            if held.product != product {
                return refuse(HeldProductMismatch, units_only);
            }
            held.exit_intent.clone().unwrap_or_default().merged(&exit)
        } else {
            exit
        };
        if !exit.valid_for(i.tick) {
            return refuse(ExitIntentInvalid, units_only);
        }
        if let Some(time) = exit.time.filter(|time| *time <= now) {
            return refuse(
                ExitTimePassed,
                RefusalFacts {
                    exit_time_ms: Some(time),
                    ..units_only
                },
            );
        }
        let policy = self.fee_policy(&i.key)?;
        let price = Self::execution_with_costs(q.ask, i.tick, true, &policy)?;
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
        let sleeve_cash = self.sleeve_spendable_cash(sleeve, now)?;
        let affordable = self.size_with_costs(i, q, sleeve_cash, product)?;
        if units > affordable {
            let facts = RefusalFacts {
                affordable_units: Some(affordable),
                price_with_costs: Some(price.amount().to_string()),
                cash: Some(sleeve_cash.to_string()),
                ..units_only
            };
            return refuse(InsufficientCash, facts);
        }
        // Only the sleeve this order spends from reads these marks.
        if let Some(stale) = self.stale_marks_in(now, sleeve).into_iter().next() {
            let facts = RefusalFacts {
                mark_age_ms: Some(stale.age_ms),
                max_age_ms: Some(MAX_FINANCIAL_AGE_MS),
                stale_instrument_key: Some(stale.instrument_key),
                sleeve: Some(stale.sleeve.as_str().to_owned()),
                ..RefusalFacts::default()
            };
            return refuse(StalePositionMark, facts);
        }
        if let Some(held) = self.positions.get(&i.key)
            && let Some(stop) = exit.stop
        {
            let notional = max_price
                .amount()
                .checked_mul(Amount::from_unsigned(units))?;
            let cost = notional.checked_add(
                policy
                    .charge(CostOrder::of(
                        Side::Buy,
                        CostKind {
                            class: i.cost_class(),
                            settlement: product.settlement(),
                        },
                        Money::try_from(notional)?,
                    ))?
                    .amount(),
            )?;
            let widens = held
                .exit_intent
                .as_ref()
                .and_then(|intent| intent.stop)
                .is_some_and(|old| stop < old);
            if (self.sizing.is_some() || widens)
                && !self.add_on_risk_fits(held, stop, cost, units, a("1"))?
            {
                return refuse(SizingPolicyExceeded, units_only);
            }
        }
        // The risk gate comes last so a refused limit never hides a cheaper
        // reason. A sell never reaches this branch: risk cannot block an exit.
        let action = crate::risk::RiskAction::Buy {
            sleeve,
            key: &i.key,
            units,
            price,
        };
        if let Some(Err(refusal)) = self.risk_admit(&action, now)? {
            return refuse(
                RiskExposure(refusal),
                RefusalFacts {
                    units: Some(units),
                    ..RefusalFacts::default()
                },
            );
        }
        let mut next = self.clone();
        next.buy(now, i, q, units, sleeve)?;
        next.model_led = true;
        next.fills.last_mut().expect("fill").decision_id = Some(decision.into());
        let p = next.positions.get_mut(&i.key).expect("bought position");
        p.exit_intent = Some(exit);
        p.decision_id = Some(decision.into());
        next.reconcile()?;
        // One order is one committed action, however it filled.
        next.risk_record(&action, now)?;
        *self = next;
        Ok(Ok(()))
    }
    /// Units of `held` that the next sale of `selling` units sells intraday.
    /// An MIS lot only ever holds units bought this session, so all of them.
    /// Any other lot counts the units bought in `now`'s exchange session,
    /// less what earlier same-session sales already matched.
    fn intraday_units(&self, held: &Position, now: i64, selling: u64) -> Result<u64> {
        if held.product == Product::Mis {
            return Ok(selling);
        }
        let key = &held.instrument.key;
        let today = crate::time::Timestamp::from_epoch_millis(now)?.ist_date();
        let mut bought = 0_u64;
        let mut sold = 0_u64;
        for fill in self.fills.iter().filter(|fill| &fill.instrument.key == key) {
            if crate::time::Timestamp::from_epoch_millis(fill.at)?.ist_date() != today {
                continue;
            }
            if fill.buy {
                bought = bought.saturating_add(fill.units);
            } else {
                sold = sold.saturating_add(fill.intraday_units);
            }
        }
        Ok(selling.min(bought.saturating_sub(sold)))
    }

    fn size_with_costs(
        &self,
        i: &Instrument,
        q: &Quote,
        budget: Amount,
        product: Product,
    ) -> Result<u64> {
        let policy = self.fee_policy(&i.key)?;
        let price = Self::execution_with_costs(q.ask, i.tick, true, &policy)?;
        Ok(policy.affordable_cash_lots(
            price,
            budget,
            i64::try_from(q.ask_units)?,
            CostKind {
                class: i.cost_class(),
                settlement: product.settlement(),
            },
            false,
            0,
        )?)
    }
    /// The legacy momentum entry: a buy for `sleeve` sized to its spendable
    /// cash, in the sleeve's entry product.
    pub fn enter(&mut self, now: i64, sleeve: SleeveId, i: &Instrument, q: &Quote) -> Result<bool> {
        let at_minute = minute(now)?;
        if self.halted
            || self.stopped
            || self.closed
            || at_minute >= self.settings.legacy_entry_cutoff_minute
            || (sleeve == SleeveId::CashIntraday && at_minute >= self.mis.entry_cutoff_minute)
            || (sleeve == SleeveId::Options
                && self
                    .options_authority
                    .is_some_and(|auth| auth.may_enter(&self.slot_schedule, at_minute).is_none()))
            || self.positions.contains_key(&i.key)
            || q.ask < q.bid
            || !q.fresh(now, MAX_FINANCIAL_AGE_MS)
            || !self.stale_marks_in(now, sleeve).is_empty()
        {
            return Ok(false);
        }
        let budget = self.sleeve_spendable_cash(sleeve, now)?;
        let units = self.size_with_costs(i, q, budget, sleeve.entry_product())?;
        if units == 0 {
            return Ok(false);
        }
        let policy = self.fee_policy(&i.key)?;
        let price = Self::execution_with_costs(q.ask, i.tick, true, &policy)?;
        let action = crate::risk::RiskAction::Buy {
            sleeve,
            key: &i.key,
            units,
            price,
        };
        if matches!(self.risk_admit(&action, now)?, Some(Err(_))) {
            return Ok(false);
        }
        self.buy(now, i, q, units, sleeve)?;
        self.risk_record(&action, now)?;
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
    SellExecutionFailed,
    PriceBelowMin,
    ProtectiveExitPending,
    ExitIntentInvalid,
    SizingPolicyExceeded,
    /// The order is larger than the contract's exchange freeze quantity.
    OptionFreezeQuantity,
    /// The instrument is not of the segment the ordering sleeve trades.
    SleeveSegmentMismatch,
    /// Another sleeve holds this instrument; sleeves never share a lot.
    HeldByOtherSleeve,
    /// The sleeve holds this instrument under another product, such as an
    /// MIS lot carried as CNC, which only unwinds.
    HeldProductMismatch,
    /// A cash intraday (MIS) buy at or after the MIS entry cutoff.
    MisEntryCutoffReached,
    /// An options buy outside an active session slot's entry window.
    OptionsSlotClosed,
    /// An options buy while the previous session slot is flattening.
    OptionsSlotHandoff,
    /// An options buy while a stuck options position holds the sleeve.
    OptionsSlotStuck,
    /// The paper risk gate refused the order: a reducing latch, an exposure
    /// cap, a rate window or no equity to measure. Carries the exact code.
    RiskExposure(crate::risk::RiskRefusal),
}
impl Refusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::RiskExposure(refusal) => refusal.code(),
            _ => self.words().0,
        }
    }
    /// The reason in plain words, as the decision brief states it.
    pub fn plain(self) -> &'static str {
        match self {
            Self::RiskExposure(refusal) => match refusal {
                crate::risk::RiskRefusal::Reducing => {
                    "the paper risk limit is reducing, so no new risk"
                }
                crate::risk::RiskRefusal::SleeveReducing => {
                    "this sleeve's risk limit is reducing, so no new risk here"
                }
                crate::risk::RiskRefusal::OrderNotional => {
                    "the order was larger than the per-order risk limit"
                }
                crate::risk::RiskRefusal::PositionExposure => {
                    "the position would exceed its risk limit"
                }
                crate::risk::RiskRefusal::GroupExposure => {
                    "the concentration group would exceed its risk limit"
                }
                crate::risk::RiskRefusal::BuyRate => "the committed-buy window was full",
                crate::risk::RiskRefusal::RevisionRate => {
                    "the risk-increasing revision window was full"
                }
                crate::risk::RiskRefusal::EquityUnavailable => {
                    "the book had no equity to measure risk against"
                }
            },
            _ => self.words().1,
        }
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
                "a held mark in this sleeve was older than the freshness bound",
            ),
            Self::NoHeldUnits => (
                "no_held_units",
                "the book did not hold that many units to sell",
            ),
            Self::PriceBelowMin => (
                "price_below_min",
                "the bid with costs was below the plan's minimum price",
            ),
            Self::ProtectiveExitPending => {
                ("protective_exit_pending", "the position is already exiting")
            }
            Self::ExitIntentInvalid => (
                "exit_intent_invalid",
                "the combined exit instructions are invalid",
            ),
            Self::SizingPolicyExceeded => (
                "sizing_policy_exceeded",
                "the whole position exceeds the sleeve's stop risk budget",
            ),
            Self::OptionFreezeQuantity => (
                "option_freeze_quantity",
                "the order is larger than the contract's freeze quantity",
            ),
            Self::SellExecutionFailed => (
                "sell_execution_failed",
                "the paper sale could not be priced or reconciled",
            ),
            Self::SellCashNegative => (
                "sell_cash_negative",
                "the sell's costs would leave cash negative",
            ),
            Self::SleeveSegmentMismatch => (
                "sleeve_segment_mismatch",
                "the instrument is not traded by this sleeve",
            ),
            Self::HeldByOtherSleeve => (
                "held_by_other_sleeve",
                "another sleeve already holds this instrument",
            ),
            Self::HeldProductMismatch => (
                "held_product_mismatch",
                "the sleeve holds this instrument under another product",
            ),
            Self::MisEntryCutoffReached => (
                "mis_entry_cutoff_reached",
                "intraday entries stop at the MIS entry cutoff",
            ),
            Self::OptionsSlotClosed => (
                "options_slot_closed",
                "options entries are closed outside an active slot entry window",
            ),
            Self::OptionsSlotHandoff => (
                "options_slot_handoff",
                "options entries wait while the previous slot flattens",
            ),
            Self::OptionsSlotStuck => (
                "options_slot_stuck",
                "options entries are blocked while an options position is stuck",
            ),
            Self::RiskExposure(refusal) => {
                (refusal.code(), "the paper risk limit refused the order")
            }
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
    /// The held instrument whose stale mark refused the order, and its sleeve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale_instrument_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleeve: Option<String>,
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
    /// The contract's exchange freeze quantity that the order exceeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeze_quantity: Option<u64>,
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
    /// Keep the newest receipt this sample has seen and report whether it
    /// replaced the previous one.
    pub fn observe_intraday(&mut self, features: crate::intraday::Features) -> bool {
        let clock = features.clock;
        if !clock.same_session(clock.receipt)
            || clock.source <= 0
            || clock.source > clock.receipt
            || self
                .intraday
                .as_ref()
                .is_some_and(|old| !clock.replaces(old.clock))
        {
            return false;
        }
        self.executable.clone_from(&features.touch);
        self.intraday = Some(features);
        true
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
                crate::intraday::Clock::at(q.source, q.receipt),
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
        crate::decision::apply_receipt_with_entries(
            self,
            crate::decision::ProtectionReceipt {
                session,
                at_ms: now,
                expiry_cutoff_minute: None,
            },
            quotes.clone(),
            entries,
        )?;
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
    pub session_vwap: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_bid: Option<Price>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_bid_qty: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_ask: Option<Price>,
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
            etf: false,
            key: "NSE_EQ|A".into(),
            symbol: "A".into(),
            series: "EQ".into(),
            tick: Price::try_from(a("0.05")).unwrap(),
        };
        let quote = |bid: &str| Quote {
            bid: Price::try_from(a(bid)).unwrap(),
            ask: Price::try_from(a(bid)).unwrap(),
            bid_units: 10,
            deeper_bids: Vec::new(),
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
                sleeve: SleeveId::CashIntraday,
                product: Product::Mis,
                units: 1,
                entry: Price::try_from(a("100")).unwrap(),
                mark: Price::try_from(a("100")).unwrap(),
                marked_at: now,
                exit_intent: Some(ExitIntent {
                    target: Some(Price::try_from(a("110")).unwrap()),
                    stop: Some(Price::try_from(a("90")).unwrap()),
                    time: None,
                }),
                exit_trigger: None,
                decision_id: Some("d1".into()),
                strategy_origin: None,
                contract: None,
                slot: None,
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
                    sleeve: SleeveId::CashIntraday,
                    product: Product::Mis,
                    units: 1,
                    entry: Price::try_from(a("100")).unwrap(),
                    mark: Price::try_from(a("100")).unwrap(),
                    marked_at: now,
                    exit_intent: Some(ExitIntent {
                        target: Some(Price::try_from(a("110")).unwrap()),
                        stop: Some(Price::try_from(a("90")).unwrap()),
                        time: None,
                    }),
                    exit_trigger: None,
                    decision_id: None,
                    strategy_origin: None,
                    contract: None,
                    slot: None,
                },
            );
            assert!(
                book.revise_exit(
                    now,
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
    fn partial_exit_patches_keep_the_existing_stop() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-16T10:00:00+05:30")
            .unwrap()
            .timestamp_millis();
        let price = |v: &str| Price::try_from(a(v)).unwrap();
        let instrument = Instrument {
            etf: false,
            key: "NSE_EQ|A".into(),
            symbol: "A".into(),
            series: "EQ".into(),
            tick: price("0.05"),
        };
        let quote = Quote {
            bid: price("100"),
            ask: price("100"),
            bid_units: 10,
            deeper_bids: Vec::new(),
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
                PlanOrder {
                    sleeve: SleeveId::CashIntraday,
                    buy: true,
                    units: 1,
                    max_price: price("200"),
                    exit,
                    decision,
                },
            )
            .unwrap()
            .unwrap()
        };
        buy(&mut book, protected.clone(), "d1");
        buy(
            &mut book,
            ExitIntent {
                time: Some(now + 1000),
                ..ExitIntent::default()
            },
            "d2",
        );
        let held = &book.positions[&instrument.key];
        assert_eq!(held.units, 2);
        assert_eq!(
            held.exit_intent,
            Some(ExitIntent {
                time: Some(now + 1000),
                ..protected
            })
        );
        assert!(
            book.revise_exit(
                now,
                &instrument,
                &ExitIntent {
                    target: Some(price("120")),
                    ..ExitIntent::default()
                },
                "d3"
            )
            .unwrap()
        );
        assert_eq!(
            book.positions[&instrument.key]
                .exit_intent
                .as_ref()
                .unwrap()
                .stop,
            Some(price("90"))
        );
    }

    #[test]
    fn a_partial_protective_exit_continues_after_the_bid_recovers() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-10-16T10:00:00+05:30").unwrap();
        let session = at.date_naive();
        let now = at.timestamp_millis();
        let price = |v: &str| Price::try_from(a(v)).unwrap();
        let instrument = Instrument {
            etf: false,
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
                    deeper_bids: Vec::new(),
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
            PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 5,
                max_price: price("200"),
                exit: ExitIntent::default(),
                decision: "d1",
            },
        )
        .unwrap()
        .unwrap();
        book.revise_exit(
            now,
            &instrument,
            &ExitIntent {
                stop: Some(price("101")),
                ..ExitIntent::default()
            },
            "stop",
        )
        .unwrap();
        let mut thin = quotes(now, 2);
        thin.get_mut(&instrument.key)
            .unwrap()
            .deeper_bids
            .push(BidLevel {
                price: price("99"),
                units: 1,
            });
        book.apply_at(session, now, &thin, &[]).unwrap();
        assert_eq!(book.positions[&instrument.key].units, 2);
        assert_eq!(
            book.fills[1..]
                .iter()
                .map(|fill| (fill.expected_price, fill.units))
                .collect::<Vec<_>>(),
            [(price("100"), 2), (price("99"), 1)]
        );
        assert_eq!(book.health, "held_exit_depth_insufficient");
        let at = now + 2_000;
        let mut recovered = quotes(at, 3);
        let q = recovered.get_mut(&instrument.key).unwrap();
        q.bid = price("103");
        q.ask = price("103");
        book.apply_at(session, at, &recovered, &[]).unwrap();
        assert!(book.positions.is_empty(), "full depth liquidates");
        assert_eq!(
            book.fills.last().unwrap().exit_reason,
            Some(ExitReason::Stop)
        );
        assert_eq!(book.health, "scanning");
    }

    #[test]
    fn a_tick_bid_stays_executable_and_a_sell_limit_is_a_floor() {
        let now = 1_792_122_300_000;
        let tick = Price::parse("0.05").unwrap();
        let price = Price::parse("100").unwrap();
        let mut book = Portfolio::with_capital(a("5000"));
        book.costs = Some(
            serde_json::from_str(include_str!(
                "../../../fixtures/test-legacy-paper-costs.json"
            ))
            .unwrap(),
        );
        assert_eq!(
            Portfolio::execution_with_costs(tick, tick, false, book.costs.as_ref().unwrap())
                .unwrap(),
            tick
        );
        let i = Instrument {
            etf: false,
            key: "NSE_EQ|A".into(),
            symbol: "A".into(),
            series: "EQ".into(),
            tick,
        };
        let q = Quote {
            bid: price,
            ask: price,
            bid_units: 10,
            deeper_bids: Vec::new(),
            ask_units: 10,
            source: now,
            receipt: now,
        };
        book.execute_plan(
            now,
            &i,
            &q,
            PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: Price::parse("101").unwrap(),
                exit: ExitIntent::default(),
                decision: "buy",
            },
        )
        .unwrap()
        .unwrap();
        assert!(
            book.execute_plan(
                now,
                &i,
                &q,
                PlanOrder {
                    sleeve: SleeveId::CashIntraday,
                    buy: false,
                    units: 10,
                    max_price: price,
                    exit: ExitIntent::default(),
                    decision: "sell"
                }
            )
            .unwrap()
            .is_err()
        );
        assert_eq!(book.positions[&i.key].units, 10);
    }
    #[test]
    fn protection_keeps_other_fills_when_one_sell_cannot_pay_its_fee() {
        let now = 1_792_122_300_000;
        let session = super::local(now).unwrap().date_naive();
        let price = |value| Price::parse(value).unwrap();
        let mut book = Portfolio::with_capital(a("425"));
        book.costs = Some(serde_json::from_value(serde_json::json!({"brokerage_per_order": "10", "brokerage_bps": "0", "exchange_bps": "0", "sebi_bps": "0", "stamp_duty_buy_bps": "0", "gst_bps": "0", "dp_charge_per_sell": "0", "stt": {"equity": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}, "etf": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}, "option": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}}, "stt_rounding": "exact", "slippage_bps": "0", "rounding_increment": null})).unwrap());
        let quote = |bid| Quote {
            bid: price(bid),
            ask: price("100"),
            bid_units: 2,
            ask_units: 2,
            deeper_bids: Vec::new(),
            source: now,
            receipt: now,
        };
        let mut quotes = BTreeMap::new();
        for (key, bid) in [("NSE_EQ|A", "0.05"), ("NSE_EQ|B", "90")] {
            let i = Instrument {
                etf: false,
                key: key.into(),
                symbol: key.into(),
                series: "EQ".into(),
                tick: price("0.05"),
            };
            book.execute_plan(
                now,
                &i,
                &quote("100"),
                PlanOrder {
                    sleeve: SleeveId::CashIntraday,
                    buy: true,
                    units: 2,
                    max_price: price("100"),
                    exit: ExitIntent {
                        stop: Some(price("95")),
                        ..ExitIntent::default()
                    },
                    decision: "open",
                },
            )
            .unwrap()
            .unwrap();
            quotes.insert(key.into(), quote(bid));
        }
        book.apply_at(session, now, &quotes, &[]).unwrap();
        assert_eq!(book.health, "held_exit_execution_failed");
        assert!(book.positions.contains_key("NSE_EQ|A"));
        assert!(!book.positions.contains_key("NSE_EQ|B"));
        assert_eq!(book.cash, a("175"));
        book.reconcile().unwrap();
    }
}

#[cfg(test)]
mod stale_mark_scope_tests {
    use super::*;
    /// The legacy `enter` path must wait only for marks in its own sleeve.
    #[test]
    fn legacy_entries_wait_only_for_their_own_sleeve() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:00:00+05:30")
            .unwrap()
            .timestamp_millis();
        let price = |v: &str| Price::try_from(a(v)).unwrap();
        let held = |key: &str, marked_at: i64| Position {
            instrument: Instrument {
                etf: false,
                key: key.into(),
                symbol: "FIXTURE".into(),
                series: if key.starts_with("NSE_FO|") {
                    "OPT"
                } else {
                    "EQ"
                }
                .into(),
                tick: price("0.05"),
            },
            sleeve: if key.starts_with("NSE_FO|") {
                SleeveId::Options
            } else {
                SleeveId::CashIntraday
            },
            product: if key.starts_with("NSE_FO|") {
                Product::Nrml
            } else {
                Product::Mis
            },
            units: 1,
            entry: price("100"),
            mark: price("100"),
            marked_at,
            exit_intent: None,
            exit_trigger: None,
            decision_id: None,
            strategy_origin: None,
            contract: None,
            slot: None,
        };
        let cash = Instrument {
            etf: false,
            key: "NSE_EQ|INE000000001".into(),
            symbol: "FIXTURE".into(),
            series: "EQ".into(),
            tick: price("0.05"),
        };
        let quote = Quote {
            bid: price("100"),
            ask: price("100"),
            bid_units: 10,
            deeper_bids: Vec::new(),
            ask_units: 10,
            source: now - 100,
            receipt: now - 100,
        };
        let mut book = Portfolio::with_capital(a("5000"));
        book.costs = Some(
            serde_json::from_str(include_str!(
                "../../../fixtures/test-legacy-paper-costs.json"
            ))
            .unwrap(),
        );
        book.positions.insert(
            "NSE_FO|NIFTY26DEC25000CE".into(),
            held("NSE_FO|NIFTY26DEC25000CE", now - 600_000),
        );
        assert!(
            book.enter(now, SleeveId::CashIntraday, &cash, &quote)
                .unwrap(),
            "an old options mark must not block a cash entry"
        );
        let mut own = Portfolio::with_capital(a("5000"));
        own.costs = book.costs.clone();
        own.positions.insert(
            "NSE_EQ|INE000000009".into(),
            held("NSE_EQ|INE000000009", now - 600_000),
        );
        assert!(
            !own.enter(now, SleeveId::CashIntraday, &cash, &quote)
                .unwrap(),
            "an old mark in the same sleeve still waits for a fresh quote"
        );
    }
}

#[cfg(test)]
mod quote_order_tests {
    use super::*;
    use crate::intraday::{Clock, Levels, Receipt};
    fn price(v: &str) -> Price {
        Price::try_from(a(v)).unwrap()
    }
    fn quote(bid: &str, source: i64, receipt: i64) -> Quote {
        Quote {
            bid: price(bid),
            ask: price(bid),
            bid_units: 10,
            deeper_bids: Vec::new(),
            ask_units: 10,
            source,
            receipt,
        }
    }
    /// The provider can stamp two updates in one millisecond. The book must
    /// keep the later frame, and it must still ignore one that is older.
    #[test]
    fn an_intraday_sample_keeps_arrival_order_within_one_millisecond() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:00:00+05:30")
            .unwrap()
            .timestamp_millis();
        let receipt = at + 1;
        let mut sample = Sample::default();
        let observe = |sample: &mut Sample, bid: &str, clock: Clock| {
            let touch = quote(bid, clock.source, clock.receipt);
            sample.observe_intraday(crate::intraday::Features::reduce(Receipt {
                clock,
                vwap: None,
                volume: None,
                buy_quantity: None,
                sell_quantity: None,
                touch: Some(touch),
                levels: Levels::default(),
            }));
        };
        let frame = |source: i64, receipt: i64, sequence: u64| Clock {
            source,
            receipt,
            sequence,
        };
        observe(&mut sample, "120", frame(at, receipt, 1));
        observe(&mut sample, "90", frame(at, receipt, 2));
        assert_eq!(
            sample.executable.as_ref().unwrap().bid,
            price("90"),
            "a later frame in the same millisecond is a distinct update"
        );
        observe(&mut sample, "120", frame(at, receipt, 1));
        assert_eq!(
            sample.executable.as_ref().unwrap().bid,
            price("90"),
            "a repeat of the same frame never brings back consumed depth"
        );
        observe(&mut sample, "80", frame(at, receipt, 3));
        assert_eq!(
            sample.executable.as_ref().unwrap().bid,
            price("80"),
            "a frame that advances the same source time replaces the touch"
        );
        observe(&mut sample, "90", frame(at - 1, receipt, 9));
        assert_eq!(
            sample.executable.as_ref().unwrap().bid,
            price("80"),
            "an older source time never replaces a newer touch"
        );
        observe(&mut sample, "90", frame(at, receipt - 1, 9));
        assert_eq!(
            sample.executable.as_ref().unwrap().bid,
            price("80"),
            "an older receipt never replaces a newer touch"
        );
    }
    /// A delayed REST read can still be inside the two-second window after a
    /// newer pushed quote superseded it. It must not price a stop.
    #[test]
    fn a_quote_older_than_the_held_mark_cannot_execute_a_stop() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:00:00+05:30")
            .unwrap()
            .timestamp_millis();
        let instrument = Instrument {
            etf: false,
            key: "NSE_EQ|INE000000001".into(),
            symbol: "FIXTURE".into(),
            series: "EQ".into(),
            tick: price("0.05"),
        };
        let mut book = Portfolio::with_capital(a("5000"));
        book.model_led = true;
        book.costs = Some(
            serde_json::from_str(include_str!(
                "../../../fixtures/test-legacy-paper-costs.json"
            ))
            .unwrap(),
        );
        book.execute_plan(
            now - 1_000,
            &instrument,
            &quote("100", now - 1_000, now - 1_000),
            PlanOrder {
                sleeve: SleeveId::CashIntraday,
                buy: true,
                units: 2,
                max_price: price("101"),
                exit: ExitIntent {
                    stop: Some(price("95")),
                    ..ExitIntent::default()
                },
                decision: "d1",
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(book.positions[&instrument.key].marked_at, now - 1_000);
        let newer = quote("120", now - 100, now - 100);
        book.protect(now, &BTreeMap::from([(instrument.key.clone(), newer)]))
            .unwrap();
        assert_eq!(book.positions[&instrument.key].mark, price("120"));
        let delayed = quote("90", now - 900, now - 400);
        book.protect(now, &BTreeMap::from([(instrument.key.clone(), delayed)]))
            .unwrap();
        assert!(
            book.positions.contains_key(&instrument.key),
            "a quote older than the mark must not execute the stop"
        );
        assert_eq!(book.positions[&instrument.key].mark, price("120"));
        let crossing = quote("90", now - 50, now - 50);
        book.protect(now, &BTreeMap::from([(instrument.key.clone(), crossing)]))
            .unwrap();
        assert!(
            !book.positions.contains_key(&instrument.key),
            "a fresh later quote still executes the latched stop"
        );
        book.reconcile().unwrap();
    }
}
