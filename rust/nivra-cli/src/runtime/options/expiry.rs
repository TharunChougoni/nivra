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
use nivra_core::execution::{ExitReason, OptionSettlement, Portfolio, Quote};
use nivra_core::time::ExchangeDate;
use std::collections::BTreeMap;

/// Explicit expiry-day outcome for the runtime status/report.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ExpiryOutcome {
    pub flattened: Vec<String>,
    pub unsettled: Vec<String>,
    pub halted: bool,
}

/// Flatten expiring long options at the bid, or fail closed. Called from the
/// held-position quote commit so the quote map is the same executable read the
/// protection path uses. The day comes from the clock, not from a catalog: a
/// position knows the contract its entry recorded. Never invents a price.
pub(crate) fn flatten_expiring(
    p: &mut Portfolio,
    quotes: &mut BTreeMap<String, Quote>,
    now: i64,
    cutoff_minute: u32,
    day: ExchangeDate,
) -> Result<ExpiryOutcome> {
    let mut outcome = ExpiryOutcome::default();
    let mut already_expired = false;
    if p.stopped || p.closed {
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
            continue;
        };
        if contract.expiry > day {
            continue;
        }
        if contract.expiry < day {
            // Already past expiry: never pretend this is a live equity row.
            already_expired = true;
            outcome.unsettled.push(key);
            continue;
        }
        let Some(quote) = quotes.get_mut(&key).filter(|_| {
            (p.settings.session_start_minute..p.settings.session_end_minute).contains(&minute(now))
        }) else {
            outcome.unsettled.push(key);
            continue;
        };
        let before = p.fills.len();
        match p.sell_protected(
            now,
            &key,
            quote,
            ExitReason::Expiry,
            Some("option_expiry_flatten"),
        ) {
            Ok(flat) => {
                for fill in &p.fills[before..] {
                    quote.consume(fill);
                }
                if flat {
                    outcome.flattened.push(key);
                } else {
                    outcome.unsettled.push(key);
                }
            }
            Err(_) => {
                p.health = "held_exit_execution_failed".into();
                outcome.unsettled.push(key);
            }
        }
    }
    if already_expired || (!outcome.unsettled.is_empty() && minute(now) >= cutoff_minute) {
        p.halted = true;
        p.health = "option_expiry_unsettled".into();
        outcome.halted = true;
    }
    Ok(outcome)
}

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
    if ExchangeDate::from_date(local(receipt).date_naive()).ok()? != day {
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

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote, a};
    use nivra_core::finance::{CostStack, FeeSchedule, Price};
    use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract, Segment};
    use nivra_core::time::ExchangeDate;

    fn instrument() -> Instrument {
        Instrument {
            key: "NSE_FO|26000CE".into(),
            symbol: "NIFTY 26000 CE 20 OCT 26".into(),
            series: "CE".into(),
            tick: Price::parse("0.05").unwrap(),
            etf: false,
        }
    }

    fn book(session: &str) -> Portfolio {
        let contract = OptionContract {
            key: "NSE_FO|26000CE".into(),
            symbol: "NIFTY 26000 CE 20 OCT 26".into(),
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            expiry: ExchangeDate::parse("2026-10-20").unwrap(),
            strike: Price::parse("26000").unwrap(),
            option: InstrumentKind::Call,
            lot_size: 65,
            tick: Price::parse("0.05").unwrap(),
            freeze_quantity: Some(1800),
            weekly: true,
        };
        let cash: CostStack = serde_json::from_str(include_str!(
            "../../../../../fixtures/test-legacy-paper-costs.json"
        ))
        .unwrap();
        let fo: CostStack = serde_json::from_value(serde_json::json!({
            "brokerage_per_order":"0.01","brokerage_bps":"0","exchange_bps":"0",
            "sebi_bps":"0","stamp_duty_buy_bps":"0","gst_bps":"0","dp_charge_per_sell":"0",
            "stt":{"option":{"delivery_buy_bps":"0","delivery_sell_bps":"0",
                "intraday_buy_bps":"0","intraday_sell_bps":"0"}},
            "stt_rounding":"exact","slippage_bps":"10","rounding_increment":"0.05"
        }))
        .unwrap();
        let mut p = Portfolio::with_allocations(vec![nivra_core::sleeve::Allocation {
            at_ms: 0,
            sleeve: nivra_core::sleeve::Sleeve::Options,
            amount: a("3255.95"),
            reason: "fixture".into(),
        }]);
        p.costs = Some(cash.clone());
        p.fee_schedule = Some(FeeSchedule::new(cash).with_segment(Segment::NseFo, fo));
        p.options = Some(
            OptionCatalog::try_new(
                ExchangeDate::parse("2026-10-16").unwrap(),
                "NSE_INDEX|Nifty 50",
                "NIFTY",
                contract.expiry,
                Price::parse("26000").unwrap(),
                [contract],
            )
            .unwrap(),
        );
        // Open the long premium through the shared fill path on a normal
        // session so the book is reconciled; the caller then advances the
        // catalog session to the expiry day under test.
        let at = 1_792_122_300_000_i64;
        let opened = p
            .execute_plan(
                at,
                &instrument(),
                &Quote {
                    bid: Price::parse("50").unwrap(),
                    ask: Price::parse("50").unwrap(),
                    bid_units: 130,
                    deeper_bids: Vec::new(),
                    ask_units: 130,
                    source: at,
                    receipt: at,
                },
                true,
                65,
                Price::parse("50.05").unwrap(),
                ExitIntent::default(),
                "option-open",
            )
            .unwrap();
        assert!(opened.is_ok());
        if let Some(catalog) = p.options.as_mut() {
            catalog.session = ExchangeDate::parse(session).unwrap();
        }
        p
    }

    fn quote(at: i64) -> Quote {
        Quote {
            bid: Price::parse("50").unwrap(),
            ask: Price::parse("50.05").unwrap(),
            bid_units: 130,
            deeper_bids: Vec::new(),
            ask_units: 130,
            source: at,
            receipt: at,
        }
    }

    #[test]
    fn expiry_closes_a_worthless_lot_at_zero_net_proceeds() {
        let at = 1_792_122_300_000_i64;
        let mut p = book("2026-10-20");
        let mut q = quote(at);
        q.bid = Price::parse("0.10").unwrap();
        q.bid_units = 35;
        q.deeper_bids.push(nivra_core::execution::BidLevel {
            price: Price::parse("0.05").unwrap(),
            units: 35,
        });
        let costs: CostStack = serde_json::from_value(serde_json::json!({
            "brokerage_per_order":"23.60","brokerage_bps":"0","exchange_bps":"0",
            "sebi_bps":"0","stamp_duty_buy_bps":"0","gst_bps":"0","dp_charge_per_sell":"0",
            "stt":{"option":{"delivery_buy_bps":"0","delivery_sell_bps":"0",
                "intraday_buy_bps":"0","intraday_sell_bps":"0"}},
            "stt_rounding":"exact","slippage_bps":"5","rounding_increment":"0.05"
        }))
        .unwrap();
        p.fee_schedule =
            Some(FeeSchedule::new(p.costs.clone().unwrap()).with_segment(Segment::NseFo, costs));
        let cash = p.cash;
        assert_eq!(cash, a("2.65"));
        let result = flatten_expiring(
            &mut p,
            &mut BTreeMap::from([(instrument().key, q)]),
            at,
            900,
            ExchangeDate::parse("2026-10-20").unwrap(),
        )
        .unwrap();
        assert_eq!(result.flattened, [instrument().key]);
        assert!(p.positions.is_empty());
        assert_eq!(p.cash, cash);
        p.reconcile().unwrap();
    }

    #[test]
    fn expiry_halts_after_a_sell_error_at_the_cutoff() {
        let at = 1_792_143_000_000;
        let mut p = book("2026-10-20");
        let mut q = quote(at);
        q.deeper_bids.push(nivra_core::execution::BidLevel {
            price: Price::parse("51").unwrap(),
            units: 65,
        });
        let outcome = flatten_expiring(
            &mut p,
            &mut BTreeMap::from([(instrument().key, q)]),
            at,
            900,
            ExchangeDate::parse("2026-10-20").unwrap(),
        )
        .unwrap();
        assert!(outcome.halted);
        assert_eq!(p.health, "option_expiry_unsettled");
        assert_eq!(p.positions[&instrument().key].units, 65);
        p.reconcile().unwrap();
    }

    #[test]
    fn expiry_flattens_at_bid_or_halts_instead_of_carrying_the_key() {
        let at = 1_792_122_300_000_i64;
        // Before expiry: no flatten, no halt, position carried normally.
        let mut p = book("2026-10-16");
        let outcome = flatten_expiring(
            &mut p,
            &mut BTreeMap::from([(instrument().key, quote(at))]),
            at,
            900,
            ExchangeDate::parse("2026-10-16").unwrap(),
        )
        .unwrap();
        assert!(outcome.flattened.is_empty() && outcome.unsettled.is_empty());
        assert_eq!(p.positions.len(), 1);
        assert!(!p.halted);
        // Expiry day before the cutoff with no executable quote: wait.
        let mut p = book("2026-10-20");
        let outcome = flatten_expiring(
            &mut p,
            &mut BTreeMap::new(),
            at,
            900,
            ExchangeDate::parse("2026-10-20").unwrap(),
        )
        .unwrap();
        assert_eq!(outcome.unsettled, vec![instrument().key]);
        assert!(!p.halted);
        // Expiry day with a fresh bid: flatten through the shared fill path.
        let mut p = book("2026-10-20");
        let outcome = flatten_expiring(
            &mut p,
            &mut BTreeMap::from([(instrument().key, quote(at))]),
            at,
            900,
            ExchangeDate::parse("2026-10-20").unwrap(),
        )
        .unwrap();
        assert_eq!(outcome.flattened, vec![instrument().key]);
        assert!(p.positions.is_empty());
        assert!(!p.halted);
        let fill = p.fills.last().unwrap();
        assert!(!fill.buy);
        assert_eq!(fill.price, Price::parse("49.95").unwrap());
        assert_eq!(fill.expected_price, Price::parse("50").unwrap());
        assert_eq!(fill.fee, a("0.05"));
        assert_eq!(fill.decision_id.as_deref(), Some("option_expiry_flatten"));
        p.reconcile().unwrap();
        // Past expiry with the key still held: fail closed, never carry it.
        let mut p = book("2026-10-21");
        let outcome = flatten_expiring(
            &mut p,
            &mut BTreeMap::from([(instrument().key, quote(at))]),
            at,
            900,
            ExchangeDate::parse("2026-10-21").unwrap(),
        )
        .unwrap();
        assert_eq!(outcome.unsettled, vec![instrument().key]);
        assert!(p.halted);
        assert_eq!(p.health, "option_expiry_unsettled");
        // A stale quote after the cutoff also halts instead of carrying.
        let mut p = book("2026-10-20");
        let late = at + 6 * 3_600_000;
        let stale = quote(late - 2_001);
        let outcome = flatten_expiring(
            &mut p,
            &mut BTreeMap::from([(instrument().key, stale)]),
            late,
            900,
            ExchangeDate::parse("2026-10-20").unwrap(),
        )
        .unwrap();
        assert!(outcome.halted);
        assert_eq!(p.positions.len(), 1);
        // Resume guard refuses an expired option and accepts a live one.
        let mut p = book("2026-10-20");
        assert!(resume_guard(&p, ExchangeDate::parse("2026-10-21").unwrap()).is_err());
        assert!(resume_guard(&p, ExchangeDate::parse("2026-10-20").unwrap()).is_ok());
        // A legacy lot without a recorded contract and no catalog cannot
        // prove its expiry; a lot that recorded one survives the restart.
        assert!(resume_guard(&p, ExchangeDate::parse("2026-10-20").unwrap()).is_ok());
        p.options = None;
        assert!(resume_guard(&p, ExchangeDate::parse("2026-10-20").unwrap()).is_ok());
        p.positions.get_mut(&instrument().key).unwrap().contract = None;
        assert_eq!(
            resume_guard(&p, ExchangeDate::parse("2026-10-20").unwrap())
                .unwrap_err()
                .to_string(),
            "option_contract_unknown"
        );
    }
}
