use super::*;
use nivra_core::{execution::Quote, finance::Price, market::InstrumentKind};
use nivra_store::market_archive::options::GateCandidate;
use serde_json::json;

fn fixture(ask: &str, age: i64, expiry: &str) -> (Policy, Cohort) {
    let session = NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
    let at = nivra_store::market_archive::ist_midnight(session) + 10 * 3_600_000;
    let price = |value: &str| Price::parse(value).unwrap();
    let contract = OptionContract {
        key: "NSE_FO|fixture".into(),
        symbol: "NIFTY fixture".into(),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        option: InstrumentKind::Call,
        expiry: ExchangeDate::parse(expiry).unwrap(),
        strike: price("26000"),
        tick: price("0.05"),
        lot_size: 65,
        freeze_quantity: None,
        weekly: true,
    };
    let key = contract.key.clone();
    let quote = |bid, ask, receipt| Quote {
        bid: price(bid),
        ask: price(ask),
        bid_units: 65,
        deeper_bids: Vec::new(),
        ask_units: 65,
        source: receipt,
        receipt,
    };
    let gate = GateObservation {
        spot: Some(OptionSpot {
            key: contract.underlying_key.clone(),
            price: price("26000"),
            source_ms: at,
            receipt_ms: at,
        }),
        candidates: vec![GateCandidate {
            instrument_key: key.clone(),
            quote: quote("49.95", ask, at - age),
            offset: 0,
            spread_ticks: 1,
            depth_lots: 1,
            round_trip_cost_bps: 10.0,
            tradable: true,
        }],
        input: json!({}),
        verdict: Some(json!({"escalate":true,"prospects":[{"instrument_key":key}]})),
    };
    let opportunity = Opportunity {
        at,
        gate,
        contracts: [(key.clone(), contract)].into(),
        exits: [(key, Some(vec![quote("55", "55.05", at + HOLD_MS)]))].into(),
    };
    let policy = Policy {
        fees: serde_json::from_value(json!({"brokerage_per_order": "20", "brokerage_bps": "0", "exchange_bps": "0", "sebi_bps": "0", "stamp_duty_buy_bps": "0", "gst_bps": "0", "dp_charge_per_sell": "0", "stt": {"option": {"delivery_buy_bps": "0", "delivery_sell_bps": "0", "intraday_sell_bps": "0"}}, "stt_rounding": "exact", "slippage_bps": "0", "rounding_increment": null}))
        .unwrap(),
        sizing: SizingPolicy {
            risk_per_trade_bps: 3000,
            max_position_bps: 10000,
            max_positions: 1,
            min_order_rupees: Amount::from_integer(200),
        },
        capital: Amount::from_integer(5_000),
        session_start_minute: 555,
        session_end_minute: 930,
    };
    (
        policy,
        Cohort {
            session,
            observations: vec![opportunity],
            dropped: 0,
        },
    )
}

#[test]
fn option_replay_requires_two_sided_evidence_and_accounts_in_whole_lots() -> Result<()> {
    let (policy, mut cohort) = fixture("50", 2_000, "2026-10-20");
    let report = compare(&policy, &cohort, Ranking::Gate)?;
    assert_eq!(report.proposed, report.frozen_gate);
    assert_eq!(report.proposed.net_pnl, Some(Amount::from_integer(285)));
    assert_eq!(report.proposed.trades, 1);
    assert_eq!(report.proposed.equity_sleeve_cash, Amount::ZERO);
    assert_eq!(report.proposed.outcomes[0].units, 65);
    cohort.observations[0]
        .exits
        .values_mut()
        .for_each(|q| *q = None);
    let report = compare(&policy, &cohort, Ranking::Gate)?;
    assert_eq!(report.reason, Some(TAPE_UNAVAILABLE));
    assert_eq!(report.proposed.net_pnl, None);
    cohort.observations.clear();
    assert_eq!(
        compare(&policy, &cohort, Ranking::Gate)?.reason,
        Some(TAPE_UNAVAILABLE)
    );
    Ok(())
}

