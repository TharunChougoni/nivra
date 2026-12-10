//! First R1 arithmetic slice, not a dated fee policy or a trading/risk decision.
//!
//! Financial inputs are strings or integers, never JSON floats/bools. Operations
//! use checked integer coefficients and reject unrepresentable exact results;
//! they do not silently use Decimal's rounding/saturating arithmetic. Python's
//! broader Decimal range and contextual rounding are not claimed compatible.

use crate::market::Segment;
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{collections::BTreeMap, error::Error, fmt, str::FromStr};

pub(crate) const SOURCES: &[&[u8]] = &[include_bytes!("finance.rs")];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinancialError {
    InvalidDecimal,
    DecimalRange,
    NegativeMoney,
    NonpositivePrice,
    InvalidCostScope,
    InvalidLotCount,
    InvalidOrderGrid,
    InvalidDivisor,
    /// Structural derivative identity refused by `PaperMandate::NiftyOptionLong`.
    InvalidOptionMandate,
    /// Option underlying is not the configured Nifty index.
    OptionUnderlyingMismatch,
    /// Option units are not a positive multiple of the contract lot.
    OptionQuantityGrid,
    /// A sell would open or exceed a short option position.
    OptionShortOpen,
    /// The order would hold an option past its expiry.
    OptionExpiry,
    /// The order is larger than the contract's exchange freeze quantity.
    OptionFreezeQuantity,
    /// A configured cost rate is outside its basis-point bound.
    InvalidCostRate,
    /// The schedule has no STT table for this instrument's class.
    CostClassMissing,
}

impl FinancialError {
    /// The snake_case failure code.
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidDecimal => "invalid_decimal_input",
            Self::DecimalRange => "exact_decimal_range_exceeded",
            Self::NegativeMoney => "money_must_be_nonnegative",
            Self::NonpositivePrice => "price_must_be_positive",
            Self::InvalidCostScope => "invalid_slippage_legs",
            Self::InvalidLotCount => "invalid_maximum_lots",
            Self::InvalidOrderGrid => "invalid_lot_or_tick_quantity",
            Self::InvalidDivisor => "positive_decimal_divisor_required",
            Self::InvalidOptionMandate => "invalid_option_mandate",
            Self::OptionUnderlyingMismatch => "option_underlying_mismatch",
            Self::OptionQuantityGrid => "option_quantity_grid",
            Self::OptionShortOpen => "option_short_open",
            Self::OptionExpiry => "option_expiry_hold",
            Self::OptionFreezeQuantity => "option_freeze_quantity",
            Self::InvalidCostRate => "invalid_cost_rate",
            Self::CostClassMissing => "cost_class_missing",
        }
    }
}

impl fmt::Display for FinancialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl Error for FinancialError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Amount(Decimal);

impl Amount {
    pub const ZERO: Self = Self(Decimal::ZERO);

    pub fn from_integer(value: i64) -> Self {
        Self(Decimal::from(value))
    }

    pub fn from_paise(value: i64) -> Self {
        Self(Decimal::new(value, 2))
    }

    /// The `f64` nearest the exact value, equal to parsing its decimal text.
    /// A coefficient below 2^53 and a power of ten up to 10^22 are exact
    /// `f64`s, so one IEEE division rounds the exact quotient once.
    pub fn to_f64(self) -> f64 {
        const POW10: [f64; 23] = [
            1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
            1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
        ];
        let mantissa = self.0.mantissa();
        match POW10.get(self.0.scale() as usize) {
            Some(power) if mantissa != 0 && mantissa.unsigned_abs() < 1 << 53 => {
                mantissa as f64 / power
            }
            _ => self.to_string().parse().unwrap_or(f64::NAN),
        }
    }

    pub(crate) fn canonical_bytes(self) -> [u8; 16] {
        self.0.normalize().serialize()
    }

    pub fn from_unsigned(value: u64) -> Self {
        Self(Decimal::from(value))
    }

    pub fn checked_add(self, other: Self) -> Result<Self, FinancialError> {
        exact_add(self.0, other.0).map(Self)
    }

