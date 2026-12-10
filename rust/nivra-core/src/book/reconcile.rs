//! Proof that a stored book is its logs: replay every fill, event and
//! session start from the opening capital and demand the same cash entries,
//! cash and lots to the paisa and the unit.

use super::{BookError, BookResult, BookState, CashEntry, EventRecord, Fill, SleeveCash, SleeveId};
use crate::finance::CostStack;
use chrono::NaiveDate;
use std::collections::BTreeMap;

/// One logged ledger step, in log order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogEntry {
    /// A fill, the fee the book recorded for it and its cost stack's digest.
    Fill {
        fill: Fill,
        fee_paise: i64,
        cost_stack: String,
    },
    Event(EventRecord),
    /// The book left its session for `to_session`.
    Roll {
        to_session: NaiveDate,
    },
}

/// The opening the logs start from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    pub session: NaiveDate,
    pub capitals: BTreeMap<SleeveId, i64>,
}

/// Replay `log` from `opening` and compare it with the stored `ledger` and
/// materialized `view`. Marks, latches and authority are not ledger state.
pub fn reconcile_from_logs(
    opening: &Opening,
    log: &[LogEntry],
    costs: &BTreeMap<String, CostStack>,
    ledger: &[CashEntry],
    view: &BookState,
) -> BookResult<()> {
    let (mut book, mut entries) = BookState::open(opening.session, &opening.capitals)?;
    for step in log {
        match step {
            LogEntry::Fill {
                fill,
                fee_paise,
                cost_stack,
            } => {
                let stack = costs
                    .get(cost_stack)
                    .ok_or(BookError("reconcile_cost_stack_missing"))?;
                let applied = book.apply_fill(fill, stack)?;
                if applied.fee_paise != *fee_paise {
                    return Err(BookError("reconcile_fee_mismatch"));
                }
                entries.extend(applied.cash);
            }
            LogEntry::Event(record) => entries.extend(book.apply_position_event(record)?),
            LogEntry::Roll { to_session } => entries.extend(book.start_session(*to_session)?),
        }
    }
    if entries != ledger {
        return Err(BookError("reconcile_cash_ledger_mismatch"));
    }
    if book.session() != view.session() {
        return Err(BookError("reconcile_session_mismatch"));
    }
    let mut folded: BTreeMap<SleeveId, SleeveCash> = BTreeMap::new();
    for entry in ledger {
        let cash = folded.entry(entry.sleeve).or_default();
        match entry.availability.settles_on() {
            None => cash.settled_paise += entry.delta_paise,
            Some(date) => *cash.buy_only_paise.entry(date).or_insert(0) += entry.delta_paise,
        }
    }
    for (id, replayed) in book.sleeves() {
        let mut ledger_cash = folded.remove(&id).unwrap_or_default();
        ledger_cash.buy_only_paise.retain(|_, paise| *paise != 0);
        let stored = view.sleeve(id);
        if ledger_cash != stored.cash || replayed.cash != stored.cash {
            return Err(BookError("reconcile_cash_mismatch"));
        }
        if !replayed.same_ledger(stored) {
            return Err(BookError("reconcile_positions_mismatch"));
        }
    }
    Ok(())
}
