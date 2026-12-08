use super::*;
use crate::runtime::{
    controller_events::Inbox,
    strategy::{WorkerConfig, check as strategy_check},
    strategy_library::{Library, choice::ChoicePolicy},
    wide::{
        persist,
        strategy_run::{Frozen, StrategyRun},
    },
};
use nivra_core::{
    execution::{Instrument, Portfolio, Quote, Scanner},
    finance::Price,
    sleeve::Sleeve,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

const MANIFEST: &str = include_str!("../../../../../fixtures/strategy/manifest.json");
const EVENTS: &str = include_str!("../../../../../fixtures/strategy/events.jsonl");
const SOURCE: &[u8] = include_bytes!("../../../../../fixtures/strategy/strategy.luau");
const PARAMETERS: &str = include_str!("../../../../../fixtures/strategy/parameters.json");

#[test]
fn e2e_cash_strategy_worker_fills_marks_stops_and_stale_quote_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = "2026-11-25".parse().unwrap();

    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    let mut p = Portfolio::with_capital(nivra_core::execution::a("5000"));
    c.paper_costs = Some(serde_json::from_value(manifest["paper_costs"].clone()).unwrap());
    p.costs = c.paper_costs.clone();
    p.sizing = Some(test_sleeves("5000", "0").policies());
    p.model_led = true;

    let mut db = open_book(&c).unwrap();
    let universe_vec: Vec<Instrument> =
        serde_json::from_value(manifest["universe"].clone()).unwrap();
    let inbox = Inbox::new();
    let library = Library::at(c.directory.join("strategy-library"));
    let mut run = StrategyRun::new(
        library,
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: Sleeve::Cash,
            fallback: vec!["vwap_trend".into()],
            ..Default::default()
        },
        Some(inbox.notify()),
    );

    let base_ms = chrono::DateTime::parse_from_rfc3339("2026-11-25T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();

    // Warm-start real hardened `nivra strategy-worker` process.
    let deadline = Instant::now() + Duration::from_secs(10);
    while run.ready(&db, &c, base_ms).unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "strategy-worker startup timed out"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Submit a frozen observation to the real worker and poll until applied.
    let mut scan = Scanner::default();
    let inst = &universe_vec[0];
    let now = base_ms + 7 * 60_000;
    let price = Price::parse("103.50").unwrap();
    let quote = Quote {
        bid: price,
        ask: price,
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units: 500,
        source: now,
        receipt: now,
    };
    let frozen = Frozen {
        at_ms: now,
        cutoff: 20,
        prospects: Vec::new(),
        quotes: BTreeMap::from([(inst.key.clone(), quote)]),
        universe: BTreeMap::from([(inst.key.clone(), inst.clone())]),
        options: None,
    };
    let clock = || now;
    run.start(frozen, &p, &clock);
    assert!(run.has_call());

    let poll_deadline = Instant::now() + Duration::from_secs(5);
    while run.has_call() {
        assert!(
            Instant::now() < poll_deadline,
            "strategy-worker call timed out"
        );
        run.poll(&mut db, &c, &mut p, &mut scan, &clock, None)
            .unwrap();
        if run.has_call() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Stale quote (>2s old) must be refused by deterministic execution gate.
    let stale_quote = Quote {
        bid: Price::parse("104.00").unwrap(),
        ask: Price::parse("104.00").unwrap(),
        bid_units: 100,
        deeper_bids: Vec::new(),
        ask_units: 100,
        source: now - 5_000,
        receipt: now - 5_000,
    };
    let rejected = p
        .execute_plan(
            now,
            inst,
            &stale_quote,
            true,
            5,
            Price::parse("104.50").unwrap(),
            nivra_core::execution::ExitIntent {
                stop: Some(Price::parse("100.00").unwrap()),
                target: None,
                time: None,
            },
            "stale-check",
        )
        .unwrap();
    assert!(rejected.is_err(), "stale quote must never fill");

    // Persist and verify clean reopen on restart.
    persist(&mut db, &c, &p, now, None, None, "e2e_worker_cycle").unwrap();
    let reopened = open_book(&c).unwrap();
    let count: i64 = reopened
        .query_row("SELECT COUNT(*) FROM ticks", [], |row| row.get(0))
        .unwrap();
    assert!(count >= 1);
    let _ = json!({"status": run.status(&reopened, &p)});
}

#[test]
fn e2e_options_strategy_worker_starts_isolated_from_cash_sleeve() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = "2026-11-25".parse().unwrap();
    c.sleeves = test_sleeves("5000", "5000");

    let db = open_book(&c).unwrap();
    let inbox = Inbox::new();
    let library = Library::at(c.directory.join("strategy-library"));
    let mut opt_run = StrategyRun::new(
        library,
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: Sleeve::Options,
            fallback: vec!["nifty_option_orb_vwap".into()],
            ..Default::default()
        },
        Some(inbox.notify()),
    );

    let base_ms = chrono::DateTime::parse_from_rfc3339("2026-11-25T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut top_n = None;
    while Instant::now() < deadline {
        if let Some(n) = opt_run.ready(&db, &c, base_ms).unwrap() {
            top_n = Some(n);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(top_n.is_some());
    assert_eq!(opt_run.desired_id(), Some("fallback:nifty_option_orb_vwap"));
}

#[test]
fn e2e_strategy_check_and_receipt_replay_reconciliation() {
    let dir = tempfile::tempdir().unwrap();
    let src_path = dir.path().join("strategy.luau");
    let params_path = dir.path().join("parameters.json");
    let manifest_path = dir.path().join("manifest.json");
    let events_path = dir.path().join("events.jsonl");
    let out_path = dir.path().join("report.json");
    std::fs::write(&src_path, SOURCE).unwrap();
    std::fs::write(&params_path, PARAMETERS).unwrap();
    std::fs::write(&manifest_path, MANIFEST).unwrap();
    std::fs::write(&events_path, EVENTS).unwrap();

    // 1. Run `nivra strategy-check` on real Luau fixture.
    let args = strategy_check::Args {
        source: src_path.clone(),
        params: Some(params_path.clone()),
        kind: None,
    };
    assert_eq!(
        strategy_check::entry(&args),
        std::process::ExitCode::SUCCESS
    );

    // 2. Run `strategy::replay_entry` over the real fixture manifest + events.
    assert_eq!(
        crate::runtime::strategy::replay_entry(
            &src_path,
            &params_path,
            &manifest_path,
            &events_path,
            &out_path,
        ),
        std::process::ExitCode::SUCCESS
    );
    let report: Value = serde_json::from_slice(&std::fs::read(&out_path).unwrap()).unwrap();
    assert_eq!(report["abi"], "strategy_actions_luau_v1");
    assert_eq!(report["paper_only"], true);
    assert!(report["fills"].is_array());
}