    pub fn checked_sub(self, other: Self) -> Result<Self, FinancialError> {
        let (a, b, scale) = aligned_coefficients(self.0, other.0)?;
        exact_parts(a.checked_sub(b).ok_or(FinancialError::DecimalRange)?, scale).map(Self)
    }

    pub fn checked_mul(self, other: Self) -> Result<Self, FinancialError> {
        exact_mul(self.0, other.0).map(Self)
    }

    /// Exact decimal division for reporting-only ratios. Financial gates must
    /// not derive cash or fees from a rounded quotient.
    pub fn checked_div(self, other: Self) -> Result<Self, FinancialError> {
        if other == Self::ZERO {
            return Err(FinancialError::InvalidDivisor);
        }
        self.0
            .checked_div(other.0)
            .map(Self)
            .ok_or(FinancialError::DecimalRange)
    }

    /// Exact integer quotient for a positive divisor, truncating toward zero
    /// like Python Decimal `//`. This is floor division for nonnegative inputs;
    /// callers must clamp negative risk budgets before using the result as lots.
    pub fn checked_floor_ratio(self, divisor: Self) -> Result<i128, FinancialError> {
        if divisor <= Self::ZERO {
            return Err(FinancialError::InvalidDivisor);
        }
        let (numerator, denominator, _) = aligned_coefficients(self.0, divisor.0)?;
        Ok(numerator / denominator)
    }

    pub fn is_multiple_of(self, divisor: Self) -> Result<bool, FinancialError> {
        if divisor <= Self::ZERO {
            return Err(FinancialError::InvalidDivisor);
        }
        let (numerator, denominator, _) = aligned_coefficients(self.0, divisor.0)?;
        Ok(numerator % denominator == 0)
    }

    pub fn parse(text: &str) -> Result<Self, FinancialError> {
        // Bound string/exponent work and reject non-decimal notation/NaN/infinity.
        if text.is_empty() || text.len() > 128 || !text.is_ascii() {
            return Err(FinancialError::InvalidDecimal);
        }
        let (negative, unsigned) = match text.as_bytes()[0] {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let mut pieces = unsigned.split(['e', 'E']);
        let base = pieces.next().ok_or(FinancialError::InvalidDecimal)?;
        let exponent = match pieces.next() {
            Some(value) => value
                .parse::<i32>()
                .map_err(|_| FinancialError::InvalidDecimal)?,
            None => 0,
        };
        if pieces.next().is_some() || !(-128..=128).contains(&exponent) {
            return Err(FinancialError::InvalidDecimal);
        }
        let mut coefficient = 0_i128;
        let mut fraction = 0_i32;
        let mut point_seen = false;
        let mut digit_seen = false;
        for byte in base.bytes() {
            if byte == b'.' && !point_seen {
                point_seen = true;
            } else if byte.is_ascii_digit() {
                digit_seen = true;
                coefficient = coefficient
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(i128::from(byte - b'0')))
                    .ok_or(FinancialError::DecimalRange)?;
                if point_seen {
                    fraction += 1;
                }
            } else {
                return Err(FinancialError::InvalidDecimal);
            }
        }
        if !digit_seen {
            return Err(FinancialError::InvalidDecimal);
        }
        let scale = fraction - exponent;
        if coefficient == 0 {
            return Ok(Self::ZERO);
        }
        if negative {
            coefficient = -coefficient;
        }
        let value = if scale < 0 {
            let factor = 10_i128
                .checked_pow(scale.unsigned_abs())
                .ok_or(FinancialError::DecimalRange)?;
            exact_parts(
                coefficient
                    .checked_mul(factor)
                    .ok_or(FinancialError::DecimalRange)?,
                0,
            )?
        } else {
            exact_parts(coefficient, scale as u32)?
        };
        Ok(Self(value))
    }
}

impl FromStr for Amount {
    type Err = FinancialError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.normalize().fmt(f)
    }
}

impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = Amount;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an exact decimal string or integer, never a float/bool")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Amount, E> {
                Amount::parse(value).map_err(E::custom)
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Amount, E> {
                Ok(Amount(Decimal::from(value)))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Amount, E> {
                Ok(Amount(Decimal::from(value)))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Money(Amount);

impl Default for Money {
    fn default() -> Self {
        Self::ZERO
    }
}

impl Money {
    pub const ZERO: Self = Self(Amount::ZERO);

    pub fn parse(text: &str) -> Result<Self, FinancialError> {
        Self::try_from(Amount::parse(text)?)
    }

    pub fn amount(self) -> Amount {
        self.0
    }

    pub fn is_zero(&self) -> bool {
        self.0 == Amount::ZERO
    }

    /// Whole paise, or `None` when the amount has a fraction of a paisa or
    /// does not fit an `i64`.
    pub fn to_paise(self) -> Option<i64> {
        let (paise, unit, _) = aligned_coefficients(self.0.0, Decimal::new(1, 2)).ok()?;
        if paise % unit != 0 {
            return None;
        }
        i64::try_from(paise / unit).ok()
    }

    pub fn from_paise(paise: i64) -> Result<Self, FinancialError> {
        Self::try_from(Amount::from_paise(paise))
    }
}

impl TryFrom<Amount> for Money {
    type Error = FinancialError;

    fn try_from(amount: Amount) -> Result<Self, FinancialError> {
        if amount < Amount::ZERO {
            Err(FinancialError::NegativeMoney)
        } else {
            Ok(Self(amount))
        }
    }
}

impl<'de> Deserialize<'de> for Money {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(Amount::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Price(Amount);

impl Price {
    pub fn parse(text: &str) -> Result<Self, FinancialError> {
        Self::try_from(Amount::parse(text)?)
    }

    pub fn amount(self) -> Amount {
        self.0
    }

    pub fn is_multiple_of(self, tick: Self) -> Result<bool, FinancialError> {
        self.0.is_multiple_of(tick.0)
    }
}

impl TryFrom<Amount> for Price {
    type Error = FinancialError;

    fn try_from(amount: Amount) -> Result<Self, FinancialError> {
        if amount <= Amount::ZERO {
            Err(FinancialError::NonpositivePrice)
        } else {
            Ok(Self(amount))
        }
    }
}

impl<'de> Deserialize<'de> for Price {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::try_from(Amount::deserialize(deserializer)?).map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

/// One aggregate fee assumption: a fixed charge, one bps rate per side and an
/// upward rounding step. This is the offline research and bar-backtest type; the
/// paper book charges the statutory [`CostStack`] instead.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FeeArithmetic {
    pub per_order: Money,
    pub buy_bps: Money,
    pub sell_bps: Money,
    pub slippage_bps: Money,
    pub rounding_increment: Option<Price>,
}

impl FeeArithmetic {
    pub fn validate(&self) -> Result<(), FinancialError> {
        if self.buy_bps.amount() > Amount::from_integer(10000)
            || self.sell_bps.amount() > Amount::from_integer(10000)
            || self.slippage_bps.amount() >= Amount::from_integer(10000)
        {
            return Err(FinancialError::InvalidCostScope);
        }
        self.cash_requirement(Money::ZERO, true, 2)?;
        Ok(())
    }

    /// The variable part of a fee: `turnover` at this side's bps, exact and
    /// before the fixed per-order charge and the rounding step.
    pub fn variable(&self, side: Side, turnover: Money) -> Result<Money, FinancialError> {
        let rate = match side {
            Side::Buy => self.buy_bps,
            Side::Sell => self.sell_bps,
        };
        Money::try_from(Amount(basis_points(turnover.0.0, rate.0.0)?))
    }

    pub fn charge(&self, side: Side, turnover: Money) -> Result<Money, FinancialError> {
        let amount = exact_add(self.per_order.0.0, self.variable(side, turnover)?.0.0)?;
        let amount = match self.rounding_increment {
            Some(increment) => round_up(amount, increment.0.0)?,
            None => amount,
        };
        Money::try_from(Amount(amount))
    }

    pub fn cash_requirement(
        &self,
        turnover: Money,
        round_trip: bool,
        slippage_legs: u8,
    ) -> Result<Money, FinancialError> {
        if slippage_legs > 2 {
            return Err(FinancialError::InvalidCostScope);
        }
        let buy = self.charge(Side::Buy, turnover)?;
        let sell = if round_trip {
            self.charge(Side::Sell, turnover)?
        } else {
            Money::ZERO
        };
        let slippage = if slippage_legs == 0 {
            Decimal::ZERO
        } else {
            exact_mul(
                basis_points(turnover.0.0, self.slippage_bps.0.0)?,
                Decimal::from(slippage_legs),
            )?
        };
        let cost = exact_add(
            exact_add(exact_add(turnover.0.0, buy.0.0)?, sell.0.0)?,
            slippage,
        )?;
        Money::try_from(Amount(cost))
    }

    pub fn affordable_cash_lots(
        &self,
        turnover_per_lot: Price,
        budget: Amount,
        maximum_lots: i64,
        round_trip: bool,
        slippage_legs: u8,
    ) -> Result<u64, FinancialError> {
        // Validate scope even if no lot is affordable.
        self.cash_requirement(Money::ZERO, round_trip, slippage_legs)?;
        affordable_lots(turnover_per_lot, budget, maximum_lots, |turnover| {
            self.cash_requirement(turnover, round_trip, slippage_legs)
        })
    }
}

/// The statutory class of an instrument's turnover. The class selects the STT
/// table; the remaining components are one rate per segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostClass {
    /// A NSE cash-equity share.
    Equity,
    /// A NSE exchange traded fund, whose STT is charged on the sale only.
    Etf,
    /// An option premium, whose STT is charged on the sale only.
    Option,
}

/// One class's STT in basis points, by how the trade settles. Indian cash
/// equity charges a delivery purchase and sale, and a sale without delivery at
/// the lower non-delivery rate. A purchase declared intraday (an MIS order)
/// pays `intraday_buy_bps`, which is zero on NSE; a schedule that omits it
/// charges nothing on intraday purchases. Any other purchase pays the
/// delivery rate.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SttRates {
    pub delivery_buy_bps: Money,
    pub delivery_sell_bps: Money,
    #[serde(default, skip_serializing_if = "Money::is_zero")]
    pub intraday_buy_bps: Money,
    pub intraday_sell_bps: Money,
}

impl SttRates {
    pub fn for_side(&self, buy: bool, intraday: bool) -> Money {
        match (buy, intraday) {
            (true, true) => self.intraday_buy_bps,
            (true, false) => self.delivery_buy_bps,
            (false, true) => self.intraday_sell_bps,
            (false, false) => self.delivery_sell_bps,
        }
    }

    fn validate(&self) -> Result<(), FinancialError> {
        [
            self.delivery_buy_bps,
            self.delivery_sell_bps,
            self.intraday_buy_bps,
            self.intraday_sell_bps,
        ]
        .into_iter()
        .try_for_each(rate_bound)
    }
}

/// How STT is rounded after it is computed. STT rule 4 rounds the contract
/// note's STT to the nearest rupee with the halfway point upward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SttRounding {
    /// Charge the exact computed STT.
    Exact,
    /// Round to the nearest whole rupee, half away from zero.
    NearestRupee,
}

/// One segment's complete Indian cost stack in statutory parts.
///
/// Every component is exact decimal arithmetic. STT alone follows a statutory
/// rounding rule ([`SttRounding`]); the other components are exact amounts and
/// the order total is rounded per `rounding_increment`. A delivery sale pays
/// the depository participant charge once per order.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CostStack {
    /// Brokerage charged per executed order, whatever its turnover.
    pub brokerage_per_order: Money,
    /// Brokerage charged in basis points of turnover, in addition to the
    /// per-order amount. A zero-brokerage plan declares `0`.
    pub brokerage_bps: Money,
    /// Exchange transaction charge and IPFT contribution, both sides.
    pub exchange_bps: Money,
    /// SEBI turnover fee, both sides.
    pub sebi_bps: Money,
    /// Stamp duty on the purchase, buy side only.
    pub stamp_duty_buy_bps: Money,
    /// GST on brokerage, exchange charge and SEBI fee.
    pub gst_bps: Money,
    /// Depository participant charge for one delivered sale order.
    pub dp_charge_per_sell: Money,
    /// STT in basis points per class this segment can execute.
    pub stt: BTreeMap<CostClass, SttRates>,
    pub stt_rounding: SttRounding,
    /// Adverse slippage per side, applied once to the execution price.
    pub slippage_bps: Money,
    /// Upward rounding step for the whole order charge. `null` is exact.
    pub rounding_increment: Option<Price>,
}

