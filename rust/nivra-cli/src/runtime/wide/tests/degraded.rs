use super::*;
use crate::runtime::wide::controller::{
    ARCHIVE_RESTART_MS, Controller, Now,
    quotes::{Completed, ReadKind, Request},
    session_minute_ms,
};
use nivra_core::instruments::{SessionMaster, Terms};
use std::os::unix::fs::PermissionsExt;

fn setup_controller_config(dir: &Path) -> (Config, planner::PlannerConfig) {
    let (mut c, cfg) = super::super::super::decision::decision_fixture_config(dir);
    let now = millis();
    let today = local(now).date_naive();
    c.session = today;
    c.previous_session = today.pred_opt().unwrap();
    c.execution.session_start_minute = 0;
    c.execution.session_end_minute = 1439;
    let archive_pw = dir.join("archive.pw");
    fs::write(&archive_pw, "test-password\n").unwrap();
    fs::set_permissions(&archive_pw, fs::Permissions::from_mode(0o600)).unwrap();
    c.market_archive = Some(MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1:1/nivra_market".into(),
        password_file: archive_pw,
        retention: Default::default(),
    });
    let dash_token = dir.join("dash.token");
    fs::write(&dash_token, "0123456789abcdef0123456789abcdef\n").unwrap();
    fs::set_permissions(&dash_token, fs::Permissions::from_mode(0o600)).unwrap();
    c.dashboard_token_file = dash_token;
    (c, cfg)
}

