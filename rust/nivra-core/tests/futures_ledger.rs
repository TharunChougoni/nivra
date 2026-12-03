use nivra_core::{
    execution::{ExitIntent, Instrument, Quote},
    finance::{Amount, CostStack, FeeSchedule, Money, Price},
    futures::{
        AdjustmentMethod, ContractBar, Effect, FuturesAdmissionEvidence, FuturesBook, FuturesEvent,
        FuturesInput, FuturesRiskPolicy, FuturesStage, FuturesStance, MarginDeficitPolicy,
        SharedWallet, StaleSettlementPolicy, build_continuous_series,
    },
    market::Segment,
    sleeve::Sleeve,
    time::ExchangeDate,
};
use serde_json::{Value, json};

fn input() -> FuturesInput {
    serde_json::from_value(json!({
        "version": 1,
        "capital": "1000",
        "underlying_key": "NSE_INDEX|FIXTURE",
        "underlying_symbol": "FIXTURE",
        "calendar": {
            "source": "fixture", "valid_from": "2026-11-23", "valid_to": "2026-11-27",
            "synthetic": true
        },
        "terms_authority": {
            "master_revision": "nse-fo-2026-11-23",
            "master_sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "effective_from": "2026-11-23",
            "effective_to": "2026-11-27"
        },
        "contracts": [
            {"key":"NSE_FO|FIRST","symbol":"FIXTURE NOV","kind":"future","lot_size":10,
             "tick_size":"0.05","version":"fixture-terms-1","expiry":"2026-11-25",
             "underlying":"FIXTURE"},
            {"key":"NSE_FO|SECOND","symbol":"FIXTURE DEC","kind":"future","lot_size":10,
             "tick_size":"0.05","version":"fixture-terms-2","expiry":"2026-12-31",
             "underlying":"FIXTURE"}
        ]
    }))
    .unwrap()
}

fn event(id: &str, at: i64, data: Value) -> FuturesEvent {
    serde_json::from_value(json!({"id": id, "at_ms": at, "event": data})).unwrap()
}

fn margin(id: &str, at: i64, key: &str, per_contract: u64) -> FuturesEvent {
    event(
        id,
        at,
        json!({"kind":"margin","contract":key,"per_contract":per_contract,"source":"fixture-margin"}),
    )
}

fn order(id: &str, at: i64, key: &str, contracts: i64, price: u64, depth: u64) -> FuturesEvent {
    event(
        id,
        at,
        json!({
            "kind":"order","contract":key,"contracts":contracts,"limit":price,"fees":"1",
            "quote":{"bid":price,"ask":price,"bid_units":depth,"ask_units":depth,
                     "source":at-100,"receipt":at-50}
        }),
    )
}

fn settlement(id: &str, at: i64, key: &str, close: u64, final_price: bool) -> FuturesEvent {
    event(
        id,
        at,
        json!({
            "kind":"settlement","contract":key,"price":close,"source":"fixture-settlement",
            "reference_key":if final_price { "NSE_INDEX|FIXTURE" } else { key },
        }),
    )
}

