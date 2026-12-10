//! The cash-equity statutory cost stack: delivery and intraday STT, stamp
//! duty, GST, the depository charge and STT's rupee rounding. The figures are
//! simulation assumptions copied from `packaging/rust/paper-costs.fragment.json`.

use nivra_core::finance::{
    Amount, CostClass, CostOrder, CostStack, FinancialError, Money, Price, Side,
};

fn shipped() -> CostStack {
    serde_json::from_str(include_str!("../../../fixtures/paper-costs.json")).unwrap()
}

fn a(text: &str) -> Amount {
    Amount::parse(text).unwrap()
}

fn m(text: &str) -> Money {
    Money::parse(text).unwrap()
}

fn delivery(side: Side, class: CostClass, turnover: &str) -> Money {
    shipped()
        .charge(CostOrder::delivery(side, class, m(turnover)))
        .unwrap()
}

#[test]
fn a_delivery_buy_pays_stt_stamp_and_the_exchange_stack() {
    // 10,000: STT 10.00 (0.1%), stamp 0.30, exchange 0.307, SEBI 0.01,
    // brokerage 0.01 and 18% GST on the three service charges (0.05886).
    assert_eq!(delivery(Side::Buy, CostClass::Equity, "10000"), m("10.69"));
    // Delivery sale: the same stack without stamp duty, plus the depository
    // charge for one delivered sale order.
    assert_eq!(delivery(Side::Sell, CostClass::Equity, "10000"), m("26.32"));
    // A round trip is therefore at least twice the delivery STT alone: the
    // retired 5/7 bps policy could not pay one side's tax.
    let round_trip = delivery(Side::Buy, CostClass::Equity, "10000")
        .amount()
        .checked_add(delivery(Side::Sell, CostClass::Equity, "10000").amount())
        .unwrap();
    assert!(round_trip >= a("20"), "delivery STT alone is 20 bps");
}

#[test]
fn an_intraday_sale_pays_the_lower_stt_and_no_depository_charge() {
    // 10,000 intraday: STT 2.50 (0.025%) rounds to 3.00, no DP charge and no
    // stamp duty. Rounding the order's STT to the rupee is the statutory
    // contract-note rule applied to one order.
    let sale = shipped()
        .charge(CostOrder {
            side: Side::Sell,
            class: CostClass::Equity,
            intraday: m("10000"),
            delivery: Money::ZERO,
        })
        .unwrap();
    assert_eq!(sale, m("3.39"));
    // A partly intraday order pays each portion at its own rate and one DP
    // charge for the delivered part.
    let mixed = shipped()
        .charge(CostOrder {
            side: Side::Sell,
            class: CostClass::Equity,
            intraday: m("5000"),
            delivery: m("5000"),
        })
        .unwrap();
    // STT 1.25 + 5.00 = 6.25 rounds to 6.00, plus 0.39 of charges and the
    // 15.93 DP charge.
    assert_eq!(mixed, m("22.32"));
}

#[test]
fn an_etf_pays_stt_on_the_sale_only() {
    // ETF delivery purchase: no STT, stamp duty still applies.
    assert_eq!(delivery(Side::Buy, CostClass::Etf, "10000"), m("0.69"));
    // ETF delivery sale: 0.1 bps of STT (0.10, rounded to zero rupees) and the
    // delivered sale's depository charge.
    assert_eq!(delivery(Side::Sell, CostClass::Etf, "10000"), m("16.32"));
    let equity_buy = delivery(Side::Buy, CostClass::Equity, "10000");
    assert!(equity_buy > delivery(Side::Buy, CostClass::Etf, "10000"));
}