fn activate_plan(db: &Connection, plan: &serde_json::Value) {
    let mut plan = plan.clone();
    let id = plan["decision_id"].as_str().unwrap().to_owned();
    let attempt = format!("fixture-attempt-{id}");
    plan["decision_owner"] = serde_json::json!("pi");
    plan["attempt_id"] = serde_json::json!(attempt);
    let cash = nivra_store::sleeve_writer::read(db, nivra_core::sleeve::Sleeve::Cash).unwrap();
    plan["sleeve_writers"] = serde_json::json!({"cash": cash});
    let body = plan.to_string();
    db.execute(
        "INSERT INTO planner_plan VALUES(?,?)",
        rusqlite::params![id, body],
    )
    .unwrap();
    db.execute(
        "INSERT INTO planner_attempt_log VALUES(?,?,'{}','planned',?)",
        rusqlite::params![
            attempt,
            format!("fixture-event-{id}"),
            serde_json::json!({"decision_id":id,"plan_sha256":digest(body.as_bytes())}).to_string()
        ],
    )
    .unwrap();
    let control: String = db
        .query_row(
            "SELECT body FROM planner_event_control WHERE id=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let mut control: serde_json::Value = serde_json::from_str(&control).unwrap();
    control["active"] = plan["decision_id"].clone();
    db.execute(
        "UPDATE planner_event_control SET body=? WHERE id=1",
        [control.to_string()],
    )
    .unwrap();
}

fn seed_open_position(c: &Config, cfg: &planner::PlannerConfig, inst: &Instrument, at: i64) {
    let mut db = open_book(c).unwrap();
    ensure_actions(&db).unwrap();
    let mut p = load_wide(&mut db, c).unwrap();
    redecision::initialize(&mut db, c, &p, Some(cfg), at).unwrap();
    let q = quote(at, 100);
    p.execute_plan(
        at,
        inst,
        &q,
        true,
        5,
        Price::parse("105").unwrap(),
        nivra_core::execution::ExitIntent {
            stop: Some(Price::parse("96").unwrap()),
            target: None,
            time: None,
        },
        "seed",
    )
    .unwrap()
    .unwrap();
    persist(&mut db, c, &p, at, None, None, "seed_position").unwrap();
}

fn quote_body_json(inst: &Instrument, bid: f64, ask: f64, receipt: i64) -> String {
    serde_json::json!({
        "status": "success",
        "data": {
            "row": {
                "instrument_token": inst.key,
                "symbol": inst.symbol,
                "timestamp": receipt,
                "last_price": bid,
                "volume": 100_000,
                "lower_circuit_limit": 50.0,
                "upper_circuit_limit": 150.0,
                "depth": {
                    "buy": [{"price": bid, "quantity": 1000}],
                    "sell": [{"price": ask, "quantity": 1000}]
                }
            }
        }
    })
    .to_string()
}

fn held_read(inst: &Instrument, bid: f64, ask: f64, receipt: i64) -> Completed {
    Completed {
        request: Request {
            kind: ReadKind::Held,
            instruments: vec![inst.clone()],
        },
        rows: Ok(FetchedQuoteRows::from_raw(
            receipt - 1,
            receipt,
            quote_body_json(inst, bid, ask, receipt),
        )),
    }
}

fn plan_read(inst: &Instrument, bid: f64, ask: f64, receipt: i64) -> Completed {
    Completed {
        request: Request {
            kind: ReadKind::Plan,
            instruments: vec![inst.clone()],
        },
        rows: Ok(FetchedQuoteRows::from_raw(
            receipt - 1,
            receipt,
            quote_body_json(inst, bid, ask, receipt),
        )),
    }
}

fn buy_plan(c: &Config, candidate: &Instrument, held: &Instrument) -> serde_json::Value {
    let input = serde_json::json!({"allowlist": [held, candidate]});
    serde_json::json!({
        "decision_id": "plan-buy-during-degraded-run",
        "session_binding": book_binding(c).unwrap(),
        "input_hash": digest(&serde_json::to_vec(&input).unwrap()),
        "input": input,
        "fake": false,
        "dry_run": false,
        "valid_until_ms": millis() + 60_000,
        "verdicts": [{
            "index": 0,
            "units": 2,
            "reason": "",
            "action": {
                "side": "buy",
                "instrument_key": candidate.key,
                "units": 2,
                "max_price": "101",
                "rationale": "fixture",
                "exit_intent": {"stop": "95", "target": "110"}
            }
        }]
    })
}

/// Fill the real spool past its 64 MiB page bound with valid envelopes. The
/// writer's first queued receipt is valid, so its worker keeps it while the
/// archive is unreachable and cannot free pages for the next stage.
fn fill_spool(path: &Path, inst: &Instrument, receipt: i64) {
    let spool = Connection::open(path).unwrap();
    spool
        .execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=OFF;
            CREATE TABLE IF NOT EXISTS batches(id INTEGER PRIMARY KEY, raw TEXT NOT NULL);",
        )
        .unwrap();
    spool.pragma_update(None, "max_page_count", 16_384).unwrap();
    for pad in [4_000, 1_000, 100, 1] {
        let body = serde_json::json!({
            "status": "success",
            "data": {
                "row": {
                    "instrument_token": inst.key,
                    "symbol": inst.symbol,
                    "timestamp": receipt,
                    "last_price": 100.0
                }
            },
            "pad": "x".repeat(pad)
        })
        .to_string();
        let raw = serde_json::json!({
            "source": "upstox-readonly-v1",
            "purpose": "scanner",
            "requested_ms": receipt - 1,
            "received_ms": receipt,
            "body": body
        })
        .to_string();
        // Autocommit each row: a failed insert must leave the earlier rows
        // committed and the page budget spent.
        while spool
            .execute("INSERT INTO batches(raw) VALUES(?1)", [&raw])
            .is_ok()
        {}
    }
}