#[test]
fn futures_settle_signed_lots_and_roll_against_separate_receipts() {
    let open = 1_795_578_600_000_i64 - 86_400_000;
    let close = open + 6 * 3_600_000 + 11 * 60_000;
    let day = 86_400_000;
    let mut book = FuturesBook::new(input()).unwrap();
    assert_eq!(
        book.apply(order("unfunded", open, "NSE_FO|FIRST", 1, 100, 10))
            .unwrap_err()
            .to_string(),
        "futures_margin_unavailable"
    );
    let events = [
        margin("m1", open - 1, "NSE_FO|FIRST", 200),
        order("long", open, "NSE_FO|FIRST", 2, 100, 20),
        settlement("mark", close, "NSE_FO|FIRST", 103, false),
        margin("m2", open + day - 2, "NSE_FO|SECOND", 200),
        margin("m3", open + day - 1, "NSE_FO|FIRST", 600),
        order("partial-close", open + day, "NSE_FO|FIRST", -2, 101, 10),
        // Underfilled roll open leg: requests -2 contracts, but book depth
        // only supplies 10 units (1 contract), so it partially fills -1.
        order("open-next", open + day + 1, "NSE_FO|SECOND", -2, 105, 10),
        settlement("expiry", close + day, "NSE_FO|FIRST", 104, true),
        settlement("short-mark", close + day + 1, "NSE_FO|SECOND", 102, false),
    ];
    for event in &events[..4] {
        book.apply(event.clone()).unwrap();
    }
    assert_eq!(
        book.report().unwrap().collateral,
        Amount::from_integer(1059)
    );
    let missing = book.report().unwrap();
    assert_eq!(missing.missing_margin, ["NSE_FO|FIRST"]);
    assert_eq!(missing.available, None);
    book.apply(events[4].clone()).unwrap();
    assert_eq!(book.report().unwrap().margin_deficit, Some(true));
    assert!(
        book.apply(order("more", open + day - 1, "NSE_FO|FIRST", 1, 100, 10))
            .is_err()
    );
    assert_eq!(
        book.apply(events[5].clone()).unwrap(),
        Some(Effect::Fill {
            contracts: -1,
            price: Price::parse("101").unwrap(),
            realised: Amount::from_integer(-20),
            fees: Money::parse("1").unwrap(),
        })
    );
    let intraday = book.report().unwrap();
    assert_eq!(intraday.collateral, Amount::from_integer(1058));
    assert_eq!(intraday.unsettled_realised, Amount::from_integer(-20));
    assert_eq!(intraday.available, Some(Amount::from_integer(438)));
    assert_eq!(intraday.positions.get("NSE_FO|FIRST"), Some(&1));
    assert!(!intraday.positions.contains_key("NSE_FO|SECOND"));
    let mut partial = FuturesBook::new(input()).unwrap();
    for event in &events[..6] {
        partial.apply(event.clone()).unwrap();
    }
    assert_eq!(partial.report().unwrap(), intraday);
    let open_next = book.apply(events[6].clone()).unwrap();
    assert_eq!(
        open_next,
        Some(Effect::Fill {
            contracts: -1,
            price: Price::parse("105").unwrap(),
            realised: Amount::ZERO,
            fees: Money::parse("1").unwrap(),
        }),
        "underfilled roll open leg must fill available depth (1 of 2 requested)"
    );
    book.apply(events[7].clone()).unwrap();
    let after_expiry = book.report().unwrap();
    assert_eq!(after_expiry.collateral, Amount::from_integer(1047));
    assert_eq!(after_expiry.unsettled_realised, Amount::ZERO);
    assert!(!after_expiry.positions.contains_key("NSE_FO|FIRST"));
    assert_eq!(
        book.apply(margin("skipped", open + 2 * day, "NSE_FO|SECOND", 200))
            .unwrap_err()
            .to_string(),
        "futures_settlement_missing"
    );
    assert_eq!(
        book.apply(settlement(
            "bad-source",
            close + day + 1,
            "NSE_FO|SECOND",
            102,
            true
        ))
        .unwrap_err()
        .to_string(),
        "futures_settlement_authority_invalid"
    );
    let mut resumed = FuturesBook::new(input()).unwrap();
    for event in &events[..8] {
        resumed.apply(event.clone()).unwrap();
    }
    assert_eq!(resumed.report().unwrap(), after_expiry);
    assert!(resumed.apply(events[7].clone()).unwrap().is_none());
    resumed.apply(events[8].clone()).unwrap();
    let report = resumed.report().unwrap();
    assert_eq!(report.collateral, Amount::from_integer(1077));
    assert_eq!(report.reserved, Some(Amount::from_integer(200)));
    assert_eq!(report.positions["NSE_FO|SECOND"], -1);
}

