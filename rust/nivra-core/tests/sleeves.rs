//! Capital sleeves: each sleeve spends only its own share of the book's cash.

use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote, Refusal};
use nivra_core::finance::{Amount, FeeArithmetic, Price};
use nivra_core::sleeve::{Allocation, Sleeve};

const AT: i64 = 1_795_066_200_000; // 2026-11-19 11:00 IST

fn a(s: &str) -> Amount {
    Amount::parse(s).unwrap()
}

fn book() -> Portfolio {
    let allocation = |sleeve, amount| Allocation {
        at_ms: 0,
        sleeve,
        amount: a(amount),
        reason: "fixture".into(),
    };
    let mut p = Portfolio::with_allocations(vec![
        allocation(Sleeve::Cash, "5000"),
        allocation(Sleeve::Options, "5000"),
    ]);
    p.costs = Some(
        serde_json::from_value::<FeeArithmetic>(serde_json::json!({"per_order":"0",
            "buy_bps":"0","sell_bps":"0","slippage_bps":"0","rounding_increment":null}))
        .unwrap(),
    );
    p
}

fn stock() -> (Instrument, Quote) {
    let price = Price::parse("100").unwrap();
    (
        Instrument {
            key: "NSE_EQ|INE000000001".into(),
            symbol: "FIXTURE".into(),
            series: "EQ".into(),
            tick: Price::parse("0.05").unwrap(),
        },
        Quote {
            bid: price,
            ask: price,
            bid_units: 1000,
            deeper_bids: Vec::new(),
            ask_units: 1000,
            source: AT - 100,
            receipt: AT - 100,
        },
    )
}

#[test]
fn a_cash_buy_cannot_spend_the_options_sleeve() {
    let mut p = book();
    let (i, q) = stock();
    let max = Price::parse("100").unwrap();
    let mut buy = |units| {
        p.execute_plan(AT, &i, &q, true, units, max, ExitIntent::default(), "d")
            .unwrap()
            .err()
    };
    // 60 units cost 6000: within the 10000 book but over the 5000 cash sleeve.
    let refused = buy(60).unwrap();
    assert_eq!(refused.reason, Refusal::InsufficientCash);
    assert_eq!(refused.facts.cash.as_deref(), Some("5000"));
    assert_eq!(buy(50), None);
    assert_eq!(p.sleeve_cash(Sleeve::Cash).unwrap(), a("0"));
    assert_eq!(p.sleeve_cash(Sleeve::Options).unwrap(), a("5000"));
    assert_eq!(p.sleeve_equity(Sleeve::Cash).unwrap(), a("5000"));
    assert_eq!(p.allocation().unwrap(), a("10000"));
    p.reconcile().unwrap();
}

#[test]
fn reconcile_refuses_a_fill_that_overdraws_its_sleeve() {
    let mut p = book();
    let (i, q) = stock();
    let max = Price::parse("100").unwrap();
    p.execute_plan(AT, &i, &q, true, 50, max, ExitIntent::default(), "d")
        .unwrap()
        .unwrap();
    // The same book stored with a 4000 cash sleeve spent 5000 from it.
    let mut tampered = p.clone();
    tampered.allocations[0].amount = a("4000");
    tampered.allocations[1].amount = a("6000");
    assert_eq!(
        tampered.reconcile().unwrap_err().to_string(),
        "sleeve_cash_overdrawn"
    );
}

#[test]
fn session_strategy_pnl_marks_its_own_lots_and_prorates_the_partial_exit_fee() {
    use nivra_core::sleeve::session_strategy_pnl;

    let mut p = book();
    p.costs = Some(
        serde_json::from_value::<FeeArithmetic>(serde_json::json!({
            "per_order": "1", "buy_bps": "0", "sell_bps": "0",
            "slippage_bps": "0", "rounding_increment": null
        }))
        .unwrap(),
    );
    let (instrument, quote) = stock();
    let mut trade = |at, buy, units, price, strategy| {
        let price = Price::parse(price).unwrap();
        let quote = Quote {
            bid: price,
            ask: price,
            source: at,
            receipt: at,
            ..quote.clone()
        };
        p.execute_plan(
            at,
            &instrument,
            &quote,
            buy,
            units,
            price,
            ExitIntent::default(),
            strategy,
        )
        .unwrap()
        .unwrap();
    };
    trade(AT - 1, true, 1, "100", "strategy");
    trade(AT, true, 4, "100", "strategy");
    trade(AT + 1, false, 3, "110", "protection");
    let mark = Price::parse("110").unwrap();
    p.protect(
        AT + 1,
        &std::collections::BTreeMap::from([(
            instrument.key.clone(),
            Quote {
                bid: mark,
                ask: mark,
                source: AT + 1,
                receipt: AT + 1,
                ..quote
            },
        )]),
    )
    .unwrap();

    // One of the three sold units belonged to the earlier entry. Two of
    // today's units sold and two remain marked at 110.
    assert_eq!(
        session_strategy_pnl(&p, AT, "strategy").unwrap(),
        Some(a("38.33333333"))
    );
    assert_eq!(session_strategy_pnl(&p, AT, "protection").unwrap(), None);
}