/// T1.6: when the spool fills while Postgres is down, a fresh held-position
/// protective exit still runs, durably, with the original receipt time. The
/// book records an explicit gap instead of a reference it cannot honour, and
/// a saved buy plan is refused.
#[test]
fn controller_protects_and_refuses_new_buys_when_archive_spool_fills() {
    let d = tempfile::tempdir().unwrap();
    let (c, cfg) = setup_controller_config(d.path());
    let held = instrument(1);
    let candidate = instrument(2);
    let seed_at = millis() - 10_000;
    seed_open_position(&c, &cfg, &held, seed_at);

    let db = open_book(&c).unwrap();
    ensure_actions(&db).unwrap();
    activate_plan(&db, &buy_plan(&c, &candidate, &held));
    drop(db);

    fill_spool(&c.directory.join("archive-spool.sqlite"), &held, seed_at);

    let mut controller = Controller::start_for_test(&c).unwrap();
    assert!(controller.archive.is_some());

    let receipt = millis();
    controller
        .commit_read(held_read(&held, 95.0, 95.2, receipt))
        .unwrap();
    assert!(
        controller.archive_degraded.is_some(),
        "a receipt stage failure must degrade the archive, not stop protection"
    );

    // Stop-loss at 96 exits the position, and the sell keeps the tick's receipt.
    assert!(controller.p.positions.is_empty());
    assert_eq!(controller.p.fills.len(), 2);
    assert!(controller.p.fills[1].at >= receipt);

    // The ledger must not publish a reference for bytes the archive never took.
    let missing_refs: i64 = controller
        .db
        .query_row(
            "SELECT count(*) FROM ticks WHERE event='wide_quotes'
             AND json_extract(body,'$.kind')='market_archive_quote'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(missing_refs, 0);
    let (gap_receipt, gap_body, gap_event): (Option<i64>, String, String) = controller
        .db
        .query_row(
            "SELECT receipt,body,event FROM ticks WHERE event='archive_quote_gap'
             ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(gap_receipt, Some(receipt));
    assert_eq!(gap_event, "archive_quote_gap");
    let gap: serde_json::Value = serde_json::from_str(&gap_body).unwrap();
    assert_eq!(gap["kind"], "archive_quote_gap");
    assert_eq!(gap["received_ms"], receipt);
    assert_eq!(gap["reason"], "archive_spool_unavailable");

    // The durable state, not just the in-memory book, holds the protective exit.
    let state: String = controller
        .db
        .query_row("SELECT body FROM state WHERE id=1", [], |r| r.get(0))
        .unwrap();
    let durable: Portfolio = serde_json::from_str(&state).unwrap();
    assert!(durable.positions.is_empty());
    assert_eq!(durable.fills.len(), 2);

    // A saved plan buy cannot take new risk while its evidence is missing.
    let buy_receipt = millis();
    controller
        .commit_read(plan_read(&candidate, 100.0, 100.1, buy_receipt))
        .unwrap();
    assert!(
        controller.p.positions.is_empty(),
        "new buy must be blocked without archived evidence"
    );
    let verdict: String = controller
        .db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='plan-buy-during-degraded-run' AND idx=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(verdict, "archive_unavailable");

    controller.stop_archive().unwrap();
}

/// T1.6: an unopenable spool must not keep the controller from starting. The
/// held position is still protected and the same gap/refusal rules apply.
#[test]
fn controller_starts_and_protects_when_archive_spool_fails_at_startup() {
    let d = tempfile::tempdir().unwrap();
    let (c, cfg) = setup_controller_config(d.path());
    let held = instrument(1);
    let candidate = instrument(2);
    let seed_at = millis() - 10_000;
    seed_open_position(&c, &cfg, &held, seed_at);
    let db = open_book(&c).unwrap();
    ensure_actions(&db).unwrap();
    activate_plan(&db, &buy_plan(&c, &candidate, &held));
    drop(db);

    // A directory where the spool file belongs makes Writer::start fail.
    fs::create_dir_all(c.directory.join("archive-spool.sqlite")).unwrap();

    let mut controller = Controller::start_for_test(&c).unwrap();
    assert!(controller.archive.is_none());
    assert!(controller.archive_degraded.is_some());

    let receipt = millis();
    controller
        .commit_read(held_read(&held, 95.0, 95.2, receipt))
        .unwrap();
    assert!(controller.p.positions.is_empty());
    assert_eq!(controller.p.fills.len(), 2);

    let gap_receipt: Option<i64> = controller
        .db
        .query_row(
            "SELECT receipt FROM ticks WHERE event='archive_quote_gap' ORDER BY id DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(gap_receipt, Some(receipt));

    controller
        .commit_read(plan_read(&candidate, 100.0, 100.1, millis()))
        .unwrap();
    assert!(controller.p.positions.is_empty());
    let verdict: String = controller
        .db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='plan-buy-during-degraded-run' AND idx=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(verdict, "archive_unavailable");
}

/// T1.6: the gap the controller raised ends when the spool can be opened
/// again. Until then the book keeps protecting and refuses new risk.
#[test]
fn controller_ends_the_archive_gap_when_the_spool_returns() {
    let d = tempfile::tempdir().unwrap();
    let (c, cfg) = setup_controller_config(d.path());
    let held = instrument(1);
    let seed_at = millis() - 10_000;
    seed_open_position(&c, &cfg, &held, seed_at);
    let spool = c.directory.join("archive-spool.sqlite");
    fs::create_dir_all(&spool).unwrap();

    let mut controller = Controller::start_for_test(&c).unwrap();
    assert!(controller.archive.is_none());
    assert!(controller.archive_degraded.is_some());
    assert_eq!(controller.buy_gate(), Some("archive_unavailable"));

    // The gap is raised once, not once per read.
    let first = millis();
    controller
        .commit_read(held_read(&held, 100.0, 100.2, first))
        .unwrap();
    controller
        .commit_read(held_read(&held, 100.0, 100.2, millis()))
        .unwrap();
    let gaps: i64 = controller
        .db
        .query_row(
            "SELECT count(*) FROM ticks WHERE event='archive_quote_gap'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(gaps, 2, "each unstageable receipt is its own gap");

    // Storage is usable again, but the retry waits for its own deadline.
    fs::remove_dir(&spool).unwrap();
    controller.record_archive_gaps(millis()).unwrap();
    assert!(
        controller.archive.is_none(),
        "the retry is bounded so a broken disk is not retried every pass"
    );

    controller
        .record_archive_gaps(millis() + ARCHIVE_RESTART_MS)
        .unwrap();
    assert!(controller.archive.is_some(), "the spool came back");
    assert_eq!(controller.buy_gate(), None);

    // The next receipt is durable evidence again: a reference, not a gap.
    let receipt = millis();
    controller
        .commit_read(held_read(&held, 105.0, 105.2, receipt))
        .unwrap();
    let reference: i64 = controller
        .db
        .query_row(
            "SELECT count(*) FROM ticks WHERE event='wide_quotes'
             AND json_extract(body,'$.kind')='market_archive_quote'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reference, 1);
    let gaps_after: i64 = controller
        .db
        .query_row(
            "SELECT count(*) FROM ticks WHERE event='archive_quote_gap'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(gaps_after, gaps, "no new gap after recovery");
    controller.stop_archive().unwrap();
}

/// A controller whose session is a fixed trading date, so a preparation pass
/// can be driven without the wall clock deciding whether the exchange is open.
fn fixed_session_controller(dir: &Path, at: i64) -> Config {
    let (mut c, _) = setup_controller_config(dir);
    let day = local(at).date_naive();
    c.session = day;
    c.previous_session = day.pred_opt().unwrap();
    c.history_preparation_enabled = true;
    c.history_preparation_check_interval_ms = 60_000;
    c
}

/// T1.10: the archive connects with a three second timeout, longer than the two
/// second executable-quote window. Coverage and volume reads therefore run on
/// their own thread; the pass that starts one returns at once and keeps
/// evaluating protective exits.
#[test]
fn an_archive_coverage_read_never_waits_on_the_controller_thread() {
    let d = tempfile::tempdir().unwrap();
    let at = start();
    let mut c = fixed_session_controller(d.path(), at);
    // A peer that accepts the connection and never speaks. A read on this
    // thread could not finish, so a pass that returns is a pass that did not
    // wait for the archive.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            std::thread::sleep(Duration::from_secs(30));
            drop(stream);
        }
    });
    c.market_archive.as_mut().unwrap().url =
        format!("postgresql://nivra@127.0.0.1:{port}/nivra_market");

    let mut controller = Controller::start_for_test(&c).unwrap();
    controller.admit_universe_for_test(universe::Universe::test_fixture(
        c.session,
        vec![instrument(1)],
        at,
    ));
    // 16:00 exchange time: inside the recovery window, after the late-start
    // window, so this pass reads coverage and starts no download.
    let now = session_minute_ms(&c, 960).unwrap();
    let t = Now {
        now,
        day: c.session,
        m: 960,
    };
    let passed = std::time::Instant::now();
    controller.prepare_history(t).unwrap();
    let spent = passed.elapsed();
    assert!(
        controller.pending_coverage.is_some(),
        "the read runs on its own thread"
    );
    assert!(
        spent < Duration::from_millis(750),
        "the pass waited {spent:?} on the archive"
    );
    // The next pass does not wait for the pending read either.
    controller.prepare_history(t).unwrap();
    assert!(controller.pending_coverage.is_some());
    controller.stop_archive().unwrap();
}

/// T1.10: both finished reads land on a later pass, so the controller never
/// blocks on the archive to report coverage or to rank the scanner.
#[test]
fn finished_archive_reads_land_on_a_later_pass() {
    let d = tempfile::tempdir().unwrap();
    let at = start();
    let c = fixed_session_controller(d.path(), at);
    let mut controller = Controller::start_for_test(&c).unwrap();
    controller.admit_universe_for_test(universe::Universe::test_fixture(
        c.session,
        vec![instrument(1)],
        at,
    ));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    // Midnight is outside both preparation windows, so only the volume load is
    // due. The fixture archive refuses the connection at once.
    let volume = Now {
        now: session_minute_ms(&c, 0).unwrap(),
        day: c.session,
        m: 0,
    };
    while !controller.volume_history_for_test().0 {
        controller.prepare_history(volume).unwrap();
        assert!(
            std::time::Instant::now() < deadline,
            "the volume read never reached the scanner"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        controller
            .volume_history_for_test()
            .1
            .iter()
            .all(Option::is_none),
        "an unreadable archive invents no traded value"
    );
    assert_eq!(
        controller.history_status["reason"], "preparation_not_started",
        "a volume load is not a coverage recheck"
    );
    // 16:00 exchange time: inside the recovery window, after the late-start
    // window, so this pass rechecks coverage and starts no download.
    let recovery = Now {
        now: session_minute_ms(&c, 960).unwrap(),
        day: c.session,
        m: 960,
    };
    while controller.history_status["target_session"] != c.session.to_string() {
        controller.prepare_history(recovery).unwrap();
        assert!(
            std::time::Instant::now() < deadline,
            "the coverage read never reached the status: {}",
            controller.history_status
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        controller.history_status["failure"], "history_coverage_unreadable",
        "the report names the unreadable archive"
    );
    assert_eq!(controller.history_status["status"], "UNKNOWN");
    controller.stop_archive().unwrap();
}

/// A controller whose archive accepts the connection and then never answers.
fn hung_archive(c: &mut Config) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            std::thread::sleep(Duration::from_secs(30));
            drop(stream);
        }
    });
    c.market_archive.as_mut().unwrap().url =
        format!("postgresql://nivra@127.0.0.1:{port}/nivra_market");
}

