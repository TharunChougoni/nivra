use crate::execution::{ExitReason, Instrument, Portfolio, Quote, Result, local, minute};
use crate::market::Segment;
use crate::time::ExchangeDate;
use chrono::NaiveDate;
use std::{collections::BTreeMap, ops::Range};

#[derive(Clone, Copy, Debug)]
pub struct ProtectionReceipt {
    pub session: NaiveDate,
    pub at_ms: i64,
    /// Set only for a held-position read with authority to flatten expiries.
    pub expiry_cutoff_minute: Option<u32>,
}

#[derive(Debug)]
pub struct ProtectionOutcome {
    /// The protective fills appended to the book, including any expiry fills.
    pub fills: Range<usize>,
    pub remaining_quotes: BTreeMap<String, Quote>,
    pub expiry: ExpiryOutcome,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExpiryOutcome {
    pub flattened: Vec<String>,
    pub unsettled: Vec<String>,
    pub halted: bool,
}

/// Apply held protection with the raw quotes carried by one receipt and return
/// that receipt's remaining depth. The book advances only after reconciliation.
pub fn apply_protection_receipt(
    book: &mut Portfolio,
    receipt: ProtectionReceipt,
    quotes: BTreeMap<String, Quote>,
) -> Result<ProtectionOutcome> {
    apply_receipt_with_entries(book, receipt, quotes, &[])
}

pub(crate) fn apply_receipt_with_entries(
    book: &mut Portfolio,
    receipt: ProtectionReceipt,
    mut quotes: BTreeMap<String, Quote>,
    entries: &[Instrument],
) -> Result<ProtectionOutcome> {
    for (key, quote) in &mut quotes {
        book.restore_quote_depth(key, quote);
    }
    let mut next = book.clone();
    let first_fill = next.fills.len();
    next.risk_open(ExchangeDate::from_date(receipt.session)?)?;
    let day = local(receipt.at_ms)?.date_naive();
    let minute = minute(receipt.at_ms)?;
    let in_session_hours =
        (next.settings.session_start_minute..next.settings.session_end_minute).contains(&minute);
    let in_session = day == receipt.session && in_session_hours;
    if in_session {
        next.health = "scanning".into();
        next.protect(receipt.at_ms, &quotes)?;
        for fill in &next.fills[first_fill..] {
            quotes
                .get_mut(&fill.instrument.key)
                .ok_or("protective_fill_receipt_missing")?
                .consume(fill);
        }
    }
    let expiry = if let Some(cutoff) = receipt.expiry_cutoff_minute {
        flatten_expiring(
            &mut next,
            &mut quotes,
            receipt.at_ms,
            ExchangeDate::from_date(day)?,
            in_session_hours,
            minute >= cutoff,
        )
    } else {
        ExpiryOutcome::default()
    };
    if !next.closed && (in_session || receipt.expiry_cutoff_minute.is_some()) {
        next.risk_evaluate(receipt.at_ms)?;
    }
    let fills = first_fill..next.fills.len();
    if in_session {
        for instrument in entries {
            if let Some(quote) = quotes.get(&instrument.key) {
                next.enter(
                    receipt.at_ms,
                    crate::book::SleeveId::CashIntraday,
                    instrument,
                    quote,
                )?;
            }
        }
    }
    next.reconcile()?;
    *book = next;
    Ok(ProtectionOutcome {
        fills,
        remaining_quotes: quotes,
        expiry,
    })
}

fn flatten_expiring(
    book: &mut Portfolio,
    quotes: &mut BTreeMap<String, Quote>,
    now: i64,
    day: ExchangeDate,
    in_session_hours: bool,
    cutoff_reached: bool,
) -> ExpiryOutcome {
    let mut outcome = ExpiryOutcome::default();
    if book.stopped || book.closed {
        return outcome;
    }
    let keys: Vec<_> = book
        .positions
        .keys()
        .filter(|key| Segment::from_key(key) == Some(Segment::NseFo))
        .cloned()
        .collect();
    let mut already_expired = false;
    for key in keys {
        let Some(contract) = book.option_contract(&key) else {
            outcome.unsettled.push(key);
            continue;
        };
        if contract.expiry > day {
            continue;
        }
        if contract.expiry < day {
            already_expired = true;
            outcome.unsettled.push(key);
            continue;
        }
        let Some(quote) = quotes.get_mut(&key).filter(|_| in_session_hours) else {
            outcome.unsettled.push(key);
            continue;
        };
        let before = book.fills.len();
        match book.sell_protected(
            now,
            &key,
            quote,
            ExitReason::Expiry,
            Some("option_expiry_flatten"),
        ) {
            Ok(flat) => {
                for fill in &book.fills[before..] {
                    quote.consume(fill);
                }
                if flat {
                    outcome.flattened.push(key);
                } else {
                    outcome.unsettled.push(key);
                }
            }
            Err(_) => {
                book.health = "held_exit_execution_failed".into();
                outcome.unsettled.push(key);
            }
        }
    }
    if already_expired || (!outcome.unsettled.is_empty() && cutoff_reached) {
        book.halted = true;
        book.health = "option_expiry_unsettled".into();
        outcome.halted = true;
    }
    outcome
}
