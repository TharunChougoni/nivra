//! A registered strategy version reaches the cash sleeves through one
//! qualification path: it is a candidate the desk cannot choose until the
//! nightly scoreboard records one clean shadow session, then it is eligible.
use super::*;
use crate::runtime::planner::{PlannerConfig, StrategyExecution};
use crate::runtime::qualification::{Outcome, step};
use crate::runtime::strategy_library::{
    self, Author, Library,
    acceptance::{self, Accepted},
    choice::{self, ChoicePolicy},
    qualification::{PublishedRung, Rungs},
    review,
};
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use nivra_core::qualification::{Evidence, Rung};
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
/// A daily swing strategy: buy the first name, then rotate into the second.
const SWING_SOURCE: &str = r#"
function on_bars(at_ms, split, bars, execution, params, state)
    state.calls = (state.calls or 0) + 1
    if state.calls == 1 then
        return { { id = 1, units = 40 } }
    end
    return { { id = 1, units = 0 }, { id = 2, units = 95 } }
end
"#;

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
    library
        .register(&accepted, &entry_review, author(), 1)
        .unwrap()
        .entry
        .strategy_id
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
fn e2e_cash_candidate_becomes_eligible_after_one_clean_shadow_session() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let session: NaiveDate = "2026-11-25".parse().unwrap();
    let mut c = config(dir);
    c.session = session;
    c.previous_session = "2026-11-24".parse().unwrap();
    c.paper_costs = Some(
        serde_json::from_value(
            serde_json::from_str::<Value>(MANIFEST).unwrap()["paper_costs"].clone(),
        )
        .unwrap(),
    );
    seed_journal(dir, session);
    let cfg = planner(dir);
    let library = Library::at(strategy_library::root(&c).unwrap());
    let version = register(&c, &cfg, &library);
    let policy = cfg.strategy_policy().unwrap();

    // A registered candidate is not on the menu: the fallback runs and the
    // desk's choice of it is refused.
    let running = |library: &Library, policy: &ChoicePolicy| {
        choice::choose(library, policy)
            .unwrap()
            .running
            .map(|r| r.run_id())
    };
    assert_eq!(
        running(&library, &policy).as_deref(),
        Some("fallback:vwap_trend")
    );
    assert!(library.resolve().unwrap().eligible().next().is_none());
    let refused = library.check_lane_choice(Some(&version), &policy).err();
    assert_eq!(
        refused.map(|e| e.to_string()).as_deref(),
        Some("strategy_not_qualified")
    );

    // The nightly scoreboard replays the session once, then settles the rung.
    let mut store = crate::runtime::autoresearch::open(&c).unwrap();
    let never = || false;
    let now = nivra_core::time::ist_midnight_ms(session) + 22 * 3_600_000;
    assert_eq!(
        step(&c, &cfg, &mut store, session, &never, &mut no_tape, now).unwrap(),
        Outcome::Scored("scoreboard_cash")
    );
    assert_eq!(
        step(&c, &cfg, &mut store, session, &never, &mut no_tape, now).unwrap(),
        Outcome::Settled
    );
    let rows = store.scores(SleeveId::CashIntraday).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    let row = &rows[0];
    assert_eq!(
        (row.version.as_str(), row.session),
        (version.as_str(), session)
    );
    assert_eq!(row.evidence, Evidence::QuoteReplay);
    assert!(
        row.inconclusive.is_none() && row.calls > 0 && row.failures == 0,
        "{row:?}"
    );
    assert!(row.report_sha256.is_some());
    // The fixture's live rules refuse two of its five actions (a sell of a
    // name it does not hold, a limit below the ask): above the default fifth.
    assert_eq!((row.actions, row.refusals), (5, 2), "{row:?}");
    let q = store.qualifications().unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(
        (q[0].qualification.rung, q[0].qualification.reason.as_str()),
        (Rung::Candidate, "shadow_refusals_over_limit")
    );
    // A looser refusal limit applies at the next step, which derives every
    // rung again from the recorded sessions without replaying.
    let mut cfg = cfg;
    let mut lenient = cfg.qualification_policy();
    lenient.max_refusal_bps = 5_000;
    cfg.strategy_qualification = Some(lenient);
    assert_eq!(
        step(&c, &cfg, &mut store, session, &never, &mut no_tape, now).unwrap(),
        Outcome::Settled
    );
    let q = store.qualifications().unwrap();
    assert_eq!(q[0].qualification.rung, Rung::Eligible);
    assert_eq!(q[0].qualification.reason, "shadow_sessions_clean");

    // Published to the library: eligible on the menu, chosen by the desk,
    // and run as the newest eligible version.
    assert_eq!(
        library
            .rungs()
            .unwrap()
            .rung(&version, SleeveId::CashIntraday, None),
        Rung::Eligible
    );
    let eligible: Vec<_> = library
        .resolve()
        .unwrap()
        .eligible()
        .map(|e| e.strategy_id.clone())
        .collect();
    assert_eq!(eligible, std::slice::from_ref(&version));
    assert!(library.check_lane_choice(Some(&version), &policy).is_ok());
    assert_eq!(
        running(&library, &policy).as_deref(),
        Some(version.as_str())
    );

    // A later step finds nothing new to score and changes nothing.
    assert_eq!(
        step(&c, &cfg, &mut store, session, &never, &mut no_tape, now + 1).unwrap(),
        Outcome::Settled
    );
    assert_eq!(store.scores(SleeveId::CashIntraday).unwrap().len(), 1);

    // A swing version the desk chose and the scoreboard later demoted runs
    // no more. The sleeve reads as refused, so the controller plans
    // protective exits for its held lots; with no choice made yet, it waits.
    let swing_policy = ChoicePolicy {
        sleeve: SleeveId::CashSwing,
        slot: None,
        fallback: Vec::new(),
        policy_sha256: "swing".into(),
    };
    let swing = library
        .register_swing(
            SWING_SOURCE.as_bytes(),
            &json!({}),
            "2026-11-01".parse().unwrap(),
            b"{}",
            json!({}),
            author(),
            1,
        )
        .unwrap()
        .0;
    let publish = |rung| {
        library
            .publish_rungs(&Rungs::new(vec![PublishedRung {
                version: swing.strategy_id.clone(),
                sleeve: SleeveId::CashSwing,
                slot: None,
                rung,
                reason: "scoreboard".into(),
                clean_sessions: 1,
                required_sessions: 1,
                at_ms: now,
            }]))
            .unwrap()
    };
    let swing_choice = || choice::choose(&library, &swing_policy).unwrap();
    assert!(!swing_choice().refused());
    publish(Rung::Eligible);
    library
        .select_by_lane(
            Some(&swing.strategy_id),
            &swing_policy,
            "qualified",
            None,
            now,
        )
        .unwrap();
    assert!(swing_choice().running.is_some());
    publish(Rung::Demoted);
    let demoted = swing_choice();
    assert!(demoted.running.is_none() && demoted.refused());
    assert_eq!(demoted.reason, Some("strategy_not_qualified"));

    // The owner's pin runs a swing version whatever its rung, as the cash
    // pin does, and leaves the cash sleeve's pin alone; unpinning hands the
    // sleeve back to its rung.
    let command = |command| strategy_library::run(&library, command, now).unwrap();
    command(strategy_library::Command::Pin {
        strategy_id: swing.strategy_id[..12].into(),
    });
    assert_eq!(
        swing_choice().running.map(|r| r.run_id()),
        Some(swing.strategy_id.clone())
    );
    assert_eq!(library.resolve().unwrap().pinned, None);
    // The desk cannot stand a pinned sleeve down, and once today's swing
    // plan is stored no choice reaches the sleeve.
    use crate::runtime::agent::mailbox::{self, Book};
    // The seeded journal is not a full book; the decisions apply to one
    // beside it.
    std::fs::create_dir_all(dir.join("book")).unwrap();
    let mut book = config(&dir.join("book"));
    book.session = session;
    let mut db = open_book(&book).unwrap();
    let mut desk = |db: &mut rusqlite::Connection, incumbent: Option<&str>| {
        let id = store
            .post_decision(&nivra_store::research_memory::NewDeskDecision {
                session,
                sleeve: SleeveId::CashSwing.as_str(),
                slot: None,
                job_id: None,
                turn_id: "swing",
                trigger: "choose_swing",
                menu_sha256: None,
                choice: None,
                rationale: "stand the swing sleeve down",
                expected_outcome: None,
                generation: 0,
                incumbent,
                valid_until_ms: now + 60_000,
                now_ms: now,
            })
            .unwrap()
            .id;
        mailbox::apply_pending(
            &mut store,
            &mut Book {
                c: &c,
                cfg: &cfg,
                db,
                portfolio: &test_portfolio(),
                now,
            },
        )
        .unwrap();
        store.decision(id).unwrap().unwrap().refusal
    };
    assert_eq!(
        desk(&mut db, Some(&swing.strategy_id)).as_deref(),
        Some("desk_owner_pinned")
    );
    command(strategy_library::Command::Unpin { swing: true });
    assert!(swing_choice().refused());
    let plan = nivra_core::book::SwingRebalancePlan {
        plan_date: session,
        basis_date: c.previous_session,
        strategy_id: swing.strategy_id.clone(),
        bars_digest: "a".repeat(64),
        plan_digest: "b".repeat(64),
        orders: Vec::new(),
        replay_holdings: Default::default(),
        replay_cash: nivra_core::finance::Amount::ZERO,
        replay_unsettled: nivra_core::finance::Amount::ZERO,
        tracking_diffs: Vec::new(),
    };
    assert!(crate::runtime::swing::store_plan(&mut db, &plan, now).unwrap());
    assert_eq!(desk(&mut db, None).as_deref(), Some("swing_plan_frozen"));
}