/// A held lot bought through the legacy path, so the ledger stays consistent.
fn hold(p: &mut Portfolio, key: &str, series: &str) {
    let instrument = Instrument {
        key: key.into(),
        symbol: "FIXTURE".into(),
        series: series.into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let price = Price::parse("100").unwrap();
    let quote = Quote {
        bid: price,
        ask: price,
        bid_units: 1000,
        deeper_bids: Vec::new(),
        ask_units: 1000,
        source: AT - 100,
        receipt: AT - 100,
    };
    if key.starts_with("NSE_FO|") {
        // The legacy path sizes the options sleeve; no catalog is needed.
        assert!(p.enter(AT, &instrument, &quote).unwrap());
    } else {
        p.execute_plan(
            AT,
            &instrument,
            &quote,
            true,
            1,
            price,
            ExitIntent::default(),
            "seed",
        )
        .unwrap()
        .unwrap();
    }
    // The name has not ticked since, so its mark is minutes old.
    p.positions.get_mut(key).unwrap().marked_at = AT - 600_000;
    p.reconcile().unwrap();
}

#[test]
fn a_stale_mark_in_another_sleeve_does_not_block_an_entry() {
    let mut p = book();
    // The options sleeve holds an illiquid contract whose mark is minutes old.
    hold(&mut p, "NSE_FO|NIFTY26DEC25000CE", "OPT");
    let (i, q) = stock();
    let max = Price::parse("100").unwrap();
    let refused = p
        .execute_plan(AT, &i, &q, true, 10, max, ExitIntent::default(), "d")
        .unwrap()
        .err();
    assert_eq!(refused, None);
    assert_eq!(p.positions[&i.key].units, 10);
}

#[test]
fn a_stale_mark_in_its_sleeve_blocks_an_entry_with_that_instrument_in_the_facts() {
    let mut p = book();
    hold(&mut p, "NSE_EQ|INE000000009", "EQ");
    let (i, q) = stock();
    let max = Price::parse("100").unwrap();
    let refused = p
        .execute_plan(AT, &i, &q, true, 10, max, ExitIntent::default(), "d")
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.reason, Refusal::StalePositionMark);
    assert_eq!(refused.facts.max_age_ms, Some(2_000));
    assert_eq!(refused.facts.mark_age_ms, Some(600_000));
    assert_eq!(
        refused.facts.stale_instrument_key.as_deref(),
        Some("NSE_EQ|INE000000009")
    );
    assert_eq!(refused.facts.sleeve.as_deref(), Some("cash"));
    assert!(!p.positions.contains_key(&i.key));
}

#[test]
fn session_decision_pnl_attributes_an_option_decision_across_its_own_lots() {
    use nivra_core::sleeve::session_decision_pnl;

    let mut p = book();
    p.costs = Some(
        serde_json::from_value::<FeeArithmetic>(serde_json::json!({
            "per_order": "1", "buy_bps": "0", "sell_bps": "0",
            "slippage_bps": "0", "rounding_increment": null
        }))
        .unwrap(),
    );
    let price = Price::parse("100").unwrap();
    let contract = Instrument {
        key: "NSE_FO|26000CE".into(),
        symbol: "NIFTY 26000 CE".into(),
        series: "FO".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let quote = |at, price: Price| Quote {
        bid: price,
        ask: price,
        bid_units: 1000,
        deeper_bids: Vec::new(),
        ask_units: 1000,
        source: at,
        receipt: at,
    };
    // Option execution needs the bounded catalog contract it trades.
    use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract};
    use nivra_core::time::ExchangeDate;
    let expiry = ExchangeDate::parse("2026-11-26").unwrap();
    p.options = Some(
        OptionCatalog::try_new(
            ExchangeDate::parse("2026-11-19").unwrap(),
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            expiry,
            Price::parse("26000").unwrap(),
            [OptionContract {
                key: contract.key.clone(),
                symbol: "NIFTY 26000 CE".into(),
                underlying_key: "NSE_INDEX|Nifty 50".into(),
                underlying_symbol: "NIFTY".into(),
                expiry,
                strike: Price::parse("26000").unwrap(),
                option: InstrumentKind::Call,
                lot_size: 2,
                tick: Price::parse("0.05").unwrap(),
                freeze_quantity: None,
                weekly: false,
            }],
        )
        .unwrap(),
    );
    // An option decision spends the options sleeve, not the cash sleeve.
    p.execute_plan(
        AT,
        &contract,
        &quote(AT, price),
        true,
        4,
        price,
        ExitIntent::default(),
        "owner-decision-option",
    )
    .unwrap()
    .unwrap();
    let higher = Price::parse("110").unwrap();
    p.execute_plan(
        AT + 1,
        &contract,
        &quote(AT + 1, higher),
        false,
        2,
        higher,
        ExitIntent::default(),
        "expiry",
    )
    .unwrap()
    .unwrap();
    p.protect(
        AT + 1,
        &std::collections::BTreeMap::from([(contract.key.clone(), quote(AT + 1, higher))]),
    )
    .unwrap();

    // One fee per fill: two exit units at 110 net of their own entry cost and
    // fee, plus two units still marked at 110.
    assert_eq!(
        session_decision_pnl(&p, AT, "owner-decision-option").unwrap(),
        Some(a("38.00000000"))
    );
    assert_eq!(
        session_decision_pnl(&p, AT, "expiry").unwrap(),
        None,
        "the exit's own decision opened no lot"
    );
    assert_eq!(
        session_decision_pnl(&p, AT + 1, "owner-decision-option").unwrap(),
        None,
        "entries before the window are outside the session result"
    );
    // The cash-only helper never reports an options result.
    assert_eq!(
        nivra_core::sleeve::session_strategy_pnl(&p, AT, "owner-decision-option").unwrap(),
        None
    );
}
