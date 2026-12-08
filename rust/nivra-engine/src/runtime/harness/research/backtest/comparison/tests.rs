use super::*;

const SOURCE: &[u8] = include_bytes!("../../../../../../../../fixtures/strategy/strategy.luau");
const MANIFEST: &[u8] = include_bytes!("../../../../../../../../fixtures/strategy/manifest.json");
const EVENTS: &[u8] = include_bytes!("../../../../../../../../fixtures/strategy/events.jsonl");
const PARAMETERS: &[u8] =
    include_bytes!("../../../../../../../../fixtures/strategy/parameters.json");

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn at(day: NaiveDate) -> i64 {
    nivra_core::time::ist_midnight_ms(day)
}

/// A fixture leg. `conviction` and `revised_target` tell two legs apart on
/// the same tape.
fn leg(run_id: &str, conviction: &str, revised_target: &str) -> Leg {
    Leg {
        run_id: run_id.into(),
        source: SOURCE.to_vec(),
        top_n: 20,
        params: serde_json::json!({
            "start_ms": 1795578600000_i64,
            "conviction": conviction,
            "target": "0.50",
            "stop": "0.50",
            "revised_target": revised_target,
            "hold_ms": 600000
        }),
    }
}

fn plan(legs: Vec<Leg>) -> Plan {
    let parameters: replay::Parameters = serde_json::from_slice(PARAMETERS).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(MANIFEST).unwrap();
    Plan {
        legs,
        capital: Amount::from_integer(5000),
        costs: serde_json::from_value(manifest["paper_costs"].clone()).unwrap(),
        sizing: parameters.sizing.clone().unwrap(),
        exit_policy: None,
        risk_policy: None,
        execution: ExecutionSettings::default(),
        policy_sha256: "fixture".into(),
        worker: strategy::WorkerConfig::default(),
        decision_latency_ms: None,
        from_ms: None,
        to_ms: None,
        data: Data {
            session: day("2026-11-25"),
            previous_session: day("2026-11-24"),
            cutoff_ms: 1,
            max_tick_id: Some(i64::MAX),
            max_receipt_id: None,
        },
    }
}

/// The tape's own window, as the frozen plan would measure it.
fn window() -> Window {
    Window {
        from_day: day("2026-11-24"),
        to_day: day("2026-11-25"),
        from_ms: at(day("2026-11-24")),
        to_ms: at(day("2026-11-25")) + 23 * 3_600_000,
    }
}

fn pass_over(plan: &Plan, directory: &std::path::Path) -> Option<Outcomes> {
    pass(
        plan,
        &window(),
        MANIFEST,
        replay::EventSource::journal(EVENTS),
        directory,
        &|| None,
    )
    .unwrap()
    .ok()
}

fn net(outcome: &LegOutcome) -> Amount {
    match outcome {
        LegOutcome::Report { report, .. } => {
            serde_json::from_value(report["summary"]["net_pnl"].clone()).unwrap()
        }
        LegOutcome::Refused(reason) => panic!("leg refused: {reason}"),
    }
}

/// Roadmap milestone 1: a leg's report is the same whether it ran alone or
/// beside its alternatives, so a batch never changes what a leg means.
#[test]
fn a_leg_reports_the_same_alone_and_in_a_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let alone = plan(vec![leg("incumbent", "0.9", "100.40")]);
    let alone = pass_over(&alone, tmp.path()).unwrap();
    let batch = plan(vec![
        leg("incumbent", "0.9", "100.40"),
        leg("fallback:a", "0.5", "100.30"),
        leg("fallback:b", "1.0", "100.45"),
    ]);
    let batch = pass_over(&batch, tmp.path()).unwrap();
    assert_eq!(batch.len(), 3, "the batch reports every leg");
    assert_ne!(
        net(&batch[0].1),
        net(&batch[1].1),
        "the fixture must tell two legs apart"
    );
    let sha = |outcome: &LegOutcome| match outcome {
        LegOutcome::Report { sha256, .. } => sha256.clone(),
        LegOutcome::Refused(reason) => panic!("leg refused: {reason}"),
    };
    assert_eq!(
        sha(&batch[0].1),
        sha(&alone[0].1),
        "the incumbent's report changes when it runs beside its alternatives"
    );
}