/// One order's turnover, classified by side, statutory class and settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CostOrder {
    pub side: Side,
    pub class: CostClass,
    /// Turnover of units bought and sold in the same session.
    pub intraday: Money,
    /// Turnover of units held from an earlier session.
    pub delivery: Money,
}

/// How an order's units settle: inside the session they were bought (an MIS
/// order, or a sale of units bought this session) or by delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    Intraday,
    Delivery,
}

/// The statutory class and settlement one estimate prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CostKind {
    pub class: CostClass,
    pub settlement: Settlement,
}

impl CostKind {
    pub fn delivery(class: CostClass) -> Self {
        Self {
            class,
            settlement: Settlement::Delivery,
        }
    }
}

impl CostOrder {
    /// One side of a round-trip estimate: every unit settles as delivery, the
    /// conservative assumption before any fill exists.
    pub fn delivery(side: Side, class: CostClass, turnover: Money) -> Self {
        Self::of(side, CostKind::delivery(class), turnover)
    }

    /// One side of an estimate whose whole turnover settles as `kind` says.
    pub fn of(side: Side, kind: CostKind, turnover: Money) -> Self {
        let (intraday, delivery) = match kind.settlement {
            Settlement::Intraday => (turnover, Money::ZERO),
            Settlement::Delivery => (Money::ZERO, turnover),
        };
        Self {
            side,
            class: kind.class,
            intraday,
            delivery,
        }
    }