/// T1.10: the daily-volume read feeds only the scanner's ranking, and it waits
/// on the same three second archive connect timeout, so it runs off the
/// controller thread for the same reason as the coverage recheck.
#[test]
fn a_daily_volume_read_never_waits_on_the_controller_thread() {
    let d = tempfile::tempdir().unwrap();
    let at = start();
    let mut c = fixed_session_controller(d.path(), at);
    hung_archive(&mut c);
    let mut controller = Controller::start_for_test(&c).unwrap();
    controller.admit_universe_for_test(universe::Universe::test_fixture(
        c.session,
        vec![instrument(1)],
        at,
    ));
    // Midnight is outside both preparation windows, so only the volume load is
    // due on this pass.
    let t = Now {
        now: session_minute_ms(&c, 0).unwrap(),
        day: c.session,
        m: 0,
    };
    let passed = std::time::Instant::now();
    controller.prepare_history(t).unwrap();
    let spent = passed.elapsed();
    assert!(
        controller.pending_coverage.is_some(),
        "the volume read runs on its own thread"
    );
    assert!(
        spent < Duration::from_millis(750),
        "the pass waited {spent:?} on the archive"
    );
    assert_eq!(
        controller.history_status["reason"], "preparation_not_started",
        "a volume load is not a coverage recheck"
    );
    controller.stop_archive().unwrap();
}

