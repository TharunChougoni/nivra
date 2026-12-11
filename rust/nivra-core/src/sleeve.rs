//! Capital sleeves and book-aware order sizing.
//!
//! One book holds one cash balance. Each sleeve's share of it is derived from
//! the allocation ledger and the fills its own orders recorded, so cash keeps
//! a single owner and `Portfolio::reconcile` can check the split. `size`
//! turns a sleeve's state and its configured policy into whole lots.
use crate::book::{SleeveId, SlotSchedule};
use crate::execution::{Portfolio, Result};
use crate::finance::{Amount, CostKind, CostOrder, CostStack, Money, Price, Side};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod pnl;
pub use pnl::{session_decision_pnl, session_strategy_pnl};

pub(crate) const SOURCES: &[&[u8]] =
    &[include_bytes!("sleeve.rs"), include_bytes!("sleeve/pnl.rs")];

/// One entry of the book's allocation ledger. Entries are only appended.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Allocation {
    pub at_ms: i64,
    pub sleeve: SleeveId,
    pub amount: Amount,
    pub reason: String,
}

/// One sleeve's state, derived from the book. `pnl` is marked equity minus
/// allocated capital and `exposure` is the holdings at their entry prices.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct SleeveView {
    pub sleeve: SleeveId,
    pub capital: Amount,
    pub cash: Amount,
    pub equity: Amount,
    pub pnl: Amount,
    pub exposure: Amount,
    pub open_positions: usize,
}

/// How old one sleeve's held marks are at one clock. Nothing held means no
/// age: a sleeve that holds nothing has no valuation to age.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SleeveEvidence {
    pub sleeve: SleeveId,
    pub open_positions: usize,
    /// Age of the oldest held mark at the clock the caller sampled.
    pub oldest_mark_age_ms: Option<i64>,
    /// Held marks older than the executable bound.
    pub stale_marks: usize,
    pub max_age_ms: i64,
}

/// How one sleeve sizes a buy. Basis points are of the sleeve's equity.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SizingPolicy {
    /// Sleeve equity lost if the stop fills, round-trip costs included.
    pub risk_per_trade_bps: u32,
    /// Largest single position.
    pub max_position_bps: u32,
    /// Open positions the sleeve may hold.
    pub max_positions: u32,
    /// Below this notional the buy is refused rather than placed as dust.
    pub min_order_rupees: Amount,
}

impl SizingPolicy {
    /// The shipped cash-sleeve policy, for offline replays that name none.
    pub fn shipped_cash() -> Self {
        Self {
            risk_per_trade_bps: 50,
            max_position_bps: 4000,
            max_positions: 3,
            min_order_rupees: Amount::from_integer(200),
        }
    }
    pub fn validate(&self) -> Result<()> {
        if !(1..=10_000).contains(&self.risk_per_trade_bps)
            || !(1..=10_000).contains(&self.max_position_bps)
            || self.max_positions == 0
            || self.min_order_rupees < Amount::ZERO
        {
            return Err("invalid_sizing_policy".into());
        }
        Ok(())
    }
}

/// The runtime sizing policies a book sizes buys with, one entry per sleeve
/// an explicit source named. A sleeve without an entry is unfunded and its
/// buys are refused: no sleeve is ever sized by another sleeve's policy.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SleevePolicies(BTreeMap<SleeveId, SizingPolicy>);

impl SleevePolicies {
    /// The policies of the funded sleeves. `explicit` names each funded
    /// sleeve's policy; a funded sleeve without one is `sleeve_policy_missing`,
    /// so a product newly admitted to a book must bring its own policy. An
    /// unfunded sleeve keeps no entry, so its buys are refused instead of
    /// inheriting another sleeve's sizing.
    pub fn funded(
        book: &Portfolio,
        explicit: impl Fn(SleeveId) -> Option<SizingPolicy>,
    ) -> Result<Self> {
        let mut policies = BTreeMap::new();
        for sleeve in SleeveId::ALL {
            if book.sleeve_allocation(sleeve)? > Amount::ZERO {
                let policy = explicit(sleeve).ok_or("sleeve_policy_missing")?;
                policy.validate()?;
                policies.insert(sleeve, policy);
            }
        }
        Ok(Self(policies))
    }

