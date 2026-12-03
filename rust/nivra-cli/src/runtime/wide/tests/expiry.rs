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

#[test]
fn restart_without_catalog_preserves_option_contract_and_nse_fo_fees() {
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let cash_costs: CostStack = serde_json::from_value(example["paper_costs"].clone()).unwrap();
    let fo_costs: CostStack =
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut c = super::super::super::tests::config(dir.path());
    c.session = chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
    c.previous_session = chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
    c.capital = Some(a("30000"));
    c.sleeves = super::super::super::tests::test_sleeves("10000", "20000");
    c.paper_costs = Some(cash_costs.clone());
    c.paper_costs_by_segment
        .insert(Segment::NseFo, fo_costs.clone());
    c.quote_keys.prefixes.push("NSE_FO|".into());
    c.nifty_options.enabled = true;
    c.nifty_options.underlying_key = "NSE_INDEX|Nifty 50".into();

    let contract = contract();
    let instrument = Instrument {
        key: contract.key.clone(),
        symbol: contract.symbol.clone(),
        series: "CE".into(),
        tick: contract.tick,
        etf: false,
    };
    let open_at = chrono::DateTime::parse_from_rfc3339("2026-10-19T10:00:00+05:30")
        .unwrap()
        .timestamp_millis();

    let mut db = open_book(&c).unwrap();
    let mut p = load_wide(&mut db, &c).unwrap();
    p.options = Some(
        OptionCatalog::try_new(
            ExchangeDate::from_date(c.session).unwrap(),
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            contract.expiry,
            Price::parse("26000").unwrap(),
            [contract.clone()],
        )
        .unwrap(),
    );
    p.execute_plan(
        open_at,
        &instrument,
        &Quote {
            bid: Price::parse("100").unwrap(),
            ask: Price::parse("100").unwrap(),
            bid_units: 130,
            deeper_bids: Vec::new(),
            ask_units: 130,
            source: open_at,
            receipt: open_at,
        },
        true,
        130,
        Price::parse("100.10").unwrap(),
        ExitIntent {
            stop: Some(Price::parse("90").unwrap()),
            target: Some(Price::parse("130").unwrap()),
            time: None,
        },
        "option-open",
    )
    .unwrap()
    .unwrap();
    persist(&mut db, &c, &p, open_at, None, None, "option_opened").unwrap();
    drop(p);

    // Reload from SQLite via stored_portfolio and load_wide with no catalog yet.
    let stored = stored_portfolio(&db, &c).unwrap().unwrap();
    assert_eq!(stored.fee_policy(&contract.key).unwrap(), fo_costs);
    assert_eq!(stored.fee_policy("NSE_EQ|RELIANCE").unwrap(), cash_costs);
    let mut loaded = load_wide(&mut db, &c).unwrap();
    assert!(loaded.options.is_none());
    assert_eq!(loaded.fee_policy(&contract.key).unwrap(), fo_costs);
    assert_eq!(loaded.option_contract(&contract.key), Some(&contract));

    // An expiry-day stop takes the available lot before expiry can use that
    // receipt. The next read fills the latched stop without a rebuilt catalog.
    let morning = chrono::DateTime::parse_from_rfc3339("2026-10-20T10:00:00+05:30")
        .unwrap()
        .timestamp_millis();
    let session = local(morning).date_naive();
    let first = apply_protection_receipt(
        &mut loaded,
        ProtectionReceipt {
            session,
            at_ms: morning,
            expiry_cutoff_minute: Some(900),
        },
        BTreeMap::from([(
            contract.key.clone(),
            Quote {
                bid: Price::parse("85").unwrap(),
                ask: Price::parse("85.05").unwrap(),
                bid_units: 65,
                deeper_bids: Vec::new(),
                ask_units: 65,
                source: morning,
                receipt: morning,
            },
        )]),
    )
    .unwrap();
    assert_eq!(first.expiry.unsettled, vec![contract.key.clone()]);
    assert_eq!(first.remaining_quotes[&contract.key].bid_units, 0);
    assert_eq!(loaded.positions[&contract.key].units, 65);
    assert_eq!(loaded.fills.last().unwrap().costs, fo_costs);

    let second = apply_protection_receipt(
        &mut loaded,
        ProtectionReceipt {
            session,
            at_ms: morning + 500,
            expiry_cutoff_minute: Some(900),
        },
        BTreeMap::from([(
            contract.key.clone(),
            Quote {
                bid: Price::parse("85").unwrap(),
                ask: Price::parse("85.05").unwrap(),
                bid_units: 65,
                deeper_bids: Vec::new(),
                ask_units: 65,
                source: morning + 500,
                receipt: morning + 500,
            },
        )]),
    )
    .unwrap();
    assert!(second.expiry.flattened.is_empty());
    assert!(loaded.positions.is_empty());
    assert_eq!(
        loaded.fills.last().unwrap().exit_reason.unwrap().as_str(),
        "stop"
    );
    assert_eq!(loaded.fills.last().unwrap().costs, fo_costs);
    loaded.reconcile().unwrap();

    // Overnight rollover carry-over (`carry-over.json` -> `load_wide`) restores
    // `fee_schedule` before universe/options bootstrap so expiry settlement and
    // protection use NSE_FO fees instead of cash fees.
    let roll_dir = tempfile::tempdir().unwrap();
    let mut roll_c = c.clone();
    roll_c.sessions_root = Some(roll_dir.path().join("sessions"));
    roll_c.session = chrono::NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
    roll_c.previous_session = chrono::NaiveDate::from_ymd_opt(2026, 10, 15).unwrap();
    roll_c.directory = roll_c
        .sessions_root
        .as_ref()
        .unwrap()
        .join(roll_c.session.to_string());
    fs::create_dir_all(&roll_c.directory).unwrap();
    let mut roll_contract = contract.clone();
    roll_contract.expiry = ExchangeDate::parse("2026-10-19").unwrap();
    let roll_open_at = chrono::DateTime::parse_from_rfc3339("2026-10-16T10:00:00+05:30")
        .unwrap()
        .timestamp_millis();
    let mut roll_db = open_book(&roll_c).unwrap();
    let mut roll_p = p_clone_for_missing_fee(&roll_c, &roll_contract, roll_open_at);
    roll_p.closed = true;
    persist(
        &mut roll_db,
        &roll_c,
        &roll_p,
        roll_open_at,
        None,
        None,
        "post_close",
    )
    .unwrap();
    fs::write(
        roll_c.directory.join("report.json"),
        serde_json::to_vec(&serde_json::json!({"session":roll_c.session,"portfolio":roll_p}))
            .unwrap(),
    )
    .unwrap();
    drop(roll_db);
    let expiry_morning = chrono::DateTime::parse_from_rfc3339("2026-10-19T09:15:00+05:30")
        .unwrap()
        .timestamp_millis();
    let next = crate::runtime::rollover::advance(&roll_c, expiry_morning)
        .unwrap()
        .unwrap();
    assert_eq!(
        next.session,
        chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap()
    );
    let mut next_db = open_book(&next).unwrap();
    let mut carried = load_wide(&mut next_db, &next).unwrap();
    assert!(carried.options.is_none());
    assert_eq!(carried.fee_policy(&roll_contract.key).unwrap(), fo_costs);
    let expiry_close = chrono::DateTime::parse_from_rfc3339("2026-10-19T15:30:05+05:30")
        .unwrap()
        .timestamp_millis();
    let observed = settlement_observation(
        &index_at(&next, expiry_close),
        &next,
        ExchangeDate::parse("2026-10-19").unwrap(),
        expiry_close,
    )
    .unwrap();
    let settled = settle_expiring(
        &mut carried,
        ExchangeDate::parse("2026-10-19").unwrap(),
        Some(&observed),
        expiry_close,
    )
    .unwrap();
    assert_eq!(settled.settled.len(), 1);
    assert_eq!(settled.settled[0].costs, fo_costs);
    carried.reconcile().unwrap();

    // Missing NSE_FO fee authority on reload fails closed instead of guessing cash fees.
    let mut missing_fee = c.clone();
    missing_fee.nifty_options.enabled = false;
    missing_fee.paper_costs_by_segment.remove(&Segment::NseFo);
    let dir2 = tempfile::tempdir().unwrap();
    missing_fee.directory = dir2.path().to_owned();
    let mut db2 = open_book(&missing_fee).unwrap();
    let seeded = p_clone_for_missing_fee(&missing_fee, &contract, open_at);
    persist(
        &mut db2,
        &missing_fee,
        &seeded,
        open_at,
        None,
        None,
        "seeded",
    )
    .unwrap();
    drop(seeded);
    let err = load_wide(&mut db2, &missing_fee).unwrap_err().to_string();
    assert_eq!(err, "paper_fee_schedule_missing");
}

