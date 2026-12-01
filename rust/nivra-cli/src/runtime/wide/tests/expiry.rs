use super::*;
use crate::runtime::options::expiry::{settle_expiring, settlement_observation};
use nivra_core::execution::ExitIntent;
use nivra_core::execution::a;
use nivra_core::finance::{CostStack, FeeSchedule};
use nivra_core::market::{InstrumentKind, OptionCatalog, OptionContract, Segment};
use nivra_core::time::ExchangeDate;

/// The close of the expiry session, in IST.
fn close_at() -> i64 {
    chrono::DateTime::parse_from_rfc3339("2026-10-20T15:30:05+05:30")
        .unwrap()
        .timestamp_millis()
}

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

/// A book that bought one lot at 50 through the shared fill path, with the
/// catalog session set to `session` so expiry is due.
fn expiring_book(session: &str) -> Portfolio {
    let contract = contract();
    let cash: CostStack = serde_json::from_str(include_str!(
        "../../../../../../fixtures/test-legacy-paper-costs.json"
    ))
    .unwrap();
    let fo: nivra_core::finance::CostStack = serde_json::from_value(serde_json::json!({
        "brokerage_per_order":"0.01","brokerage_bps":"0",
        "exchange_bps":"0","sebi_bps":"0","stamp_duty_buy_bps":"0",
        "gst_bps":"0","dp_charge_per_sell":"0",
        "stt":{"option":{"delivery_buy_bps":"0","delivery_sell_bps":"0","intraday_sell_bps":"0"}},
        "stt_rounding":"exact","slippage_bps":"5","rounding_increment":"0.05"
    }))
    .unwrap();
    let at = 1_792_122_300_000_i64;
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
        source: at,
        receipt: at,
    };
    p.execute_plan(
        at,
        &instrument,
        &quote,
        true,
        65,
        Price::parse("50.05").unwrap(),
        ExitIntent::default(),
        "option-open",
    )
    .unwrap()
    .unwrap();
    // The book opens on a normal session, then the catalog advances to the
    // session under test, exactly as a running controller's session would.
    p.options.as_mut().unwrap().session = ExchangeDate::parse(session).unwrap();
    p.reconcile().unwrap();
    p
}

/// The index context the feed recorded, with one Nifty point at `receipt`.
fn index_at(c: &Config, receipt: i64) -> IndexContext {
    let point = super::super::super::market_feed::Point {
        price: Price::parse("26200").unwrap(),
        source: receipt - 5,
        receipt,
        sequence: 0,
        last_trade: receipt,
        prior_close: None,
        depth: None,
        open_interest: None,
        buy_quantity: None,
        sell_quantity: None,
    };
    let points = [(c.nifty_options.underlying_key.clone(), point)].into();
    let store = nivra_core::feature_store::FeatureStore::new(Default::default()).unwrap();
    super::super::IndexContext::capture(
        c,
        &points,
        &store,
        &Default::default(),
        receipt,
        Some(receipt),
    )
}

fn config() -> Config {
    let dir = tempfile::tempdir().unwrap();
    let mut c = super::super::super::tests::config(dir.path());
    c.nifty_options.enabled = true;
    c.nifty_options.underlying_key = "NSE_INDEX|Nifty 50".into();
    c
}

/// Expiry runs from the clock, not from a successful held read. At the close an
/// in-the-money lot is cash-settled at intrinsic less the fee schedule's
/// charge, journalled as a settlement and shown as one in the sealed report.
/// Without a recorded observation of the expiry day nothing is invented: the
/// book halts instead of sealing the lot as carried.
#[test]
fn close_settles_an_expiring_lot_from_the_clock_and_reports_it() {
    let now = close_at();
    let c = config();
    let day = ExchangeDate::parse("2026-10-20").unwrap();
    let mut p = expiring_book("2026-10-20");
    let observed = settlement_observation(&index_at(&c, now), &c, day, now).unwrap();
    let outcome = settle_expiring(&mut p, day, Some(&observed), now).unwrap();
    assert_eq!(outcome.settled.len(), 1);
    assert!(!outcome.halted);
    assert!(outcome.unsettled.is_empty());
    assert!(p.positions.is_empty(), "a settled lot is never carried");
    assert_eq!(outcome.settled[0].intrinsic, a("200"));
    assert_eq!(outcome.settled[0].turnover, a("13000"));
    assert_eq!(outcome.settled[0].cash, a("12999.95"));
    assert!(
        p.fills.iter().all(|fill| fill.buy),
        "a settlement is not a fill"
    );
    p.reconcile().unwrap();
    // The sealed report shows the settlement beside the fills, with its basis.
    let report = super::controller::report_body(&c, &p, None, &serde_json::json!({}), 0, now);
    assert_eq!(
        report["option_settlements"],
        serde_json::to_value(&p.settlements).unwrap()
    );
    assert_eq!(
        report["realised_net_pnl_by_settlement"],
        serde_json::to_value(p.realised_net_pnl_by_settlement()).unwrap()
    );
    assert!(
        report["settlement_basis"]
            .as_str()
            .unwrap()
            .contains("not an executable quote")
    );
    assert_eq!(report["carried_positions"], 0);
    // No recorded observation of the expiry day: halt, keep the lot, and never
    // price it from another day or from its old mark.
    let mut p = expiring_book("2026-10-20");
    let outcome = settle_expiring(&mut p, day, None, now).unwrap();
    assert!(outcome.halted);
    assert_eq!(p.health, "option_expiry_unsettled");
    assert_eq!(p.positions.len(), 1);
    assert_eq!(
        outcome.reason.as_deref(),
        Some("option_expiry_settlement_underlying_unavailable")
    );
    let yesterday = index_at(&c, now - 24 * 3_600_000);
    assert!(settlement_observation(&yesterday, &c, day, now).is_none());
    // A book past the expiry day cannot be priced from today's observation.
    let mut late = expiring_book("2026-10-21");
    let outcome = settle_expiring(
        &mut late,
        ExchangeDate::parse("2026-10-21").unwrap(),
        Some(&observed),
        now,
    )
    .unwrap();
    assert!(outcome.halted);
    assert_eq!(
        outcome.reason.as_deref(),
        Some("option_expiry_settlement_expiry_passed")
    );
    assert_eq!(late.positions.len(), 1);
}
