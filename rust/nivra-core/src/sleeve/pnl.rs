use super::*;
use crate::execution::{Portfolio, allocate_basis};
use std::collections::{BTreeMap, VecDeque};

/// Net marked P&L of a strategy's entries in `sleeve` since the session
/// opened. FIFO attributes each exit to its entry, including protective and
/// manual exits. Earlier inventory and entries made by other strategies keep
/// their place in the queue. A strategy that opened nothing has no result yet.
pub fn session_strategy_pnl(
    book: &Portfolio,
    sleeve: SleeveId,
    session_open_ms: i64,
    strategy_id: &str,
) -> Result<Option<Amount>> {
    attributed_pnl(book, session_open_ms, strategy_id, Some(sleeve))
}

/// Net marked P&L of every entry one decision opened since `since_ms`, after
/// fees and slippage, across every sleeve that decision bought. FIFO
/// attributes each exit to its own entry, so a protective, manual or expiry
/// exit counts against the decision that opened the lot. A decision that
/// opened nothing has no result yet.
pub fn session_decision_pnl(
    book: &Portfolio,
    since_ms: i64,
    decision_id: &str,
) -> Result<Option<Amount>> {
    attributed_pnl(book, since_ms, decision_id, None)
}

/// Consume `units` from a lot queue and report how many belonged to the
/// decision. The queue is never outlived: an exit without its opening lot is
/// a reporting error, not a silent zero.
fn consume(queue: &mut VecDeque<(u64, bool)>, units: u64) -> Result<u64> {
    let mut remaining = units;
    let mut owned = 0;
    while remaining > 0 {
        let (open, is_owned) = queue.front_mut().ok_or("unknown_opening_lot")?;
        let taken = remaining.min(*open);
        remaining -= taken;
        *open -= taken;
        if *is_owned {
            owned += taken;
        }
        if *open == 0 {
            queue.pop_front();
        }
    }
    Ok(owned)
}

fn attributed_pnl(
    book: &Portfolio,
    since_ms: i64,
    decision_id: &str,
    sleeve: Option<SleeveId>,
) -> Result<Option<Amount>> {
    let owned_entry = |fill: &crate::execution::Fill| {
        fill.buy
            && fill.at >= since_ms
            && fill.decision_id.as_deref() == Some(decision_id)
            && sleeve.is_none_or(|sleeve| fill.sleeve == sleeve)
    };
    let mut lots: BTreeMap<&str, VecDeque<(u64, bool)>> = book
        .fills
        .iter()
        .filter(|fill| owned_entry(fill))
        .map(|fill| (fill.instrument.key.as_str(), VecDeque::new()))
        .collect();
    if lots.is_empty() {
        return Ok(None);
    }
    let mut pnl = Amount::ZERO;
    // Exits and expiry settlements consume the same lots in time order: a
    // settled lot is an exit for the decision that opened it.
    let mut events = book
        .fills
        .iter()
        .enumerate()
        .map(|(index, fill)| (fill.at, 0_u8, index))
        .chain(
            book.settlements
                .iter()
                .enumerate()
                .map(|(index, settlement)| (settlement.at, 1, index)),
        )
        .collect::<Vec<_>>();
    events.sort_by_key(|(at, kind, _)| (*at, *kind));
    for (_, kind, index) in events {
        if kind == 0 {
            let fill = &book.fills[index];
            let Some(queue) = lots.get_mut(fill.instrument.key.as_str()) else {
                continue;
            };
            if fill.buy {
                let owned = owned_entry(fill);
                queue.push_back((fill.units, owned));
                if owned {
                    let cost = fill
                        .price
                        .amount()
                        .checked_mul(Amount::from_unsigned(fill.units))?;
                    pnl = pnl.checked_sub(cost.checked_add(fill.fee)?)?;
                }
                continue;
            }
            let sold = consume(queue, fill.units)?;
            if sold > 0 {
                let units = Amount::from_unsigned(sold);
                let proceeds = fill.price.amount().checked_mul(units)?;
                let fee = if sold == fill.units {
                    fill.fee
                } else {
                    let share = fill
                        .fee
                        .checked_mul(units)?
                        .checked_div(Amount::from_unsigned(fill.units))?;
                    let decimal: rust_decimal::Decimal = share.to_string().parse()?;
                    Amount::parse(&decimal.round_dp(8).to_string())?
                };
                pnl = pnl.checked_add(proceeds.checked_sub(fee)?)?;
            }
            continue;
        }
        let settlement = &book.settlements[index];
        let Some(queue) = lots.get_mut(settlement.instrument.key.as_str()) else {
            continue;
        };
        let settled = consume(queue, settlement.units)?;
        if settled > 0 {
            // The settlement's net cash covers every unit it closed; the
            // decision owns only its own share.
            pnl = pnl.checked_add(allocate_basis(settlement.cash, settled, settlement.units)?)?;
        }
    }

    for (key, queue) in lots {
        let units: u64 = queue
            .into_iter()
            .filter_map(|(units, owned)| owned.then_some(units))
            .sum();
        if units > 0 {
            let position = book.positions.get(key).ok_or("missing_position_mark")?;
            pnl = pnl.checked_add(
                position
                    .mark
                    .amount()
                    .checked_mul(Amount::from_unsigned(units))?,
            )?;
        }
    }
    Ok(Some(pnl))
}
