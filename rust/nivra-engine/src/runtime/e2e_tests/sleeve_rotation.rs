use super::*;
use crate::runtime::{
    controller_events::{Event as ControllerEvent, Inbox},
    decision_journal::StrategySessionResult,
    harness::research::backtest::comparison::{self, Data, LegOutcome, Plan},
    planner::{PlannerConfig, StrategyExecution},
    strategy_library::{
        Control, ControlRecord, Library,
        acceptance::Thresholds,
        choice::{self, ChoicePolicy},
        options,
    },
    strategy_rotation::{
        self, Book, COMPARISON_UNAVAILABLE_FALLBACK, Evidence, Proposer, Step,
        selection::{Decision, SelectionRecord},
    },
    wide::controller::choice_watch::ChoiceWatch,
};
use chrono::NaiveDate;
use nivra_core::{book::SleeveId, execution::ExitPolicy, finance::Amount};
use serde_json::{Value, json};
use std::time::Duration;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

#[test]
fn e2e_library_lock_and_choice_watch_cover_cash_and_options() {
    let dir = tempfile::tempdir().unwrap();
    let lib_dir = dir.path().join("strategy-library");
    let inbox = Inbox::new();
    let _watcher = ChoiceWatch::start(&lib_dir, inbox.notify()).unwrap();

    let library = Library::at(lib_dir.clone());
    library
        .select_by_lane(None, &ChoicePolicy::default(), "e2e", None, 1)
        .unwrap();
    assert!(
        inbox
            .wait(Duration::from_secs(1))
            .contains(ControllerEvent::Choice)
    );
    assert!(lib_dir.join("library.lock").is_file());

    library
        .append(ControlRecord {
            at_ms: 2,
            control: Control::Unpin {
                sleeve: SleeveId::CashIntraday,
            },
        })
        .unwrap();
    assert!(
        inbox
            .wait(Duration::from_secs(1))
            .contains(ControllerEvent::Choice)
    );

    crate::runtime::strategy_library::write_new(
        &lib_dir.join(options::ENTRIES),
        &format!("{}.json", "a".repeat(64)),
        b"{}",
    )
    .unwrap();
    assert!(
        inbox
            .wait(Duration::from_secs(1))
            .contains(ControllerEvent::Choice)
    );

    // A lane choice binds to the execution settings only: editing acceptance
    // or autoresearch keeps the options choice; an exit policy edit drops it
    // back to the first configured fallback.
    let cfg = |exit_policy| PlannerConfig {
        strategy_execution: Some(StrategyExecution {
            enabled: true,
            options_fallback: vec![
                "nifty_option_orb_vwap".into(),
                "nifty_option_momentum_pullback".into(),
            ],
            ..Default::default()
        }),
        exit_policy,
        ..Default::default()
    };
    let running = |cfg: &PlannerConfig| {
        choice::choose(&library, &cfg.sleeve_policy(SleeveId::Options).unwrap())
            .unwrap()
            .running
            .map(|running| running.run_id())
    };
    let chosen = "fallback:nifty_option_momentum_pullback";
    library
        .select_by_lane(
            Some(chosen),
            &cfg(None).sleeve_policy(SleeveId::Options).unwrap(),
            "e2e",
            None,
            3,
        )
        .unwrap();
    assert_eq!(running(&cfg(None)).as_deref(), Some(chosen));
    let research_edit = PlannerConfig {
        strategy_acceptance: Some(Thresholds {
            min_trades: 99,
            ..Default::default()
        }),
        autoresearch: Some(Default::default()),
        ..cfg(None)
    };
    assert_eq!(running(&research_edit).as_deref(), Some(chosen));
    assert_eq!(
        running(&cfg(Some(ExitPolicy::default()))).as_deref(),
        Some("fallback:nifty_option_orb_vwap")
    );

    // Per-slot options choices stay isolated across open / midday / afternoon.
    let open_pol = cfg(None)
        .sleeve_policy(SleeveId::Options)
        .unwrap()
        .with_slot(Some(nivra_core::book::SessionSlot::Open));
    let midday_pol = cfg(None)
        .sleeve_policy(SleeveId::Options)
        .unwrap()
        .with_slot(Some(nivra_core::book::SessionSlot::Midday));
    library
        .select_by_lane(Some(chosen), &open_pol, "open slot pick", None, 4)
        .unwrap();
    assert_eq!(
        choice::choose(&library, &open_pol)
            .unwrap()
            .running
            .map(|r| r.run_id())
            .as_deref(),
        Some(chosen)
    );
    assert_eq!(
        choice::choose(&library, &midday_pol)
            .unwrap()
            .running
            .map(|r| r.run_id())
            .as_deref(),
        Some("fallback:nifty_option_orb_vwap")
    );
}

