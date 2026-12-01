//! Deterministic expiry settlement for long options.
//!
//! Expiry is neither a trade nor a cash-session rollover. A long option that
//! reaches its expiry day is cash-settled at the contract's intrinsic value:
//! out of the money returns nothing, in the money returns the difference
//! between the recorded underlying and the strike. The price comes from a
//! recorded observation, never from a symbol, a guess or an executable quote;
//! the charges come from the book's own fee schedule.
use super::*;

impl Portfolio {
    /// Cash-settle a held long option on its expiry day.
    ///
    /// `underlying` is the recorded observation that prices the day, and
    /// `underlying_receipt` is its original receipt time. Neither is resampled.
    /// Returns `None` when the book holds no such key, so a caller that walks
    /// every position may run the rule unconditionally.
    pub fn settle_expired_option(
        &mut self,
        at: i64,
        key: &str,
        day: crate::time::ExchangeDate,
        underlying: Price,
        underlying_receipt: i64,
    ) -> Result<Option<OptionSettlement>> {
        let Some(position) = self.positions.get(key) else {
            return Ok(None);
        };
        let contract = self
            .option_contract(key)
            .cloned()
            .ok_or("option_contract_unknown")?;
        if contract.expiry != day {
            return Err("option_settlement_not_due".into());
        }
        if position.units == 0 || contract.lot_size == 0 || position.units % contract.lot_size != 0
        {
            return Err("option_settlement_units".into());
        }
        let costs = self.fee_policy(key)?;
        costs.validate()?;
        let intrinsic = intrinsic_value(&contract, underlying);
        let turnover = intrinsic.checked_mul(Amount::from_unsigned(position.units))?;
        let (fee, capped) = settlement_fee(&costs, CostClass::Option, turnover)?;
        let cash = turnover.checked_sub(fee)?;
        let sleeve = Sleeve::of_key(key);
        let sleeve_cash = self.sleeve_cash(sleeve)?.checked_add(cash)?;
        if sleeve_cash < Amount::ZERO || cash < Amount::ZERO {
            return Err("option_settlement_cash_negative".into());
        }
        let settlement = OptionSettlement {
            at,
            instrument: position.instrument.clone(),
            contract,
            units: position.units,
            entry: position.entry,
            expiry: day,
            underlying,
            underlying_receipt,
            intrinsic,
            turnover,
            fee,
            fee_capped_at_proceeds: capped,
            cash,
            costs,
        };
        self.cash = self.cash.checked_add(cash)?;
        self.positions.remove(key);
        self.settlements.push(settlement.clone());
        Ok(Some(settlement))
    }
}

/// Intrinsic value of one unit at the recorded underlying. An option is never
/// worth less than nothing, and a call or put's strike and side come from the
/// contract the entry recorded.
pub fn intrinsic_value(contract: &OptionContract, underlying: Price) -> Amount {
    let difference = match contract.option {
        crate::market::InstrumentKind::Call => {
            underlying.amount().checked_sub(contract.strike.amount())
        }
        crate::market::InstrumentKind::Put => {
            contract.strike.amount().checked_sub(underlying.amount())
        }
        _ => Ok(Amount::ZERO),
    };
    difference
        .ok()
        .filter(|value| *value > Amount::ZERO)
        .unwrap_or(Amount::ZERO)
}

/// The sell charge on a settlement's turnover. An option's fee is paid from
/// its proceeds: a lot worth less than its own fee returns nothing and charges
/// nothing, exactly as a worthless sell does.
pub(super) fn settlement_fee(
    costs: &CostStack,
    class: CostClass,
    turnover: Amount,
) -> Result<(Amount, bool)> {
    let order = CostOrder::delivery(Side::Sell, class, Money::try_from(turnover)?);
    let fee = costs.charge(order)?.amount();
    if fee > turnover {
        return Ok((turnover, true));
    }
    Ok((fee, false))
}