    /// A funded sleeve's explicit policy. `None` for an unfunded sleeve.
    pub fn get(&self, sleeve: SleeveId) -> Option<&SizingPolicy> {
        self.0.get(&sleeve)
    }
}

/// The options sleeve and the shared shape of every sleeve's limits: its
/// capital, sizing policy, session loss limit, drawdown limit (both in basis
/// points of the sleeve's own equity) and session slot schedule.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SleeveConfig {
    pub capital: Amount,
    pub sizing: SizingPolicy,
    pub loss_bps: u32,
    pub drawdown_bps: u32,
    #[serde(default)]
    pub slot_schedule: SlotSchedule,
}

/// The cash intraday sleeve: MIS entries that stop at `entry_cutoff_minute`
/// and square off at `square_off_minute`, both IST minutes since midnight.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IntradaySleeveConfig {
    pub capital: Amount,
    pub sizing: SizingPolicy,
    pub loss_bps: u32,
    pub drawdown_bps: u32,
    #[serde(default = "default_entry_cutoff_minute")]
    pub entry_cutoff_minute: u32,
    #[serde(default = "default_square_off_minute")]
    pub square_off_minute: u32,
}

fn default_entry_cutoff_minute() -> u32 {
    MisWindow::NSE.entry_cutoff_minute
}

fn default_square_off_minute() -> u32 {
    MisWindow::NSE.square_off_minute
}

/// The cash swing sleeve. It holds across sessions by design, so it has no
/// session loss limit: one bad day must not stop it buying. Only its
/// drawdown limit latches it, and `loss_bps` is not a field it accepts.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SwingSleeveConfig {
    pub capital: Amount,
    pub sizing: SizingPolicy,
    pub drawdown_bps: u32,
    /// Same-day spendable credit on CNC delivery sale proceeds, in bps
    /// (NSE T+1 default: 8000 = 80%). Remainder settles on D+1.
    #[serde(default = "default_swing_sale_credit_bps")]
    pub sale_credit_bps: u32,
    /// Maximum adverse opening shortfall (in bps vs official open / plan
    /// reference price) before an opening swing order is abandoned.
    #[serde(default = "default_swing_max_shortfall_bps")]
    pub max_shortfall_bps: u32,
    /// Opening rebalance window start (IST minute since midnight; default 09:15 = 555).
    #[serde(default = "default_swing_open_from_minute")]
    pub open_from_minute: u32,
    /// Opening rebalance window end (IST minute since midnight; default 09:45 = 585).
    #[serde(default = "default_swing_open_until_minute")]
    pub open_until_minute: u32,
}

fn default_swing_sale_credit_bps() -> u32 {
    8_000
}

fn default_swing_max_shortfall_bps() -> u32 {
    150
}

fn default_swing_open_from_minute() -> u32 {
    555
}

fn default_swing_open_until_minute() -> u32 {
    585
}

/// When MIS entries stop and when open MIS lots square off, in IST minutes
/// since midnight.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MisWindow {
    pub entry_cutoff_minute: u32,
    pub square_off_minute: u32,
}

impl MisWindow {
    /// 15:05 and 15:15 IST: ten minutes before the exchange's MIS square-off.
    pub const NSE: Self = Self {
        entry_cutoff_minute: 905,
        square_off_minute: 915,
    };
}

impl Default for MisWindow {
    fn default() -> Self {
        Self::NSE
    }
}

/// One sleeve's limits as every consumer reads them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SleeveTerms<'a> {
    pub capital: Amount,
    pub sizing: &'a SizingPolicy,
    /// `None` for the swing sleeve, which has no session loss limit.
    pub loss_bps: Option<u32>,
    pub drawdown_bps: u32,
}

