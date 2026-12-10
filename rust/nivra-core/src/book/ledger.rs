//! Sleeve cash, positions and the pure transitions that move them. Every
//! transition returns the cash entries it wrote, so the store appends exactly
//! what the book applied and a replay can compare entry for entry.

use super::{Availability, BookError, BookResult, ExitReason, Product, SleeveId, named_enum};
use crate::finance::{CostClass, CostOrder, CostStack, Money, Side};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The last observed price of an open lot. Marks value the book; they never
/// enter cash or reconciliation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub paise: i64,
    pub ms: i64,
}

/// One lot: a sleeve's holding of one symbol under one product.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub units: u64,
    /// Purchase turnover of the units still held, fees excluded. A sale
    /// releases the held cost pro rata, rounded down.
    pub cost_paise: i64,
    /// Units bought this session and still held. A sale consumes them first,
    /// and that part of the sale is intraday turnover for STT.
    pub day_units: u64,
    pub opened_session: NaiveDate,
    pub mark: Option<Mark>,
}

impl Position {
    fn validate(&self) -> BookResult<()> {
        if self.units == 0 || self.day_units > self.units || self.cost_paise < 0 {
            return Err(BookError("position_invalid"));
        }
        Ok(())
    }

    /// The same lot, marks aside.
    pub fn same_lot(&self, other: &Self) -> bool {
        Self {
            mark: None,
            ..self.clone()
        } == Self {
            mark: None,
            ..other.clone()
        }
    }
}

/// A sleeve's cash: settled, plus sale proceeds that fund purchases now and
/// settle on a later date, bucketed by that date.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleeveCash {
    pub settled_paise: i64,
    pub buy_only_paise: BTreeMap<NaiveDate, i64>,
}

impl SleeveCash {
    /// Cash a purchase may spend.
    pub fn total(&self) -> i64 {
        self.settled_paise + self.buy_only_paise.values().sum::<i64>()
    }

    pub fn bucket(&self, availability: Availability) -> i64 {
        match availability {
            Availability::Settled => self.settled_paise,
            Availability::BuyOnly { settles_on } => {
                self.buy_only_paise.get(&settles_on).copied().unwrap_or(0)
            }
        }
    }

    /// Every bucket with its balance; settled first, then by date.
    pub fn buckets(&self) -> impl Iterator<Item = (Availability, i64)> + '_ {
        std::iter::once((Availability::Settled, self.settled_paise)).chain(
            self.buy_only_paise.iter().map(|(settles_on, paise)| {
                (
                    Availability::BuyOnly {
                        settles_on: *settles_on,
                    },
                    *paise,
                )
            }),
        )
    }

    fn validate(&self) -> BookResult<()> {
        if self.settled_paise < 0 || self.buy_only_paise.values().any(|paise| *paise <= 0) {
            return Err(BookError("sleeve_cash_invalid"));
        }
        Ok(())
    }

    /// Add `delta` to one bucket. A buy-only bucket that reaches zero goes.
    fn post(&mut self, availability: Availability, delta: i64) -> BookResult<()> {
        let slot = match availability {
            Availability::Settled => &mut self.settled_paise,
            Availability::BuyOnly { settles_on } => {
                self.buy_only_paise.entry(settles_on).or_insert(0)
            }
        };
        *slot = slot
            .checked_add(delta)
            .filter(|paise| *paise >= 0)
            .ok_or(BookError("sleeve_cash_negative"))?;
        self.buy_only_paise.retain(|_, paise| *paise != 0);
        Ok(())
    }
}

named_enum!(
    /// Why one cash entry moved.
    CashKind, "cash_kind_unknown" {
        Capital => "capital",
        Purchase => "purchase",
        Sale => "sale",
        Fee => "fee",
        Dividend => "dividend",
        ExpirySettle => "expiry_settle",
        Settle => "settle",
    }
);

/// One signed movement of one bucket of one sleeve's cash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CashEntry {
    pub sleeve: SleeveId,
    pub kind: CashKind,
    pub availability: Availability,
    pub delta_paise: i64,
}

/// A sale's proceeds availability and reason; a purchase has neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "side", rename_all = "snake_case")]
pub enum FillSide {
    Buy,
    Sell {
        proceeds: Availability,
        reason: ExitReason,
    },
}

impl FillSide {
    pub fn side(self) -> Side {
        match self {
            Self::Buy => Side::Buy,
            Self::Sell { .. } => Side::Sell,
        }
    }
}

/// One executed order. The fee is not an input: [`SleeveMut::apply_fill`]
/// settles it from the cost stack and the lot's intraday units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    pub order_id: String,
    pub sleeve: SleeveId,
    pub product: Product,
    pub symbol: String,
    pub class: CostClass,
    pub side: FillSide,
    pub units: u64,
    pub price_paise: i64,
    pub session: NaiveDate,
    pub at_ms: i64,
}