/// One pass publishes every leg: a refusal sits beside its siblings'
/// reports, and a stopped pass publishes nothing at all.
#[test]
fn a_pass_publishes_one_batch_or_none() {
    let tmp = tempfile::tempdir().unwrap();
    let mut unsafe_leg = leg("unsafe", "0.9", "100.40");
    unsafe_leg.source =
        b"local socket = require('socket')\nfunction on_observation(obs) return {} end".to_vec();
    let outcomes = pass_over(
        &plan(vec![leg("incumbent", "0.9", "100.40"), unsafe_leg]),
        tmp.path(),
    )
    .unwrap();
    assert!(
        matches!(&outcomes[0].1, LegOutcome::Report { .. }),
        "a sibling's refusal must not cost the incumbent its report"
    );
    match &outcomes[1].1 {
        LegOutcome::Refused(reason) => assert!(reason.starts_with("strategy_review_unsafe")),
        LegOutcome::Report { .. } => panic!("an unsafe source produced a report"),
    }
    // A pass the caller stops answers with no batch: a comparison never
    // decides on partial evidence.
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let stop = || {
        (asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 8)
            .then_some("strategy_replay_wall_budget")
    };
    let halted = pass(
        &plan(vec![leg("incumbent", "0.9", "100.40")]),
        &window(),
        MANIFEST,
        replay::EventSource::journal(EVENTS),
        tmp.path(),
        &stop,
    )
    .unwrap();
    assert!(matches!(halted, Err("strategy_replay_wall_budget")));
}

/// A report a comparison can compare, as a leg over the fixture tape would
/// produce: it ended flat with `net`, or holds ten units marked at 101.
fn report(net: &str, holding: bool) -> Value {
    let ending = |less: i64| {
        Amount::from_integer(5000 - less)
            .checked_add(Amount::parse(net).unwrap())
            .unwrap()
    };
    serde_json::json!({
        "capital": "5000",
        "open_positions": if holding {
            serde_json::json!({"NSE_EQ|A": {"units": 10, "mark": "101"}})
        } else {
            serde_json::json!({})
        },
        "manifest_sha256": "a".repeat(64),
        "events_sha256": "b".repeat(64),
        "strategy_failures": {},
        "summary": {
            "net_pnl": net,
            "ending_cash": if holding { ending(1000) } else { ending(0) },
            "open_positions": if holding { 1 } else { 0 },
            "unmarked_positions": if holding { vec!["NSE_EQ|A"] } else { vec![] },
        },
        "tape": {"dates": ["2026-11-24", "2026-11-25"], "events": 120, "strategy_calls": 9,
            "first_at_ms":1,"last_at_ms":20,"observation_coverage":{"calls_with_fresh_quote":8}},
    })
}

fn reported(net: &str) -> LegOutcome {
    LegOutcome::Report {
        sha256: digest(net.as_bytes()),
        report: report(net, false),
    }
}