/// Each sleeve's loss and drawdown limits, attached to a book at runtime.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SleeveLimits(pub BTreeMap<SleeveId, (Option<u32>, u32)>);

impl SleeveLimits {
    pub fn loss_bps(&self, sleeve: SleeveId) -> Option<u32> {
        self.0.get(&sleeve).and_then(|(loss, _)| *loss)
    }

    pub fn drawdown_bps(&self, sleeve: SleeveId) -> Option<u32> {
        self.0.get(&sleeve).map(|(_, drawdown)| *drawdown)
    }
}

/// The paper config's `sleeves`: one block per sleeve. The book's capital is
/// their sum; there is no second capital figure to disagree with it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SleeveConfigs {
    pub options: SleeveConfig,
    pub cash_intraday: IntradaySleeveConfig,
    pub cash_swing: SwingSleeveConfig,
}

impl SleeveConfigs {
    pub fn terms(&self, sleeve: SleeveId) -> SleeveTerms<'_> {
        match sleeve {
            SleeveId::Options => SleeveTerms {
                capital: self.options.capital,
                sizing: &self.options.sizing,
                loss_bps: Some(self.options.loss_bps),
                drawdown_bps: self.options.drawdown_bps,
            },
            SleeveId::CashIntraday => SleeveTerms {
                capital: self.cash_intraday.capital,
                sizing: &self.cash_intraday.sizing,
                loss_bps: Some(self.cash_intraday.loss_bps),
                drawdown_bps: self.cash_intraday.drawdown_bps,
            },
            SleeveId::CashSwing => SleeveTerms {
                capital: self.cash_swing.capital,
                sizing: &self.cash_swing.sizing,
                loss_bps: None,
                drawdown_bps: self.cash_swing.drawdown_bps,
            },
        }
    }

    pub fn mis_window(&self) -> MisWindow {
        MisWindow {
            entry_cutoff_minute: self.cash_intraday.entry_cutoff_minute,
            square_off_minute: self.cash_intraday.square_off_minute,
        }
    }

    /// The book's capital: the sum of the sleeves.
    pub fn capital(&self) -> Result<Amount> {
        SleeveId::ALL.iter().try_fold(Amount::ZERO, |sum, sleeve| {
            Ok(sum.checked_add(self.terms(*sleeve).capital)?)
        })
    }

    /// The sleeves whose one trade may risk more than their daily loss limit,
    /// as `(sleeve, risk_per_trade_bps, loss_bps)`. Sizing still caps every
    /// buy at the sleeve's daily loss room, so a book may run on such a file;
    /// `planner config-check` refuses one. The swing sleeve has no loss limit.
    pub fn trade_risk_above_loss_limit(&self) -> impl Iterator<Item = (SleeveId, u32, u32)> + '_ {
        SleeveId::ALL.into_iter().filter_map(|sleeve| {
            let terms = self.terms(sleeve);
            let risk = terms.sizing.risk_per_trade_bps;
            terms
                .loss_bps
                .filter(|loss| risk > *loss)
                .map(|loss| (sleeve, risk, loss))
        })
    }

    /// Every sleeve's policy and limits hold, the MIS window sits inside the
    /// trading session that ends at `session_end_minute`, and the book holds
    /// some capital.
    pub fn validate(&self, session_end_minute: u32) -> Result<()> {
        for sleeve in SleeveId::ALL {
            let terms = self.terms(sleeve);
            terms.sizing.validate()?;
            if terms.capital < Amount::ZERO {
                return Err("sleeve_capital_invalid".into());
            }
            if terms
                .loss_bps
                .into_iter()
                .chain([terms.drawdown_bps])
                .any(|bps| !(1..=10_000).contains(&bps))
            {
                return Err("sleeve_risk_limit_invalid".into());
            }
        }
        let window = self.mis_window();
        if !(window.entry_cutoff_minute <= window.square_off_minute
            && window.square_off_minute < session_end_minute)
        {
            return Err("mis_window_invalid".into());
        }
        if !((1..=10_000).contains(&self.cash_swing.sale_credit_bps)
            && (1..=5_000).contains(&self.cash_swing.max_shortfall_bps)
            && self.cash_swing.open_from_minute < self.cash_swing.open_until_minute
            && self.cash_swing.open_until_minute <= session_end_minute)
        {
            return Err("swing_config_invalid".into());
        }
        if self.capital()? <= Amount::ZERO {
            return Err("positive_paper_capital_required".into());
        }
        Ok(())
    }

    pub fn policies(&self) -> SleevePolicies {
        SleevePolicies(
            SleeveId::ALL
                .iter()
                .map(|sleeve| (*sleeve, self.terms(*sleeve).sizing.clone()))
                .collect(),
        )
    }

    pub fn limits(&self) -> SleeveLimits {
        SleeveLimits(
            SleeveId::ALL
                .iter()
                .map(|sleeve| {
                    let terms = self.terms(*sleeve);
                    (*sleeve, (terms.loss_bps, terms.drawdown_bps))
                })
                .collect(),
        )
    }

    /// The opening allocation ledger of a fresh book. A sleeve with no
    /// capital gets no entry.
    pub fn allocations(&self, at_ms: i64) -> Vec<Allocation> {
        SleeveId::ALL
            .iter()
            .filter(|sleeve| self.terms(**sleeve).capital > Amount::ZERO)
            .map(|sleeve| Allocation {
                at_ms,
                sleeve: *sleeve,
                amount: self.terms(*sleeve).capital,
                reason: "config_sleeves".into(),
            })
            .collect()
    }
}

