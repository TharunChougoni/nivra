//! Offline index futures accounting for an explicitly funded paper book.

use crate::{
    execution::{Quote, Result, local},
    finance::{Amount, Money, Price},
    market::{Calendar, Instrument, InstrumentKind, MAX_FINANCIAL_AGE_MS, Segment},
    time::{ExchangeDate, Timestamp},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

mod policy;
pub use policy::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuturesInput {
    pub version: u32,
    pub capital: Money,
    pub underlying_key: String,
    pub underlying_symbol: String,
    pub calendar: Calendar,
    pub terms_authority: ContractTermsAuthority,
    pub contracts: Vec<Instrument>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuturesEvent {
    pub id: String,
    pub at_ms: i64,
    pub event: Event,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", deny_unknown_fields)]
pub enum Event {
    Margin {
        contract: String,
        per_contract: Money,
        source: String,
    },
    Order {
        contract: String,
        contracts: i64,
        limit: Price,
        fees: Money,
        quote: Quote,
    },
    Settlement {
        contract: String,
        price: Price,
        reference_key: String,
        source: String,
    },
}

impl Event {
    fn contract(&self) -> &str {
        match self {
            Self::Margin { contract, .. }
            | Self::Order { contract, .. }
            | Self::Settlement { contract, .. } => contract,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Effect {
    MarginUpdated,
    Fill {
        contracts: i64,
        price: Price,
        realised: Amount,
        fees: Money,
    },
    Adjustment {
        variation: Amount,
        expired: bool,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FuturesReport {
    pub collateral: Amount,
    pub unsettled_realised: Amount,
    pub reserved: Option<Amount>,
    pub available: Option<Amount>,
    pub margin_deficit: Option<bool>,
    pub missing_margin: Vec<String>,
    pub positions: BTreeMap<String, i64>,
    pub admitted_stage: FuturesStage,
    pub execution_authorized: bool,
}

#[derive(Clone)]
struct Lot {
    contracts: i64,
    basis: Price,
}

#[derive(Clone)]
struct Margin {
    session: ExchangeDate,
    per_contract: Money,
}

#[derive(Clone)]
struct Touch {
    raw: Quote,
    bought: u64,
    sold: u64,
}

#[derive(Clone)]
struct State {
    collateral: Amount,
    lots: BTreeMap<String, VecDeque<Lot>>,
    pending_realised: BTreeMap<String, Amount>,
    margins: BTreeMap<String, Margin>,
    settlements: BTreeMap<String, ExchangeDate>,
    last_settlement_at: Option<i64>,
    touches: BTreeMap<String, Touch>,
    last_at: Option<i64>,
}

pub struct FuturesBook {
    calendar: Calendar,
    terms_authority: ContractTermsAuthority,
    contracts: BTreeMap<String, Instrument>,
    underlying_key: String,
    admitted_stage: FuturesStage,
    state: State,
    operations: BTreeMap<String, String>,
}

impl FuturesBook {
    pub fn new(input: FuturesInput) -> Result<Self> {
        if input.version != 1
            || input.capital == Money::ZERO
            || input.contracts.is_empty()
            || input.underlying_symbol.is_empty()
            || Segment::from_key(&input.underlying_key) != Some(Segment::NseIndex)
        {
            return Err("futures_input_invalid".into());
        }
        input.terms_authority.validate()?;
        let mut contracts = BTreeMap::new();
        for terms in input.contracts {
            if terms.kind() != InstrumentKind::Future
                || terms.segment() != Some(Segment::NseFo)
                || terms.underlying() != Some(input.underlying_symbol.as_str())
                || contract_units(&terms).is_err()
            {
                return Err("futures_contract_invalid".into());
            }
            if contracts.insert(terms.key().to_owned(), terms).is_some() {
                return Err("futures_contract_duplicate".into());
            }
        }
        Ok(Self {
            calendar: input.calendar,
            terms_authority: input.terms_authority,
            contracts,
            underlying_key: input.underlying_key,
            admitted_stage: FuturesStage::Research,
            state: State {
                collateral: input.capital.amount(),
                lots: BTreeMap::new(),
                pending_realised: BTreeMap::new(),
                margins: BTreeMap::new(),
                settlements: BTreeMap::new(),
                last_settlement_at: None,
                touches: BTreeMap::new(),
                last_at: None,
            },
            operations: BTreeMap::new(),
        })
    }

    /// Admit this futures book to `stage` (Replay, Shadow, or Paper) under the
    /// deterministic evidence policy.
    pub fn authorize(
        &mut self,
        stage: FuturesStage,
        evidence: &FuturesAdmissionEvidence,
    ) -> Result<()> {
        evaluate_admission(stage, evidence)?;
        self.admitted_stage = stage;
        Ok(())
    }

    pub(crate) fn latest_settlement_at_ms(&self) -> Option<i64> {
        self.state.last_settlement_at
    }

    pub(crate) fn calendar(&self) -> &Calendar {
        &self.calendar
    }

    pub(crate) fn last_event_at_ms(&self) -> Option<i64> {
        self.state.last_at
    }

    pub(crate) fn has_unsettled_prior_session(&self, session: ExchangeDate) -> bool {
        self.state
            .lots
            .keys()
            .chain(self.state.pending_realised.keys())
            .any(|key| self.state.settlements.get(key) != Some(&session))
    }

    /// Apply an immutable journal event. Repeating it after recovery is safe.
    pub fn apply(&mut self, event: FuturesEvent) -> Result<Option<Effect>> {
        if event.id.is_empty() || event.id.len() > 256 {
            return Err("futures_event_identity_invalid".into());
        }
        let hash = crate::replay::digest(&serde_json::to_vec(&event)?);
        if let Some(prior) = self.operations.get(&event.id) {
            return if prior == &hash {
                Ok(None)
            } else {
                Err("futures_event_identity_conflict".into())
            };
        }
        let at = Timestamp::from_epoch_millis(event.at_ms)?;
        let day = at.ist_date();
        let Some((open, close)) = self.calendar.hours(day)? else {
            return Err("futures_session_unavailable".into());
        };
        if !self.terms_authority.covers(day) {
            return Err("futures_contract_authority_unavailable".into());
        }
        self.check_ordering(event.at_ms, day)?;
        let instrument = self
            .contracts
            .get(event.event.contract())
            .ok_or("futures_contract_unavailable")?;
        let expiry = instrument.expiry().ok_or("futures_contract_invalid")?;
        if day > expiry || self.state.settlements.get(instrument.key()) == Some(&day) {
            return Err("futures_contract_closed".into());
        }

        let mut state = self.state.clone();
        let effect = match event.event {
            Event::Margin {
                contract,
                per_contract,
                source,
            } => {
                if per_contract == Money::ZERO || source.trim().is_empty() {
                    return Err("futures_margin_invalid".into());
                }
                state.margins.insert(
                    contract,
                    Margin {
                        session: day,
                        per_contract,
                    },
                );
                Effect::MarginUpdated
            }
            Event::Order {
                contracts,
                limit,
                fees,
                quote,
                ..
            } => {
                if !(open..close).contains(&at.ist_time()) {
                    return Err("futures_outside_session".into());
                }
                state.execute(
                    instrument,
                    Trade {
                        day,
                        at_ms: event.at_ms,
                        contracts,
                        limit,
                        fees,
                        quote,
                    },
                )?
            }
            Event::Settlement {
                price,
                reference_key,
                source,
                ..
            } => {
                let expired = day == expiry;
                let authority = if expired {
                    &self.underlying_key
                } else {
                    instrument.key()
                };
                if at.ist_time() < close || reference_key != authority || source.trim().is_empty() {
                    return Err("futures_settlement_authority_invalid".into());
                }
                // A daily mark comes from the contract's own tick-grid trades.
                // Final settlement follows the underlying index, which is not
                // on the futures grid.
                if !expired && !price.is_multiple_of(instrument.tick_size())? {
                    return Err("futures_settlement_price_invalid".into());
                }
                let effect = state.settle(instrument, day, price, expired)?;
                state.last_settlement_at = Some(event.at_ms);
                effect
            }
        };
        state.last_at = Some(event.at_ms);
        self.state = state;
        self.operations.insert(event.id, hash);
        Ok(Some(effect))
    }

    pub fn report(&self) -> Result<FuturesReport> {
        let positions = self.state.positions()?;
        let day = self
            .state
            .last_at
            .map(Timestamp::from_epoch_millis)
            .transpose()?
            .map(Timestamp::ist_date);
        let missing_margin: Vec<_> = positions
            .keys()
            .filter(|key| self.state.margins.get(*key).map(|margin| margin.session) != day)
            .cloned()
            .collect();
        let reserved = missing_margin
            .is_empty()
            .then(|| self.state.reserved(&positions))
            .transpose()?;
        let available = reserved
            .map(|reserved| self.state.available(reserved))
            .transpose()?;
        let unsettled_realised = self
            .state
            .pending_realised
            .values()
            .try_fold(Amount::ZERO, |total, profit| total.checked_add(*profit))?;
        Ok(FuturesReport {
            collateral: self.state.collateral,
            unsettled_realised,
            reserved,
            available,
            margin_deficit: available.map(|amount| amount < Amount::ZERO),
            missing_margin,
            positions,
            admitted_stage: self.admitted_stage,
            execution_authorized: self.admitted_stage == FuturesStage::Paper,
        })
    }

    fn check_ordering(&self, at_ms: i64, day: ExchangeDate) -> Result<()> {
        let Some(previous) = self.state.last_at else {
            return Ok(());
        };
        if at_ms < previous {
            return Err("futures_event_out_of_order".into());
        }
        let previous_day = Timestamp::from_epoch_millis(previous)?.ist_date();
        if previous_day == day
            || (self.state.lots.is_empty() && self.state.pending_realised.is_empty())
        {
            return Ok(());
        }
        if self
            .state
            .lots
            .keys()
            .chain(self.state.pending_realised.keys())
            .any(|key| self.state.settlements.get(key) != Some(&previous_day))
        {
            return Err("futures_settlement_missing".into());
        }
        let today = local(at_ms)?.date_naive();
        let mut cursor = local(previous)?.date_naive();
        while let Some(next) = cursor.succ_opt().filter(|next| *next < today) {
            if self
                .calendar
                .hours(ExchangeDate::from_date(next)?)?
                .is_some()
            {
                return Err("futures_settlement_session_skipped".into());
            }
            cursor = next;
        }
        Ok(())
    }
}

struct Trade {
    day: ExchangeDate,
    at_ms: i64,
    contracts: i64,
    limit: Price,
    fees: Money,
    quote: Quote,
}

impl State {
    fn positions(&self) -> Result<BTreeMap<String, i64>> {
        self.lots
            .iter()
            .map(|(key, lots)| Ok((key.clone(), position(lots)?)))
            .collect()
    }

    fn reserved(&self, positions: &BTreeMap<String, i64>) -> Result<Amount> {
        positions
            .iter()
            .try_fold(Amount::ZERO, |total, (key, contracts)| {
                let margin = self.margins.get(key).ok_or("futures_margin_unavailable")?;
                Ok(total.checked_add(
                    margin
                        .per_contract
                        .amount()
                        .checked_mul(Amount::from_unsigned(contracts.unsigned_abs()))?,
                )?)
            })
    }

    fn available(&self, reserved: Amount) -> Result<Amount> {
        let after_margin = self.collateral.checked_sub(reserved)?;
        Ok(self
            .pending_realised
            .values()
            .try_fold(after_margin, |cash, pnl| {
                cash.checked_add((*pnl).min(Amount::ZERO))
            })?)
    }

    fn execute(&mut self, instrument: &Instrument, trade: Trade) -> Result<Effect> {
        let Trade {
            day,
            at_ms,
            contracts,
            limit,
            fees,
            quote,
        } = trade;
        let key = instrument.key();
        let tick = instrument.tick_size();
        if contracts == 0 || !limit.is_multiple_of(tick)? {
            return Err("futures_order_invalid".into());
        }
        if quote.source <= 0
            || quote.source > quote.receipt
            || !quote.fresh(at_ms, MAX_FINANCIAL_AGE_MS)
            || !quote.clock().same_session(at_ms)
            || quote.bid > quote.ask
            || !quote.bid.is_multiple_of(tick)?
            || !quote.ask.is_multiple_of(tick)?
        {
            return Err("futures_quote_invalid".into());
        }
        let depth = self.touches.entry(key.to_owned()).or_insert_with(|| Touch {
            raw: quote.clone(),
            bought: 0,
            sold: 0,
        });
        if quote.clock().replaces(depth.raw.clock()) {
            *depth = Touch {
                raw: quote.clone(),
                bought: 0,
                sold: 0,
            };
        } else if quote != depth.raw {
            return Err("futures_quote_superseded".into());
        }
        let (price, displayed, consumed) = if contracts > 0 {
            (quote.ask, quote.ask_units, &mut depth.bought)
        } else {
            (quote.bid, quote.bid_units, &mut depth.sold)
        };
        if (contracts > 0 && price > limit) || (contracts < 0 && price < limit) {
            return Err("futures_price_limit".into());
        }
        let unit = contract_units(instrument)?;
        let fill = ((displayed - *consumed) / unit).min(contracts.unsigned_abs());
        if fill == 0 {
            return Err("futures_depth_unavailable".into());
        }
        let filled =
            i64::try_from(fill).map_err(|_| "futures_order_overflow")? * contracts.signum();
        let lots = self.lots.entry(key.into()).or_default();
        let before = position(lots)?;
        let after = before
            .checked_add(filled)
            .ok_or("futures_position_overflow")?;
        let reducing = before != 0 && before.signum() != filled.signum();
        if reducing && fill > before.unsigned_abs() {
            return Err("futures_close_before_reverse".into());
        }
        if !reducing && instrument.expiry() == Some(day) {
            return Err("futures_expiry_reduce_only".into());
        }
        let realised = if reducing {
            let realised = close_lots(lots, fill, unit, price)?;
            let pending = self
                .pending_realised
                .entry(key.into())
                .or_insert(Amount::ZERO);
            *pending = pending.checked_add(realised)?;
            realised
        } else {
            lots.push_back(Lot {
                contracts: filled,
                basis: price,
            });
            Amount::ZERO
        };
        if after == 0 {
            self.lots.remove(key);
        }
        *consumed += fill * unit;
        self.collateral = self.collateral.checked_sub(fees.amount())?;
        if !reducing {
            let positions = self.positions()?;
            if positions.keys().any(|key| {
                self.margins
                    .get(key)
                    .is_none_or(|margin| margin.session != day)
            }) {
                return Err("futures_margin_unavailable".into());
            }
            if self.available(self.reserved(&positions)?)? < Amount::ZERO {
                return Err("futures_margin_deficit".into());
            }
        }
        Ok(Effect::Fill {
            contracts: filled,
            price,
            realised,
            fees,
        })
    }

    fn settle(
        &mut self,
        instrument: &Instrument,
        day: ExchangeDate,
        price: Price,
        expired: bool,
    ) -> Result<Effect> {
        let key = instrument.key();
        let mut variation = match self.pending_realised.remove(key) {
            Some(realised) => realised,
            None if self.lots.contains_key(key) => Amount::ZERO,
            None => return Err("futures_position_unavailable".into()),
        };
        let units = contract_units(instrument)?;
        for lot in self.lots.get_mut(key).into_iter().flatten() {
            variation = variation.checked_add(profit(price, lot.basis, units, lot.contracts)?)?;
            lot.basis = price;
        }
        self.collateral = self.collateral.checked_add(variation)?;
        self.settlements.insert(key.into(), day);
        if expired {
            self.lots.remove(key);
        }
        Ok(Effect::Adjustment { variation, expired })
    }
}

fn contract_units(instrument: &Instrument) -> Result<u64> {
    instrument
        .lot_size()
        .checked_mul(instrument.qty_multiplier())
        .ok_or("futures_contract_invalid".into())
}

fn position(lots: &VecDeque<Lot>) -> Result<i64> {
    lots.iter().try_fold(0_i64, |net, lot| {
        net.checked_add(lot.contracts)
            .ok_or("futures_position_overflow".into())
    })
}

fn profit(price: Price, basis: Price, units: u64, contracts: i64) -> Result<Amount> {
    Ok(price
        .amount()
        .checked_sub(basis.amount())?
        .checked_mul(Amount::from_unsigned(units))?
        .checked_mul(Amount::from_integer(contracts))?)
}

fn close_lots(lots: &mut VecDeque<Lot>, mut left: u64, units: u64, price: Price) -> Result<Amount> {
    let mut realised = Amount::ZERO;
    while left > 0 {
        let lot = lots.front_mut().ok_or("futures_position_unavailable")?;
        let take = left.min(lot.contracts.unsigned_abs());
        let signed = i64::try_from(take)? * lot.contracts.signum();
        realised = realised.checked_add(profit(price, lot.basis, units, signed)?)?;
        lot.contracts -= signed;
        if lot.contracts == 0 {
            lots.pop_front();
        }
        left -= take;
    }
    Ok(realised)
}