#[test]
fn e2e_cash_losing_fallback_intraday_rotation_and_selection_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = date("2026-12-01");
    let library = Library::at(dir.path().join("strategy-library"));

    let losing = vec![StrategySessionResult {
        strategy_id: "accepted-x".into(),
        selected_at_ms: Some(100),
        selected_reason: Some("e2e".into()),
        outcomes: std::collections::BTreeMap::new(),
        evaluations: 2,
        applied_actions: 1,
        refused_actions: 0,
        fills: 2,
        net_pnl_after_costs: Some("-120".into()),
        ran: true,
        lost_this_session: true,
    }];
    let eligible = vec!["accepted-x".to_owned(), "fallback:calm".to_owned()];

    // 1. Losing accepted strategy with refused comparison rotates intraday to fallback.
    let book = Book {
        session: c.session,
        cutoff_ms: 200,
        now_ms: 200,
        running: Some("accepted-x".into()),
        running_blocked: None,
        results: losing,
        eligible,
        evidence: Evidence::Refused("strategy_replay_process_stopped".into()),
        comparison_policy: "fixture".into(),
        owner_pinned: false,
        last_switch_session: None,
        session_boundary: false,
        risk_capacity_ok: true,
        capital: Amount::from_integer(100_000),
    };
    assert!(!book.wants_comparison(true));
    assert!(!book.wants_comparison(false));
    let host = strategy_rotation::choose(&book, &library, Proposer::Host { losing: true });
    assert_eq!(host.proposal, Step::Rotate("fallback:calm".into()));
    assert_eq!(
        host.decision,
        Decision::Switch {
            to: "fallback:calm".into(),
            reason: COMPARISON_UNAVAILABLE_FALLBACK.into(),
        }
    );

    // 2. SelectionRecord persists cleanly per sleeve and deduplicates unchanged decisions.
    assert_eq!(
        SelectionRecord::read(&c, SleeveId::CashIntraday).unwrap(),
        None
    );
    assert!(SelectionRecord::write(&c, &host.record).unwrap());
    assert!(!SelectionRecord::write(&c, &host.record).unwrap());
    assert_eq!(
        SelectionRecord::read(&c, SleeveId::CashIntraday).unwrap(),
        Some(host.record)
    );
    assert_eq!(SelectionRecord::read(&c, SleeveId::Options).unwrap(), None);

    // 3. One-day comparable evidence (min_common_dates = 1) permits rotation to better challenger.
    let one_day_evidence = Evidence::Finished {
        incumbent: "accepted-x".into(),
        policy_sha256: "fixture".into(),
        result: json!({
            "retention": {
                "challenger": "fallback:calm",
                "keep": "accepted-x",
                "reason": "challenger_ahead"
            },
            "window": {
                "first_date": "2026-12-01",
                "last_date": "2026-12-01",
                "common_dates": 1
            }
        }),
    };
    let book_with_evidence = Book {
        evidence: one_day_evidence,
        ..book
    };
    let desk = strategy_rotation::choose(
        &book_with_evidence,
        &library,
        Proposer::Desk {
            turn_id: "turn-1",
            target: Some("fallback:calm"),
            reason: "challenger ahead on 1-day tape",
        },
    );
    assert!(matches!(desk.decision, Decision::Switch { ref to, .. } if to == "fallback:calm"));

    // 4. Stale intraday comparison refreshes when the incumbent keeps losing,
    //    but fresh comparisons and non-losing scans do not spam replays.
    let fresh_evidence = Evidence::Finished {
        incumbent: "accepted-x".into(),
        policy_sha256: "fixture".into(),
        result: json!({
            "data": { "cutoff_ms": 1_000_000 },
            "window": { "from_day": "2026-12-01", "to_day": "2026-12-01" },
            "legs": [{ "tape": { "dates": ["2026-12-01"] } }]
        }),
    };
    let book_fresh = Book {
        now_ms: 1_000_000 + strategy_rotation::INTRADAY_COMPARISON_REFRESH_MS - 1,
        evidence: fresh_evidence.clone(),
        ..book_with_evidence
    };
    assert!(!book_fresh.wants_comparison(true));
    assert!(!book_fresh.wants_comparison(false));
    let book_stale = Book {
        now_ms: 1_000_000 + strategy_rotation::INTRADAY_COMPARISON_REFRESH_MS,
        evidence: fresh_evidence,
        ..book_fresh
    };
    assert!(book_stale.wants_comparison(true));
    assert!(!book_stale.wants_comparison(false));
}