#[test]
fn option_replay_refuses_unaffordable_stale_expired_and_shallow_quotes() -> Result<()> {
    for (ask, age, expiry, code) in [
        ("77", 0, "2026-10-20", "sleeve_cash_insufficient"),
        ("50", 2_001, "2026-10-20", "stale_quote"),
        ("50", 0, "2026-10-16", "option_contract_invalid"),
        ("50", 0, "2026-10-15", "option_contract_invalid"),
    ] {
        let (policy, cohort) = fixture(ask, age, expiry);
        let report = compare(&policy, &cohort, Ranking::Gate)?;
        assert_eq!(report.proposed.outcomes[0].reason, code);
        assert_eq!(report.proposed.trades, 0);
    }
    let (policy, mut cohort) = fixture("50", 0, "2026-10-20");
    cohort.observations[0]
        .exits
        .values_mut()
        .for_each(|q| q.as_mut().unwrap()[0].bid_units = 64);
    let report = compare(&policy, &cohort, Ranking::Gate)?;
    assert_eq!(report.proposed.outcomes[0].reason, "insufficient_depth");
    assert_eq!(report.proposed.net_pnl, None);
    Ok(())
}

fn contract(
    key: &str,
    option: InstrumentKind,
    expiry: &str,
    strike: &str,
    weekly: bool,
) -> OptionContract {
    let price = |value: &str| Price::parse(value).unwrap();
    OptionContract {
        key: key.into(),
        symbol: format!("NIFTY {strike}"),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        option,
        expiry: ExchangeDate::parse(expiry).unwrap(),
        strike: price(strike),
        tick: price("0.05"),
        lot_size: 65,
        freeze_quantity: Some(1800),
        weekly,
    }
}

fn candidate(key: &str, ask: &str, age: i64, at: i64, tradable: bool) -> GateCandidate {
    let price = |value: &str| Price::parse(value).unwrap();
    GateCandidate {
        instrument_key: key.into(),
        quote: Quote {
            bid: price("49.95"),
            ask: price(ask),
            bid_units: 65,
            deeper_bids: Vec::new(),
            ask_units: 65,
            source: at - age,
            receipt: at - age,
        },
        offset: 0,
        spread_ticks: 1,
        depth_lots: 1,
        round_trip_cost_bps: 10.0,
        tradable,
    }
}

