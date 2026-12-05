use super::coverage::MandateSpec;
use super::session::{ABI, PinnedRuleConfig, SessionPolicy, replay_tapes};
use super::{Policy, Result};
use chrono::NaiveDate;
use nivra_core::{
    execution::{BidLevel, Quote},
    finance::{Amount, CostStack, Price},
    market::{InstrumentKind, OptionContract},
    sleeve::SizingPolicy,
    time::{ExchangeDate, ist_midnight_ms},
};
use nivra_store::market_archive::options::{
    ContractMaster, GateCandidate, GateObservation, OptionEvidence, OptionGap, OptionObservation,
    OptionPoll, OptionSessionTape, OptionSpot, OptionTapeBounds, OptionTapeEvent,
};
use serde_json::json;

fn price(value: &str) -> Price {
    Price::parse(value).unwrap()
}

fn fo_costs() -> CostStack {
    serde_json::from_value(json!({
        "brokerage_per_order": "20",
        "brokerage_bps": "0",
        "exchange_bps": "0",
        "sebi_bps": "0",
        "stamp_duty_buy_bps": "0",
        "gst_bps": "0",
        "dp_charge_per_sell": "0",
        "stt": {
            "option": {
                "delivery_buy_bps": "0",
                "delivery_sell_bps": "0",
                "intraday_sell_bps": "0"
            }
        },
        "stt_rounding": "exact",
        "slippage_bps": "0",
        "rounding_increment": "0.05"
    }))
    .unwrap()
}

fn session_policy(capital: i64) -> SessionPolicy {
    SessionPolicy {
        replay: Policy {
            fees: fo_costs(),
            sizing: SizingPolicy {
                risk_per_trade_bps: 5_000,
                max_position_bps: 10_000,
                max_positions: 1,
                min_order_rupees: Amount::from_integer(200),
            },
            capital: Amount::from_integer(capital),
            session_start_minute: 555,
            session_end_minute: 930,
        },
        mandate: MandateSpec {
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            require_weekly: true,
        },
        expiry_cutoff_minute: 900,
    }
}

fn contract(key: &str, option: InstrumentKind, expiry: &str, strike: &str) -> OptionContract {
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
        weekly: true,
    }
}

fn spot_at(value: &str, at: i64) -> OptionSpot {
    OptionSpot {
        key: "NSE_INDEX|Nifty 50".into(),
        price: price(value),
        source_ms: at,
        receipt_ms: at,
    }
}

fn quote_at(
    bid: &str,
    ask: &str,
    bid_units: u64,
    ask_units: u64,
    source: i64,
    receipt: i64,
) -> Quote {
    Quote {
        bid: price(bid),
        ask: price(ask),
        bid_units,
        deeper_bids: Vec::new(),
        ask_units,
        source,
        receipt,
    }
}

fn obs(key: &str, quote: Option<Quote>, gap: Option<&str>) -> OptionObservation {
    OptionObservation {
        instrument_key: key.into(),
        source_ms: quote.as_ref().map(|q| q.source),
        bid: quote.as_ref().map(|q| (q.bid, q.bid_units)),
        ask: quote.as_ref().map(|q| (q.ask, q.ask_units)),
        ltp: quote.as_ref().map(|q| q.bid),
        oi: Some(10_000),
        quote,
        gap: gap.map(str::to_owned),
    }
}