    pub fn turnover(self) -> Result<Money, FinancialError> {
        Money::try_from(Amount(exact_add(self.intraday.0.0, self.delivery.0.0)?))
    }

    fn buy(self) -> bool {
        self.side == Side::Buy
    }

    fn delivered(self) -> bool {
        self.delivery.amount() > Amount::ZERO
    }
}

impl CostStack {
    pub fn validate(&self) -> Result<(), FinancialError> {
        for rate in [
            self.brokerage_bps,
            self.exchange_bps,
            self.sebi_bps,
            self.stamp_duty_buy_bps,
            self.gst_bps,
            self.slippage_bps,
        ] {
            rate_bound(rate)?;
        }
        if self.slippage_bps.amount() >= Amount::from_integer(10000) {
            return Err(FinancialError::InvalidCostRate);
        }
        if self.stt.is_empty() {
            return Err(FinancialError::CostClassMissing);
        }
        for (class, rates) in &self.stt {
            rates.validate()?;
            self.charge(CostOrder::delivery(Side::Buy, *class, Money::ZERO))?;
        }
        Ok(())
    }

    /// STT on one side, exact, before its rounding rule.
    fn stt(&self, order: CostOrder) -> Result<Amount, FinancialError> {
        let rates = self
            .stt
            .get(&order.class)
            .ok_or(FinancialError::CostClassMissing)?;
        let buy = order.buy();
        Ok(Amount(exact_add(
            basis_points(order.intraday.0.0, rates.for_side(buy, true).0.0)?,
            basis_points(order.delivery.0.0, rates.for_side(buy, false).0.0)?,
        )?))
    }

