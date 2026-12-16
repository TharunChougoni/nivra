//! The nightly scoreboard on real books: cash versions replayed on the
//! session's recorded quotes, and the desk's applied choices graded against
//! the versions they replaced. Eligibility itself comes from the arena
//! protocol's promotions (see `arena_engine`).
use super::*;
use crate::runtime::planner::{PlannerConfig, StrategyExecution};
use crate::runtime::qualification::{Outcome, step};
use crate::runtime::strategy_library::{
    self, Author, Library,
    acceptance::{self, Accepted},
    review,
};
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use nivra_core::qualification::Rung;
use serde_json::{Value, json};

/// The cash sleeves never read an option tape.
fn no_tape(
    _: NaiveDate,
) -> crate::runtime::Result<nivra_store::market_archive::options::OptionTape> {
    Err("option_tape_unused".into())
}

const MANIFEST: &str = include_str!("../../../../../fixtures/strategy/manifest.json");
const EVENTS: &str = include_str!("../../../../../fixtures/strategy/events.jsonl");
const SOURCE: &str = include_str!("../../../../../fixtures/strategy/strategy.luau");
const PARAMETERS: &str = include_str!("../../../../../fixtures/strategy/parameters.json");
fn author() -> Author {
    Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    }
}

/// The fixture tape as the session's own quote journal: the frozen universe
/// and one `wide_quotes` receipt per event, at its receipt time.
fn seed_journal(dir: &Path, session: NaiveDate) {
    let manifest: Value = serde_json::from_str(MANIFEST).unwrap();
    std::fs::write(
        dir.join("wide-universe.json"),
        json!({"session": session, "instruments": manifest["universe"]}).to_string(),
    )
    .unwrap();
    let db = rusqlite::Connection::open(dir.join("paper.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS ticks(id INTEGER PRIMARY KEY, at INTEGER NOT NULL,
            receipt INTEGER, body TEXT NOT NULL, event TEXT NOT NULL)",
    )
    .unwrap();
    for line in EVENTS.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        let at = event["at"].as_i64().unwrap();
        let data: serde_json::Map<String, Value> = event["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| {
                let key = o["key"].as_str().unwrap();
                let price = |side: &str| {
                    o["quote"][side]
                        .as_str()
                        .unwrap()
                        .parse::<serde_json::Number>()
                        .unwrap()
                };
                let row = json!({
                    "instrument_token": key, "symbol": key.trim_start_matches("NSE_EQ|"),
                    "timestamp": at - 100, "last_price": price("bid"), "volume": o["volume"],
                    "lower_circuit_limit": 10, "upper_circuit_limit": 1000, "average_price": 99.5,
                    "total_buy_quantity": 300.0, "total_sell_quantity": 100.0,
                    "depth": {
                        "buy": [{"price": price("bid"), "quantity": o["quote"]["bid_units"]}],
                        "sell": [{"price": price("ask"), "quantity": o["quote"]["ask_units"]}]
                    }
                });
                (key.to_owned(), row)
            })
            .collect();
        let raw = json!({
            "source": "upstox-readonly-v1", "purpose": "execution_or_protection",
            "requested_ms": at - 200, "received_ms": at,
            "body": json!({"status": "success", "data": data}).to_string()
        });
        db.execute(
            "INSERT INTO ticks(at,receipt,body,event) VALUES(?1,?1,?2,'wide_quotes')",
            rusqlite::params![at, raw.to_string()],
        )
        .unwrap();
    }
}

/// Register the fixture strategy from its own replay on `c`'s tape, as an
/// accepted research backtest would, before the session opened.
fn register(c: &Config, cfg: &PlannerConfig, library: &Library) -> String {
    let parameters: Value = serde_json::from_str(PARAMETERS).unwrap();
    let source_sha256 = nivra_core::replay::digest(SOURCE.as_bytes());
    let params = parameters["params"].clone();
    let leg = crate::runtime::harness::research::backtest::comparison::Leg {
        run_id: "fixture".into(),
        source: SOURCE.as_bytes().to_vec(),
        params: params.clone(),
        top_n: 20,
    };
    let report = shadow_report(c, cfg, leg);
    let bytes = crate::canonical_json::bytes(&report).unwrap();
    let accepted = Accepted {
        report: &bytes,
        report_sha256: nivra_core::replay::digest(&bytes),
        source: SOURCE.as_bytes(),
        source_sha256: source_sha256.clone(),
        params,
        summary: report["summary"].clone(),
        tape_dates: vec![c.session.to_string()],
        thresholds: acceptance::Thresholds::default(),
        metadata: acceptance::metadata_of(&report).unwrap(),
    };
    let entry_review = review::review_source(SOURCE.as_bytes(), None, 1).unwrap();
    let id = strategy_library::strategy_id(&accepted.source_sha256, &accepted.params).unwrap();
    library
        .register(&accepted, &entry_review, author(), 1)
        .unwrap();
    id
}

