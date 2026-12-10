//! Exact arithmetic/domain boundaries; synthetic values are not a dated fee policy.

use nivra_core::finance::{
    Amount, CashOrderGrid, CostStack, FeeArithmetic, FeeSchedule, FinancialError, Money, Price,
    Side,
};

fn fees(
    per_order: &str,
    buy: &str,
    sell: &str,
    slippage: &str,
    tick: Option<&str>,
) -> FeeArithmetic {
    FeeArithmetic {
        per_order: Money::parse(per_order).unwrap(),
        buy_bps: Money::parse(buy).unwrap(),
        sell_bps: Money::parse(sell).unwrap(),
        slippage_bps: Money::parse(slippage).unwrap(),
        rounding_increment: tick.map(|value| Price::parse(value).unwrap()),
    }
}

#[test]
fn fee_increments_round_up_only_across_the_exact_boundary() {
    for (increment, rows) in [
        (
            "0.01",
            [("99.999", "0.01"), ("100", "0.01"), ("100.001", "0.02")],
        ),
        (
            "0.05",
            [("499.999", "0.05"), ("500", "0.05"), ("500.001", "0.1")],
        ),
    ] {
        let policy = fees("0", "1", "2", "0", Some(increment));
        assert_eq!(policy.charge(Side::Buy, Money::ZERO).unwrap(), Money::ZERO);
        for (turnover, expected) in rows {
            assert_eq!(
                policy
                    .charge(Side::Buy, Money::parse(turnover).unwrap())
                    .unwrap(),
                Money::parse(expected).unwrap()
            );
        }
    }
    // Fixed and variable fees are added before one rounding operation.
    let policy = fees("0.001", "1", "3", "10", Some("0.01"));
    let turnover = Money::parse("100").unwrap();
    assert_eq!(
        policy.charge(Side::Buy, turnover).unwrap(),
        Money::parse("0.02").unwrap()
    );
    assert_eq!(
        policy.charge(Side::Sell, turnover).unwrap(),
        Money::parse("0.04").unwrap()
    );
    assert_eq!(
        policy.cash_requirement(turnover, true, 2).unwrap(),
        Money::parse("100.26").unwrap()
    );
    // The fee increment does not independently round slippage.
    let policy = fees("0", "0", "0", "1", Some("1"));
    assert_eq!(
        policy
            .cash_requirement(Money::parse("1").unwrap(), true, 2)
            .unwrap(),
        Money::parse("1.0002").unwrap()
    );

    // Per-segment lookup: cash keeps its stack; a non-cash segment needs its
    // own configured entry and never borrows the cash schedule.
    use nivra_core::market::Segment;
    let cash: CostStack =
        serde_json::from_str(include_str!("../../../fixtures/paper-costs.json")).unwrap();
    let fo: CostStack = serde_json::from_value(serde_json::json!({
        "brokerage_per_order": "20", "brokerage_bps": "0", "exchange_bps": "3.553",
        "sebi_bps": "0.01", "stamp_duty_buy_bps": "0.3", "gst_bps": "1800",
        "dp_charge_per_sell": "0",
        "stt": {"option": {"delivery_buy_bps": "0", "delivery_sell_bps": "15",
            "intraday_sell_bps": "15"}},
        "stt_rounding": "exact", "slippage_bps": "5", "rounding_increment": "0.01"
    }))
    .unwrap();
    let schedule = FeeSchedule::new(cash.clone()).with_segment(Segment::NseFo, fo.clone());
    schedule.validate().unwrap();
    assert_eq!(schedule.for_segment(Segment::NseEq), Some(&cash));
    assert_eq!(schedule.for_segment(Segment::NseFo), Some(&fo));
    assert_eq!(schedule.for_segment(Segment::NseIndex), None);
    let encoded = serde_json::to_value(&schedule).unwrap();
    assert_eq!(encoded["by_segment"]["NSE_FO"]["exchange_bps"], "3.553");
    assert_eq!(
        serde_json::from_value::<FeeSchedule>(encoded).unwrap(),
        schedule
    );
}