/// The book state and order facts one sizing decision reads.
#[derive(Clone, Copy)]
pub struct HoldingRisk {
    pub units: u64,
    /// Remaining acquisition cost, including the buy fees.
    pub cost: Amount,
}

impl Default for HoldingRisk {
    fn default() -> Self {
        Self {
            units: 0,
            cost: Amount::ZERO,
        }
    }
}

impl HoldingRisk {
    pub fn add(self, units: u64, cost: Amount) -> Result<Self> {
        Ok(Self {
            units: self
                .units
                .checked_add(units)
                .ok_or("position_units_overflow")?,
            cost: self.cost.checked_add(cost)?,
        })
    }

    pub fn fits_stop(
        self,
        policy: &SizingPolicy,
        equity: Amount,
        conviction: Amount,
        stop_fill: Price,
        costs: &CostStack,
        kind: CostKind,
    ) -> Result<bool> {
        let budget = bps(equity.max(Amount::ZERO), whole(policy.risk_per_trade_bps))?
            .checked_mul(conviction)?;
        Ok(self.loss_at_stop(stop_fill, costs, kind)? <= budget)
    }

    /// What the holding loses if its stop fills at `stop_fill`: the cost left
    /// less the sale proceeds, plus the sale fee.
    pub fn loss_at_stop(
        self,
        stop_fill: Price,
        costs: &CostStack,
        kind: CostKind,
    ) -> Result<Amount> {
        let exit = stop_fill
            .amount()
            .checked_mul(Amount::from_unsigned(self.units))?;
        // The exit settles as the lot does: an MIS lot's sale is intraday,
        // anything else is estimated as a delivery sale, the higher STT.
        let fee = costs
            .charge(CostOrder::of(Side::Sell, kind, Money::try_from(exit)?))?
            .amount();
        Ok(self.cost.checked_sub(exit)?.checked_add(fee)?)
    }
}