#[test]
fn session_replay_compares_pinned_rule_frozen_gate_and_cash_across_contract_rebuild_partial_exit_and_settlement()
-> Result<()> {
    let s1 = NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
    let s2 = NaiveDate::from_ymd_opt(2026, 10, 20).unwrap();
    let t1 = ist_midnight_ms(s1) + 10 * 3_600_000;
    let t2 = ist_midnight_ms(s2) + 10 * 3_600_000;

    let c26000_ce = contract(
        "NSE_FO|26000CE",
        InstrumentKind::Call,
        "2026-10-20",
        "26000",
    );
    let c26000_pe = contract("NSE_FO|26000PE", InstrumentKind::Put, "2026-10-20", "26000");
    let c26100_ce = contract(
        "NSE_FO|26100CE",
        InstrumentKind::Call,
        "2026-10-20",
        "26100",
    );
    let c26300_ce = contract(
        "NSE_FO|26300CE",
        InstrumentKind::Call,
        "2026-10-20",
        "26300",
    );

    // Session 1 events:
    // 1. Master loads 26000CE/PE + 26100CE.
    // 2. Poll at t1 enters 2 lots of ATM 26000CE @ 50.00 (cost = 130*50 + 20 = 6520).
    // 3. Duplicate Poll at t1+4s is blocked (cannot open second position).
    // 4. Gate at t1+6s enters 2 lots of 26100CE @ 30.00 (cost = 130*30 + 20 = 3920); duplicate Gate at t1+8s blocked.
    // 5. Master rebuilds shortlist at t1+20s dropping 26000CE & 26100CE!
    // 6. Held at t1+30s hits stop on 26000CE with thin book (1 lot @ 39.00, 1 lot remaining) and closes 26100CE @ 24.00 (2 lots).
    // 7. Poll at t1+32s has missing spot + silent 26000CE.
    // 8. Held at t1+35s finishes remaining 1 lot of 26000CE @ 41.00 (latched stop, above stop price!).
    // 9. Poll at t1+120s (past 60s cooldown) opens 1 lot of 26300CE @ 50.00 (bid_units=65, ask_units=65) which carries overnight to expiry day s2!
    let mut s1_events = Vec::new();
    let mut id = 1_i64;
    let mut push1 = |at_ms: i64, evidence: OptionEvidence| {
        let cur = id;
        id += 1;
        OptionTapeEvent {
            id: cur,
            session: s1,
            at_ms,
            evidence,
        }
    };

    s1_events.push(push1(
        t1 - 5_000,
        OptionEvidence::Master(ContractMaster {
            contracts: vec![c26000_ce.clone(), c26000_pe, c26100_ce.clone()],
            spot: spot_at("26000", t1 - 5_000),
            contract_sha256: "a".repeat(64),
            bod_sha256: "b".repeat(64),
        }),
    ));
    let q_26000_entry = quote_at("49.90", "50.00", 130, 130, t1, t1);
    let q_26100_entry = quote_at("29.90", "30.00", 130, 130, t1, t1);
    s1_events.push(push1(
        t1,
        OptionEvidence::Poll(OptionPoll {
            requested_ms: t1 - 10,
            spot: Some(spot_at("26000", t1)),
            rows: vec![
                obs("NSE_FO|26000CE", Some(q_26000_entry.clone()), None),
                obs("NSE_FO|26100CE", Some(q_26100_entry.clone()), None),
            ],
        }),
    ));
    s1_events.push(push1(
        t1 + 4_000,
        OptionEvidence::Poll(OptionPoll {
            requested_ms: t1 + 3_990,
            spot: Some(spot_at("26000", t1 + 4_000)),
            rows: vec![
                obs(
                    "NSE_FO|26000CE",
                    Some(quote_at("49.90", "50.00", 130, 130, t1 + 4_000, t1 + 4_000)),
                    None,
                ),
                obs("NSE_FO|26100CE", Some(q_26100_entry), None),
            ],
        }),
    ));
    let q_gate_entry = quote_at("29.90", "30.00", 130, 130, t1 + 6_000, t1 + 6_000);
    s1_events.push(push1(
        t1 + 6_000,
        OptionEvidence::Gate(GateObservation {
            spot: Some(spot_at("26000", t1 + 6_000)),
            candidates: vec![GateCandidate {
                instrument_key: "NSE_FO|26100CE".into(),
                quote: q_gate_entry,
                offset: 1,
                spread_ticks: 2,
                depth_lots: 2,
                round_trip_cost_bps: 10.0,
                tradable: true,
            }],
            input: json!({}),
            verdict: Some(json!({
                "escalate": true,
                "prospects": [{"instrument_key": "NSE_FO|26100CE"}]
            })),
        }),
    ));
    s1_events.push(push1(
        t1 + 8_000,
        OptionEvidence::Gate(GateObservation {
            spot: Some(spot_at("26000", t1 + 8_000)),
            candidates: vec![GateCandidate {
                instrument_key: "NSE_FO|26100CE".into(),
                quote: quote_at("29.90", "30.00", 130, 130, t1 + 8_000, t1 + 8_000),
                offset: 1,
                spread_ticks: 2,
                depth_lots: 2,
                round_trip_cost_bps: 10.0,
                tradable: true,
            }],
            input: json!({}),
            verdict: Some(json!({
                "escalate": true,
                "prospects": [{"instrument_key": "NSE_FO|26100CE"}]
            })),
        }),
    ));
    // Shortlist rebuild drops 26000CE and 26100CE; held contracts still carry and exit!
    s1_events.push(push1(
        t1 + 20_000,
        OptionEvidence::Master(ContractMaster {
            contracts: vec![c26300_ce.clone()],
            spot: spot_at("26300", t1 + 20_000),
            contract_sha256: "c".repeat(64),
            bod_sha256: "d".repeat(64),
        }),
    ));
    s1_events.push(push1(
        t1 + 30_000,
        OptionEvidence::Held(OptionPoll {
            requested_ms: t1 + 29_990,
            spot: None,
            rows: vec![
                // Stop triggered (39 <= 40), thin book only fills 65 units (1 lot of 2).
                obs(
                    "NSE_FO|26000CE",
                    Some(quote_at("39.00", "39.10", 65, 65, t1 + 30_000, t1 + 30_000)),
                    None,
                ),
                // Gate position hits stop (24 <= 24), fills 130 units across 2 bid levels (sweep!).
                obs(
                    "NSE_FO|26100CE",
                    Some(Quote {
                        bid: price("24.00"),
                        ask: price("24.10"),
                        bid_units: 65,
                        deeper_bids: vec![BidLevel {
                            price: price("23.50"),
                            units: 65,
                        }],
                        ask_units: 130,
                        source: t1 + 30_000,
                        receipt: t1 + 30_000,
                    }),
                    None,
                ),
            ],
        }),
    ));
    // Silent held strike + missing spot poll.
    s1_events.push(push1(
        t1 + 32_000,
        OptionEvidence::Poll(OptionPoll {
            requested_ms: t1 + 31_990,
            spot: None,
            rows: vec![obs(
                "NSE_FO|26000CE",
                None,
                Some("option_depth_unavailable"),
            )],
        }),
    ));
    // Held quote completes remaining 1 lot via latched stop even though bid recovered to 41.00.
    s1_events.push(push1(
        t1 + 35_000,
        OptionEvidence::Held(OptionPoll {
            requested_ms: t1 + 34_990,
            spot: None,
            rows: vec![obs(
                "NSE_FO|26000CE",
                Some(quote_at("41.00", "41.10", 65, 65, t1 + 35_000, t1 + 35_000)),
                None,
            )],
        }),
    ));
    // After 60s cooldown (35s + 60s = 95s), pinned rule enters 1 lot of 26300CE @ 50.00 at t1+120s.
    s1_events.push(push1(
        t1 + 120_000,
        OptionEvidence::Poll(OptionPoll {
            requested_ms: t1 + 119_990,
            spot: Some(spot_at("26300", t1 + 120_000)),
            rows: vec![obs(
                "NSE_FO|26300CE",
                Some(quote_at(
                    "49.90",
                    "50.00",
                    65,
                    65,
                    t1 + 120_000,
                    t1 + 120_000,
                )),
                None,
            )],
        }),
    ));

    // Session 2 (expiry day 2026-10-20):
    // 26300CE is carried across overnight session boundary with NO Master loaded first!
    // Morning Held has no quote (waits before cutoff); after cutoff (15:05) Held still empty (halts);
    // 15:30:05 Poll supplies closing spot 26450 -> settle_expired_option settles intrinsic 150 * 65 - 20 = 9730.
    let s2_cutoff_after = ist_midnight_ms(s2) + 905 * 60_000;
    let s2_close = ist_midnight_ms(s2) + 930 * 60_000 + 5_000;
    let s2_events = vec![
        OptionTapeEvent {
            id: 1,
            session: s2,
            at_ms: t2,
            evidence: OptionEvidence::Held(OptionPoll {
                requested_ms: t2 - 10,
                spot: None,
                rows: vec![obs("NSE_FO|26300CE", None, Some("no_quote_returned"))],
            }),
        },
        OptionTapeEvent {
            id: 2,
            session: s2,
            at_ms: s2_cutoff_after,
            evidence: OptionEvidence::Held(OptionPoll {
                requested_ms: s2_cutoff_after - 10,
                spot: None,
                rows: vec![obs("NSE_FO|26300CE", None, Some("no_quote_returned"))],
            }),
        },
        OptionTapeEvent {
            id: 3,
            session: s2,
            at_ms: s2_close,
            evidence: OptionEvidence::Poll(OptionPoll {
                requested_ms: s2_close - 10,
                spot: Some(spot_at("26450", s2_close)),
                rows: Vec::new(),
            }),
        },
    ];

    let bounds = OptionTapeBounds::default();
    let tape1 = OptionSessionTape::from_events(s1, id - 1, s1_events, bounds)?;
    let tape2 = OptionSessionTape::from_events(s2, 3, s2_events, bounds)?;

    let policy = session_policy(20_000);
    // hold_ms = None so 26300CE carries to expiry day s2 and tests expiry settlement.
    let rule = PinnedRuleConfig {
        hold_ms: None,
        ..PinnedRuleConfig::nifty_weekly_atm_call_v1()
    };
    let report = replay_tapes(&policy, &rule, &[tape1.clone(), tape2.clone()], &|| false)?;
    assert_eq!(report.abi, ABI);
    assert!(!report.execution_authorized);
    assert_eq!(report.sessions.len(), 2);
    assert_eq!(report.sessions[0].master_rebuilds, 2);
    assert_eq!(report.sessions[0].missing_spot_polls, 1);

    // Pinned rule arithmetic check:
    // Trade 1 (26000CE): buy 130 @ 50 (fee 20) => -6520; partial sell 65 @ 39 (fee 20) => +2515;
    //   final sell 65 @ 41 (fee 20) => +2645. Net = -1360.
    // Trade 2 (26300CE): buy 65 @ 50 (fee 20) => -3270; expiry settlement @ 26450 =>
    //   intrinsic 150 * 65 = 9750 - 20 = +9730. Net = +6460.
    // Total pinned_rule net_pnl = -1360 + 6460 = +5100.
    assert!(report.pinned_rule.resolved);
    assert_eq!(report.pinned_rule.buy_fills, 2);
    assert_eq!(report.pinned_rule.sell_fills, 2);
    assert_eq!(report.pinned_rule.partial_exit_fills, 1);
    assert_eq!(report.pinned_rule.closed_trades, 2);
    assert_eq!(report.pinned_rule.settlements, 1);
    assert_eq!(report.pinned_rule.duplicate_signals_refused, 2);
    assert_eq!(report.pinned_rule.silent_held_polls, 4);
    assert_eq!(
        report.pinned_rule.settlement_records[0].intrinsic,
        Amount::from_integer(150)
    );
    assert_eq!(
        report.pinned_rule.net_pnl,
        Some(Amount::from_integer(5_100))
    );
    assert_eq!(report.pinned_rule.equity_sleeve_cash, Amount::ZERO);
    assert_eq!(report.pinned_rule.total_fees, Amount::from_integer(100));

    // Frozen gate arithmetic check:
    // Buy 130 @ 30 (fee 20) => -3920; sweep sell 65 @ 24 + 65 @ 23.50 = 1560 + 1527.50 - 20 = +3067.50.
    // Net = -852.50.
    assert!(report.frozen_gate.resolved);
    assert_eq!(report.frozen_gate.buy_fills, 1);
    assert_eq!(report.frozen_gate.sell_fills, 2);
    assert_eq!(report.frozen_gate.partial_exit_fills, 0);
    assert_eq!(report.frozen_gate.closed_trades, 1);
    assert_eq!(report.frozen_gate.duplicate_signals_refused, 1);
    assert_eq!(report.frozen_gate.net_pnl, Some(Amount::parse("-852.50")?));

    // Cash baseline and paired comparisons.
    assert_eq!(report.cash.net_pnl, Some(Amount::ZERO));
    assert_eq!(
        report.comparison.pinned_vs_cash,
        Some(Amount::from_integer(5_100))
    );
    assert_eq!(
        report.comparison.pinned_vs_frozen_gate,
        Some(Amount::parse("5952.50")?)
    );
    assert_eq!(
        report.comparison.frozen_gate_vs_cash,
        Some(Amount::parse("-852.50")?)
    );
    assert!(report.comparison.incumbent_had_signals);
    assert_eq!(report.comparison.reason, None);

    // Deterministic repeatability.
    let repeated = replay_tapes(&policy, &rule, &[tape1, tape2], &|| false)?;
    assert_eq!(report, repeated);
    Ok(())
}