#[test]
fn eligibility_coverage_records_mandate_and_missing_before_ranking() -> Result<()> {
    use coverage::{MandateSpec, assess_cohorts};
    let (policy, mut cohort) = fixture("50", 0, "2026-10-20");
    let session = cohort.session;
    let at = cohort.observations[0].at;
    let expiry_a = ExchangeDate::parse("2026-10-20")?;
    let expiry_b = ExchangeDate::parse("2026-10-16")?;
    let price = |value: &str| Price::parse(value).unwrap();
    let exit_quote = |bid: &str, bid_units, receipt| Quote {
        bid: price(bid),
        ask: price("55.05"),
        bid_units,
        deeper_bids: Vec::new(),
        ask_units: 65,
        source: receipt,
        receipt,
    };

    let obs = &mut cohort.observations[0];
    // Master has a non-gate weekly PE, non-weekly CE, wrong-underlying CE,
    // stale/untradable/unaffordable candidates, and an expiry-day contract.
    obs.contracts.insert(
        "NSE_FO|pe_ungated".into(),
        contract(
            "NSE_FO|pe_ungated",
            InstrumentKind::Put,
            "2026-10-20",
            "26000",
            true,
        ),
    );
    obs.contracts.insert(
        "NSE_FO|ce_monthly".into(),
        contract(
            "NSE_FO|ce_monthly",
            InstrumentKind::Call,
            "2026-10-20",
            "26100",
            false,
        ),
    );
    let mut wrong_underlying = contract(
        "NSE_FO|ce_banknifty",
        InstrumentKind::Call,
        "2026-10-20",
        "26200",
        true,
    );
    wrong_underlying.underlying_symbol = "BANKNIFTY".into();
    obs.contracts
        .insert(wrong_underlying.key.clone(), wrong_underlying);
    obs.contracts.insert(
        "NSE_FO|ce_stale".into(),
        contract(
            "NSE_FO|ce_stale",
            InstrumentKind::Call,
            "2026-10-20",
            "26300",
            true,
        ),
    );
    obs.contracts.insert(
        "NSE_FO|ce_untradable".into(),
        contract(
            "NSE_FO|ce_untradable",
            InstrumentKind::Call,
            "2026-10-20",
            "26400",
            true,
        ),
    );
    obs.contracts.insert(
        "NSE_FO|ce_expensive".into(),
        contract(
            "NSE_FO|ce_expensive",
            InstrumentKind::Call,
            "2026-10-20",
            "26500",
            true,
        ),
    );
    obs.contracts.insert(
        "NSE_FO|ce_expiry_day".into(),
        contract(
            "NSE_FO|ce_expiry_day",
            InstrumentKind::Call,
            "2026-10-16",
            "26000",
            true,
        ),
    );

    obs.gate.candidates.extend([
        candidate("NSE_FO|ce_monthly", "50", 0, at, true),
        candidate("NSE_FO|ce_banknifty", "50", 0, at, true),
        candidate("NSE_FO|ce_stale", "50", 2_001, at, true),
        candidate("NSE_FO|ce_untradable", "50", 0, at, false),
        candidate("NSE_FO|ce_expensive", "77", 0, at, true),
        candidate("NSE_FO|ce_expiry_day", "50", 0, at, true),
    ]);
    obs.exits.insert(
        "NSE_FO|fixture".into(),
        Some(vec![exit_quote("55", 65, at + HOLD_MS)]),
    );

    // Add a second observation with missing spot to verify pre-ranking accounting.
    let missing_spot = |verdict| Opportunity {
        at: at + 30_000,
        gate: GateObservation {
            spot: None,
            candidates: vec![candidate("NSE_FO|fixture", "50", 0, at + 30_000, true)],
            input: json!({}),
            verdict,
        },
        contracts: [(
            "NSE_FO|fixture".into(),
            contract(
                "NSE_FO|fixture",
                InstrumentKind::Call,
                "2026-10-20",
                "26000",
                true,
            ),
        )]
        .into(),
        exits: BTreeMap::new(),
    };
    cohort
        .observations
        .push(missing_spot(Some(json!({"escalate": false}))));

    let mandate = MandateSpec::nifty_weekly();
    let with_verdict = assess_cohorts(&policy, &mandate, &[cohort])?;

    // Clearing gate verdicts must not change pre-ranking eligibility or coverage.
    let mut clean_no_verdict = fixture("50", 0, "2026-10-20").1;
    clean_no_verdict.observations[0].contracts = with_verdict_contracts_fixture();
    clean_no_verdict.observations[0].gate.candidates = vec![
        candidate("NSE_FO|fixture", "50", 0, at, true),
        candidate("NSE_FO|ce_monthly", "50", 0, at, true),
        candidate("NSE_FO|ce_banknifty", "50", 0, at, true),
        candidate("NSE_FO|ce_stale", "50", 2_001, at, true),
        candidate("NSE_FO|ce_untradable", "50", 0, at, false),
        candidate("NSE_FO|ce_expensive", "77", 0, at, true),
        candidate("NSE_FO|ce_expiry_day", "50", 0, at, true),
    ];
    clean_no_verdict.observations[0].gate.verdict = None;
    clean_no_verdict.observations[0].exits.insert(
        "NSE_FO|fixture".into(),
        Some(vec![exit_quote("55", 65, at + HOLD_MS)]),
    );
    clean_no_verdict.observations.push(missing_spot(None));
    let without_verdict = assess_cohorts(&policy, &mandate, &[clean_no_verdict])?;
    assert_eq!(with_verdict, without_verdict);

    assert!(!with_verdict.execution_authorized);
    assert_eq!(with_verdict.sessions.len(), 1);
    let sess = &with_verdict.sessions[0];
    assert_eq!(sess.session, session);
    assert_eq!(sess.status, "partial");
    assert_eq!(sess.observations_missing_spot, 1);
    assert_eq!(sess.master_without_gate_candidate, 1);
    assert!(sess.gate_only_capture);
    assert!(with_verdict.totals.shadow_collection_required);

    let cov_a = &with_verdict.expiries[&expiry_a];
    assert_eq!(cov_a.sessions, 1);
    assert_eq!(cov_a.observations, 2);
    assert_eq!(cov_a.master_contract_observations, 8);
    assert_eq!(cov_a.gate_candidate_observations, 7);
    assert_eq!(cov_a.eligible_observations, 1);
    assert_eq!(cov_a.exit_covered_observations, 1);
    assert_eq!(cov_a.unresolved_exit_observations, 0);
    assert_eq!(cov_a.ineligible_reasons["not_in_gate_candidates"], 1);
    assert_eq!(cov_a.ineligible_reasons["option_contract_not_weekly"], 1);
    assert_eq!(cov_a.ineligible_reasons["option_underlying_mismatch"], 1);
    assert_eq!(cov_a.ineligible_reasons["stale_quote"], 1);
    assert_eq!(cov_a.ineligible_reasons["candidate_untradable"], 1);
    assert_eq!(cov_a.ineligible_reasons["sleeve_cash_insufficient"], 1);
    assert_eq!(cov_a.ineligible_reasons["spot_missing"], 1);

    let cov_b = &with_verdict.expiries[&expiry_b];
    assert_eq!(cov_b.eligible_observations, 0);
    assert_eq!(cov_b.ineligible_reasons["option_expiry_hold"], 1);
    Ok(())
}