/// What one fill did: its settled fee and the cash it moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub fee_paise: i64,
    pub cash: Vec<CashEntry>,
}

/// A change to a lot that is not a trade. None of these invents a price:
/// a conversion moves cost as it stands, a split or bonus keeps it, and a
/// dividend or expiry carries the exchange's published amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PositionEvent {
    ProductConversion {
        symbol: String,
        from: Product,
        to: Product,
        units: u64,
    },
    /// Every `from_units` held become `to_units`.
    Split {
        symbol: String,
        from_units: u64,
        to_units: u64,
    },
    /// Every `held` units earn `bonus` new units.
    Bonus {
        symbol: String,
        held: u64,
        bonus: u64,
    },
    Dividend {
        symbol: String,
        per_unit_paise: i64,
        proceeds: Availability,
    },
    ExpirySettle {
        symbol: String,
        settle_price_paise: i64,
        fee_paise: i64,
        proceeds: Availability,
    },
}

impl PositionEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ProductConversion { .. } => "product_conversion",
            Self::Split { .. } => "split",
            Self::Bonus { .. } => "bonus",
            Self::Dividend { .. } => "dividend",
            Self::ExpirySettle { .. } => "expiry_settle",
        }
    }

    pub fn symbol(&self) -> &str {
        match self {
            Self::ProductConversion { symbol, .. }
            | Self::Split { symbol, .. }
            | Self::Bonus { symbol, .. }
            | Self::Dividend { symbol, .. }
            | Self::ExpirySettle { symbol, .. } => symbol,
        }
    }
}

/// One position event as the book logs it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRecord {
    pub event_id: String,
    pub sleeve: SleeveId,
    pub session: NaiveDate,
    pub at_ms: i64,
    pub event: PositionEvent,
}

/// A split, bonus or dividend announced for one symbol. Rollover applies it
/// on its ex-date to every sleeve that holds the symbol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorporateAction {
    pub action_id: String,
    pub event: PositionEvent,
}

/// One sleeve's cash and lots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleeveBook {
    pub cash: SleeveCash,
    pub positions: BTreeMap<(Product, String), Position>,
}

impl SleeveBook {
    /// Units of `symbol` bought this session and still held, across products.
    pub fn intraday_units(&self, symbol: &str) -> u64 {
        self.positions
            .iter()
            .filter(|((_, held), _)| held == symbol)
            .map(|(_, position)| position.day_units)
            .sum()
    }

    pub fn is_flat(&self) -> bool {
        self.positions.is_empty()
    }

    /// The same lots and cash, marks aside.
    pub fn same_ledger(&self, other: &Self) -> bool {
        self.cash == other.cash
            && self.positions.len() == other.positions.len()
            && self.positions.iter().zip(&other.positions).all(
                |((key, lot), (other_key, other_lot))| key == other_key && lot.same_lot(other_lot),
            )
    }

    pub(super) fn validate(&self, sleeve: SleeveId) -> BookResult<()> {
        self.cash.validate()?;
        for ((product, symbol), position) in &self.positions {
            if !sleeve.holds(*product) || symbol.is_empty() {
                return Err(BookError("product_not_held_by_sleeve"));
            }
            position.validate()?;
        }
        Ok(())
    }

    pub(super) fn holdings(&self, symbol: &str) -> impl Iterator<Item = (&Product, &Position)> {
        self.positions
            .iter()
            .filter(move |((_, held), _)| held == symbol)
            .map(|((product, _), position)| (product, position))
    }
}

/// The only way to change a sleeve: a handle that reaches one sleeve's cash
/// and lots and nothing else in the book.
pub struct SleeveMut<'a> {
    pub(super) id: SleeveId,
    pub(super) session: NaiveDate,
    pub(super) book: &'a mut SleeveBook,
}

fn paise_product(price_paise: i64, units: u64) -> BookResult<i64> {
    i64::try_from(i128::from(price_paise) * i128::from(units))
        .map_err(|_| BookError("paise_overflow"))
}

fn money(paise: i64) -> BookResult<Money> {
    Ok(Money::from_paise(paise)?)
}

/// `value * numerator / denominator`, exact or refused.
fn scale_exact(value: u64, numerator: u64, denominator: u64) -> BookResult<u64> {
    let scaled = u128::from(value) * u128::from(numerator);
    if denominator == 0 || scaled % u128::from(denominator) != 0 {
        return Err(BookError("corporate_action_fractional_units"));
    }
    u64::try_from(scaled / u128::from(denominator)).map_err(|_| BookError("paise_overflow"))
}