    /// The component amounts of one order, before STT's rounding rule and the
    /// order rounding step.
    fn components(&self, order: CostOrder) -> Result<Components, FinancialError> {
        let turnover = order.turnover()?;
        let brokerage_variable = basis_points(turnover.0.0, self.brokerage_bps.0.0)?;
        let brokerage = exact_add(self.brokerage_per_order.0.0, brokerage_variable)?;
        let exchange = basis_points(turnover.0.0, self.exchange_bps.0.0)?;
        let sebi = basis_points(turnover.0.0, self.sebi_bps.0.0)?;
        let stamp = if order.buy() {
            basis_points(turnover.0.0, self.stamp_duty_buy_bps.0.0)?
        } else {
            Decimal::ZERO
        };
        let gst_base = exact_add(exact_add(brokerage, exchange)?, sebi)?;
        let gst = basis_points(gst_base, self.gst_bps.0.0)?;
        let variable_gst = basis_points(
            exact_add(exact_add(brokerage_variable, exchange)?, sebi)?,
            self.gst_bps.0.0,
        )?;
        let stt = self.stt(order)?.0;
        let dp = if order.buy() || !order.delivered() {
            Decimal::ZERO
        } else {
            self.dp_charge_per_sell.0.0
        };
        Ok(Components {
            brokerage_variable,
            variable_gst,
            exchange,
            sebi,
            stamp,
            gst,
            stt,
            dp,
        })
    }

    /// The whole order charge.
    pub fn charge(&self, order: CostOrder) -> Result<Money, FinancialError> {
        let parts = self.components(order)?;
        let stt = match self.stt_rounding {
            SttRounding::Exact => parts.stt,
            SttRounding::NearestRupee => round_nearest(parts.stt, Decimal::ONE)?,
        };
        let total = [
            self.brokerage_per_order.0.0,
            parts.brokerage_variable,
            parts.exchange,
            parts.sebi,
            parts.stamp,
            parts.gst,
            stt,
            parts.dp,
        ]
        .into_iter()
        .try_fold(Decimal::ZERO, exact_add)?;
        let total = match self.rounding_increment {
            Some(increment) => round_up(total, increment.0.0)?,
            None => total,
        };
        Money::try_from(Amount(total))
    }

    /// The order charge in whole paise: [`Self::charge`] rounded to the
    /// nearest paisa, halves upward, as a contract note prints it. Live
    /// fills, the paper book and backtests settle fees through this one
    /// function.
    pub fn settle(&self, order: CostOrder) -> Result<i64, FinancialError> {
        let charge = self.charge(order)?;
        let paisa = Decimal::new(1, 2);
        Money::try_from(Amount(round_nearest(charge.0.0, paisa)?))?
            .to_paise()
            .ok_or(FinancialError::DecimalRange)
    }

    /// The turnover-dependent part of the charge, exact and before the
    /// per-order amounts and every rounding step. An order's fixed charges and
    /// rounding residue sit in `charge - variable`.
    pub fn variable(&self, order: CostOrder) -> Result<Money, FinancialError> {
        let parts = self.components(order)?;
        let variable = [
            parts.brokerage_variable,
            parts.exchange,
            parts.sebi,
            parts.stamp,
            parts.variable_gst,
            parts.stt,
        ]
        .into_iter()
        .try_fold(Decimal::ZERO, exact_add)?;
        Money::try_from(Amount(variable))
    }

    /// Turnover plus both sides' charges and the requested slippage legs. Both
    /// sides settle as `kind` says: an MIS round trip is intraday throughout.
    pub fn cash_requirement(
        &self,
        turnover: Money,
        kind: CostKind,
        round_trip: bool,
        slippage_legs: u8,
    ) -> Result<Money, FinancialError> {
        if slippage_legs > 2 {
            return Err(FinancialError::InvalidCostScope);
        }
        let buy = self.charge(CostOrder::of(Side::Buy, kind, turnover))?;
        let sell = if round_trip {
            self.charge(CostOrder::of(Side::Sell, kind, turnover))?
        } else {
            Money::ZERO
        };
        let slippage = if slippage_legs == 0 {
            Decimal::ZERO
        } else {
            exact_mul(
                basis_points(turnover.0.0, self.slippage_bps.0.0)?,
                Decimal::from(slippage_legs),
            )?
        };
        let cost = exact_add(
            exact_add(exact_add(turnover.0.0, buy.0.0)?, sell.0.0)?,
            slippage,
        )?;
        Money::try_from(Amount(cost))
    }