#[test]
fn futures_authority_admission_and_controller_risk_policy() {
    // Unverified digest is rejected at construction.
    let mut bad = input();
    bad.terms_authority.master_sha256 = "not-a-sha".into();
    assert_eq!(
        FuturesBook::new(bad).err().unwrap().to_string(),
        "futures_contract_authority_invalid"
    );

    // Session outside verified effective-date window is refused.
    let mut expired_terms = input();
    expired_terms.terms_authority.effective_to = Some(ExchangeDate::parse("2026-11-23").unwrap());
    let mut book = FuturesBook::new(expired_terms).unwrap();
    let open = 1_795_578_600_000_i64 - 86_400_000;
    assert_eq!(
        book.apply(margin("m1", open, "NSE_FO|FIRST", 200))
            .unwrap_err()
            .to_string(),
        "futures_contract_authority_unavailable"
    );

    // Real admission gate replaces hardcoded execution_authorized: false.
    let mut book = FuturesBook::new(input()).unwrap();
    assert!(!book.report().unwrap().execution_authorized);
    let mut evidence = FuturesAdmissionEvidence {
        contract_authority_verified: true,
        dated_margin_verified: true,
        settlement_authority_verified: true,
        replay_parity_passed: true,
        shadow_sessions: 0,
        min_shadow_sessions: 5,
        exit_coverage_bps: 9800,
        min_exit_coverage_bps: 9500,
        unresolved_settlements: 0,
        margin_deficit_violations: 0,
        comparator_ahead_after_costs: true,
        owner_authorized: false,
    };
    book.authorize(FuturesStage::Shadow, &evidence).unwrap();
    assert_eq!(book.report().unwrap().admitted_stage, FuturesStage::Shadow);
    assert!(!book.report().unwrap().execution_authorized);
    assert_eq!(
        book.authorize(FuturesStage::Paper, &evidence)
            .unwrap_err()
            .to_string(),
        "futures_shadow_sessions_insufficient"
    );
    evidence.shadow_sessions = 5;
    assert_eq!(
        book.authorize(FuturesStage::Paper, &evidence)
            .unwrap_err()
            .to_string(),
        "futures_owner_authorization_required"
    );
    evidence.owner_authorized = true;
    book.authorize(FuturesStage::Paper, &evidence).unwrap();
    assert!(book.report().unwrap().execution_authorized);

    // Controller risk stance for margin deficit and stale settlement.
    let close = open + 6 * 3_600_000 + 11 * 60_000;
    let day = 86_400_000;
    book.apply(margin("m1", open - 1, "NSE_FO|FIRST", 200))
        .unwrap();
    book.apply(order("long", open, "NSE_FO|FIRST", 2, 100, 20))
        .unwrap();
    let policy = FuturesRiskPolicy::default();
    assert_eq!(
        book.controller_stance(open + 1000, &policy).unwrap(),
        FuturesStance::Normal
    );
    // Unsettled prior session on next day -> Halt under HaltNewRisk.
    assert_eq!(
        book.controller_stance(open + day, &policy).unwrap(),
        FuturesStance::Halt {
            reason: "futures_settlement_stale".into()
        }
    );
    book.apply(settlement("mark", close, "NSE_FO|FIRST", 103, false))
        .unwrap();
    // Stale settlement past max_settlement_age_ms -> ReduceOnly under HoldAndAlert.
    let hold_policy = FuturesRiskPolicy {
        stale_settlement: StaleSettlementPolicy::HoldAndAlert,
        max_settlement_age_ms: 1000,
        ..FuturesRiskPolicy::default()
    };
    assert_eq!(
        book.controller_stance(close + 5000, &hold_policy).unwrap(),
        FuturesStance::ReduceOnly {
            reason: "futures_settlement_stale".into()
        }
    );
    // Margin shock -> deficit stance.
    book.apply(margin("m2", open + day - 1, "NSE_FO|FIRST", 600))
        .unwrap();
    assert_eq!(
        book.controller_stance(open + day, &policy).unwrap(),
        FuturesStance::ReduceOnly {
            reason: "futures_margin_deficit".into()
        }
    );
    let force_policy = FuturesRiskPolicy {
        margin_deficit: MarginDeficitPolicy::ForceSquareOff,
        ..FuturesRiskPolicy::default()
    };
    assert_eq!(
        book.controller_stance(open + day, &force_policy).unwrap(),
        FuturesStance::Halt {
            reason: "futures_margin_deficit".into()
        }
    );
}