impl SleeveMut<'_> {
    pub fn id(&self) -> SleeveId {
        self.id
    }

    pub fn view(&self) -> &SleeveBook {
        self.book
    }

    /// Apply one fill on a copy and keep it only if every step holds.
    pub fn apply_fill(&mut self, fill: &Fill, costs: &CostStack) -> BookResult<Applied> {
        if fill.sleeve != self.id {
            return Err(BookError("fill_sleeve_mismatch"));
        }
        if fill.session != self.session {
            return Err(BookError("fill_session_mismatch"));
        }
        if fill.order_id.is_empty() || fill.symbol.is_empty() || fill.units == 0 {
            return Err(BookError("fill_invalid"));
        }
        if fill.price_paise <= 0 {
            return Err(BookError("fill_price_invalid"));
        }
        if !self.id.holds(fill.product) {
            return Err(BookError("product_not_held_by_sleeve"));
        }
        let mut next = self.book.clone();
        let key = (fill.product, fill.symbol.clone());
        let turnover = paise_product(fill.price_paise, fill.units)?;
        let mut cash = Vec::new();
        let fee_paise = match fill.side {
            FillSide::Buy => {
                if fill.product != self.id.entry_product() {
                    return Err(BookError("buy_product_invalid"));
                }
                let (intraday, delivery) = if fill.product.is_intraday_buy() {
                    (turnover, 0)
                } else {
                    (0, turnover)
                };
                let fee = settle(costs, Side::Buy, fill.class, intraday, delivery)?;
                debit(
                    &mut next.cash,
                    self.id,
                    CashKind::Purchase,
                    turnover,
                    &mut cash,
                )?;
                debit(&mut next.cash, self.id, CashKind::Fee, fee, &mut cash)?;
                let lot = next.positions.entry(key).or_insert(Position {
                    units: 0,
                    cost_paise: 0,
                    day_units: 0,
                    opened_session: fill.session,
                    mark: None,
                });
                lot.units += fill.units;
                lot.day_units += fill.units;
                lot.cost_paise = lot
                    .cost_paise
                    .checked_add(turnover)
                    .ok_or(BookError("paise_overflow"))?;
                fee
            }
            FillSide::Sell { proceeds, .. } => {
                let lot = next
                    .positions
                    .get_mut(&key)
                    .ok_or(BookError("sell_without_position"))?;
                if fill.units > lot.units {
                    return Err(BookError("sell_exceeds_position"));
                }
                let intraday_units = if fill.product == Product::Mis {
                    fill.units
                } else {
                    fill.units.min(lot.day_units)
                };
                let intraday = paise_product(fill.price_paise, intraday_units)?;
                let fee = settle(costs, Side::Sell, fill.class, intraday, turnover - intraday)?;
                let fee = if fill.class == CostClass::Option {
                    fee.min(turnover)
                } else {
                    fee
                };
                let released =
                    i128::from(lot.cost_paise) * i128::from(fill.units) / i128::from(lot.units);
                lot.cost_paise -= released as i64;
                lot.units -= fill.units;
                lot.day_units -= intraday_units.min(lot.day_units);
                if lot.units == 0 {
                    next.positions.remove(&key);
                }
                credit(
                    &mut next.cash,
                    self.id,
                    CashKind::Sale,
                    proceeds,
                    turnover,
                    &mut cash,
                )?;
                debit(&mut next.cash, self.id, CashKind::Fee, fee, &mut cash)?;
                fee
            }
        };
        *self.book = next;
        Ok(Applied { fee_paise, cash })
    }

    /// Apply one position event on a copy and keep it only if every step
    /// holds.
    pub fn apply_position_event(&mut self, record: &EventRecord) -> BookResult<Vec<CashEntry>> {
        if record.sleeve != self.id {
            return Err(BookError("event_sleeve_mismatch"));
        }
        if record.session != self.session {
            return Err(BookError("event_session_mismatch"));
        }
        if record.event_id.is_empty() || record.event.symbol().is_empty() {
            return Err(BookError("event_invalid"));
        }
        let mut next = self.book.clone();
        let mut cash = Vec::new();
        let symbol = record.event.symbol().to_string();
        if next.holdings(&symbol).next().is_none() {
            return Err(BookError("event_without_position"));
        }
        match &record.event {
            PositionEvent::ProductConversion {
                from, to, units, ..
            } => {
                // The one conversion the exchange makes: an MIS lot left open
                // at the square-off becomes delivery. Nothing converts back.
                if (*from, *to) != (Product::Mis, Product::Cnc)
                    || !self.id.holds(*from)
                    || *units == 0
                {
                    return Err(BookError("conversion_invalid"));
                }
                let source = next
                    .positions
                    .get_mut(&(*from, symbol.clone()))
                    .ok_or(BookError("conversion_without_position"))?;
                if *units > source.units {
                    return Err(BookError("conversion_exceeds_position"));
                }
                let moved_cost = (i128::from(source.cost_paise) * i128::from(*units)
                    / i128::from(source.units)) as i64;
                let moved_day = (*units).min(source.day_units);
                let opened_session = source.opened_session;
                source.units -= units;
                source.cost_paise -= moved_cost;
                source.day_units -= moved_day;
                if source.units == 0 {
                    next.positions.remove(&(*from, symbol.clone()));
                }
                let target = next.positions.entry((*to, symbol)).or_insert(Position {
                    units: 0,
                    cost_paise: 0,
                    day_units: 0,
                    opened_session,
                    mark: None,
                });
                target.units += units;
                target.cost_paise += moved_cost;
                target.day_units += moved_day;
            }
            PositionEvent::Split {
                from_units,
                to_units,
                ..
            } => rescale(&mut next, &symbol, |units| {
                scale_exact(units, *to_units, *from_units)
            })?,
            PositionEvent::Bonus { held, bonus, .. } => rescale(&mut next, &symbol, |units| {
                Ok(units + scale_exact(units, *bonus, *held)?)
            })?,
            PositionEvent::Dividend {
                per_unit_paise,
                proceeds,
                ..
            } => {
                if *per_unit_paise <= 0 {
                    return Err(BookError("dividend_invalid"));
                }
                let units: u64 = next.holdings(&symbol).map(|(_, lot)| lot.units).sum();
                let amount = paise_product(*per_unit_paise, units)?;
                credit(
                    &mut next.cash,
                    self.id,
                    CashKind::Dividend,
                    *proceeds,
                    amount,
                    &mut cash,
                )?;
            }
            PositionEvent::ExpirySettle {
                settle_price_paise,
                fee_paise,
                proceeds,
                ..
            } => {
                if *settle_price_paise < 0 || *fee_paise < 0 {
                    return Err(BookError("expiry_settle_invalid"));
                }
                let lot = next
                    .positions
                    .remove(&(Product::Nrml, symbol))
                    .ok_or(BookError("expiry_without_option"))?;
                let amount = paise_product(*settle_price_paise, lot.units)?;
                credit(
                    &mut next.cash,
                    self.id,
                    CashKind::ExpirySettle,
                    *proceeds,
                    amount,
                    &mut cash,
                )?;
                debit(
                    &mut next.cash,
                    self.id,
                    CashKind::Fee,
                    *fee_paise,
                    &mut cash,
                )?;
            }
        }
        *self.book = next;
        Ok(cash)
    }

    /// Record a mark on an open lot. A missing lot is not an error: the lot
    /// may have closed since the quote was read.
    pub fn mark(&mut self, product: Product, symbol: &str, mark: Mark) {
        if let Some(lot) = self.book.positions.get_mut(&(product, symbol.to_string())) {
            lot.mark = Some(mark);
        }
    }
}