    pub fn affordable_cash_lots(
        &self,
        turnover_per_lot: Price,
        budget: Amount,
        maximum_lots: i64,
        kind: CostKind,
        round_trip: bool,
        slippage_legs: u8,
    ) -> Result<u64, FinancialError> {
        // Validate scope even if no lot is affordable.
        self.cash_requirement(Money::ZERO, kind, round_trip, slippage_legs)?;
        affordable_lots(turnover_per_lot, budget, maximum_lots, |turnover| {
            self.cash_requirement(turnover, kind, round_trip, slippage_legs)
        })
    }
}

/// One order's statutory components, exact, before STT and order rounding.
struct Components {
    brokerage_variable: Decimal,
    variable_gst: Decimal,
    exchange: Decimal,
    sebi: Decimal,
    stamp: Decimal,
    gst: Decimal,
    stt: Decimal,
    dp: Decimal,
}

/// The most whole lots a budget buys: the largest `units` whose cost fits.
fn affordable_lots(
    turnover_per_lot: Price,
    budget: Amount,
    maximum_lots: i64,
    requirement: impl Fn(Money) -> Result<Money, FinancialError>,
) -> Result<u64, FinancialError> {
    let mut upper = u64::try_from(maximum_lots).map_err(|_| FinancialError::InvalidLotCount)?;
    if budget <= Amount::ZERO {
        return Ok(0);
    }
    let (budget_coefficient, unit_coefficient, _) =
        aligned_coefficients(budget.0, turnover_per_lot.0.0)?;
    upper = (budget_coefficient / unit_coefficient).min(i128::from(upper)) as u64;
    let mut lower = 0;
    while lower < upper {
        let middle = lower + (upper - lower).div_ceil(2);
        let turnover = Money::try_from(Amount(exact_mul(
            turnover_per_lot.0.0,
            Decimal::from(middle),
        )?))?;
        let cost = requirement(turnover)?;
        if cost.amount() <= budget {
            lower = middle;
        } else {
            upper = middle - 1;
        }
    }
    Ok(lower)
}

/// Per-segment fee lookup. `cash` is the session `paper_costs` stack;
/// `by_segment` holds optional non-cash stacks (for example `NSE_FO`). A
/// non-cash instrument never borrows the cash rates as a stand-in.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FeeSchedule {
    cash: CostStack,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    by_segment: BTreeMap<Segment, CostStack>,
}

impl FeeSchedule {
    pub fn new(cash: CostStack) -> Self {
        Self {
            cash,
            by_segment: BTreeMap::new(),
        }
    }

    pub fn with_segment(mut self, segment: Segment, fees: CostStack) -> Self {
        self.by_segment.insert(segment, fees);
        self
    }

    pub fn cash(&self) -> &CostStack {
        &self.cash
    }

    /// Configured non-cash schedules, in segment order.
    pub fn segments(&self) -> impl Iterator<Item = (Segment, &CostStack)> {
        self.by_segment
            .iter()
            .map(|(segment, fees)| (*segment, fees))
    }

    /// Cash equity uses `paper_costs`; other segments need a configured entry.
    pub fn for_segment(&self, segment: Segment) -> Option<&CostStack> {
        match segment {
            Segment::NseEq => Some(&self.cash),
            segment => self.by_segment.get(&segment),
        }
    }

    pub fn validate(&self) -> Result<(), FinancialError> {
        self.cash.validate()?;
        for fees in self.by_segment.values() {
            fees.validate()?;
        }
        Ok(())
    }
}

/// Tick/lot arithmetic only. This cannot establish instrument/session eligibility.
#[derive(Debug, Clone, Copy)]
pub struct CashOrderGrid {
    lot_size: u64,
    tick_size: Price,
}

impl CashOrderGrid {
    pub fn new(lot_size: u64, tick_size: Price) -> Result<Self, FinancialError> {
        if lot_size == 0 {
            return Err(FinancialError::InvalidOrderGrid);
        }
        Ok(Self {
            lot_size,
            tick_size,
        })
    }