/// One leg's report over the session's journal tape.
fn shadow_report(
    c: &Config,
    cfg: &PlannerConfig,
    leg: crate::runtime::harness::research::backtest::comparison::Leg,
) -> Value {
    use crate::runtime::harness::research::backtest::comparison::{
        self, Data, LegOutcome, Protection,
    };
    let settings = cfg
        .research_tools
        .as_ref()
        .and_then(|r| r.candidate_compute.as_ref())
        .and_then(|compute| compute.strategy.clone())
        .unwrap();
    let mut plan = comparison::plan(c, cfg, vec![leg], Data::freeze(c, i64::MAX / 2)).unwrap();
    plan.to_ms = Some(nivra_core::time::ist_midnight_ms(c.session) + 86_399_999);
    let never = || false;
    let stop = comparison::wall_stop(&settings, &never);
    let passed = comparison::pass_session(c, &settings, &plan, &Protection::default(), &stop)
        .unwrap()
        .unwrap();
    match passed.outcomes.into_iter().next().unwrap().1 {
        LegOutcome::Report { report, .. } => report,
        LegOutcome::Refused(reason) => panic!("fixture leg refused: {reason}"),
    }
}

fn planner(dir: &Path) -> PlannerConfig {
    PlannerConfig {
        strategy_execution: Some(StrategyExecution {
            enabled: true,
            fallback: vec!["vwap_trend".into()],
            ..Default::default()
        }),
        research_tools: Some(
            serde_json::from_value(json!({
                "queue": dir.join("jobs.sqlite"),
                "stage_root": dir.join("stage"),
                "registrations": [],
                "candidate_compute": {
                    "enabled": true,
                    "sandbox": nivra_luau::SandboxConfig::default(),
                    "max_source_bytes": 65536,
                    "max_params_bytes": 8192,
                    "wall_millis": 60000,
                    "datasets": [],
                    "strategy": {"enabled": true, "abi": crate::runtime::strategy::ABI}
                }
            }))
            .unwrap(),
        ),
        ..Default::default()
    }
}

