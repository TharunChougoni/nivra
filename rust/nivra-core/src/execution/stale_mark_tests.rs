//! A held lot whose mark is older than the executable bound never refuses a
//! buy of another instrument. The risk gate values it at the lower of its last
//! mark and entry price, and the loss limits read its last mark.

use super::*;
use crate::risk::{RateLimit, RiskPolicy};
use crate::sleeve::SleeveLimits;

/// 2026-12-01 10:00 IST, inside the session.
const T0: i64 = 1_796_099_400_000;
/// A minute later: every mark taken at `T0` is stale.
const T1: i64 = T0 + 60_000;

fn price(v: &str) -> Price {
    Price::try_from(a(v)).unwrap()
}

fn equity(key: &str) -> Instrument {
    Instrument {
        etf: false,
        key: key.into(),
        symbol: key.trim_start_matches("NSE_EQ|").into(),
        series: "EQ".into(),
        tick: price("0.05"),
    }
}

fn quote(bid: &str, at: i64) -> Quote {
    Quote {
        bid: price(bid),
        ask: price(bid),
        bid_units: 1_000,
        deeper_bids: Vec::new(),
        ask_units: 1_000,
        source: at,
        receipt: at,
    }
}

fn buy(sleeve: SleeveId, units: u64, exit: ExitIntent) -> PlanOrder<'static> {
    PlanOrder {
        sleeve,
        buy: true,
        units,
        max_price: price("1000"),
        exit,
        decision: "fixture",
    }
}

/// Intraday ₹1,00,000 and swing ₹20,000 under a risk policy whose only
/// binding limits are a 20% position cap and a 10% swing drawdown.
fn book() -> Portfolio {
    let mut book = Portfolio::with_allocations(
        [
            (SleeveId::CashIntraday, "100000"),
            (SleeveId::CashSwing, "20000"),
        ]
        .into_iter()
        .map(|(sleeve, amount)| Allocation {
            at_ms: 0,
            sleeve,
            amount: a(amount),
            reason: "fixture".into(),
        })
        .collect(),
    );
    book.costs = Some(
        serde_json::from_str(include_str!(
            "../../../../fixtures/test-legacy-paper-costs.json"
        ))
        .unwrap(),
    );
    let roomy = RateLimit {
        actions: 100,
        window_ms: 60_000,
    };
    book.attach_risk(
        RiskPolicy {
            max_quote_age_ms: 2_000,
            daily_loss_bps: 10_000,
            drawdown_bps: 10_000,
            sleeves: SleeveLimits(BTreeMap::from([
                (SleeveId::Options, (Some(10_000), 10_000)),
                (SleeveId::CashIntraday, (Some(10_000), 10_000)),
                (SleeveId::CashSwing, (None, 1_000)),
            ])),
            max_order_rupees: a("50000"),
            max_position_bps: 2_000,
            max_group_bps: 10_000,
            buys: roomy,
            revisions: roomy,
            trail_bps: None,
            groups: BTreeMap::new(),
            reset_drawdown_on_open: false,
            allow_reset_while_open: false,
            allow_reset_with_positions: false,
        },
        crate::time::ExchangeDate::parse("2026-12-01").unwrap(),
    )
    .unwrap();
    book
}

/// Buy `units` of `key` at ₹100 at `T0` for `sleeve`.
fn hold(book: &mut Portfolio, sleeve: SleeveId, key: &str, units: u64, exit: ExitIntent) {
    book.execute_plan(
        T0,
        &equity(key),
        &quote("100", T0),
        buy(sleeve, units, exit),
    )
    .unwrap()
    .unwrap();
}