#[test]
fn e2e_comparison_retention_handles_open_marks_ties_and_refusals() {
    let report = |net: &str, holding: bool| -> Value {
        let ending = |less: i64| {
            Amount::from_integer(5000 - less)
                .checked_add(Amount::parse(net).unwrap())
                .unwrap()
        };
        json!({
            "capital": "5000",
            "open_positions": if holding {
                json!({"NSE_EQ|A": {"units": 10, "mark": "101"}})
            } else {
                json!({})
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
            "tape": {
                "dates": ["2026-11-24"],
                "events": 120,
                "strategy_calls": 9,
                "first_at_ms": 1,
                "last_at_ms": 20,
                "observation_coverage": {"calls_with_fresh_quote": 8}
            }
        })
    };
    let leg = |run_id: &str| comparison::Leg {
        run_id: run_id.into(),
        source: b"return {}".to_vec(),
        params: json!({}),
        top_n: 20,
    };
    let plan = Plan {
        legs: vec![leg("incumbent"), leg("fallback:better")],
        capital: Amount::from_integer(5000),
        costs: test_costs(),
        sizing: test_sleeves("5000", "0")
            .policies()
            .get(SleeveId::CashIntraday)
            .unwrap()
            .clone(),
        exit_policy: Some(ExitPolicy::default()),
        risk_policy: None,
        execution: config(std::path::Path::new("fixture")).execution,
        policy_sha256: "fixture-policy".into(),
        worker: crate::runtime::strategy::WorkerConfig::default(),
        decision_latency_ms: None,
        from_ms: None,
        to_ms: None,
        data: Data {
            session: date("2026-11-24"),
            previous_session: date("2026-11-23"),
            cutoff_ms: 20,
            max_tick_id: Some(1),
            max_receipt_id: None,
        },
    };
    let reported = |net: &str, holding: bool| LegOutcome::Report {
        sha256: digest(net.as_bytes()),
        report: report(net, holding),
    };

    let ahead = comparison::retention(
        &plan,
        &[
            ("incumbent".into(), reported("-4.27", false)),
            ("fallback:better".into(), reported("2.49", false)),
        ],
    );
    assert_eq!(ahead.challenger.as_deref(), Some("fallback:better"));

    let tied = comparison::retention(
        &plan,
        &[
            ("incumbent".into(), reported("2.49", false)),
            ("fallback:better".into(), reported("2.49", false)),
        ],
    );
    assert_eq!(tied.challenger, None);
    assert_eq!(tied.reason, "incumbent_best");

    let refused = comparison::retention(
        &plan,
        &[
            ("incumbent".into(), reported("-4.27", false)),
            (
                "fallback:better".into(),
                LegOutcome::Refused("comparison_window_protected".into()),
            ),
        ],
    );
    assert_eq!(refused.challenger, None);
    assert_eq!(refused.reason, "comparison_incomplete");
}