fn p_clone_for_missing_fee(c: &Config, contract: &OptionContract, open_at: i64) -> Portfolio {
    let cash_costs = c.paper_costs.clone().unwrap();
    let fo_costs: CostStack = serde_json::from_value(
        serde_json::from_str::<serde_json::Value>(include_str!(
            "../../../../../../packaging/rust/paper-current.example.json"
        ))
        .unwrap()["paper_costs_by_segment"]["NSE_FO"]
            .clone(),
    )
    .unwrap();
    let mut p = Portfolio::with_allocations(c.sleeves.allocations(0));
    p.costs = Some(cash_costs.clone());
    p.fee_schedule = Some(FeeSchedule::new(cash_costs).with_segment(Segment::NseFo, fo_costs));
    p.options = Some(
        OptionCatalog::try_new(
            ExchangeDate::from_date(c.session).unwrap(),
            "NSE_INDEX|Nifty 50",
            "NIFTY",
            contract.expiry,
            Price::parse("26000").unwrap(),
            [contract.clone()],
        )
        .unwrap(),
    );
    p.execute_plan(
        open_at,
        &Instrument {
            key: contract.key.clone(),
            symbol: contract.symbol.clone(),
            series: "CE".into(),
            tick: contract.tick,
            etf: false,
        },
        &Quote {
            bid: Price::parse("100").unwrap(),
            ask: Price::parse("100").unwrap(),
            bid_units: 65,
            deeper_bids: Vec::new(),
            ask_units: 65,
            source: open_at,
            receipt: open_at,
        },
        true,
        65,
        Price::parse("100.10").unwrap(),
        ExitIntent::default(),
        "option-open",
    )
    .unwrap()
    .unwrap();
    p
}