#[test]
fn an_old_mark_on_another_lot_never_refuses_a_buy_and_counts_at_its_lower_value() {
    let mut book = book();
    hold(
        &mut book,
        SleeveId::CashIntraday,
        "NSE_EQ|AAA",
        100,
        ExitIntent::default(),
    );
    // AAA falls to ₹50 on a fresh quote, then its mark ages past the bound.
    let fall = BTreeMap::from([("NSE_EQ|AAA".to_string(), quote("50", T0 + 1))]);
    book.protect(T0 + 1, &fall).unwrap();
    assert!(!book.stale_marks(T1).is_empty());

    // The traded instrument still needs a fresh executable quote.
    let bbb = equity("NSE_EQ|BBB");
    let old_quote = book
        .execute_plan(
            T1,
            &bbb,
            &quote("100", T1 - 3_000),
            buy(SleeveId::CashIntraday, 10, ExitIntent::default()),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(old_quote.code(), "stale_quote");

    // AAA counts at its ₹50 mark, not its ₹100 entry: the book is worth about
    // ₹1,15,000, so 20% caps a new position near ₹23,000. Valued at entry it
    // would have admitted ₹23,500.
    let over = book
        .execute_plan(
            T1,
            &bbb,
            &quote("100", T1),
            buy(SleeveId::CashIntraday, 235, ExitIntent::default()),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(over.code(), "risk_position_exposure");
    book.execute_plan(
        T1,
        &bbb,
        &quote("100", T1),
        buy(SleeveId::CashIntraday, 225, ExitIntent::default()),
    )
    .unwrap()
    .unwrap();
    assert_eq!(book.positions["NSE_EQ|BBB"].units, 225);

    // The legacy entry path takes the same rule.
    assert!(
        book.enter(
            T1,
            SleeveId::CashIntraday,
            &equity("NSE_EQ|CCC"),
            &quote("10", T1)
        )
        .unwrap()
    );
}

#[test]
fn old_marks_keep_protective_sells_and_scope_a_sleeve_drawdown_to_its_sleeve() {
    let mut book = book();
    let stop = ExitIntent {
        stop: Some(price("90")),
        ..ExitIntent::default()
    };
    hold(
        &mut book,
        SleeveId::CashIntraday,
        "NSE_EQ|AAA",
        10,
        stop.clone(),
    );
    hold(&mut book, SleeveId::CashIntraday, "NSE_EQ|BBB", 10, stop);
    hold(
        &mut book,
        SleeveId::CashSwing,
        "NSE_EQ|SSS",
        50,
        ExitIntent::default(),
    );
    hold(
        &mut book,
        SleeveId::CashSwing,
        "NSE_EQ|TTT",
        50,
        ExitIntent::default(),
    );

    // At T1 only BBB and SSS quote. BBB breaks its stop and sells although
    // AAA's mark is a minute old. SSS falls to ₹50 while TTT's mark is a
    // minute old: the swing sleeve is ₹2,500 below its ₹20,000 high-water
    // mark, past its 10% drawdown limit.
    let quotes = BTreeMap::from([
        ("NSE_EQ|BBB".to_string(), quote("85", T1)),
        ("NSE_EQ|SSS".to_string(), quote("50", T1)),
    ]);
    book.protect(T1, &quotes).unwrap();
    assert!(!book.positions.contains_key("NSE_EQ|BBB"));
    assert!(book.positions.contains_key("NSE_EQ|AAA"));
    let latches = &book.risk.as_ref().unwrap().latches;
    assert_eq!(latches.len(), 1);
    assert_eq!(
        latches[0].scope,
        crate::book::RiskScope::Sleeve(SleeveId::CashSwing)
    );

    // The swing latch refuses only swing buys; an intraday buy still fills
    // beside the old AAA and TTT marks.
    let swing = book
        .execute_plan(
            T1,
            &equity("NSE_EQ|UUU"),
            &quote("100", T1),
            buy(SleeveId::CashSwing, 1, ExitIntent::default()),
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(swing.code(), "sleeve_risk_reducing");
    book.execute_plan(
        T1,
        &equity("NSE_EQ|CCC"),
        &quote("100", T1),
        buy(SleeveId::CashIntraday, 10, ExitIntent::default()),
    )
    .unwrap()
    .unwrap();
}