/// Needs a disposable TimescaleDB, as in `docs/TESTING.md`: the swing dry run
/// reads official daily bars from the market archive.
#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn e2e_swing_candidate_becomes_eligible_after_one_clean_dry_run() {
    let url = std::env::var("NIVRA_ARCHIVE_TEST_URL").unwrap();
    let (scheme, rest) = url.split_once("://").unwrap();
    let (auth, location) = rest.rsplit_once('@').unwrap();
    let (user, password) = auth.split_once(':').unwrap();
    let host = location.split_once('/').map_or(location, |(host, _)| host);
    let database = format!("swing_qualification_{}", std::process::id());
    let mut admin =
        nivra_store::market_archive::connect(&url.replace(&format!(":{password}@"), "@"), password)
            .unwrap();
    admin.batch_execute("SET statement_timeout = 0").unwrap();
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))
        .unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let password_file = dir.join("archive-password");
    std::fs::write(&password_file, password).unwrap();
    std::fs::set_permissions(
        &password_file,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let session: NaiveDate = "2026-12-03".parse().unwrap();
    let mut c = config(dir);
    c.session = session;
    c.previous_session = "2026-12-02".parse().unwrap();
    c.sleeves = test_sleeves("0", "0");
    c.sleeves.cash_swing.capital = nivra_core::finance::Amount::from_integer(10_000);
    c.market_archive = Some(MarketArchiveSettings {
        url: format!("{scheme}://{user}@{host}/{database}"),
        password_file,
        retention: Default::default(),
    });
    let mut db =
        crate::runtime::market_archive::connect(c.market_archive.as_ref().unwrap()).unwrap();
    nivra_store::market_archive::init(&mut db).unwrap();
    // Three sessions of two names. The replay buys the first at the second
    // open, and it closes half again higher; the session opens where the
    // basis closed and the second name closes one rupee higher.
    db.batch_execute(
        "INSERT INTO instruments(key) VALUES ('NSE_EQ|SWING_A'), ('NSE_EQ|SWING_B');
         INSERT INTO receipts(kind, requested_ms, received_ms, sha256, body)
         VALUES (2, 0, 0, decode(repeat('00', 32), 'hex'), '');
         INSERT INTO daily_bars(instrument_id, day, o, h, l, c, volume, oi, receipt_id)
         SELECT i.id, day, o, greatest(o, c) + 100, least(o, c) - 100, c, 150000, 0, r.id
         FROM (VALUES ('NSE_EQ|SWING_A', DATE '2026-12-01', 10000, 10000),
                      ('NSE_EQ|SWING_A', DATE '2026-12-02', 10000, 15000),
                      ('NSE_EQ|SWING_A', DATE '2026-12-03', 15000, 15000),
                      ('NSE_EQ|SWING_B', DATE '2026-12-01', 10000, 10000),
                      ('NSE_EQ|SWING_B', DATE '2026-12-02', 10000, 10000),
                      ('NSE_EQ|SWING_B', DATE '2026-12-03', 10000, 10100)) d(key, day, o, c)
         JOIN instruments i ON i.key = d.key CROSS JOIN receipts r",
    )
    .unwrap();
    let source = SWING_SOURCE;
    let library = Library::at(strategy_library::root(&c).unwrap());
    let register = |source: &str| {
        library
            .register_swing(
                source.as_bytes(),
                &json!({"lookback": 1}),
                "2026-12-01".parse().unwrap(),
                br#"{"ok":true}"#,
                json!({"net_pnl": "0"}),
                author(),
                1,
            )
            .unwrap()
            .0
    };
    let entry = register(source);
    // A version whose strategy fails building the session's plan.
    let failing = register(&source.replace("units = 95", "units = -95"));
    let policy = ChoicePolicy {
        sleeve: SleeveId::CashSwing,
        slot: None,
        fallback: Vec::new(),
        policy_sha256: "swing-qualification".into(),
    };
    assert_eq!(
        library.runnable_swing(&entry.strategy_id).unwrap().err(),
        Some("strategy_not_qualified")
    );

    let cfg = PlannerConfig::default();
    let mut store = crate::runtime::autoresearch::open(&c).unwrap();
    let never = || false;
    let now = nivra_core::time::ist_midnight_ms(session) + 22 * 3_600_000;
    let mut settle = |c: &Config, session: NaiveDate| {
        let mut scored = 0;
        while step(c, &cfg, &mut store, session, &never, &mut no_tape, now).unwrap()
            != Outcome::Settled
        {
            scored += 1;
            assert!(scored <= 2, "one step per version");
        }
        scored
    };
    // An error that is not the strategy's own records an inconclusive row:
    // it neither counts nor demotes.
    let mut no_costs = c.clone();
    no_costs.paper_costs = None;
    let earlier: NaiveDate = "2026-12-02".parse().unwrap();
    assert_eq!(settle(&no_costs, earlier), 2);
    assert_eq!(settle(&c, session), 2);
    let rows = store.scores(SleeveId::CashSwing).unwrap();
    assert_eq!(rows.len(), 4, "{rows:?}");
    for row in rows.iter().filter(|row| row.session == earlier) {
        assert_eq!(row.failures, 0, "{row:?}");
        assert_eq!(
            row.inconclusive.as_deref(),
            Some("swing_plan_costs_missing")
        );
    }
    // The strategy's own failure is a conclusive failed call, and the log
    // names it.
    let failed = rows
        .iter()
        .find(|row| row.version == failing.strategy_id && row.session == session)
        .unwrap();
    assert_eq!(failed.inconclusive, None, "{failed:?}");
    assert_eq!((failed.calls, failed.failures), (1, 1), "{failed:?}");
    let log = std::fs::read_to_string(c.directory.join(crate::runtime::diagnostics::FILE)).unwrap();
    assert!(
        log.lines().any(|line| line.contains(&failing.strategy_id)
            && line.contains("\"reason\":\"output_invalid\"")),
        "{log}"
    );
    let row = rows
        .iter()
        .find(|row| row.version == entry.strategy_id && row.session == session)
        .unwrap();
    assert_eq!(row.evidence, Evidence::SwingDryRun);
    assert!(row.inconclusive.is_none() && row.failures == 0, "{row:?}");
    // Sell the first name, then buy the second, both at the open.
    assert_eq!(
        (row.actions, row.refusals, row.trades),
        (2, 0, 2),
        "{row:?}"
    );
    // The book starts from the replay's own cash, ₹5,968.99 after its
    // first buy, not the capital less the held value (₹2,500): with 80% of
    // the sale it buys all 95 of the second name, and a one-rupee rise on 95
    // shares is ₹21.54 after costs.
    assert_eq!(
        row.net_pnl,
        nivra_core::finance::Amount::parse("21.54").unwrap(),
        "{row:?}"
    );
    let rung = |version: &str| {
        store
            .qualifications()
            .unwrap()
            .into_iter()
            .find(|q| q.version == version)
            .unwrap()
            .qualification
    };
    assert_eq!(rung(&entry.strategy_id).rung, Rung::Eligible);
    let failed = rung(&failing.strategy_id);
    assert_eq!(
        (failed.rung, failed.reason.as_str()),
        (Rung::Candidate, "shadow_strategy_failures")
    );

    // Eligible: the desk may choose it and the sleeve runs it.
    assert!(library.runnable_swing(&entry.strategy_id).unwrap().is_ok());
    library
        .select_by_lane(Some(&entry.strategy_id), &policy, "qualified", None, now)
        .unwrap();
    assert_eq!(
        choice::choose(&library, &policy)
            .unwrap()
            .running
            .map(|r| r.run_id()),
        Some(entry.strategy_id.clone())
    );
    drop(db);
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))
        .unwrap();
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
    // This version exceeds the refusal limit. Only the fallback is eligible.
    assert_eq!(store.qualifications().unwrap()[0].version, version);
    assert_eq!(
        store.qualifications().unwrap()[0].qualification.rung,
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