#[test]
fn shared_wallet_isolates_futures_collateral_and_continuous_series_records_provenance() {
    let open = 1_795_578_600_000_i64 - 86_400_000;
    let mut wallet = SharedWallet::new(
        open - 10,
        Money::parse("500").unwrap(),
        Money::parse("500").unwrap(),
        input(),
    )
    .unwrap();
    let example: Value = serde_json::from_str(include_str!(
        "../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    let cash_costs: CostStack = serde_json::from_value(example["paper_costs"].clone()).unwrap();
    let fo_costs: CostStack =
        serde_json::from_value(example["paper_costs_by_segment"]["NSE_FO"].clone()).unwrap();
    wallet.portfolio.fee_schedule =
        Some(FeeSchedule::new(cash_costs).with_segment(Segment::NseFo, fo_costs));
    assert_eq!(wallet.total_capital, Amount::from_integer(2000));
    wallet
        .futures
        .apply(margin("m1", open - 1, "NSE_FO|FIRST", 300))
        .unwrap();
    wallet
        .futures
        .apply(order("long", open, "NSE_FO|FIRST", 2, 100, 20))
        .unwrap();
    assert_eq!(
        wallet.reserved_futures_collateral().unwrap(),
        Amount::from_integer(600)
    );
    assert_eq!(
        wallet.sleeve_available_cash(Sleeve::Cash).unwrap(),
        Amount::from_integer(500)
    );
    assert_eq!(
        wallet.sleeve_available_cash(Sleeve::Options).unwrap(),
        Amount::from_integer(500)
    );

    // Cash sleeve cannot spend reserved futures collateral (600 > 500 cash
    // allocation even though total wallet holds 2000).
    let cash_inst = Instrument {
        key: "NSE_EQ|A".into(),
        symbol: "A".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let q = Quote {
        bid: Price::parse("100").unwrap(),
        ask: Price::parse("100").unwrap(),
        bid_units: 100,
        deeper_bids: Vec::new(),
        ask_units: 100,
        source: open,
        receipt: open,
    };
    assert!(
        wallet
            .portfolio
            .execute_plan(
                open,
                &cash_inst,
                &q,
                true,
                6,
                Price::parse("100").unwrap(),
                ExitIntent::default(),
                "cash_strat",
            )
            .unwrap()
            .is_err(),
        "cash sleeve must not spend reserved futures collateral"
    );
    // Option sleeve also cannot spend reserved futures collateral.
    let opt_inst = Instrument {
        key: "NSE_FO|OPT1".into(),
        symbol: "NIFTY CE".into(),
        series: "OPT".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    assert!(
        wallet
            .portfolio
            .execute_plan(
                open,
                &opt_inst,
                &q,
                true,
                6,
                Price::parse("100").unwrap(),
                ExitIntent::default(),
                "opt_strat",
            )
            .unwrap()
            .is_err(),
        "option sleeve must not spend reserved futures collateral"
    );
    wallet.verify_collateral_isolation().unwrap();

    // Continuous series construction records provenance and stays research-only.
    let bars = vec![
        ContractBar {
            session: ExchangeDate::parse("2026-11-23").unwrap(),
            contract: "NSE_FO|FIRST".into(),
            expiry: ExchangeDate::parse("2026-11-25").unwrap(),
            close: Price::parse("100").unwrap(),
        },
        ContractBar {
            session: ExchangeDate::parse("2026-11-24").unwrap(),
            contract: "NSE_FO|FIRST".into(),
            expiry: ExchangeDate::parse("2026-11-25").unwrap(),
            close: Price::parse("102").unwrap(),
        },
        ContractBar {
            session: ExchangeDate::parse("2026-11-24").unwrap(),
            contract: "NSE_FO|SECOND".into(),
            expiry: ExchangeDate::parse("2026-12-31").unwrap(),
            close: Price::parse("107").unwrap(),
        },
        ContractBar {
            session: ExchangeDate::parse("2026-11-25").unwrap(),
            contract: "NSE_FO|SECOND".into(),
            expiry: ExchangeDate::parse("2026-12-31").unwrap(),
            close: Price::parse("109").unwrap(),
        },
    ];
    let series = build_continuous_series(&bars, AdjustmentMethod::BackAdjusted, 1).unwrap();
    assert!(!series.provenance.execution_eligible);
    assert_eq!(
        series.execution_price_error(),
        "futures_continuous_series_not_executable"
    );
    assert_eq!(series.provenance.rolls.len(), 1);
    assert_eq!(
        series.provenance.rolls[0].price_delta,
        Amount::from_integer(5)
    );
    assert_eq!(series.bars[0].research_close, Amount::from_integer(105));
    assert_eq!(series.bars[1].research_close, Amount::from_integer(107));
    assert_eq!(series.bars[2].research_close, Amount::from_integer(109));
}
