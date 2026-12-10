//! Capital sleeves: each sleeve spends only its own share of the book's cash.

use nivra_core::book::SleeveId;
use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote, Refusal};
use nivra_core::finance::{Amount, CostStack, Price};
use nivra_core::sleeve::Allocation;

const AT: i64 = 1_795_066_200_000; // 2026-11-19 11:00 IST

fn a(s: &str) -> Amount {
    Amount::parse(s).unwrap()
}

fn zero_costs() -> CostStack {
    serde_json::from_str(include_str!("../../../fixtures/paper-costs-zero.json")).unwrap()
}

/// Zero fees plus one rupee of brokerage per order.
fn one_rupee_costs() -> CostStack {
    let mut costs = zero_costs();
    costs.brokerage_per_order = nivra_core::finance::Money::parse("1").unwrap();
    costs
}

fn book() -> Portfolio {
    let allocation = |sleeve, amount| Allocation {
        at_ms: 0,
        sleeve,
        amount: a(amount),
        reason: "fixture".into(),
    };
    let mut p = Portfolio::with_allocations(vec![
        allocation(SleeveId::CashIntraday, "5000"),
        allocation(SleeveId::Options, "5000"),
    ]);
    p.costs = Some(zero_costs());
    p
}

fn stock() -> (Instrument, Quote) {
    let price = Price::parse("100").unwrap();
    (
        Instrument {
            etf: false,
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
        p.execute_plan(
            AT,
            &i,
            &q,
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy: true,
                units,
                max_price: max,
                exit: ExitIntent::default(),
                decision: "d",
            },
        )
        .unwrap()
        .err()
    };
    // 60 units cost 6000: within the 10000 book but over the 5000 cash sleeve.
    let refused = buy(60).unwrap();
    assert_eq!(refused.reason, Refusal::InsufficientCash);
    assert_eq!(refused.facts.cash.as_deref(), Some("5000"));
    assert_eq!(buy(50), None);
    assert_eq!(p.sleeve_cash(SleeveId::CashIntraday).unwrap(), a("0"));
    assert_eq!(p.sleeve_cash(SleeveId::Options).unwrap(), a("5000"));
    assert_eq!(p.sleeve_equity(SleeveId::CashIntraday).unwrap(), a("5000"));
    assert_eq!(p.allocation().unwrap(), a("10000"));
    p.reconcile().unwrap();

    // The cash sleeve now holds one position with no cash for a minimum
    // order: it is deployed, and its buy capacity refusals are noise. The
    // empty options sleeve is not deployed whatever it refuses.
    let sizing = |max_positions: u32, min_order: &str| {
        serde_json::from_value::<nivra_core::sleeve::SleeveConfigs>(serde_json::json!({
            "options": {"capital":"5000","sizing":{"risk_per_trade_bps":100,"max_position_bps":10000,
                        "max_positions":1,"min_order_rupees":"200"},"loss_bps":10000,"drawdown_bps":10000},
            "cash_intraday": {"capital":"5000","sizing":{"risk_per_trade_bps":100,"max_position_bps":10000,
                     "max_positions":max_positions,"min_order_rupees":min_order},"loss_bps":10000,"drawdown_bps":10000},
            "cash_swing": {"capital":"0","sizing":{"risk_per_trade_bps":100,"max_position_bps":10000,
                     "max_positions":1,"min_order_rupees":"200"},"drawdown_bps":10000}
        }))
        .unwrap()
        .policies()
    };
    p.sizing = Some(sizing(3, "200"));
    assert!(p.sleeve_deployed(SleeveId::CashIntraday, AT).unwrap());
    assert!(!p.sleeve_deployed(SleeveId::Options, AT).unwrap());
    p.sizing = Some(sizing(3, "0"));
    assert!(!p.sleeve_deployed(SleeveId::CashIntraday, AT).unwrap());
    p.sizing = Some(sizing(1, "0"));
    assert!(p.sleeve_deployed(SleeveId::CashIntraday, AT).unwrap());
    let result = |side, outcome: &str| nivra_core::decision::ActionResult {
        index: 0,
        key: Some(i.key.clone()),
        side,
        units: 0,
        outcome: outcome.into(),
        max_price: None,
        refused: None,
        gate_at_ms: None,
    };
    for code in [
        "sleeve_positions_full",
        "sleeve_cash_insufficient",
        "size_below_min_order",
        "sizing_policy_exceeded",
        "insufficient_cash",
    ] {
        assert!(result(Some("buy"), code).capacity_refusal(), "{code}");
        assert!(
            !result(Some("revise_exit"), code).capacity_refusal(),
            "{code}"
        );
    }
    for code in ["stale_position_mark", "stale_quote", "risk_order_notional"] {
        assert!(!result(Some("buy"), code).capacity_refusal(), "{code}");
    }
    assert!(!result(Some("sell"), "no_held_units").capacity_refusal());
}

