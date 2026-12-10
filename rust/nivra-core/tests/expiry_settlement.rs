use nivra_core::book::SleeveId;
use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote, a, intrinsic_value};
use nivra_core::finance::{CostStack, FeeSchedule, Price};
use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract, Segment};
use nivra_core::sleeve::Allocation;
use nivra_core::time::ExchangeDate;

const AT: i64 = 1_792_122_300_000;

fn contract() -> OptionContract {
    OptionContract {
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
    }
}

/// A book that bought one lot at 50 through the shared fill path.
fn book() -> Portfolio {
    let contract = contract();
    // A synthetic schedule: one 23.60 charge per order and no statutory
    // component, so the settlement fee in this test is exactly the sell charge.
    let cash: CostStack = serde_json::from_value(serde_json::json!({
        "brokerage_per_order":"23.60","brokerage_bps":"0",
        "exchange_bps":"0","sebi_bps":"0","stamp_duty_buy_bps":"0",
        "gst_bps":"0","dp_charge_per_sell":"0",
        "stt":{"equity":{"delivery_buy_bps":"0","delivery_sell_bps":"0","intraday_sell_bps":"0"},
               "etf":{"delivery_buy_bps":"0","delivery_sell_bps":"0","intraday_sell_bps":"0"},
               "option":{"delivery_buy_bps":"0","delivery_sell_bps":"0","intraday_sell_bps":"0"}},
        "stt_rounding":"exact","slippage_bps":"10","rounding_increment":"0.05"
    }))
    .unwrap();
    let fo: CostStack = serde_json::from_value(serde_json::json!({
        "brokerage_per_order":"23.60","brokerage_bps":"0",
        "exchange_bps":"0","sebi_bps":"0","stamp_duty_buy_bps":"0",
        "gst_bps":"0","dp_charge_per_sell":"0",
        "stt":{"option":{"delivery_buy_bps":"0","delivery_sell_bps":"0","intraday_sell_bps":"0"}},
        "stt_rounding":"exact","slippage_bps":"10","rounding_increment":"0.05"
    }))
    .unwrap();
    let mut p = Portfolio::with_allocations(vec![Allocation {
        at_ms: 0,
        sleeve: SleeveId::Options,
        amount: a("5000"),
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
            [contract.clone()],
        )
        .unwrap(),
    );
    let instrument = Instrument {
        key: contract.key.clone(),
        symbol: contract.symbol.clone(),
        series: "CE".into(),
        tick: contract.tick,
        etf: false,
    };
    let quote = Quote {
        bid: Price::parse("50").unwrap(),
        ask: Price::parse("50").unwrap(),
        bid_units: 65,
        deeper_bids: Vec::new(),
        ask_units: 65,
        source: AT,
        receipt: AT,
    };
    p.execute_plan(
        AT,
        &instrument,
        &quote,
        nivra_core::execution::PlanOrder {
            sleeve: nivra_core::book::SleeveId::Options,
            buy: true,
            units: 65,
            max_price: Price::parse("50.05").unwrap(),
            exit: ExitIntent::default(),
            decision: "option-open",
        },
    )
    .unwrap()
    .unwrap();
    p.reconcile().unwrap();
    // 5,000 - 65 * 50.05 - 23.60.
    assert_eq!(p.cash, a("1723.15"));
    p
}

/// Expiry settles the held long at intrinsic, not at whatever a marked lot was
/// last worth: an out-of-the-money lot returns nothing, an in-the-money lot
/// returns intrinsic less the fee schedule's sell charge. Both are recorded as
/// settlements, never as fills, and both reconcile after a reload.
#[test]
fn expiry_settles_a_long_option_at_intrinsic_and_never_carries_it() {
    let day = ExchangeDate::parse("2026-10-20").unwrap();
    let key = contract().key;
    // Out of the money: worthless, no cash, no charge, the lot is gone.
    let mut otm = book();
    let settled = otm
        .settle_expired_option(AT, &key, day, Price::parse("25900").unwrap(), AT)
        .unwrap()
        .unwrap();
    assert_eq!(settled.intrinsic, a("0"));
    assert_eq!(settled.turnover, a("0"));
    assert_eq!(settled.fee, a("0"));
    assert!(settled.fee_capped_at_proceeds);
    assert_eq!(settled.cash, a("0"));
    assert_eq!(otm.cash, a("1723.15"));
    assert!(otm.positions.is_empty());
    assert!(
        otm.fills.iter().all(|fill| fill.buy),
        "a settlement is not a fill"
    );
    otm.reconcile().unwrap();
    assert_eq!(
        otm.realised_net_pnl_by_settlement(),
        vec![Some(a("-3276.85"))],
        "a worthless lot loses exactly its entry and fee"
    );
    assert_eq!(
        nivra_core::sleeve::session_decision_pnl(&otm, 0, "option-open").unwrap(),
        Some(a("-3276.85")),
        "a settlement is an exit for the decision that opened the lot"
    );
    // In the money: intrinsic 26,200 - 26,000 = 200 a unit, less the sell fee.
    let mut itm = book();
    let settled = itm
        .settle_expired_option(AT, &key, day, Price::parse("26200").unwrap(), AT - 500)
        .unwrap()
        .unwrap();
    assert_eq!(settled.intrinsic, a("200"));
    assert_eq!(settled.turnover, a("13000"));
    assert_eq!(settled.fee, a("23.60"));
    assert!(!settled.fee_capped_at_proceeds);
    assert_eq!(settled.cash, a("12976.40"));
    assert_eq!(settled.underlying_receipt, AT - 500);
    assert_eq!(settled.contract, contract());
    assert_eq!(itm.cash, a("14699.55"));
    assert!(itm.positions.is_empty());
    itm.reconcile().unwrap();
    assert_eq!(
        itm.realised_net_pnl_by_settlement(),
        vec![Some(a("9699.55"))]
    );
    // The settlement survives the book it is written into and a reload.
    let bytes = serde_json::to_vec(&itm).unwrap();
    let reloaded: Portfolio = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reloaded.settlements, itm.settlements);
    reloaded.reconcile().unwrap();
    // A settlement is only due on its own expiry day, and only for a held key.
    let mut early = book();
    assert_eq!(
        early
            .settle_expired_option(
                AT,
                &key,
                ExchangeDate::parse("2026-10-19").unwrap(),
                Price::parse("26200").unwrap(),
                AT
            )
            .unwrap_err()
            .to_string(),
        "option_settlement_not_due"
    );
    assert!(
        early
            .settle_expired_option(
                AT,
                "NSE_FO|26000PE",
                day,
                Price::parse("26200").unwrap(),
                AT
            )
            .unwrap()
            .is_none()
    );
    assert_eq!(
        early.positions.len(),
        1,
        "a refused settlement carries nothing"
    );
    // Intrinsic is the contract's side and strike against the recorded
    // underlying: a put's value is the mirror of its call's.
    let put = OptionContract {
        option: InstrumentKind::Put,
        key: "NSE_FO|26000PE".into(),
        ..contract()
    };
    assert_eq!(
        intrinsic_value(&put, Price::parse("25900").unwrap()),
        a("100")
    );
    assert_eq!(
        intrinsic_value(&put, Price::parse("26200").unwrap()),
        a("0")
    );
    assert_eq!(
        intrinsic_value(&contract(), Price::parse("26200").unwrap()),
        a("200")
    );
}