#[test]
fn stt_rounds_to_the_nearest_rupee_with_the_halfway_point_upward() {
    let mut only_stt = shipped();
    only_stt.brokerage_per_order = Money::ZERO;
    only_stt.exchange_bps = Money::ZERO;
    only_stt.sebi_bps = Money::ZERO;
    only_stt.stamp_duty_buy_bps = Money::ZERO;
    only_stt.gst_bps = Money::ZERO;
    only_stt.dp_charge_per_sell = Money::ZERO;
    only_stt.rounding_increment = None;
    // 500 rupees at 0.1% is exactly 0.50, which rounds up to one rupee.
    assert_eq!(
        only_stt
            .charge(CostOrder::delivery(Side::Sell, CostClass::Equity, m("500")))
            .unwrap(),
        m("1")
    );
    // 149 rupees is 0.149: below half a rupee stays at zero.
    assert_eq!(
        only_stt
            .charge(CostOrder::delivery(Side::Sell, CostClass::Equity, m("149")))
            .unwrap(),
        Money::ZERO
    );
    // The aggregation step is separate: a 0.01 step never re-rounds STT.
    only_stt.rounding_increment = Some(Price::parse("0.01").unwrap());
    assert_eq!(
        only_stt
            .charge(CostOrder::delivery(Side::Sell, CostClass::Equity, m("500")))
            .unwrap(),
        m("1")
    );
}

#[test]
fn a_schedule_without_the_instruments_class_is_refused() {
    let mut cash = shipped();
    cash.stt.remove(&CostClass::Etf);
    assert_eq!(
        cash.charge(CostOrder::delivery(Side::Buy, CostClass::Etf, m("100")))
            .unwrap_err(),
        FinancialError::CostClassMissing
    );
    assert_eq!(
        FinancialError::CostClassMissing.to_string(),
        "cost_class_missing"
    );
}

#[test]
fn the_option_premium_stack_keeps_its_documented_derivation() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let fo: CostStack =
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();
    // One 65-unit lot bought at 100 and sold at 130: the worked example in
    // docs/reference/NSE_FO_PAPER_COSTS.md.
    assert_eq!(
        fo.charge(CostOrder::delivery(Side::Buy, CostClass::Option, m("6500")))
            .unwrap(),
        m("26.53")
    );
    assert_eq!(
        fo.charge(CostOrder::delivery(
            Side::Sell,
            CostClass::Option,
            m("8450")
        ))
        .unwrap(),
        m("39.83")
    );
}

#[test]
fn mis_and_cnc_settle_to_contract_note_paise() {
    let costs = shipped();
    let settle = |side, intraday: &str, delivery: &str| {
        costs
            .settle(CostOrder {
                side,
                class: CostClass::Equity,
                intraday: m(intraday),
                delivery: m(delivery),
            })
            .unwrap()
    };
    // MIS buy: no STT (the fixture omits `intraday_buy_bps`, which is zero on
    // NSE) and no DP charge; MIS sell: 2.5 bps STT, rounded to 3 rupees, and
    // no DP charge.
    assert_eq!(settle(Side::Buy, "10000", "0"), 69);
    assert_eq!(settle(Side::Sell, "10000", "0"), 339);
    // CNC: 10 bps STT both sides, and the 15.93 DP charge on the sale.
    assert_eq!(settle(Side::Buy, "0", "10000"), 1069);
    assert_eq!(settle(Side::Sell, "0", "10000"), 2632);
    // An omitted intraday buy rate stays omitted when the stack is written
    // back, so existing fee digests do not move; a declared one is charged.
    let text = serde_json::to_string(&costs).unwrap();
    assert!(!text.contains("intraday_buy_bps"));
    let mut taxed = costs.clone();
    taxed
        .stt
        .get_mut(&CostClass::Equity)
        .unwrap()
        .intraday_buy_bps = m("2.5");
    assert!(
        serde_json::to_string(&taxed)
            .unwrap()
            .contains("intraday_buy_bps")
    );
    let order = CostOrder {
        side: Side::Buy,
        class: CostClass::Equity,
        intraday: m("10000"),
        delivery: Money::ZERO,
    };
    assert_eq!(taxed.settle(order).unwrap(), 369);
    // Without an order rounding step the exact charge rounds to the nearest
    // paisa, halves upward.
    let mut exact = costs.clone();
    exact.rounding_increment = None;
    assert_eq!(exact.charge(order).unwrap(), m("0.68586"));
    assert_eq!(exact.settle(order).unwrap(), 69);
    taxed
        .stt
        .get_mut(&CostClass::Equity)
        .unwrap()
        .intraday_buy_bps = m("10001");
    assert_eq!(taxed.validate(), Err(FinancialError::InvalidCostRate));
}