/// #76: a saved action trades only on the session's dated instrument master.
/// A key the master lists as suspended, and a plan sized on another day's
/// tick, are refused by name in the lane turn, before a quote is read; today's
/// date, tick, lot and suspension stay the only authority.
#[test]
fn a_plan_action_outside_the_dated_master_is_refused_by_name() {
    let d = tempfile::tempdir().unwrap();
    let (c, cfg) = setup_controller_config(d.path());
    let held = instrument(1);
    let candidate = instrument(2);
    let seed_at = millis() - 10_000;
    seed_open_position(&c, &cfg, &held, seed_at);
    let db = open_book(&c).unwrap();
    ensure_actions(&db).unwrap();
    let mut plan = buy_plan(&c, &candidate, &held);
    activate_plan(&db, &plan);
    drop(db);

    let mut controller = Controller::start_for_test(&c).unwrap();
    let master = |terms: Vec<(&Instrument, Terms)>| {
        SessionMaster::new(
            c.session,
            "nse_cm_security+upstox_bod+upstox_suspended",
            "fixture",
            millis(),
            terms
                .into_iter()
                .map(|(instrument, terms)| (instrument.key.clone(), terms))
                .collect(),
        )
    };
    let at = millis();
    // The session's master lists the candidate as suspended. It is not in the
    // tradeable universe, so no quote exists; the lane must name the reason.
    controller.admit_universe_for_test(universe::Universe::test_fixture_with_authority(
        c.session,
        Vec::new(),
        master(vec![(&candidate, Terms::new(candidate.tick, 1, true))]),
        at,
    ));
    controller.plan_read(true, at).unwrap();
    let verdict: String = controller
        .db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='plan-buy-during-degraded-run' AND idx=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(verdict, nivra_core::instruments::SUSPENDED);
    let refusal: String = controller
        .db
        .query_row(
            "SELECT reason FROM planner_refusal WHERE decision='plan-buy-during-degraded-run' AND idx=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(refusal, nivra_core::instruments::SUSPENDED);

    // A plan sized on the previous day's tick cannot trade today: the master
    // records a different tick for the same key.
    plan["decision_id"] = serde_json::json!("plan-tick-from-another-day");
    let stale = plan["input"]["allowlist"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|row| row["key"] == candidate.key)
        .unwrap();
    stale["tick"] = serde_json::json!("0.10");
    plan["input_hash"] = serde_json::json!(digest(&serde_json::to_vec(&plan["input"]).unwrap()));
    activate_plan(&controller.db, &plan);
    controller.admit_universe_for_test(universe::Universe::test_fixture_with_authority(
        c.session,
        vec![candidate.clone()],
        master(vec![(&candidate, Terms::new(candidate.tick, 1, false))]),
        at,
    ));
    controller.plan_read(true, at + 2_001).unwrap();
    let stale_tick: String = controller
        .db
        .query_row(
            "SELECT verdict FROM planner_action WHERE decision='plan-tick-from-another-day' AND idx=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stale_tick, "instrument_tick_authority_changed");

    // An F&O key is authorised by the dated option catalogue, not the cash
    // master, so the cash date never refuses an option.
    let mut option_plan = plan.clone();
    option_plan["input"] = serde_json::json!({"allowlist": []});
    let master_terms = master(vec![(&candidate, Terms::new(candidate.tick, 1, false))]);
    assert_eq!(
        crate::runtime::wide::authority_refusal(
            Some(&master_terms),
            c.session,
            &option_plan,
            "NSE_FO|NIFTY26OCT26000CE",
        ),
        None
    );
}