#[test]
fn reconcile_refuses_a_fill_that_overdraws_its_sleeve() {
    let mut p = book();
    let (i, q) = stock();
    let max = Price::parse("100").unwrap();
    p.execute_plan(
        AT,
        &i,
        &q,
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::CashIntraday,
            buy: true,
            units: 50,
            max_price: max,
            exit: ExitIntent::default(),
            decision: "d",
        },
    )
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
    p.costs = Some(one_rupee_costs());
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
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy,
                units,
                max_price: price,
                exit: ExitIntent::default(),
                decision: strategy,
            },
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
        session_strategy_pnl(&p, SleeveId::CashIntraday, AT, "strategy").unwrap(),
        Some(a("38.33333333"))
    );
    assert_eq!(
        session_strategy_pnl(&p, SleeveId::CashIntraday, AT, "protection").unwrap(),
        None
    );
}

/// A held lot bought through the legacy path, so the ledger stays consistent.
fn hold(p: &mut Portfolio, key: &str, series: &str) {
    let instrument = Instrument {
        etf: false,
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
        assert!(p.enter(AT, SleeveId::Options, &instrument, &quote).unwrap());
    } else {
        p.execute_plan(
            AT,
            &instrument,
            &quote,
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy: true,
                units: 1,
                max_price: price,
                exit: ExitIntent::default(),
                decision: "seed",
            },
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
        .execute_plan(
            AT,
            &i,
            &q,
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: max,
                exit: ExitIntent::default(),
                decision: "d",
            },
        )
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
        .execute_plan(
            AT,
            &i,
            &q,
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: max,
                exit: ExitIntent::default(),
                decision: "d",
            },
        )
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.reason, Refusal::StalePositionMark);
    assert_eq!(refused.facts.max_age_ms, Some(2_000));
    assert_eq!(refused.facts.mark_age_ms, Some(600_000));
    assert_eq!(
        refused.facts.stale_instrument_key.as_deref(),
        Some("NSE_EQ|INE000000009")
    );
    assert_eq!(refused.facts.sleeve.as_deref(), Some("cash_intraday"));
    assert!(!p.positions.contains_key(&i.key));
}

#[test]
fn session_decision_pnl_attributes_an_option_decision_across_its_own_lots() {
    use nivra_core::sleeve::session_decision_pnl;

    let mut p = book();
    p.costs = Some(one_rupee_costs());
    let price = Price::parse("100").unwrap();
    let contract = Instrument {
        etf: false,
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
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::Options,
            buy: true,
            units: 4,
            max_price: price,
            exit: ExitIntent::default(),
            decision: "owner-decision-option",
        },
    )
    .unwrap()
    .unwrap();
    let higher = Price::parse("110").unwrap();
    p.execute_plan(
        AT + 1,
        &contract,
        &quote(AT + 1, higher),
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::Options,
            buy: false,
            units: 2,
            max_price: higher,
            exit: ExitIntent::default(),
            decision: "expiry",
        },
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
        nivra_core::sleeve::session_strategy_pnl(
            &p,
            SleeveId::CashIntraday,
            AT,
            "owner-decision-option"
        )
        .unwrap(),
        None
    );
}