#[test]
fn e2e_nightly_desk_grades_use_applied_windows_and_alert_once_on_losses() {
    use crate::runtime::agent::mailbox::{self, Book};
    use nivra_core::finance::Amount;
    use nivra_store::research_memory::NewDeskDecision;
    let tmp = tempfile::tempdir().unwrap();
    let mut c = config(tmp.path());
    c.session = "2026-11-25".parse().unwrap();
    c.previous_session = "2026-11-24".parse().unwrap();
    c.paper_costs = Some(
        serde_json::from_value(
            serde_json::from_str::<Value>(MANIFEST).unwrap()["paper_costs"].clone(),
        )
        .unwrap(),
    );
    let cfg = planner(tmp.path());
    seed_journal(tmp.path(), c.session);
    let mut db = rusqlite::Connection::open(tmp.path().join("paper.sqlite")).unwrap();
    nivra_store::sleeve_writer::ensure(&db).unwrap();
    let library = Library::at(strategy_library::root(&c).unwrap());
    let version = register(&c, &cfg, &library);
    let mut store = crate::runtime::autoresearch::open(&c).unwrap();
    let start = serde_json::from_str::<Value>(PARAMETERS).unwrap()["params"]["start_ms"]
        .as_i64()
        .unwrap();
    let night = start + 12 * 3600000;
    store.observe_regime(c.session, "trend").unwrap();
    let score = |store: &mut nivra_store::research_memory::Store| {
        step(&c, &cfg, store, c.session, &|| false, &mut no_tape, night).unwrap()
    };
    assert_eq!(score(&mut store), Outcome::Scored("scoreboard_cash"));
    assert_eq!(score(&mut store), Outcome::Settled);
    assert_eq!(
        store.scores(SleeveId::CashIntraday).unwrap()[0].regime_tags,
        ["trend"]
    );
    let p = test_portfolio();
    let mut ids = Vec::new();
    // A version without a promotion has no published rung: only the
    // fallback can run.
    assert_eq!(
        library
            .rungs()
            .unwrap()
            .rung(&version, SleeveId::CashIntraday, None),
        Rung::Candidate
    );
    for (at, choice) in [(start, Some("fallback:vwap_trend")), (start + 3000, None)] {
        let d = store
            .post_decision(&NewDeskDecision {
                session: c.session,
                sleeve: "cash_intraday",
                slot: None,
                job_id: None,
                turn_id: "review",
                trigger: "losing",
                menu_sha256: None,
                choice,
                rationale: "review the fixture",
                expected_outcome: None,
                generation: 0,
                incumbent: Some("fallback:vwap_trend"),
                valid_until_ms: at + 1000,
                now_ms: at,
            })
            .unwrap();
        mailbox::apply_pending(
            &mut store,
            &mut Book {
                c: &c,
                cfg: &cfg,
                db: &mut db,
                portfolio: &p,
                now: at,
            },
        )
        .unwrap();
        assert!(nivra_store::sleeve_writer::applied(&db, d.id).unwrap());
        ids.push(d.id);
    }
    // Nine earlier sessions each lost on a switch. The keep-only days
    // between them do not count toward the ten-session window.
    for day in 1..=18 {
        let session = c.session - chrono::Duration::days(day);
        let switched = day % 2 == 0;
        let id = store
            .post_decision(&NewDeskDecision {
                session,
                sleeve: "cash_intraday",
                slot: None,
                job_id: None,
                turn_id: "earlier",
                trigger: "losing",
                menu_sha256: None,
                choice: Some("fallback:vwap_trend"),
                rationale: "an earlier session",
                expected_outcome: None,
                generation: 0,
                incumbent: None,
                valid_until_ms: 0,
                now_ms: 0,
            })
            .unwrap()
            .id;
        store
            .record_grade(&nivra_store::research_memory::DeskGrade {
                decision_id: id,
                session,
                action: if switched { "switch" } else { "keep" }.into(),
                incumbent: switched.then(|| "fallback:bollinger_reversion".into()),
                chosen: Some("fallback:vwap_trend".into()),
                from_ms: 0,
                until_ms: 1,
                incumbent_net: None,
                chosen_net: None,
                advantage: Some(if switched {
                    Amount::from_integer(-100_000)
                } else {
                    Amount::ZERO
                }),
                verdict: if switched { "worse" } else { "equal" }.into(),
                reason: None,
            })
            .unwrap();
    }
    assert_eq!(
        step(
            &c,
            &cfg,
            &mut store,
            c.session,
            &|| true,
            &mut no_tape,
            night
        )
        .unwrap(),
        Outcome::Wait("decision_preempted")
    );
    for _ in &ids {
        assert_eq!(score(&mut store), Outcome::Scored("desk_grade"));
    }
    let keep = store.grade(ids[0]).unwrap().unwrap();
    assert_eq!((keep.from_ms, keep.until_ms), (start, start + 3000));
    assert_eq!(keep.action, "keep");
    // A keep is graded even without a replay.
    assert_eq!(keep.advantage, Some(Amount::ZERO), "{keep:?}");
    assert_eq!((keep.chosen_net, keep.incumbent_net), (None, None));
    let stand = store.grade(ids[1]).unwrap().unwrap();
    assert_eq!(stand.action, "stand_down");
    assert_eq!(stand.from_ms, keep.until_ms);
    assert_eq!(stand.chosen_net, Some(Amount::ZERO), "{stand:?}");
    // Both replays pay their own fees; nothing more is charged for the switch.
    assert_eq!(
        stand.advantage,
        Some(
            Amount::ZERO
                .checked_sub(stand.incumbent_net.unwrap())
                .unwrap()
        )
    );
    assert_eq!(score(&mut store), Outcome::Scored("desk_report"));
    assert_eq!(score(&mut store), Outcome::Settled);
    // Today's stand-down makes ten sessions with a comparable choice, and the
    // owner hears of the losing streak once, when it starts.
    let notes: Vec<Value> =
        std::fs::read_to_string(c.directory.join(crate::runtime::diagnostics::FILE))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|line: &Value| line["event"] == "desk_grade")
            .collect();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(
        (
            &notes[0]["verdict"],
            &notes[0]["sessions"],
            &notes[0]["alert"]
        ),
        (&json!("poor"), &json!(10), &json!(true)),
        "{notes:?}"
    );
}