#[test]
fn affordable_lots_obey_exact_cost_and_maximum_boundaries() {
    let policy = fees("1", "0", "0", "0", None);
    let unit = Price::parse("10").unwrap();
    for (budget, round_trip, expected) in [
        ("100", false, 9),
        ("101", false, 10),
        ("101", true, 9),
        ("102", true, 10),
    ] {
        assert_eq!(
            policy
                .affordable_cash_lots(unit, Amount::parse(budget).unwrap(), 20, round_trip, 0)
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        policy
            .affordable_cash_lots(unit, Amount::parse("1000").unwrap(), 3, false, 0)
            .unwrap(),
        3
    );
    assert_eq!(
        policy
            .affordable_cash_lots(unit, Amount::parse("1000").unwrap(), 0, false, 0)
            .unwrap(),
        0
    );
    for budget in ["-1", "0", "0.1", "10.99"] {
        assert_eq!(
            policy
                .affordable_cash_lots(unit, Amount::parse(budget).unwrap(), 100, false, 0)
                .unwrap(),
            0
        );
    }
    // Impossible oversized lots must not be multiplied just to discover zero is affordable.
    assert_eq!(
        policy
            .affordable_cash_lots(
                Price::parse("1e28").unwrap(),
                Amount::parse("1").unwrap(),
                100,
                false,
                0
            )
            .unwrap(),
        0
    );
}

#[test]
fn order_grid_rejects_invalid_units_and_off_tick_prices_exactly() {
    assert_eq!(
        CashOrderGrid::new(0, Price::parse("0.05").unwrap()).unwrap_err(),
        FinancialError::InvalidOrderGrid
    );
    let grid = CashOrderGrid::new(25, Price::parse("0.05").unwrap()).unwrap();
    for units in [25, 50, 100] {
        for price in ["0.05", "1", "1.05", "105e-2"] {
            assert_eq!(grid.validate(units, Price::parse(price).unwrap()), Ok(()));
        }
    }
    for units in [i64::MIN, -25, 0, 1, 24, 26] {
        assert_eq!(
            grid.validate(units, Price::parse("1.05").unwrap())
                .unwrap_err(),
            FinancialError::InvalidOrderGrid
        );
    }
    for price in [
        "0.01",
        "1.0499999999999999999999999999",
        "1.0500000000000000000000000001",
    ] {
        assert_eq!(
            grid.validate(25, Price::parse(price).unwrap()).unwrap_err(),
            FinancialError::InvalidOrderGrid
        );
    }
    let larger_than_signed_units =
        CashOrderGrid::new(u64::MAX, Price::parse("1").unwrap()).unwrap();
    assert_eq!(
        larger_than_signed_units
            .validate(i64::MAX, Price::parse("1").unwrap())
            .unwrap_err(),
        FinancialError::InvalidOrderGrid
    );
    assert_eq!(
        CashOrderGrid::new(1, Price::parse("1e-28").unwrap())
            .unwrap()
            .validate(1, Price::parse("2e-28").unwrap()),
        Ok(())
    );
}

#[test]
fn model_led_cash_has_no_archived_entry_caps_and_keeps_freshness_and_cash_integrity() {
    use nivra_core::execution::{Instrument, Portfolio, Quote, a};
    use std::collections::BTreeMap;
    let at = chrono::DateTime::parse_from_rfc3339("2026-10-19T09:30:00+05:30")
        .unwrap()
        .timestamp_millis();
    let i = |n| Instrument {
        etf: false,
        key: format!("SYNTHETIC|{n}"),
        symbol: format!("S{n}"),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    let mut q = Quote {
        bid: Price::parse("100").unwrap(),
        ask: Price::parse("100").unwrap(),
        bid_units: 1,
        deeper_bids: Vec::new(),
        ask_units: 1,
        source: at,
        receipt: at,
    };
    let mut p = Portfolio::with_capital(a("5000"));
    p.costs = Some(
        serde_json::from_str(include_str!(
            "../../../fixtures/test-legacy-paper-costs.json"
        ))
        .unwrap(),
    );
    for n in 0..8 {
        assert!(
            p.enter(at, nivra_core::book::SleeveId::CashIntraday, &i(n), &q)
                .unwrap()
        );
    }
    assert_eq!(p.positions.len(), 8);
    p.reconcile().unwrap();
    let serialized = serde_json::to_value(&p).unwrap();
    for field in ["costs", "expected_price"] {
        let mut missing = serialized.clone();
        missing["fills"][0].as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<Portfolio>(missing).is_err(),
            "missing {field}"
        );
    }
    let mut tampered = p.clone();
    tampered.fills[0].fee = Amount::ZERO;
    assert_eq!(
        tampered.reconcile().unwrap_err().to_string(),
        "fee_reconciliation"
    );
    q.receipt = at - 2001;
    assert!(
        !p.enter(at, nivra_core::book::SleeveId::CashIntraday, &i(9), &q)
            .unwrap()
    );
    q.receipt = at;
    let mut expensive = q.clone();
    expensive.bid = Price::parse("6000").unwrap();
    expensive.ask = expensive.bid;
    assert!(
        !p.enter(
            at,
            nivra_core::book::SleeveId::CashIntraday,
            &i(9),
            &expensive
        )
        .unwrap()
    );
    assert!(p.cash >= a("0"));
    let mut loss = q.clone();
    loss.bid = Price::parse("1").unwrap();
    loss.ask = loss.bid;
    let quotes = (0..8)
        .map(|n| (i(n).key, loss.clone()))
        .collect::<BTreeMap<_, _>>();
    p.protect(at, &quotes).unwrap();
    assert!(!p.halted); // Loss and drawdown no longer impose a runtime risk limit.
    assert!(p.positions.is_empty());
    p.reconcile().unwrap();
    let mut many = Portfolio::with_capital(a("5000"));
    many.costs = p.costs.clone();
    let mut target = q.clone();
    target.bid = Price::parse("103").unwrap();
    target.ask = target.bid;
    for n in 0..51 {
        assert!(
            many.enter(at, nivra_core::book::SleeveId::CashIntraday, &i(n), &q)
                .unwrap()
        );
        many.protect(at, &BTreeMap::from([(i(n).key, target.clone())]))
            .unwrap();
    }
    assert_eq!(many.fills.len(), 102);
    many.reconcile().unwrap();
    // Large entries spend available cash rather than an old per-position/planned-loss cap.
    let mut large = Portfolio::with_capital(a("20000"));
    large.costs = p.costs.clone();
    q.ask_units = 10000;
    assert!(
        large
            .enter(at, nivra_core::book::SleeveId::CashIntraday, &i(99), &q)
            .unwrap()
    );
    assert!(large.exposure().unwrap() > a("10000"));
    large.reconcile().unwrap();
}

/// The shipped F&O costs reproduce the worked example in
/// docs/reference/NSE_FO_PAPER_COSTS.md: one 65-unit Nifty lot bought at 100
/// and sold at 130.
#[test]
fn shipped_option_costs_match_the_reference_example() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let fo: CostStack =
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();
    use nivra_core::finance::{CostClass, CostOrder};
    assert_eq!(
        fo.charge(CostOrder::delivery(
            Side::Buy,
            CostClass::Option,
            Money::parse("6500").unwrap()
        ))
        .unwrap(),
        Money::parse("26.53").unwrap()
    );
    assert_eq!(
        fo.charge(CostOrder::delivery(
            Side::Sell,
            CostClass::Option,
            Money::parse("8450").unwrap()
        ))
        .unwrap(),
        Money::parse("39.83").unwrap()
    );
}