pub struct SizingInput<'a> {
    pub sleeve_equity: Amount,
    pub sleeve_cash: Amount,
    pub open_positions: u32,
    /// False when the buy adds to a position the sleeve already holds.
    pub opens_position: bool,
    /// Value of the units of this instrument already held, which count
    /// against the position cap.
    pub held_value: Amount,
    pub held_risk: HoldingRisk,
    pub tick: Price,
    /// The worst fill price the order accepts.
    pub max_price: Price,
    pub stop: Price,
    pub ask_units: u64,
    pub lot: u64,
    pub costs: &'a CostStack,
    /// The statutory class whose STT table applies to this instrument, and
    /// how the lot settles: an MIS lot is intraday on both sides.
    pub kind: CostKind,
    /// Scales the risk budget, in (0, 1].
    pub conviction: Amount,
    /// What the sleeve may still lose today before its daily loss latch
    /// fires: the limit less today's loss, floored at zero. `None` for a
    /// sleeve with no session loss limit or a book with no risk policy.
    pub loss_room: Option<Amount>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SizingRefusal {
    SleevePositionsFull,
    StopNotBelowPrice,
    SizeBelowLot,
    SleeveCashInsufficient,
    SizeBelowMinOrder,
    PolicyExceeded,
    /// The buy, even at one lot, could lose more at its stop than the
    /// sleeve's daily loss limit has left.
    SleeveLossRoomInsufficient,
}

impl SizingRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::SleevePositionsFull => "sleeve_positions_full",
            Self::StopNotBelowPrice => "size_stop_not_below_price",
            Self::SizeBelowLot => "size_below_lot",
            Self::SleeveCashInsufficient => "sleeve_cash_insufficient",
            Self::SizeBelowMinOrder => "size_below_min_order",
            Self::PolicyExceeded => "sizing_policy_exceeded",
            Self::SleeveLossRoomInsufficient => "sleeve_loss_room_insufficient",
        }
    }
}

fn bps(value: Amount, points: Amount) -> Result<Amount> {
    Ok(value
        .checked_mul(points)?
        .checked_mul(Amount::parse("0.0001")?)?)
}
fn whole(points: u32) -> Amount {
    Amount::from_unsigned(u64::from(points))
}

/// One limit a buy of some units breaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limit {
    /// The notional at `max_price` plus the buy fee exceeds the sleeve's cash.
    Cash,
    /// The position cap, or the risk budget: the loss from `max_price` to
    /// `stop` with both fees and the sell-side slippage below the stop.
    Policy,
    /// The entry's own loss at its stop exceeds the sleeve's daily loss room.
    LossRoom,
}

/// The first limit `units` breaks, in the order cash, policy, loss room, or
/// `None` when the units keep them all.
fn breaks(
    policy: &SizingPolicy,
    input: &SizingInput,
    units: u64,
    stop_fill: Price,
    cap: Amount,
) -> Result<Option<Limit>> {
    let n = Amount::from_unsigned(units);
    let notional = input.max_price.amount().checked_mul(n)?;
    let buy_fee = input
        .costs
        .charge(CostOrder::of(
            Side::Buy,
            input.kind,
            Money::try_from(notional)?,
        ))?
        .amount();
    let cost = notional.checked_add(buy_fee)?;
    if cost > input.sleeve_cash {
        return Ok(Some(Limit::Cash));
    }
    if notional.checked_add(input.held_value)? > cap
        || !input.held_risk.add(units, cost)?.fits_stop(
            policy,
            input.sleeve_equity,
            input.conviction,
            stop_fill,
            input.costs,
            input.kind,
        )?
    {
        return Ok(Some(Limit::Policy));
    }
    if let Some(room) = input.loss_room {
        let entry = HoldingRisk::default().add(units, cost)?;
        if entry.loss_at_stop(stop_fill, input.costs, input.kind)? > room {
            return Ok(Some(Limit::LossRoom));
        }
    }
    Ok(None)
}