#[test]
fn session_replay_preserves_unresolved_exits_and_enforces_realistic_decision_latency() -> Result<()>
{
    let s1 = NaiveDate::from_ymd_opt(2026, 10, 19).unwrap();
    let t0 = ist_midnight_ms(s1) + 10 * 3_600_000;
    let c26000_ce = contract(
        "NSE_FO|26000CE",
        InstrumentKind::Call,
        "2026-10-20",
        "26000",
    );

    // Part A: realistic decision_latency_ms = 250 catches superseded quote before decision_at,
    // and decision_latency_ms = 2500 catches stale quote at decision_at.
    let bounds = OptionTapeBounds::default();
    let master = OptionTapeEvent {
        id: 1,
        session: s1,
        at_ms: t0 - 1_000,
        evidence: OptionEvidence::Master(ContractMaster {
            contracts: vec![c26000_ce.clone()],
            spot: spot_at("26000", t0 - 1_000),
            contract_sha256: "a".repeat(64),
            bod_sha256: "b".repeat(64),
        }),
    };
    let poll_t0 = OptionTapeEvent {
        id: 2,
        session: s1,
        at_ms: t0,
        evidence: OptionEvidence::Poll(OptionPoll {
            requested_ms: t0 - 10,
            spot: Some(spot_at("26000", t0)),
            rows: vec![obs(
                "NSE_FO|26000CE",
                Some(quote_at("49.90", "50.00", 65, 65, t0, t0)),
                None,
            )],
        }),
    };
    let poll_supersede = OptionTapeEvent {
        id: 3,
        session: s1,
        at_ms: t0 + 100,
        evidence: OptionEvidence::Poll(OptionPoll {
            requested_ms: t0 + 90,
            spot: Some(spot_at("26000", t0 + 100)),
            rows: vec![obs(
                "NSE_FO|26000CE",
                Some(quote_at("50.90", "51.00", 65, 65, t0 + 100, t0 + 100)),
                None,
            )],
        }),
    };
    let poll_flush = OptionTapeEvent {
        id: 4,
        session: s1,
        at_ms: t0 + 2_000,
        evidence: OptionEvidence::Poll(OptionPoll {
            requested_ms: t0 + 1_990,
            spot: Some(spot_at("26000", t0 + 2_000)),
            rows: vec![obs(
                "NSE_FO|26000CE",
                Some(quote_at("50.90", "51.00", 65, 65, t0 + 2_000, t0 + 2_000)),
                None,
            )],
        }),
    };

    let policy = session_policy(10_000);
    let latency_250 = PinnedRuleConfig {
        decision_latency_ms: 250,
        ..PinnedRuleConfig::nifty_weekly_atm_call_v1()
    };
    let superseded_tape = OptionSessionTape::from_events(
        s1,
        4,
        vec![master.clone(), poll_t0.clone(), poll_supersede, poll_flush],
        bounds,
    )?;
    let superseded_report = replay_tapes(&policy, &latency_250, &[superseded_tape], &|| false)?;
    assert_eq!(
        superseded_report
            .pinned_rule
            .delayed_refusals
            .get("quote_superseded"),
        Some(&1)
    );
    assert_eq!(superseded_report.pinned_rule.entries_opened, 1);

    // Without intermediate quote replacement, a 2500ms latency turns the observed quote stale.
    let latency_2500 = PinnedRuleConfig {
        decision_latency_ms: 2_500,
        ..PinnedRuleConfig::nifty_weekly_atm_call_v1()
    };
    let stale_tape = OptionSessionTape::from_events(
        s1,
        3,
        vec![
            master.clone(),
            poll_t0.clone(),
            OptionTapeEvent {
                id: 3,
                session: s1,
                at_ms: t0 + 3_000,
                evidence: OptionEvidence::Poll(OptionPoll {
                    requested_ms: t0 + 2_990,
                    spot: None,
                    rows: Vec::new(),
                }),
            },
        ],
        bounds,
    )?;
    let stale_report = replay_tapes(&policy, &latency_2500, &[stale_tape], &|| false)?;
    assert_eq!(
        stale_report.pinned_rule.delayed_refusals.get("stale_quote"),
        Some(&1)
    );
    assert_eq!(stale_report.pinned_rule.entries_opened, 0);

    // Part B: unresolved exit (CaptureGap while holding + no exit quote before tape end) must
    // withhold net_pnl and paired differences and preserve the open position in unresolved_exits.
    let unresolved_tape = OptionSessionTape::from_events(
        s1,
        3,
        vec![
            master,
            poll_t0,
            OptionTapeEvent {
                id: 3,
                session: s1,
                at_ms: t0 + 10_000,
                evidence: OptionEvidence::CaptureGap(OptionGap {
                    reason: "option_capture_gap".into(),
                }),
            },
        ],
        bounds,
    )?;
    let unresolved_report = replay_tapes(
        &policy,
        &PinnedRuleConfig::nifty_weekly_atm_call_v1(),
        &[unresolved_tape],
        &|| false,
    )?;
    assert!(!unresolved_report.pinned_rule.resolved);
    assert_eq!(unresolved_report.pinned_rule.net_pnl, None);
    assert_eq!(unresolved_report.pinned_rule.gaps_while_holding, 1);
    assert_eq!(unresolved_report.pinned_rule.unresolved_exits.len(), 1);
    assert_eq!(
        unresolved_report.pinned_rule.unresolved_exits[0].instrument_key,
        "NSE_FO|26000CE"
    );
    assert_eq!(unresolved_report.pinned_rule.unresolved_exits[0].units, 65);
    assert_eq!(
        unresolved_report.pinned_rule.unresolved_exits[0].reason,
        "position_open_at_tape_end"
    );
    assert_eq!(unresolved_report.comparison.pinned_vs_cash, None);
    assert_eq!(unresolved_report.comparison.pinned_vs_frozen_gate, None);
    assert_eq!(
        unresolved_report.comparison.reason,
        Some("unresolved_exits_present")
    );
    Ok(())
}