/// Only a complete, comparable batch can name a challenger: a tie, a
/// malformed summary, zero evidence, a shared window the legs disagree on or a
/// missing leg all keep the incumbent.
#[test]
fn only_comparable_evidence_names_a_challenger() {
    let plan = plan(vec![
        leg("incumbent", "0.9", "100.40"),
        leg("fallback:better", "0.5", "100.30"),
    ]);
    let batch = |held: LegOutcome, rival: LegOutcome| {
        retention(
            &plan,
            &[
                ("incumbent".into(), held),
                ("fallback:better".into(), rival),
            ],
        )
    };
    // A challenger ahead on after-cost net is named, and the incumbent
    // still runs until the lane selects.
    let ahead = batch(reported("-4.27"), reported("2.49"));
    assert_eq!(ahead.challenger.as_deref(), Some("fallback:better"));
    assert_eq!(ahead.keep, "incumbent");
    assert_eq!(ahead.reason, "challenger_ahead");
    // A tie keeps the incumbent: the book does not flip between equals.
    let tied = batch(reported("2.49"), reported("2.49"));
    assert_eq!(tied.challenger, None);
    assert_eq!(tied.reason, "incumbent_best");
    // One refused leg is missing evidence, not support for a challenger.
    let refused = batch(
        reported("-4.27"),
        LegOutcome::Refused("strategy_replay_wall_budget".into()),
    );
    assert_eq!(refused.challenger, None);
    assert_eq!(refused.reason, "comparison_incomplete");
    // A summary without a net, or under the wrong type, is not a zero.
    let malformed = batch(
        reported("-4.27"),
        LegOutcome::Report {
            sha256: digest(b"x"),
            report: serde_json::json!({"summary":{"net_pnl":"not money"},"tape":{"events":1,"strategy_calls":1}}),
        },
    );
    assert_eq!(malformed.reason, "comparison_summary_malformed");
    assert_eq!(malformed.challenger, None);
    // A leg that made no strategy call produced no evidence at all.
    let empty = batch(
        reported("-4.27"),
        LegOutcome::Report {
            sha256: digest(b"y"),
            report: serde_json::json!({"manifest_sha256":"a".repeat(64),
                "capital":"5000","open_positions":{},
                "summary":{"net_pnl":"2.49","ending_cash":"5002.49"},
                "tape":{"dates":["2026-11-24"],"events":0,"strategy_calls":0}}),
        },
    );
    assert_eq!(empty.reason, "comparison_zero_evidence");
    // A leg that still holds a position is valued with it: -5 in cash and fees
    // plus ten units bought at 100 and marked at 101 is +5 in all.
    let holding = |net: &str| LegOutcome::Report {
        sha256: digest(b"z"),
        report: report(net, true),
    };
    let ahead = batch(reported("2.49"), holding("-5"));
    assert_eq!(ahead.challenger.as_deref(), Some("fallback:better"));
    let behind = batch(reported("5.01"), holding("-5"));
    assert_eq!(behind.reason, "incumbent_best");
    // The legs must have read the same window to be compared at all.
    let mut other = report("2.49", false);
    other["tape"]["dates"] = serde_json::json!(["2026-11-24"]);
    let mismatched = batch(
        reported("-4.27"),
        LegOutcome::Report {
            sha256: digest(b"w"),
            report: other,
        },
    );
    assert_eq!(mismatched.reason, "comparison_window_mismatch");
    // A comparison that produced no batch at all reads the same way.
    let delayed = retention(&plan, &[]);
    assert_eq!(delayed.keep, "incumbent");
    assert_eq!(delayed.reason, "comparison_incomplete");
    assert_eq!(delayed.challenger, None);
}

/// A date qualification sealed is sealed for every caller: the other
/// caller's arguments cannot reach it, and a clear window still passes.
#[test]
fn a_sealed_date_is_refused_whichever_caller_asks() {
    let sealed = day("2026-11-25");
    let protection = Protection {
        reserved: vec![(sealed, sealed)],
        spent: vec![day("2026-11-20")],
    };
    let named = |from: Option<i64>, to: Option<i64>| protection.refuses_named(from, to);
    // Both endpoints are checked, not the first one present.
    assert_eq!(named(Some(at(sealed)), Some(at(sealed))), Some(SEALED));
    assert_eq!(
        named(Some(at(day("2026-11-24"))), Some(at(sealed))),
        Some(SEALED)
    );
    assert_eq!(named(Some(at(day("2026-11-20"))), None), Some(SEALED));
    assert_eq!(named(Some(at(day("2026-11-24"))), None), None);
    // The active session is refused before anything is read, while a sealed
    // previous_session alone does not block a clear active session (the tape
    // read clips to `session`).
    let mut held = plan(vec![leg("incumbent", "0.9", "100.40")]);
    assert_eq!(protection.refuses_sessions(held.data), Some(SEALED));
    held.data.session = day("2026-11-26");
    held.data.previous_session = sealed;
    assert_eq!(protection.refuses_sessions(held.data), None);
    held.data.session = day("2026-11-27");
    held.data.previous_session = day("2026-11-26");
    assert_eq!(protection.refuses_sessions(held.data), None);
    // The measured window is refused when it covers a sealed day.
    let cover = Window {
        from_day: day("2026-11-20"),
        to_day: day("2026-11-20"),
        from_ms: at(day("2026-11-20")),
        to_ms: at(day("2026-11-20")) + 23 * 3_600_000,
    };
    assert_eq!(protection.refuses_cover(&cover), Some(SEALED));
    let later = Window {
        from_day: day("2026-11-27"),
        to_day: day("2026-11-27"),
        from_ms: at(day("2026-11-27")),
        to_ms: at(day("2026-11-27")) + 23 * 3_600_000,
    };
    assert_eq!(protection.refuses_cover(&later), None);
}
