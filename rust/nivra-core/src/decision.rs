//! Pure paper decision cycles and executable receipt rules.
//!
//! Each adapter (paper controller, paper shadow, historical replay)
//! freezes observed executable quotes when a strategy worker call starts and
//! revalidates them at decision time against current receipts, availability
//! bounds, remaining depth, and the configured two-second freshness policy.

use crate::{execution::Quote, market::MAX_FINANCIAL_AGE_MS};
use std::collections::BTreeMap;

/// Seal the session while retaining positions and their exit policy for carry.
pub fn close_portfolio(
    book: &mut crate::execution::Portfolio,
    now: i64,
) -> crate::execution::Result<bool> {
    if book.closed {
        return Ok(false);
    }
    // An MIS lot still open had no fresh bid at the square-off: it is carried
    // as CNC, never priced, and unwinds at the next session's first bid.
    book.carry_open_mis(now)?;
    book.closed = true;
    if !book.halted {
        book.health = if book.positions.is_empty() {
            "closed"
        } else if book.model_led {
            "closed_with_carried_positions"
        } else {
            "closed_with_unresolved_positions"
        }
        .into();
    }
    Ok(true)
}

mod intent;
mod option_entry;
mod protection;
mod sleeve;

pub use intent::{
    Action, ActionBook, CONTRACT_REFUSALS, HeldLot, Intent, OptionScope, PlanSide, Proposer,
    Verdict, validate_actions,
};
pub use option_entry::OptionEntryTerms;
pub(crate) use protection::apply_receipt_with_entries;
pub use protection::{
    ExpiryOutcome, ProtectionOutcome, ProtectionReceipt, apply_protection_receipt,
};
pub use sleeve::{
    ActionResult, FALLBACK_PREFIX, SleeveDecision, SleeveMaster, SleeveOutcome, StrategyCommitId,
    is_capacity_outcome, is_strategy_run, position_origin,
};

pub(crate) const SOURCES: &[&[u8]] = &[
    include_bytes!("decision.rs"),
    include_bytes!("decision/sleeve.rs"),
    include_bytes!("decision/intent.rs"),
    include_bytes!("decision/option_entry.rs"),
    include_bytes!("decision/protection.rs"),
];

/// How a receipt-matched quote that exceeded `max_age_ms` at decision time is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StaleQuotePolicy {
    /// Drop stale matched quotes during revalidation so action execution
    /// reports `quote_unavailable` (preserving historical replay's contract).
    DropUnavailable,
    /// Retain identity-matched quotes past `max_age_ms` so `Portfolio::execute_plan`
    /// refuses them at the two-second gate with `Refusal::StaleQuote` (`stale_quote`).
    DeferToGate,
}

/// Explicit adapter clock and receipt-revalidation policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceiptPolicy {
    /// Maximum allowed age from original quote source/receipt to decision time.
    pub max_age_ms: i64,
    /// Policy for matched quotes that have exceeded `max_age_ms` at decision time.
    pub stale_quote: StaleQuotePolicy,
}

impl ReceiptPolicy {
    /// Paper controller and paper shadow policy: defer staleness to
    /// `Portfolio::execute_plan` so the gate records `Refusal::StaleQuote`.
    pub const fn paper() -> Self {
        Self {
            max_age_ms: MAX_FINANCIAL_AGE_MS,
            stale_quote: StaleQuotePolicy::DeferToGate,
        }
    }

    /// Historical replay policy: drop stale quotes at decision time before
    /// action execution, yielding `quote_unavailable`.
    pub const fn replay() -> Self {
        Self {
            max_age_ms: MAX_FINANCIAL_AGE_MS,
            stale_quote: StaleQuotePolicy::DropUnavailable,
        }
    }
}

/// Current receipt state supplied by an adapter for one instrument key.
#[derive(Clone, Copy, Debug)]
pub struct CurrentReceipt<'a> {
    pub quote: &'a Quote,
    /// Earliest decision timestamp at which this current receipt is visible.
    pub available_at_ms: i64,
}

/// Why an observed quote was invalidated during decision-time revalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptInvalidation {
    /// No current receipt is present at decision time.
    Missing,
    /// Current receipt is not yet visible at `decision_at_ms`.
    UnavailableAtDecision,
    /// A newer or different receipt superseded the observed receipt identity.
    Superseded,
    /// The matched receipt exceeded `max_age_ms` under `StaleQuotePolicy::DropUnavailable`.
    Stale,
}

/// Summary of revalidating observed quotes at decision time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RevalidationOutcome {
    pub retained: usize,
    pub invalidated: BTreeMap<String, ReceiptInvalidation>,
}

/// Clamp `target`'s displayed depth monotonically to `source`'s remaining depth
/// when both carry the exact same receipt identity (`Clock`).
pub fn sync_remaining_depth(target: &mut Quote, source: &Quote) -> bool {
    if target.clock() != source.clock() {
        return false;
    }
    target.bid_units = target.bid_units.min(source.bid_units);
    target.ask_units = target.ask_units.min(source.ask_units);
    for (idx, level) in target.deeper_bids.iter_mut().enumerate() {
        let remaining = source
            .deeper_bids
            .get(idx)
            .filter(|other| other.price == level.price)
            .map_or(0, |other| other.units);
        level.units = level.units.min(remaining);
    }
    true
}