/// Units for one buy: the most whole lots that the risk budget, the position
/// cap, the sleeve's cash, its daily loss room and the displayed depth all
/// allow. With `requested`
/// units, admit them only when they fit the same limits. `Ok(Err(_))` is a
/// refusal with a stable snake_case code.
pub fn size(
    policy: &SizingPolicy,
    input: &SizingInput,
    requested: Option<u64>,
) -> Result<std::result::Result<u64, SizingRefusal>> {
    use SizingRefusal::*;
    if input.lot == 0 {
        return Err("sizing_lot_invalid".into());
    }
    if input.opens_position && input.open_positions >= policy.max_positions {
        return Ok(Err(SleevePositionsFull));
    }
    if input.stop >= input.max_price {
        return Ok(Err(StopNotBelowPrice));
    }
    let equity = input.sleeve_equity.max(Amount::ZERO);
    let stop_fill = crate::execution::Portfolio::execution_with_costs(
        input.stop,
        input.tick,
        false,
        input.costs,
    )?;
    let cap = bps(equity, whole(policy.max_position_bps))?;
    let units = if let Some(units) = requested {
        // Named units must fit the same limits; the execution gate checks
        // the lot grid and the displayed depth.
        match breaks(policy, input, units, stop_fill, cap)? {
            Some(Limit::Cash) => return Ok(Err(SleeveCashInsufficient)),
            Some(Limit::Policy) => return Ok(Err(PolicyExceeded)),
            Some(Limit::LossRoom) => return Ok(Err(SleeveLossRoomInsufficient)),
            None => units,
        }
    } else {
        let max_lots = input.ask_units / input.lot;
        if max_lots == 0 {
            return Ok(Err(SizeBelowLot));
        }
        match breaks(policy, input, input.lot, stop_fill, cap)? {
            Some(Limit::Cash) => return Ok(Err(SleeveCashInsufficient)),
            Some(Limit::Policy) => return Ok(Err(SizeBelowLot)),
            Some(Limit::LossRoom) => return Ok(Err(SleeveLossRoomInsufficient)),
            None => {}
        }
        let (mut low, mut high) = (1, max_lots);
        while low < high {
            let middle = low + (high - low).div_ceil(2);
            let units = middle.checked_mul(input.lot).ok_or("sizing_units_range")?;
            if breaks(policy, input, units, stop_fill, cap)?.is_none() {
                low = middle;
            } else {
                high = middle - 1;
            }
        }
        low * input.lot
    };
    if input
        .max_price
        .amount()
        .checked_mul(Amount::from_unsigned(units))?
        < policy.min_order_rupees
    {
        return Ok(Err(SizeBelowMinOrder));
    }
    Ok(Ok(units))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finance::CostClass;

    fn a(s: &str) -> Amount {
        Amount::parse(s).unwrap()
    }
    fn p(s: &str) -> Price {
        Price::parse(s).unwrap()
    }
    fn costs() -> CostStack {
        serde_json::from_str(include_str!("../../../fixtures/paper-costs-zero.json")).unwrap()
    }
    fn policy() -> SizingPolicy {
        SizingPolicy {
            risk_per_trade_bps: 50,
            max_position_bps: 4000,
            max_positions: 3,
            min_order_rupees: a("200"),
        }
    }

    #[test]
    fn only_a_funded_sleeve_with_an_explicit_policy_sizes() {
        let cash = policy();
        let book = Portfolio::with_capital(a("5000"));
        let policies = SleevePolicies::funded(&book, |sleeve| {
            (sleeve == SleeveId::CashIntraday).then(|| cash.clone())
        })
        .unwrap();
        assert_eq!(policies.get(SleeveId::CashIntraday), Some(&cash));
        assert_eq!(policies.get(SleeveId::Options), None);
        assert_eq!(
            SleevePolicies::funded(&book, |_| None)
                .unwrap_err()
                .to_string(),
            "sleeve_policy_missing"
        );
    }

    fn input<'a>(costs: &'a CostStack, stop: &str) -> SizingInput<'a> {
        SizingInput {
            sleeve_equity: a("5000"),
            sleeve_cash: a("5000"),
            open_positions: 0,
            opens_position: true,
            held_value: a("0"),
            held_risk: HoldingRisk::default(),
            tick: p("0.05"),
            max_price: p("100"),
            stop: p(stop),
            ask_units: 1000,
            lot: 1,
            costs,
            kind: CostKind::delivery(CostClass::Equity),
            conviction: a("1"),
            loss_room: None,
        }
    }

    #[test]
    fn a_wider_stop_buys_fewer_units() {
        let costs = costs();
        // Risk budget 25 rupees: a 1-rupee stop allows 25 units, capped by
        // the 2000-rupee position limit at 20; a 5-rupee stop allows 5.
        assert_eq!(size(&policy(), &input(&costs, "99"), None).unwrap(), Ok(20));
        assert_eq!(size(&policy(), &input(&costs, "95"), None).unwrap(), Ok(5));
        let half = SizingInput {
            conviction: a("0.5"),
            ..input(&costs, "95")
        };
        assert_eq!(size(&policy(), &half, None).unwrap(), Ok(2));
    }

    #[test]
    fn options_size_to_whole_lots_from_the_sleeve() {
        let costs = costs();
        let options = SizingPolicy {
            risk_per_trade_bps: 3000,
            max_position_bps: 10_000,
            max_positions: 1,
            min_order_rupees: a("200"),
        };
        let lot = |max_price: &str, stop: &str| SizingInput {
            max_price: p(max_price),
            stop: p(stop),
            lot: 75,
            ..input(&costs, stop)
        };
        // One lot at 60 is 4500 of the 5000 sleeve; two lots do not fit.
        assert_eq!(size(&options, &lot("60", "40"), None).unwrap(), Ok(75));
        assert_eq!(
            size(&options, &lot("70", "50"), None).unwrap(),
            Err(SizingRefusal::SleeveCashInsufficient)
        );
        assert_eq!(
            size(&options, &lot("60", "40"), Some(150)).unwrap(),
            Err(SizingRefusal::SleeveCashInsufficient)
        );
        let deep = SizingInput {
            sleeve_equity: a("20000"),
            sleeve_cash: a("20000"),
            ..lot("60", "30")
        };
        // The budget is 30% of 20000, 6000. Two lots risk 4500; four lots
        // fit the cash but risk 9000.
        assert_eq!(size(&options, &deep, Some(150)).unwrap(), Ok(150));
        assert_eq!(
            size(&options, &deep, Some(300)).unwrap(),
            Err(SizingRefusal::PolicyExceeded)
        );
        assert_eq!(size(&options, &lot("60", "40"), Some(75)).unwrap(), Ok(75));
    }

    #[test]
    fn one_trade_never_risks_more_than_the_daily_loss_limit_has_left() {
        // A sleeve may not plan a trade that risks more than its loss limit.
        // The swing sleeve has no session loss limit, so nothing bounds it.
        let configs = |risk: u32| {
            serde_json::from_value::<SleeveConfigs>(serde_json::json!({
                "options": {"capital":"30000","sizing":{"risk_per_trade_bps":risk,
                    "max_position_bps":10000,"max_positions":1,"min_order_rupees":"200"},
                    "loss_bps":1000,"drawdown_bps":3000},
                "cash_intraday": {"capital":"0","sizing":{"risk_per_trade_bps":50,
                    "max_position_bps":4000,"max_positions":3,"min_order_rupees":"200"},
                    "loss_bps":1000,"drawdown_bps":3000},
                "cash_swing": {"capital":"0","sizing":{"risk_per_trade_bps":5000,
                    "max_position_bps":2500,"max_positions":5,"min_order_rupees":"500"},
                    "drawdown_bps":1500}
            }))
            .unwrap()
        };
        // Such a file still loads: the daily loss room below caps every buy,
        // so a host already running one can install a release that checks it.
        configs(2500).validate(930).unwrap();
        assert_eq!(
            configs(2500)
                .trade_risk_above_loss_limit()
                .collect::<Vec<_>>(),
            [(SleeveId::Options, 2500, 1000)]
        );
        assert_eq!(configs(1000).trade_risk_above_loss_limit().count(), 0);

        // 1000 bps of a 30,000 sleeve is a 3,000 budget. A 12.35 stop
        // distance risks 802.75 a lot, so three 65-unit lots fit.
        let costs = costs();
        let options = configs(1000).options.sizing;
        let entry = |room: Option<&str>| SizingInput {
            sleeve_equity: a("30000"),
            sleeve_cash: a("30000"),
            max_price: p("152.35"),
            stop: p("140"),
            ask_units: 6500,
            lot: 65,
            loss_room: room.map(a),
            ..input(&costs, "140")
        };
        assert_eq!(size(&options, &entry(None), None).unwrap(), Ok(195));
        // 2,000 of today's limit is left: two lots fit and the third does not.
        assert_eq!(size(&options, &entry(Some("2000")), None).unwrap(), Ok(130));
        assert_eq!(
            size(&options, &entry(Some("2000")), Some(195)).unwrap(),
            Err(SizingRefusal::SleeveLossRoomInsufficient)
        );
        // 500 is left: not even one lot fits.
        assert_eq!(
            size(&options, &entry(Some("500")), None).unwrap(),
            Err(SizingRefusal::SleeveLossRoomInsufficient)
        );
        assert_eq!(
            SizingRefusal::SleeveLossRoomInsufficient.code(),
            "sleeve_loss_room_insufficient"
        );
    }

    #[test]
    fn refusals_name_the_limit() {
        let costs = costs();
        let full = SizingInput {
            open_positions: 3,
            ..input(&costs, "99")
        };
        assert_eq!(
            size(&policy(), &full, None).unwrap(),
            Err(SizingRefusal::SleevePositionsFull)
        );
        let adding = SizingInput {
            opens_position: false,
            ..full
        };
        assert!(size(&policy(), &adding, None).unwrap().is_ok());
        assert_eq!(
            size(&policy(), &input(&costs, "100"), None).unwrap(),
            Err(SizingRefusal::StopNotBelowPrice)
        );
        // A 30-rupee stop risks more than the 25-rupee budget on one unit.
        assert_eq!(
            size(&policy(), &input(&costs, "70"), None).unwrap(),
            Err(SizingRefusal::SizeBelowLot)
        );
        // Depth for one unit at 100 is below the 200-rupee floor.
        let thin = SizingInput {
            ask_units: 1,
            ..input(&costs, "99")
        };
        assert_eq!(
            size(&policy(), &thin, None).unwrap(),
            Err(SizingRefusal::SizeBelowMinOrder)
        );
    }

    #[test]
    fn fees_count_against_cash_and_risk() {
        let costs: CostStack = serde_json::from_value(serde_json::json!({
            "brokerage_per_order":"20","brokerage_bps":"0","exchange_bps":"0",
            "sebi_bps":"0","stamp_duty_buy_bps":"0","gst_bps":"0","dp_charge_per_sell":"0",
            "stt":{"equity":{"delivery_buy_bps":"0","delivery_sell_bps":"0",
                "intraday_sell_bps":"0"}},
            "stt_rounding":"exact","slippage_bps":"0","rounding_increment":null}))
        .unwrap();
        // 25 rupees of risk minus 40 rupees of brokerage leaves nothing.
        assert_eq!(
            size(&policy(), &input(&costs, "99"), None).unwrap(),
            Err(SizingRefusal::SizeBelowLot)
        );
        let tight = SizingInput {
            sleeve_cash: a("110"),
            ..input(&costs, "99")
        };
        let roomy = SizingPolicy {
            risk_per_trade_bps: 10_000,
            min_order_rupees: a("0"),
            ..policy()
        };
        assert_eq!(
            size(&roomy, &tight, None).unwrap(),
            Err(SizingRefusal::SleeveCashInsufficient)
        );
    }
}