    pub fn validate(&self, units: i64, price: Price) -> Result<(), FinancialError> {
        let units = u64::try_from(units).map_err(|_| FinancialError::InvalidOrderGrid)?;
        if units == 0 || !units.is_multiple_of(self.lot_size) {
            return Err(FinancialError::InvalidOrderGrid);
        }
        let (price, tick, _) = aligned_coefficients(price.0.0, self.tick_size.0.0)?;
        if price % tick != 0 {
            return Err(FinancialError::InvalidOrderGrid);
        }
        Ok(())
    }
}

fn exact_parts(mut coefficient: i128, mut scale: u32) -> Result<Decimal, FinancialError> {
    if coefficient == 0 {
        return Ok(Decimal::ZERO);
    }
    while scale > 0 && coefficient % 10 == 0 {
        coefficient /= 10;
        scale -= 1;
    }
    if scale > Decimal::MAX_SCALE {
        return Err(FinancialError::DecimalRange);
    }
    Decimal::try_from_i128_with_scale(coefficient, scale).map_err(|_| FinancialError::DecimalRange)
}

fn aligned_coefficients(a: Decimal, b: Decimal) -> Result<(i128, i128, u32), FinancialError> {
    let scale = a.scale().max(b.scale());
    let align = |value: Decimal| {
        let factor = 10_i128
            .checked_pow(scale - value.scale())
            .ok_or(FinancialError::DecimalRange)?;
        value
            .mantissa()
            .checked_mul(factor)
            .ok_or(FinancialError::DecimalRange)
    };
    Ok((align(a)?, align(b)?, scale))
}

fn exact_add(a: Decimal, b: Decimal) -> Result<Decimal, FinancialError> {
    let (a, b, scale) = aligned_coefficients(a, b)?;
    exact_parts(a.checked_add(b).ok_or(FinancialError::DecimalRange)?, scale)
}

fn exact_mul(a: Decimal, b: Decimal) -> Result<Decimal, FinancialError> {
    exact_parts(
        a.mantissa()
            .checked_mul(b.mantissa())
            .ok_or(FinancialError::DecimalRange)?,
        a.scale() + b.scale(),
    )
}

fn basis_points(turnover: Decimal, rate: Decimal) -> Result<Decimal, FinancialError> {
    exact_parts(
        turnover
            .mantissa()
            .checked_mul(rate.mantissa())
            .ok_or(FinancialError::DecimalRange)?,
        turnover.scale() + rate.scale() + 4,
    )
}

/// A configured basis-point rate must not exceed 10,000, one hundred percent.
fn rate_bound(rate: Money) -> Result<(), FinancialError> {
    if rate.amount() > Amount::from_integer(10000) {
        return Err(FinancialError::InvalidCostRate);
    }
    Ok(())
}

fn round_nearest(amount: Decimal, increment: Decimal) -> Result<Decimal, FinancialError> {
    if amount < Decimal::ZERO {
        return Err(FinancialError::NegativeMoney);
    }
    let (numerator, denominator, _) = aligned_coefficients(amount, increment)?;
    let mut steps = numerator / denominator;
    let remainder = numerator % denominator;
    if remainder
        .checked_mul(2)
        .ok_or(FinancialError::DecimalRange)?
        >= denominator
    {
        steps = steps.checked_add(1).ok_or(FinancialError::DecimalRange)?;
    }
    exact_parts(
        steps
            .checked_mul(increment.mantissa())
            .ok_or(FinancialError::DecimalRange)?,
        increment.scale(),
    )
}

fn round_up(amount: Decimal, increment: Decimal) -> Result<Decimal, FinancialError> {
    let (numerator, denominator, _) = aligned_coefficients(amount, increment)?;
    let steps = (numerator / denominator)
        .checked_add(i128::from(numerator % denominator != 0))
        .ok_or(FinancialError::DecimalRange)?;
    exact_parts(
        steps
            .checked_mul(increment.mantissa())
            .ok_or(FinancialError::DecimalRange)?,
        increment.scale(),
    )
}