#[test]
fn amount_to_f64_equals_parsing_its_decimal_text() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut texts = vec![
        "0".to_owned(),
        "-0.01".to_owned(),
        "0.1".to_owned(),
        "1234.05".to_owned(),
        "9007199254740993".to_owned(),
        "0.0000000000000000000000000001".to_owned(),
        "79228162514264337593543950335".to_owned(),
    ];
    for _ in 0..20_000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let digits = (state >> 32) % 19 + 1;
        let scale = (state >> 8) % 29;
        let coefficient = (state >> 1) % 10_u64.pow(digits as u32);
        let text = format!("{coefficient}");
        let text = if scale as usize >= text.len() {
            format!("0.{}{text}", "0".repeat(scale as usize - text.len()))
        } else {
            let (whole, fraction) = text.split_at(text.len() - scale as usize);
            if fraction.is_empty() {
                whole.to_owned()
            } else {
                format!("{whole}.{fraction}")
            }
        };
        texts.push(if state & 1 == 1 {
            format!("-{text}")
        } else {
            text
        });
    }
    for text in texts {
        let amount = Amount::parse(&text).unwrap();
        let expected: f64 = amount.to_string().parse().unwrap();
        assert_eq!(amount.to_f64().to_bits(), expected.to_bits(), "{text}");
    }
}
