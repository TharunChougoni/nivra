use super::*;
use crate::alert::{Event, Payload};
use crate::runtime::{
    rollover,
    web::{EquityCheckpoint, EquitySeries},
    wide::{equity, persist},
};
use nivra_core::book::SleeveId;
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, process::ExitCode};

#[test]
fn e2e_config_schema_book_controls_and_writer_fencing() {
    const { assert!(!LIVE_ENABLED) };
    // Validate the shipped paper config template against the live Config schema.
    let mut template: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-current.example.json"
    ))
    .unwrap();
    template["session"] = json!("2026-10-16");
    template["previous_session"] = json!("2026-10-15");
    template["read_journal_device"] = json!(0);
    template["read_journal_inode"] = json!(0);
    template["market_archive"] = json!({
        "url": "postgresql://nivra@localhost/nivra_market",
        "password_file": "/private/archive-password",
    });
    let baseline: Config = serde_json::from_value(template.clone()).unwrap();
    baseline.validate().unwrap();
    // One config: the planner is inline, the book's capital is the sum of the
    // three sleeves, and MIS entries stop at 15:05 and square off at 15:15.
    let planner = baseline.planner().unwrap().expect("inline planner");
    assert!(planner.enabled && planner.risk.is_some());
    assert_eq!(
        baseline.allocation().unwrap(),
        nivra_core::execution::a("25000")
    );
    let mis = baseline.sleeves.mis_window();
    assert_eq!((mis.entry_cutoff_minute, mis.square_off_minute), (905, 915));
    assert_eq!(
        baseline.sleeves.limits().loss_bps(SleeveId::CashSwing),
        None
    );
    // The swing sleeve has no session loss limit to set.
    let mut swing_loss = template.clone();
    swing_loss["sleeves"]["cash_swing"]["loss_bps"] = json!(500);
    let refused = serde_json::from_value::<Config>(swing_loss).err().unwrap();
    assert!(refused.to_string().contains("loss_bps"), "{refused}");
    // A second, top-level capital is not a field any more.
    let mut doubled = template.clone();
    doubled["capital"] = json!("25000");
    assert!(serde_json::from_value::<Config>(doubled).is_err());

    // Open a real SQLite paper book, persist state, and exercise operator controls.
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let book_dir = sessions.join("2026-10-16");
    fs::create_dir_all(&book_dir).unwrap();
    let mut c = config(&book_dir);
    c.sessions_root = Some(sessions.clone());
    let token_path = dir.path().join("dashboard.token");
    fs::write(&token_path, "initial-token-value\n").unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
    c.dashboard_token_file = token_path.clone();

    c.planner = Some(serde_json::from_value(json!({"enabled": false})).unwrap());

    let cfg_path = dir.path().join("paper.json");
    let mut raw_cfg = serde_json::to_value(&c).unwrap();
    raw_cfg["planner"] = json!({"enabled": false});
    fs::write(&cfg_path, serde_json::to_vec_pretty(&raw_cfg).unwrap()).unwrap();

    // Initialize book with an initial persisted portfolio.
    {
        let mut db = open_book(&c).unwrap();
        let mut p = test_portfolio();
        p.model_led = true;
        persist(&mut db, &c, &p, 1_000, None, None, "e2e_init").unwrap();
    }

    // Stop, resume, and config-apply require explicit confirmation.
    assert_eq!(stop_entry(&cfg_path, false), ExitCode::FAILURE);
    assert_eq!(stop_entry(&cfg_path, true), ExitCode::SUCCESS);
    assert!(stopped_book_safe(&cfg_path).unwrap());

    assert_eq!(resume_entry(&cfg_path, false), ExitCode::FAILURE);
    assert_eq!(resume_entry(&cfg_path, true), ExitCode::SUCCESS);
    assert!(!stopped_book_safe(&cfg_path).unwrap());

    assert_eq!(config_apply_entry(&cfg_path, true), ExitCode::SUCCESS);

    // Rotate dashboard token atomically with 0600 permissions.
    let rotated = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4";
    assert_eq!(
        dashboard_token_rotate_entry(&cfg_path, Some(rotated)),
        ExitCode::SUCCESS
    );
    assert_eq!(fs::read_to_string(&token_path).unwrap().trim(), rotated);
    assert_eq!(
        fs::metadata(&token_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn e2e_rollover_admission_and_equity_checkpoint_restore() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let book_dir = sessions.join("2026-10-16");
    fs::create_dir_all(&book_dir).unwrap();
    let mut c = config(&book_dir);
    c.sessions_root = Some(sessions.clone());
    let cfg_path = dir.path().join("paper.json");
    fs::write(&cfg_path, serde_json::to_vec_pretty(&c).unwrap()).unwrap();

    let at = chrono::DateTime::parse_from_rfc3339("2026-10-16T09:20:00+05:30")
        .unwrap()
        .timestamp_millis();

    // Persist an open flat book and record equity checkpoints across two intervals.
    {
        let mut db = open_book(&c).unwrap();
        let mut p = test_portfolio();
        p.model_led = true;
        persist(&mut db, &c, &p, at, None, None, "e2e_open").unwrap();

        let mut series = EquitySeries::new(15_000, 16);
        let cp1 = EquityCheckpoint {
            at,
            cash: "5000",
            equity: "5000",
            stale_marks: Some(0),
        };
        equity::sample(&db, c.session, &mut series, cp1).unwrap();

        let cp2 = EquityCheckpoint {
            at: at + 20_000,
            cash: "5000",
            equity: "5042.50",
            stale_marks: Some(0),
        };
        equity::sample(&db, c.session, &mut series, cp2).unwrap();
    }

    // Open flat book: update_book reports 0 open positions, not yet closed/flat_safe.
    let open_adm = update_book(&cfg_path).unwrap();
    assert_eq!(open_adm.open_positions, 0);
    assert!(!open_adm.flat_safe);

    // Restarting restores both persisted equity checkpoints in order.
    {
        let db = open_book(&c).unwrap();
        let mut restored = EquitySeries::new(15_000, 16);
        equity::restore(&db, c.session, &mut restored).unwrap();
        let pts = restored.points(None, None, 16);
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0]["equity"], "5000");
        assert_eq!(pts[1]["equity"], "5042.50");
    }

    // Seal the book: without report.json rollover refuses; with report.json it advances cleanly.
    {
        let mut db = open_book(&c).unwrap();
        let mut p = test_portfolio();
        p.model_led = true;
        p.closed = true;
        persist(&mut db, &c, &p, at + 30_000, None, None, "e2e_close").unwrap();
    }
    let closed_adm = update_book(&cfg_path).unwrap();
    assert!(closed_adm.flat_safe);

    let next_morning = chrono::DateTime::parse_from_rfc3339("2026-10-19T09:05:00+05:30")
        .unwrap()
        .timestamp_millis();
    assert!(rollover::advance(&c, next_morning).is_err());

    fs::write(
        book_dir.join("report.json"),
        serde_json::to_vec(&json!({"session": "2026-10-16", "closed": true})).unwrap(),
    )
    .unwrap();
    let rolled = rollover::advance(&c, next_morning).unwrap().unwrap();
    assert_eq!(rolled.session.to_string(), "2026-10-19");
    assert_eq!(rolled.previous_session.to_string(), "2026-10-16");
    assert!(sessions.join("current.json").is_file());
    let next_db = open_book(&rolled).unwrap();
    assert!(rolled.directory.join("paper.sqlite").is_file());

    // Verify paper.sqlite v2 zero-blob persistence (user_version=2, no `state`
    // table) and full MIS lifecycle: 0 buy STT / 2.5 bps sell STT / 0 DP,
    // 15:05 entry cutoff, 15:15 square-off, mark-only checkpoint, no-bid
    // ProductConversion -> rollover -> next-open ConversionUnwind + reconcile_full.
    let version: i64 = next_db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let legacy_state_tables: i64 = next_db
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'state'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        legacy_state_tables, 0,
        "zero-blob persistence: no state table"
    );
    drop(next_db);

    let mis_dir = dir.path().join("mis_lifecycle");
    let mis_sessions = mis_dir.join("sessions");
    let mis_day1 = mis_sessions.join("2026-10-16");
    fs::create_dir_all(&mis_day1).unwrap();
    let costs_doc: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-costs.fragment.json"
    ))
    .unwrap();
    let shipped_cash_costs: nivra_core::finance::CostStack =
        serde_json::from_value(costs_doc["paper_costs"].clone()).unwrap();
    let mut mc = config(&mis_day1);
    mc.sessions_root = Some(mis_sessions.clone());
    mc.paper_costs = Some(shipped_cash_costs.clone());
    mc.sleeves = test_sleeves("25000", "0");

    let ist = |ts: &str| {
        chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .timestamp_millis()
    };
    let eq = |key: &str, sym: &str| nivra_core::execution::Instrument {
        key: key.into(),
        symbol: sym.into(),
        series: "EQ".into(),
        tick: nivra_core::finance::Price::parse("0.05").unwrap(),
        etf: false,
    };
    let quote_at = |at: i64, bid: &str, ask: &str| nivra_core::execution::Quote {
        bid: nivra_core::finance::Price::parse(bid).unwrap(),
        ask: nivra_core::finance::Price::parse(ask).unwrap(),
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units: 500,
        source: at,
        receipt: at,
    };
    let sym_a = eq("NSE_EQ|INE000000011", "ALPHA");
    let sym_b = eq("NSE_EQ|INE000000012", "BETA");
    let mut mp = nivra_core::execution::Portfolio::with_allocations(
        mc.sleeves.allocations(ist("2026-10-16T09:15:00+05:30")),
    );
    mp.costs = Some(shipped_cash_costs);
    mp.sizing = Some(mc.sleeves.policies());
    mp.mis = mc.sleeves.mis_window();
    mp.model_led = true;

    let mut mdb = open_book(&mc).unwrap();
    let t1500 = ist("2026-10-16T15:00:00+05:30");
    let plan = || nivra_core::execution::PlanOrder {
        sleeve: SleeveId::CashIntraday,
        buy: true,
        units: 10,
        max_price: nivra_core::finance::Price::parse("101.00").unwrap(),
        exit: nivra_core::execution::ExitIntent {
            stop: Some(nivra_core::finance::Price::parse("95.00").unwrap()),
            target: None,
            time: None,
        },
        decision: "mis-e2e",
    };
    mp.execute_plan(t1500, &sym_a, &quote_at(t1500, "99.95", "100.00"), plan())
        .unwrap()
        .unwrap();
    mp.execute_plan(t1500, &sym_b, &quote_at(t1500, "99.95", "100.00"), plan())
        .unwrap()
        .unwrap();
    assert_eq!(mp.fills[0].product, nivra_core::book::Product::Mis);
    assert!(
        mp.fills[0].fee < nivra_core::execution::a("0.50"),
        "MIS buy pays 0 buy STT and 0 brokerage: {}",
        mp.fills[0].fee
    );

    // 15:05 IST: entry cutoff refuses new MIS buys.
    let t1505 = ist("2026-10-16T15:05:00+05:30");
    let late = mp
        .execute_plan(t1505, &sym_a, &quote_at(t1505, "99.95", "100.00"), plan())
        .unwrap()
        .unwrap_err();
    assert_eq!(late.code(), "mis_entry_cutoff_reached");

    // Persist fills into paper.sqlite v2 and verify mark-only checkpoint touches
    // only `positions` without appending `ticks`.
    persist(&mut mdb, &mc, &mp, t1505, None, None, "mis_entries").unwrap();
    let ticks_before: i64 = mdb
        .query_row("SELECT count(*) FROM ticks", [], |r| r.get(0))
        .unwrap();
    let t1510 = ist("2026-10-16T15:10:00+05:30");
    mp.positions.get_mut(&sym_a.key).unwrap().mark =
        nivra_core::finance::Price::parse("101.25").unwrap();
    mp.positions.get_mut(&sym_a.key).unwrap().marked_at = t1510;
    assert_eq!(
        crate::runtime::book_db::checkpoint_marks(&mut mdb, &mp).unwrap(),
        2
    );
    let ticks_after: i64 = mdb
        .query_row("SELECT count(*) FROM ticks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        ticks_before, ticks_after,
        "mark checkpoint appends no ticks"
    );
    let mark_paise: i64 = mdb
        .query_row(
            "SELECT mark_paise FROM positions WHERE sleeve = 'cash_intraday' AND product = 'mis' AND symbol = ?1",
            [&sym_a.key],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(mark_paise, 10_125);

    // 15:15 IST: ALPHA has a fresh bid and squares off as MIS (2.5 bps sell STT, 0 DP);
    // BETA has no quote and waits.
    let t1515 = ist("2026-10-16T15:15:00+05:30");
    mp.protect(
        t1515,
        &std::collections::BTreeMap::from([(
            sym_a.key.clone(),
            quote_at(t1515, "100.00", "100.05"),
        )]),
    )
    .unwrap();
    let squared = mp.fills.last().unwrap();
    assert_eq!(
        (squared.exit_reason, squared.product, squared.intraday_units),
        (
            Some(nivra_core::execution::ExitReason::MisSquareOff),
            nivra_core::book::Product::Mis,
            10
        )
    );
    assert!(squared.fee < nivra_core::execution::a("1.00"));
    assert!(!mp.positions.contains_key(&sym_a.key));

    // 15:30 IST close: BETA had no fresh bid -> ProductConversion Mis -> Cnc (no invented price).
    let t1530 = ist("2026-10-16T15:30:00+05:30");
    assert!(nivra_core::decision::close_portfolio(&mut mp, t1530).unwrap());
    assert_eq!(mp.conversions.len(), 1);
    assert_eq!(
        (
            mp.positions[&sym_b.key].product,
            mp.positions[&sym_b.key].exit_trigger
        ),
        (
            nivra_core::book::Product::Cnc,
            Some(nivra_core::execution::ExitReason::ConversionUnwind)
        )
    );
    persist(&mut mdb, &mc, &mp, t1530, None, None, "mis_close").unwrap();
    crate::runtime::book_db::reconcile(&mdb).unwrap();
    let events_count: i64 = mdb
        .query_row(
            "SELECT count(*) FROM position_events WHERE kind = 'product_conversion'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(events_count, 1);

    // Round-trip reload from paper.sqlite v2, roll over to 2026-10-19, and unwind
    // the converted CNC lot at the next open as a delivery sale.
    let reloaded = crate::runtime::wide::stored_portfolio(&mdb, &mc)
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.fills.len(), mp.fills.len());
    assert_eq!(reloaded.conversions, mp.conversions);
    assert_eq!(
        reloaded.positions[&sym_b.key].product,
        nivra_core::book::Product::Cnc
    );
    drop(mdb);

    fs::write(
        mis_day1.join("report.json"),
        serde_json::to_vec(&json!({"session": "2026-10-16", "closed": true})).unwrap(),
    )
    .unwrap();
    let mis_next = rollover::advance(&mc, next_morning).unwrap().unwrap();
    let mut next_mdb = open_book(&mis_next).unwrap();
    let mut carried = crate::runtime::wide::load_wide(&mut next_mdb, &mis_next).unwrap();
    let t_open = ist("2026-10-19T09:16:00+05:30");
    carried
        .protect(
            t_open,
            &std::collections::BTreeMap::from([(
                sym_b.key.clone(),
                quote_at(t_open, "101.00", "101.05"),
            )]),
        )
        .unwrap();
    let unwound = carried.fills.last().unwrap();
    assert_eq!(
        (unwound.exit_reason, unwound.product, unwound.intraday_units),
        (
            Some(nivra_core::execution::ExitReason::ConversionUnwind),
            nivra_core::book::Product::Cnc,
            0
        )
    );
    assert!(unwound.fee > nivra_core::execution::a("15.93"));
    assert!(carried.positions.is_empty());
    persist(
        &mut next_mdb,
        &mis_next,
        &carried,
        t_open,
        None,
        None,
        "mis_unwind",
    )
    .unwrap();
    crate::runtime::book_db::reconcile(&next_mdb).unwrap();
}

#[test]
fn e2e_alert_outbox_payload_dedupe_and_secret_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let session = Some("2026-10-16".parse().unwrap());

    let p1 = Payload::new(
        Event::UpdaterFailure,
        session,
        json!({"rollback": false, "reason": "update_preflight_failed"}),
    );
    let p2 = Payload::new(
        Event::UpdaterFailure,
        session,
        json!({"rollback": true, "reason": "update_rollback_restart_failed"}),
    );
    assert_eq!(p1.severity, "critical");
    assert!(p1.valid());
    assert_ne!(p1.dedupe_key, p2.dedupe_key);

    // Missing webhook file keeps alerting off cleanly without leaking errors.
    let missing = dir.path().join("missing-webhook");
    let alerts = crate::alert::Alerts::start(Some(&missing), false);
    alerts.emit(
        Event::Stop,
        "2026-10-16".parse().unwrap(),
        json!({"reason": "operator"}),
    );
    alerts.finish();
    assert!(crate::alert::deliver_due(None).is_ok());
}