/// Revalidate frozen `observed` quotes at `decision_at_ms` against `current`.
///
/// An observed quote is retained only when `current(key)` exists, is available
/// by `decision_at_ms`, and carries the exact same receipt identity (`Clock`).
/// Retained quotes are clamped to the remaining bid, ask, and deeper-bid depth
/// on `current`. Under `StaleQuotePolicy::DropUnavailable`, matched quotes older
/// than `policy.max_age_ms` at `decision_at_ms` are also dropped.
pub fn revalidate_quotes<'a>(
    observed: &mut BTreeMap<String, Quote>,
    current: impl Fn(&str) -> Option<CurrentReceipt<'a>>,
    decision_at_ms: i64,
    policy: ReceiptPolicy,
) -> RevalidationOutcome {
    let mut outcome = RevalidationOutcome::default();
    observed.retain(|key, frozen| {
        let Some(latest) = current(key) else {
            outcome
                .invalidated
                .insert(key.clone(), ReceiptInvalidation::Missing);
            return false;
        };
        if latest.available_at_ms > decision_at_ms {
            outcome
                .invalidated
                .insert(key.clone(), ReceiptInvalidation::UnavailableAtDecision);
            return false;
        }
        if latest.quote.clock() != frozen.clock() {
            outcome
                .invalidated
                .insert(key.clone(), ReceiptInvalidation::Superseded);
            return false;
        }
        if matches!(policy.stale_quote, StaleQuotePolicy::DropUnavailable)
            && !frozen.fresh(decision_at_ms, policy.max_age_ms)
        {
            outcome
                .invalidated
                .insert(key.clone(), ReceiptInvalidation::Stale);
            return false;
        }
        let synced = sync_remaining_depth(frozen, latest.quote);
        debug_assert!(synced);
        outcome.retained += 1;
        true
    });
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{execution::BidLevel, finance::Price};

    fn quote(bid_units: u64, ask_units: u64, deeper: u64, source: i64, receipt: i64) -> Quote {
        Quote {
            bid: Price::parse("99.95").unwrap(),
            ask: Price::parse("100.00").unwrap(),
            bid_units,
            deeper_bids: vec![BidLevel {
                price: Price::parse("99.90").unwrap(),
                units: deeper,
            }],
            ask_units,
            source,
            receipt,
        }
    }

    #[test]
    fn revalidation_enforces_identity_depth_availability_and_stale_policy() {
        let same_observed = quote(10, 12, 8, 1_000, 1_010);
        let same_current = quote(4, 5, 3, 1_000, 1_010);
        let superseded_observed = quote(10, 10, 5, 1_000, 1_010);
        let superseded_current = quote(10, 10, 5, 1_100, 1_110);
        let future_observed = quote(10, 10, 5, 1_000, 1_010);
        let missing_observed = quote(10, 10, 5, 1_000, 1_010);

        let mut observed = BTreeMap::from([
            ("SAME".to_owned(), same_observed.clone()),
            ("MOVED".to_owned(), superseded_observed),
            ("FUTURE".to_owned(), future_observed),
            ("MISSING".to_owned(), missing_observed),
        ]);
        let current = BTreeMap::from([
            ("SAME".to_owned(), (same_current, 1_010)),
            ("MOVED".to_owned(), (superseded_current, 1_110)),
            ("FUTURE".to_owned(), (same_observed.clone(), 1_500)),
        ]);

        let outcome = revalidate_quotes(
            &mut observed,
            |key| {
                current
                    .get(key)
                    .map(|(quote, available_at_ms)| CurrentReceipt {
                        quote,
                        available_at_ms: *available_at_ms,
                    })
            },
            1_200,
            ReceiptPolicy::paper(),
        );
        assert_eq!(outcome.retained, 1);
        assert_eq!(
            outcome.invalidated,
            BTreeMap::from([
                ("MISSING".to_owned(), ReceiptInvalidation::Missing),
                ("MOVED".to_owned(), ReceiptInvalidation::Superseded),
                (
                    "FUTURE".to_owned(),
                    ReceiptInvalidation::UnavailableAtDecision
                ),
            ])
        );
        let retained = &observed["SAME"];
        assert_eq!(retained.bid_units, 4);
        assert_eq!(retained.ask_units, 5);
        assert_eq!(retained.deeper_bids[0].units, 3);

        // Stale policy: DeferToGate keeps matched stale quote for execute_plan;
        // DropUnavailable drops it during revalidation.
        let mut defer = BTreeMap::from([("STALE".to_owned(), same_observed.clone())]);
        let defer_current = BTreeMap::from([("STALE".to_owned(), (same_observed.clone(), 1_010))]);
        let stale_at = 1_000 + MAX_FINANCIAL_AGE_MS + 1;
        let deferred = revalidate_quotes(
            &mut defer,
            |key| {
                defer_current.get(key).map(|(q, at)| CurrentReceipt {
                    quote: q,
                    available_at_ms: *at,
                })
            },
            stale_at,
            ReceiptPolicy::paper(),
        );
        assert_eq!(deferred.retained, 1);
        assert!(defer.contains_key("STALE"));

        let mut drop_stale = BTreeMap::from([("STALE".to_owned(), same_observed)]);
        let dropped = revalidate_quotes(
            &mut drop_stale,
            |key| {
                defer_current.get(key).map(|(q, at)| CurrentReceipt {
                    quote: q,
                    available_at_ms: *at,
                })
            },
            stale_at,
            ReceiptPolicy::replay(),
        );
        assert_eq!(dropped.retained, 0);
        assert_eq!(
            dropped.invalidated,
            BTreeMap::from([("STALE".to_owned(), ReceiptInvalidation::Stale)])
        );
        assert!(drop_stale.is_empty());
    }
}
