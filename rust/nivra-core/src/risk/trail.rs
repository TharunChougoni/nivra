//! Trailing-stop arithmetic: fresh bids, tick alignment, ratchet only up.

use super::RiskPolicy;
use crate::execution::{Quote, Result};
use crate::finance::Amount;
use crate::finance::Price;

/// The stop a trailing policy implies for one held position.
///
/// The distance is `trail_bps` below the bid, floored to the instrument's
/// tick, and never below `current`: the stop ratchets only in the protective
/// direction. `Ok(None)` means keep the recorded stop — no trail policy, no
/// fresh bid, or a bid that implies nothing tighter. The result feeds the
/// existing exit intent, so a latched exit path still sees one stop.
pub fn trailed_stop(
    policy: &RiskPolicy,
    current: Option<Price>,
    quote: Option<&Quote>,
    now: i64,
    tick: Price,
) -> Result<Option<Price>> {
    let Some(trail_bps) = policy.trail_bps else {
        return Ok(None);
    };
    let Some(quote) =
        quote.filter(|quote| quote.fresh(now, policy.quote_limit_ms()) && quote.bid <= quote.ask)
    else {
        return Ok(None);
    };
    let keep = 10_000u32
        .checked_sub(trail_bps)
        .ok_or("risk_trail_limit_invalid")?;
    let factor = Amount::from_unsigned(u64::from(keep)).checked_mul(Amount::parse("0.0001")?)?;
    let value = quote.bid.amount().checked_mul(factor)?;
    let steps = value.checked_floor_ratio(tick.amount())?;
    let aligned = tick
        .amount()
        .checked_mul(Amount::from_integer(i64::try_from(steps)?))?;
    if aligned <= Amount::ZERO {
        return Ok(None);
    }
    let stop = Price::try_from(aligned)?;
    if current.is_some_and(|held| held >= stop) {
        return Ok(None);
    }
    Ok(Some(stop))
}