fn with_verdict_contracts_fixture() -> BTreeMap<String, OptionContract> {
    let mut wrong_underlying = contract(
        "NSE_FO|ce_banknifty",
        InstrumentKind::Call,
        "2026-10-20",
        "26200",
        true,
    );
    wrong_underlying.underlying_symbol = "BANKNIFTY".into();
    [
        contract(
            "NSE_FO|fixture",
            InstrumentKind::Call,
            "2026-10-20",
            "26000",
            true,
        ),
        contract(
            "NSE_FO|pe_ungated",
            InstrumentKind::Put,
            "2026-10-20",
            "26000",
            true,
        ),
        contract(
            "NSE_FO|ce_monthly",
            InstrumentKind::Call,
            "2026-10-20",
            "26100",
            false,
        ),
        wrong_underlying,
        contract(
            "NSE_FO|ce_stale",
            InstrumentKind::Call,
            "2026-10-20",
            "26300",
            true,
        ),
        contract(
            "NSE_FO|ce_untradable",
            InstrumentKind::Call,
            "2026-10-20",
            "26400",
            true,
        ),
        contract(
            "NSE_FO|ce_expensive",
            InstrumentKind::Call,
            "2026-10-20",
            "26500",
            true,
        ),
        contract(
            "NSE_FO|ce_expiry_day",
            InstrumentKind::Call,
            "2026-10-16",
            "26000",
            true,
        ),
    ]
    .into_iter()
    .map(|c| (c.key.clone(), c))
    .collect()
}