/// The step that grades a session's last desk choice can end before it
/// reports the desk's record (a crash, a failed webhook, a preemption). The
/// report is owed, not lost: a later step reports it, and the owner still
/// hears of a losing streak once (`DeskGrade.tla`, ReportOwed).
#[test]
fn e2e_desk_grade_report_survives_a_step_cut_off_after_the_grade() {
    use nivra_core::finance::Amount;
    use nivra_store::research_memory::{DecisionEnd, DeskGrade, NewDeskDecision};
    let tmp = tempfile::tempdir().unwrap();
    let mut c = config(tmp.path());
    c.session = "2026-11-25".parse().unwrap();
    c.previous_session = "2026-11-24".parse().unwrap();
    let cfg = planner(tmp.path());
    let mut store = crate::runtime::autoresearch::open(&c).unwrap();
    // Ten sessions, each with one losing switch; today's is the tenth, so
    // the desk's record turns poor tonight.
    let mut today = None;
    for day in 0..10 {
        let session = c.session - chrono::Duration::days(day);
        let d = store
            .post_decision(&NewDeskDecision {
                session,
                sleeve: "cash_intraday",
                slot: None,
                job_id: None,
                turn_id: "desk",
                trigger: "losing",
                menu_sha256: None,
                choice: Some("fallback:vwap_trend"),
                rationale: "switch to the trend",
                expected_outcome: None,
                generation: 0,
                incumbent: Some("fallback:bollinger_reversion"),
                valid_until_ms: 1,
                now_ms: 0,
            })
            .unwrap();
        store
            .settle_decision(d.id, DecisionEnd::Applied, 0)
            .unwrap();
        // The step grading today's choice wrote its grade and then ended.
        store
            .record_grade(&DeskGrade {
                decision_id: d.id,
                session,
                action: "switch".into(),
                incumbent: Some("fallback:bollinger_reversion".into()),
                chosen: Some("fallback:vwap_trend".into()),
                from_ms: 0,
                until_ms: 1,
                incumbent_net: Some(Amount::ZERO),
                chosen_net: Some(Amount::from_integer(-100)),
                advantage: Some(Amount::from_integer(-100)),
                verdict: "worse".into(),
                reason: None,
            })
            .unwrap();
        if day == 0 {
            today = Some(d.id);
        }
    }
    assert!(today.is_some());
    let notes = || -> Vec<Value> {
        std::fs::read_to_string(c.directory.join(crate::runtime::diagnostics::FILE))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|line: &Value| line["event"] == "desk_grade")
            .collect()
    };
    let mut steps = 0;
    while step(&c, &cfg, &mut store, c.session, &|| false, &mut no_tape, 0).unwrap()
        != Outcome::Settled
    {
        steps += 1;
        assert!(steps < 5, "the nightly step does not settle");
    }
    let reported = notes();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(
        (&reported[0]["verdict"], &reported[0]["alert"]),
        (&json!("poor"), &json!(true)),
        "{reported:?}"
    );
    // Reported once: the next night's step on this session says nothing.
    assert_eq!(
        step(&c, &cfg, &mut store, c.session, &|| false, &mut no_tape, 0).unwrap(),
        Outcome::Settled
    );
    assert_eq!(notes().len(), 1);
}

#[test]
fn research_replay_risk_policies_attach_sleeve_limits_like_live() {
    use crate::runtime::harness::research::backtest::comparison::{self, Data};
    use nivra_core::book::SleeveId;
    let tmp = tempfile::tempdir().unwrap();
    let mut c = config(tmp.path());
    c.session = "2026-11-25".parse().unwrap();
    c.previous_session = "2026-11-24".parse().unwrap();
    c.sleeves = test_sleeves("5000", "30000");
    c.sleeves.cash_intraday.loss_bps = 700;
    c.sleeves.options.loss_bps = 1200;
    c.paper_costs_by_segment
        .insert(nivra_core::market::Segment::NseFo, test_costs());
    let mut cfg = planner(tmp.path());
    cfg.risk = Some(
        serde_json::from_value(json!({
            "max_quote_age_ms": 2000,
            "daily_loss_bps": 5000,
            "drawdown_bps": 5000,
            "max_order_rupees": "15000",
            "max_position_bps": 10000,
            "max_group_bps": 10000,
            "buys": {"actions": 20, "window_ms": 60000},
            "revisions": {"actions": 20, "window_ms": 60000}
        }))
        .unwrap(),
    );
    let expected = c.sleeves.limits();
    let plan = comparison::plan(&c, &cfg, Vec::new(), Data::freeze(&c, 0)).unwrap();
    assert_eq!(plan.risk_policy.as_ref().unwrap().sleeves, expected);
    assert_eq!(c.risk_policy_with_sleeves(&cfg).unwrap().sleeves, expected);
    assert_eq!(expected.loss_bps(SleeveId::CashIntraday), Some(700));
    assert_eq!(expected.loss_bps(SleeveId::Options), Some(1200));
    assert_eq!(expected.loss_bps(SleeveId::CashSwing), None);
    let policy = crate::runtime::autoresearch::option_policy(&c, None).unwrap();
    assert_eq!(policy.loss_bps, Some(1200));
}