fn rescale(
    book: &mut SleeveBook,
    symbol: &str,
    scale: impl Fn(u64) -> BookResult<u64>,
) -> BookResult<()> {
    for ((_, held), lot) in &mut book.positions {
        if held == symbol {
            lot.units = scale(lot.units)?;
            lot.day_units = scale(lot.day_units)?;
            lot.mark = None;
        }
    }
    Ok(())
}

fn settle(
    costs: &CostStack,
    side: Side,
    class: CostClass,
    intraday: i64,
    delivery: i64,
) -> BookResult<i64> {
    Ok(costs.settle(CostOrder {
        side,
        class,
        intraday: money(intraday)?,
        delivery: money(delivery)?,
    })?)
}

pub(super) fn credit(
    cash: &mut SleeveCash,
    sleeve: SleeveId,
    kind: CashKind,
    availability: Availability,
    paise: i64,
    entries: &mut Vec<CashEntry>,
) -> BookResult<()> {
    if paise == 0 {
        return Ok(());
    }
    cash.post(availability, paise)?;
    entries.push(CashEntry {
        sleeve,
        kind,
        availability,
        delta_paise: paise,
    });
    Ok(())
}

/// Spend `paise`: buy-only proceeds first, earliest settlement first, then
/// settled cash, so settled cash stays withdrawable as long as it can.
fn debit(
    cash: &mut SleeveCash,
    sleeve: SleeveId,
    kind: CashKind,
    paise: i64,
    entries: &mut Vec<CashEntry>,
) -> BookResult<()> {
    if paise > cash.total() {
        return Err(BookError("sleeve_cash_insufficient"));
    }
    let mut owed = paise;
    let buckets: Vec<_> = cash
        .buckets()
        .skip(1)
        .chain(cash.buckets().take(1))
        .collect();
    for (availability, balance) in buckets {
        if owed == 0 {
            break;
        }
        let take = owed.min(balance);
        if take > 0 {
            cash.post(availability, -take)?;
            entries.push(CashEntry {
                sleeve,
                kind,
                availability,
                delta_paise: -take,
            });
            owed -= take;
        }
    }
    Ok(())
}
