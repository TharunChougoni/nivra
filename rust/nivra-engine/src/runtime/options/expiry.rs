//! Option expiry is not cash session rollover.
//!
//! A cash book rolls over dated session directories. An F&O contract identity
//! dies at `expiry`. On expiry day the runtime first flattens the long through
//! the same executable fill path (sell at bid, F&O fee, tick rounding), while
//! a quote exists before the cutoff. Whatever remains at the close is
//! cash-settled from the clock and the contract the entry recorded: an
//! out-of-the-money lot returns nothing, an in-the-money lot returns intrinsic
//! less the fee schedule's charges. Settlement is not a trade and is never
//! labelled as one. A lot that cannot be settled either way halts the book
//! instead of carrying a dead key into the next session as if it were equity.
use super::*;
use nivra_core::execution::{OptionSettlement, Portfolio};
use nivra_core::time::ExchangeDate;

/// Refuse to carry an expired option into a later session. The caller halts
/// the book with this explicit reason; it never resumes the row as equity. The
/// contract comes from the position, so this holds before a catalog rebuild.
pub(crate) fn resume_guard(p: &Portfolio, today: ExchangeDate) -> Result<()> {
    let option_keys = p
        .positions
        .keys()
        .filter(|key| is_option_key(key))
        .collect::<Vec<_>>();
    if option_keys.is_empty() {
        return Ok(());
    }
    for key in option_keys {
        let contract = p.option_contract(key).ok_or("option_contract_unknown")?;
        if contract.expiry < today {
            return Err("option_expiry_unsettled".into());
        }
    }
    Ok(())
}

/// The underlying observation that prices an expiry-day settlement: the last
/// index point recorded on that day. Settlement is not an executable quote, so
/// the two-second executable bound does not apply, but the observation must
/// still be real, from the expiry day and never later than the clock. Missing
/// or foreign evidence settles nothing and halts instead of inventing a spot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SettlementObservation {
    pub price: nivra_core::finance::Price,
    pub source_at: i64,
    pub receipt: i64,
}

pub(crate) fn settlement_observation(
    index: &super::super::wide::IndexContext,
    c: &Config,
    day: ExchangeDate,
    now: i64,
) -> Option<SettlementObservation> {
    if !c.nifty_options.enabled {
        return None;
    }
    let (price, source_at, receipt) = index.point(&c.nifty_options.underlying_key)?;
    if source_at <= 0 || source_at > receipt || receipt <= 0 || receipt > now {
        return None;
    }
    if ExchangeDate::from_date(local(source_at).date_naive()).ok()? != day
        || ExchangeDate::from_date(local(receipt).date_naive()).ok()? != day
    {
        return None;
    }
    Some(SettlementObservation {
        price,
        source_at,
        receipt,
    })
}

/// What the close-time settlement did, for the report and the dashboard.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct ExpirySettlement {
    pub settled: Vec<OptionSettlement>,
    pub unsettled: Vec<String>,
    pub halted: bool,
    /// The first failure code that kept a lot from being settled.
    pub reason: Option<String>,
}

/// Settle every held option whose expiry is `day`, from the clock and the
/// contract the entry recorded. This runs at the close, whether or not any
/// held read succeeded, so a lot can never be sealed as an ordinary carried
/// position. Any lot that cannot be settled halts the book.
pub(crate) fn settle_expiring(
    p: &mut Portfolio,
    day: ExchangeDate,
    observed: Option<&SettlementObservation>,
    now: i64,
) -> Result<ExpirySettlement> {
    let mut outcome = ExpirySettlement::default();
    if p.closed {
        return Ok(outcome);
    }
    let keys = p
        .positions
        .keys()
        .filter(|key| is_option_key(key))
        .cloned()
        .collect::<Vec<_>>();
    for key in keys {
        let Some(contract) = p.option_contract(&key).cloned() else {
            outcome.unsettled.push(key);
            outcome
                .reason
                .get_or_insert_with(|| "option_contract_unknown".into());
            continue;
        };
        if contract.expiry > day {
            continue;
        }
        if contract.expiry < day {
            // The expiry day is gone and today's observation cannot price it.
            outcome.unsettled.push(key);
            outcome
                .reason
                .get_or_insert_with(|| "option_expiry_settlement_expiry_passed".into());
            continue;
        }
        let Some(observed) = observed else {
            outcome.unsettled.push(key);
            outcome
                .reason
                .get_or_insert_with(|| "option_expiry_settlement_underlying_unavailable".into());
            continue;
        };
        match p.settle_expired_option(now, &key, day, observed.price, observed.receipt) {
            Ok(Some(settlement)) => outcome.settled.push(settlement),
            Ok(None) => {}
            Err(error) => {
                outcome.unsettled.push(key);
                outcome
                    .reason
                    .get_or_insert_with(|| failure_code(error.as_ref()));
            }
        }
    }
    if !outcome.unsettled.is_empty() {
        p.halted = true;
        p.health = "option_expiry_unsettled".into();
        outcome.halted = true;
    }
    Ok(outcome)
}
