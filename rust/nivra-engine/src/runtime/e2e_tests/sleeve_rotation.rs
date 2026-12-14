use super::*;
use crate::runtime::{
    controller_events::{Event as ControllerEvent, Inbox},
    harness::research::backtest::comparison::{self, Data, LegOutcome, Plan},
    planner::{PlannerConfig, StrategyExecution},
    strategy_library::{
        Control, ControlRecord, Library,
        acceptance::Thresholds,
        choice::{self, ChoicePolicy},
        options,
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

    // Slot-aware options fallback defaulting: when the configured list contains
    // slot-dedicated references alongside universal ones, each slot defaults to
    // its dedicated fallback instead of running a universal fallback in all three.
    let slotted_cfg = PlannerConfig {
        strategy_execution: Some(StrategyExecution {
            enabled: true,
            options_fallback: vec![
                "nifty_vol_expansion_trend".into(),
                "nifty_vol_exp_active".into(),
                "nifty_midday_breakout".into(),
                "nifty_afternoon_momentum".into(),
                "nifty_afternoon_breakout".into(),
                "nifty_open_trend_drive".into(),
            ],
            ..Default::default()
        }),
        ..Default::default()
    };
    let slotted_base = slotted_cfg.sleeve_policy(SleeveId::Options).unwrap();
    for (slot, expected) in [
        (
            nivra_core::book::SessionSlot::Open,
            "fallback:nifty_open_trend_drive",
        ),
        (
            nivra_core::book::SessionSlot::Midday,
            "fallback:nifty_midday_breakout",
        ),
        (
            nivra_core::book::SessionSlot::Afternoon,
            "fallback:nifty_afternoon_momentum",
        ),
    ] {
        let picked = choice::choose(&library, &slotted_base.with_slot(Some(slot)))
            .unwrap()
            .running
            .map(|r| r.run_id());
        assert_eq!(picked.as_deref(), Some(expected));
    }
}

#[test]
fn e2e_cash_fallback_and_stand_down_control_new_risk() {
    let dir = tempfile::tempdir().unwrap();
    let library = Library::at(dir.path().join("strategy-library"));
    let policy = ChoicePolicy {
        fallback: vec!["vwap_trend".into(), "bollinger_reversion".into()],
        policy_sha256: "a".repeat(64),
        ..Default::default()
    };
    for (at, id) in [
        (1, Some("fallback:bollinger_reversion")),
        (2, None),
        (3, Some("fallback:vwap_trend")),
    ] {
        library
            .select_by_lane(id, &policy, "review", Some("desk"), at)
            .unwrap();
        assert_eq!(
            choice::choose(&library, &policy)
                .unwrap()
                .running
                .map(|r| r.run_id())
                .as_deref(),
            id
        );
    }

    // Swing fallback selection: defaults to first configured daily reference,
    // honors explicit desk fallback choice, and respects stand-down.
    let swing_policy = ChoicePolicy {
        sleeve: SleeveId::CashSwing,
        fallback: vec!["swing_regime_trend".into(), "swing_low_beta_trend".into()],
        policy_sha256: "b".repeat(64),
        ..Default::default()
    };
    assert_eq!(
        choice::choose(&library, &swing_policy)
            .unwrap()
            .running
            .map(|r| r.run_id())
            .as_deref(),
        Some("fallback:swing_regime_trend")
    );
    for (at, id) in [
        (10, Some("fallback:swing_low_beta_trend")),
        (11, None),
        (12, Some("fallback:swing_regime_trend")),
    ] {
        library
            .select_by_lane(id, &swing_policy, "swing review", Some("desk"), at)
            .unwrap();
        let chosen = choice::choose(&library, &swing_policy).unwrap();
        assert_eq!(chosen.running.as_ref().map(|r| r.run_id()).as_deref(), id);
        assert_eq!(chosen.refused(), id.is_none());
    }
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