#[test]
fn eligibility_coverage_classifies_exit_gaps_and_aggregates_sessions() -> Result<()> {
    use coverage::{MandateSpec, assess_cohorts};
    use nivra_store::market_archive::options::{OptionObservation, OptionPoll};
    let (policy, mut s1) = fixture("50", 0, "2026-10-20");
    let at1 = s1.observations[0].at;
    let price = |value: &str| Price::parse(value).unwrap();
    let quote = |bid: &str, bid_units: u64, source: i64, receipt: i64| Quote {
        bid: price(bid),
        ask: price("55.05"),
        bid_units,
        deeper_bids: Vec::new(),
        ask_units: 65,
        source,
        receipt,
    };

    let obs1 = &mut s1.observations[0];
    for (key, strike) in [
        ("NSE_FO|missing_exit", "26100"),
        ("NSE_FO|stale_exit", "26200"),
        ("NSE_FO|short_window", "26300"),
        ("NSE_FO|partial_depth", "26400"),
        ("NSE_FO|zero_depth", "26500"),
    ] {
        obs1.contracts.insert(
            key.into(),
            contract(key, InstrumentKind::Call, "2026-10-20", strike, true),
        );
        obs1.gate
            .candidates
            .push(candidate(key, "50", 0, at1, true));
    }
    obs1.exits = [
        // Stop hit (bid 40 <= 0.8 * 50) before HOLD_MS counts as covered.
        (
            "NSE_FO|fixture".into(),
            Some(vec![quote("40", 65, at1 + 2_000, at1 + 2_000)]),
        ),
        ("NSE_FO|missing_exit".into(), None),
        (
            "NSE_FO|stale_exit".into(),
            Some(vec![quote("55", 65, at1 + HOLD_MS - 2_001, at1 + HOLD_MS)]),
        ),
        (
            "NSE_FO|short_window".into(),
            Some(vec![quote("55", 65, at1 + 2_000, at1 + 2_000)]),
        ),
        (
            "NSE_FO|partial_depth".into(),
            Some(vec![quote("55", 64, at1 + HOLD_MS, at1 + HOLD_MS)]),
        ),
        (
            "NSE_FO|zero_depth".into(),
            Some(vec![quote("55", 0, at1 + HOLD_MS, at1 + HOLD_MS)]),
        ),
    ]
    .into();

    let (_, mut s2) = fixture("50", 0, "2026-10-20");
    let session2 = NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
    let at2 = nivra_store::market_archive::ist_midnight(session2) + 10 * 3_600_000;
    s2.session = session2;
    s2.observations[0].at = at2;
    s2.observations[0].gate.spot.as_mut().unwrap().source_ms = at2;
    s2.observations[0].gate.spot.as_mut().unwrap().receipt_ms = at2;
    s2.observations[0].gate.candidates[0].quote.source = at2;
    s2.observations[0].gate.candidates[0].quote.receipt = at2;
    s2.observations[0].exits.insert(
        "NSE_FO|fixture".into(),
        Some(vec![quote("55", 65, at2 + HOLD_MS, at2 + HOLD_MS)]),
    );

    let mandate = MandateSpec::nifty_weekly();
    let ready = assess_cohorts(&policy, &mandate, std::slice::from_ref(&s2))?;
    assert!(!ready.totals.shadow_collection_required);
    s2.observations[0].gate.spot.as_mut().unwrap().source_ms = at2 - 2_001;
    let stale = assess_cohorts(&policy, &mandate, std::slice::from_ref(&s2))?;
    assert_eq!(stale.sessions[0].observations_stale_spot, 1);
    assert_eq!(stale.totals.eligible_observations, 0);
    s2.observations[0].gate.spot.as_mut().unwrap().source_ms = at2;
    let report = assess_cohorts(&policy, &mandate, &[s1, s2])?;
    assert_eq!(report.sessions.len(), 2);
    assert_eq!(report.sessions[0].status, "partial");
    assert_eq!(report.sessions[1].status, "ready");
    assert_eq!(report.totals.sessions, 2);
    assert_eq!(report.totals.sessions_with_exit_coverage, 2);
    assert_eq!(report.totals.eligible_observations, 7);
    assert_eq!(report.totals.exit_covered_observations, 2);
    assert_eq!(report.totals.unresolved_exit_observations, 5);
    assert!(!report.totals.gate_only_capture);
    assert!(report.totals.shadow_collection_required);

    let expiry = ExchangeDate::parse("2026-10-20")?;
    let cov = &report.expiries[&expiry];
    assert_eq!(cov.sessions, 2);
    assert_eq!(cov.exit_gap_reasons["exit_tape_missing"], 1);
    assert_eq!(cov.exit_gap_reasons["stale_exit_quote"], 1);
    assert_eq!(cov.exit_gap_reasons["exit_window_incomplete"], 1);
    assert_eq!(cov.exit_gap_reasons["exit_depth_partial"], 1);
    assert_eq!(cov.exit_gap_reasons["exit_depth_zero"], 1);

    // Verify archive-window helper parity across poll continuity and gaps.
    let poll = |t, key: &str, q: Option<Quote>| {
        (
            t,
            OptionPoll {
                requested_ms: t - 10,
                spot: None,
                rows: vec![OptionObservation {
                    instrument_key: key.into(),
                    source_ms: q.as_ref().map(|x| x.source),
                    bid: q.as_ref().map(|x| (x.bid, x.bid_units)),
                    ask: q.as_ref().map(|x| (x.ask, x.ask_units)),
                    ltp: None,
                    oi: None,
                    quote: q,
                    gap: None,
                }],
            },
        )
    };
    let good_window = vec![
        poll(
            at1 + 4_000,
            "NSE_FO|fixture",
            Some(quote("52", 65, at1 + 4_000, at1 + 4_000)),
        ),
        poll(
            at1 + 8_000,
            "NSE_FO|fixture",
            Some(quote("53", 65, at1 + 8_000, at1 + 8_000)),
        ),
        poll(
            at1 + HOLD_MS,
            "NSE_FO|fixture",
            Some(quote("55", 65, at1 + HOLD_MS, at1 + HOLD_MS)),
        ),
    ];
    assert!(complete_exit_polls(&good_window, at1, HOLD_MS, MAX_POLL_GAP_MS).is_some());
    let gapped_window = vec![
        poll(
            at1 + 4_001,
            "NSE_FO|fixture",
            Some(quote("52", 65, at1 + 4_001, at1 + 4_001)),
        ),
        poll(
            at1 + HOLD_MS,
            "NSE_FO|fixture",
            Some(quote("55", 65, at1 + HOLD_MS, at1 + HOLD_MS)),
        ),
    ];
    assert!(complete_exit_polls(&gapped_window, at1, HOLD_MS, MAX_POLL_GAP_MS).is_none());
    assert_eq!(
        coverage::evaluate_exit_coverage(
            &coverage::ExitSource::Window {
                window: None,
                at: at1
            },
            at1,
            "NSE_FO|fixture",
            price("40"),
            65,
        ),
        coverage::ExitCheck::Gap("exit_archive_gap_or_overflow")
    );
    assert_eq!(
        coverage::evaluate_exit_coverage(
            &coverage::ExitSource::Window {
                window: Some(&good_window),
                at: at1
            },
            at1,
            "NSE_FO|fixture",
            price("40"),
            65,
        ),
        coverage::ExitCheck::Covered
    );
    assert_eq!(
        coverage::evaluate_exit_coverage(
            &coverage::ExitSource::Window {
                window: Some(&good_window),
                at: at1
            },
            at1,
            "NSE_FO|missing",
            price("40"),
            65,
        ),
        coverage::ExitCheck::Gap("exit_quote_missing")
    );
    let mismatched_receipt = vec![
        poll(
            at1 + 4_000,
            "NSE_FO|fixture",
            Some(quote("52", 65, at1 + 3_999, at1 + 3_999)),
        ),
        poll(
            at1 + 8_000,
            "NSE_FO|fixture",
            Some(quote("53", 65, at1 + 8_000, at1 + 8_000)),
        ),
        poll(
            at1 + HOLD_MS,
            "NSE_FO|fixture",
            Some(quote("55", 65, at1 + HOLD_MS, at1 + HOLD_MS)),
        ),
    ];
    assert_eq!(
        coverage::evaluate_exit_coverage(
            &coverage::ExitSource::Window {
                window: Some(&mismatched_receipt),
                at: at1
            },
            at1,
            "NSE_FO|fixture",
            price("40"),
            65,
        ),
        coverage::ExitCheck::Gap("exit_quote_receipt_mismatch")
    );

    // Invalid mandate or zero capital must fail closed.
    let mut bad_mandate = mandate.clone();
    bad_mandate.underlying_key = "NSE_EQ|RELIANCE".into();
    assert_eq!(
        assess_cohorts(&policy, &bad_mandate, &[])
            .unwrap_err()
            .to_string(),
        "option_mandate_invalid"
    );
    Ok(())
}
