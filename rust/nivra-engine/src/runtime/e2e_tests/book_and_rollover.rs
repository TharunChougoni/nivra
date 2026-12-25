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
        nivra_core::execution::a("500000")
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
    // `sessions_root` is never serialized; without it the file falls back
    // to `$HOME/nivra-data/sessions`.
    raw_cfg["sessions_root"] = json!(sessions);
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
        // A pre-upgrade session has account history only.
        let old = rusqlite::Connection::open(c.directory.join("equity.sqlite")).unwrap();
        old.execute_batch("CREATE TABLE equity_point(at INTEGER,session TEXT,cash TEXT,equity TEXT,stale_marks INTEGER,PRIMARY KEY(session,at))").unwrap();
        old.execute(
            "INSERT INTO equity_point VALUES(?,?,'5000','5000',0)",
            rusqlite::params![at, c.session.to_string()],
        )
        .unwrap();
        drop(old);
        let equity_db = equity::open(&c.directory).unwrap();
        equity::restore(&equity_db, c.session, &mut series).unwrap();

        let sleeves = equity::sleeves(&p, at + 20_000).unwrap();
        let total = sleeves
            .values()
            .try_fold(nivra_core::finance::Amount::ZERO, |sum, s| {
                sum.checked_add(s.equity)
            })
            .unwrap();
        assert_eq!(total, p.equity().unwrap(), "sleeves add up to the account");
        let cp2 = EquityCheckpoint {
            sleeves: Some(&sleeves),
            at: at + 20_000,
            cash: "5000",
            equity: "5042.50",
            stale_marks: Some(0),
        };
        equity::sample(&equity_db, c.session, &mut series, cp2).unwrap();
    }

    // Open flat book: update_book reports 0 open positions, not yet closed/flat_safe.
    let open_adm = update_book(&cfg_path).unwrap();
    assert_eq!(open_adm.open_positions, 0);
    assert!(!open_adm.flat_safe);

    // Restarting restores both persisted equity checkpoints in order.
    {
        let mut restored = EquitySeries::new(15_000, 16);
        equity::restore(
            &equity::open(&c.directory).unwrap(),
            c.session,
            &mut restored,
        )
        .unwrap();
        let pts = restored.points(None, None, 16);
        assert_eq!(pts.len(), 2);
        assert_eq!(pts[0]["equity"], "5000");
        assert!(pts[0]["sleeves"].is_null());
        assert_eq!(pts[1]["sleeves"].as_object().unwrap().len(), 3);
        assert_eq!(pts[1]["sleeves"]["cash_swing"]["stale_marks"], 0);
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

/// An edit to the paper config after the close binds the next session's
/// book at its rollover, which reads the file again and checks the closed
/// book against its own anchor. The host shape: a book bound to a sleeve
/// that risks more per trade than its daily loss limit, closed while it
/// carries a lot. The release loads that file, installs on the closed book
/// after the edit, restarts on it, and rolls it over onto the edit.
#[test]
fn e2e_a_config_edit_after_the_close_binds_the_next_session() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let book_dir = sessions.join("2026-10-16");
    fs::create_dir_all(&book_dir).unwrap();
    let cfg_path = dir.path().join("paper.json");
    // `sessions_root` and `planner` are read from the file but never serialized.
    let write = |c: &Config| {
        let mut raw = serde_json::to_value(c).unwrap();
        raw["sessions_root"] = json!(sessions);
        raw["planner"] = json!({"enabled": false});
        fs::write(&cfg_path, serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
    };
    let config_check = || {
        crate::runtime::planner::entry(crate::runtime::planner::Command::ConfigCheck {
            config: cfg_path.clone(),
        })
    };
    let costs: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-costs.fragment.json"
    ))
    .unwrap();
    let mut original = config(&book_dir);
    original.sessions_root = Some(sessions.clone());
    original.paper_costs = Some(serde_json::from_value(costs["paper_costs"].clone()).unwrap());
    original.sleeves = test_sleeves("25000", "0");
    original.sleeves.options.sizing.risk_per_trade_bps = 2500;
    original.sleeves.options.loss_bps = 1000;
    write(&original);
    // A key this build no longer reads is named in the refusal, its value never.
    let mut stale: serde_json::Value =
        serde_json::from_slice(&fs::read(&cfg_path).unwrap()).unwrap();
    stale["planner"]["quiet_ms"] = json!(120_000);
    let stale_path = dir.path().join("stale.json");
    fs::write(&stale_path, serde_json::to_vec(&stale).unwrap()).unwrap();
    assert_eq!(
        Config::read(&stale_path)
            .err()
            .map(|e| e.to_string())
            .as_deref(),
        Some("config_invalid field=quiet_ms")
    );
    // The release loads the host's file: the daily loss room caps each buy.
    // `config-check` refuses it, so no new file is written that way.
    let c = Config::read(&cfg_path).unwrap();
    c.validate().unwrap();
    assert_eq!(config_check(), ExitCode::FAILURE);

    // The controller keeps the config it read at start. Its book buys a
    // lot that has no bid at the close and carries it as CNC.
    let ist = |ts: &str| {
        chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .timestamp_millis()
    };
    let beta = nivra_core::execution::Instrument {
        key: "NSE_EQ|INE000000012".into(),
        symbol: "BETA".into(),
        series: "EQ".into(),
        tick: nivra_core::finance::Price::parse("0.05").unwrap(),
        etf: false,
    };
    let t1500 = ist("2026-10-16T15:00:00+05:30");
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::wide::load_wide(&mut db, &c).unwrap();
    p.model_led = true;
    p.execute_plan(
        t1500,
        &beta,
        &nivra_core::execution::Quote {
            bid: nivra_core::finance::Price::parse("99.95").unwrap(),
            ask: nivra_core::finance::Price::parse("100.00").unwrap(),
            bid_units: 500,
            deeper_bids: Vec::new(),
            ask_units: 500,
            source: t1500,
            receipt: t1500,
        },
        nivra_core::execution::PlanOrder {
            sleeve: SleeveId::CashIntraday,
            buy: true,
            units: 10,
            max_price: nivra_core::finance::Price::parse("101.00").unwrap(),
            exit: nivra_core::execution::ExitIntent {
                stop: Some(nivra_core::finance::Price::parse("95.00").unwrap()),
                target: None,
                time: None,
            },
            decision: "carry-e2e",
        },
    )
    .unwrap()
    .unwrap();
    persist(&mut db, &c, &p, t1500, None, None, "e2e_entry").unwrap();

    // An edit while the book is open binds nothing: a restart and the
    // updater both refuse it.
    let mut edited = original.clone();
    edited.sleeves.options.sizing.risk_per_trade_bps = 1000;
    write(&edited);
    assert_eq!(config_check(), ExitCode::SUCCESS);
    let restarted = rollover::controller_config(&Config::read(&cfg_path).unwrap()).unwrap();
    let refused = open_book(&restarted).err().unwrap();
    assert_eq!(
        failure_code(refused.as_ref()),
        "book_config_changed_restore_backup"
    );
    assert!(update_book(&cfg_path).is_err());
    assert!(!stopped_book_safe(&cfg_path).unwrap());

    write(&original);
    assert!(
        nivra_core::decision::close_portfolio(&mut p, ist("2026-10-16T15:30:00+05:30")).unwrap()
    );
    persist(&mut db, &c, &p, 2_000, None, None, "e2e_close").unwrap();
    drop(db);
    fs::write(
        book_dir.join("report.json"),
        serde_json::to_vec(&json!({"session": "2026-10-16", "closed": true})).unwrap(),
    )
    .unwrap();

    // After the close the operator edits sizing, outside the planner policy.
    // The updater reads the closed book by its own anchor and admits it, by
    // either path, and a restart opens it the same way.
    write(&edited);
    let restarted = Config::read(&cfg_path).unwrap();
    assert_eq!(rollover::binding_status(&restarted).unwrap(), "changed");
    let admission = update_book(&cfg_path).unwrap();
    assert!(admission.carried_safe && admission.open_positions == 1);
    assert!(stopped_book_safe(&cfg_path).unwrap());
    let started = rollover::controller_config(&restarted).unwrap();
    {
        let mut db = open_book(&started).unwrap();
        let p = crate::runtime::wide::load_wide(&mut db, &started).unwrap();
        assert!(p.closed && p.positions.len() == 1);
        persist(&mut db, &started, &p, 3_000, None, None, "wide_reconciled").unwrap();
    }

    // The rollover (`advance_pi` takes the same path) reads the file again.
    // Sleeve capital funds a fresh book only, so a capital edit refuses the
    // rollover, offline or in the controller, and leaves the book as it was.
    let next_morning = chrono::DateTime::parse_from_rfc3339("2026-10-19T09:05:00+05:30").unwrap();
    let mut funded = edited.clone();
    funded.sleeves.cash_swing.capital = nivra_core::execution::a("1000");
    write(&funded);
    let refused = rollover::advance(&started, next_morning.timestamp_millis())
        .err()
        .unwrap();
    assert_eq!(
        failure_code(refused.as_ref()),
        "rollover_sleeve_capital_changed"
    );
    assert_eq!(
        rollover::advance_entry(&cfg_path, Some(next_morning), true),
        ExitCode::FAILURE
    );
    let refused =
        open_book(&rollover::controller_config(&Config::read(&cfg_path).unwrap()).unwrap())
            .err()
            .unwrap();
    assert_eq!(failure_code(refused.as_ref()), "sleeve_capital_mismatch");
    assert_eq!(
        fs::read_to_string(sessions.join("current.json")).ok(),
        None,
        "a refused advance moves no pointer"
    );

    // The controller's rollover binds the successor to the edited file and
    // carries the lot.
    write(&edited);
    let next = rollover::advance(&started, next_morning.timestamp_millis())
        .unwrap()
        .unwrap();
    assert_eq!(next.session.to_string(), "2026-10-19");
    assert_eq!(next.sleeves.options.sizing.risk_per_trade_bps, 1000);
    // The next start resolves the new session, opens its book on the edited
    // sizing and adopts the carried book.
    let next = rollover::controller_config(&Config::read(&cfg_path).unwrap()).unwrap();
    assert_eq!(rollover::binding_status(&next).unwrap(), "no_book");
    let mut db = open_book(&next).unwrap();
    let p = crate::runtime::wide::load_wide(&mut db, &next).unwrap();
    assert!(!p.closed && p.positions.len() == 1);
    assert_eq!(rollover::binding_status(&next).unwrap(), "unchanged");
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

#[test]
fn e2e_cash_swing_rebalance_plan_open_execution_and_corporate_actions() {
    use chrono::NaiveDate;
    use nivra_core::book::{
        SleeveId, SwingRebalanceOrder, SwingRebalancePlan, SwingRebalanceState,
    };
    use nivra_core::corporate::{ActionKind, ShareRatio};
    use nivra_core::execution::{Instrument, Quote};
    use nivra_core::finance::{Amount, CostStack, Price, Side};
    use nivra_core::time::ist_midnight_ms;
    use nivra_research::archive_bars::plan::{SwingPlanInput, replay_swing_plan_from_batches};
    use nivra_store::market_archive::{Bar, RecordedCorporateAction};
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let costs_doc: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-costs.fragment.json"
    ))
    .unwrap();
    let cash_costs: CostStack = serde_json::from_value(costs_doc["paper_costs"].clone()).unwrap();

    // 1. Register an archive_bars_luau_v1 swing strategy in strategy_library/swing-entries
    //    and verify unified ChoicePolicy selection on SleeveId::CashSwing.
    let swing_source = r#"
function on_bars(at_ms, split, bars, execution, params, state)
    state.calls = (state.calls or 0) + 1
    local out = {}
    if state.calls == 1 then
        table.insert(out, { id = 1, units = 50 })
    elseif state.calls == 2 then
        table.insert(out, { id = 1, units = 0 })
        table.insert(out, { id = 2, units = 30 })
    end
    return out
end
"#;
    let params = json!({"lookback": 1});
    let anchor = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let basis = NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
    let plan_date = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
    let library =
        crate::runtime::strategy_library::Library::at(dir.path().join("strategy-library"));
    let author = crate::runtime::strategy_library::Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: Some(basis),
    };
    let (entry, status) = library
        .register_swing(
            swing_source.as_bytes(),
            &params,
            anchor,
            br#"{"ok":true}"#,
            json!({"net_pnl": "1200"}),
            author,
            1_000,
        )
        .unwrap();
    assert_eq!(
        status,
        crate::runtime::strategy_library::RegistrationStatus::Registered
    );
    let swing_policy = crate::runtime::strategy_library::choice::ChoicePolicy {
        sleeve: SleeveId::CashSwing,
        slot: None,
        fallback: Vec::new(),
        policy_sha256: "swing-e2e-policy".into(),
    };
    // A registered swing version is a candidate until its shadow session
    // makes it eligible.
    let refused = library
        .select_by_lane(
            Some(&entry.strategy_id),
            &swing_policy,
            "too early",
            None,
            1_500,
        )
        .err();
    assert_eq!(
        refused.map(|e| e.to_string()).as_deref(),
        Some("strategy_not_qualified")
    );
    use crate::runtime::strategy_library::qualification::{PublishedRung, Rungs};
    library
        .publish_rungs(&Rungs::new(vec![PublishedRung {
            version: entry.strategy_id.clone(),
            sleeve: SleeveId::CashSwing,
            slot: None,
            rung: nivra_core::qualification::Rung::Eligible,
            reason: "shadow_sessions_clean".into(),
            clean_sessions: 1,
            required_sessions: 1,
            at_ms: 1_600,
        }]))
        .unwrap();
    library
        .select_by_lane(
            Some(&entry.strategy_id),
            &swing_policy,
            "promote swing",
            None,
            2_000,
        )
        .unwrap();
    let chosen = crate::runtime::strategy_library::choice::choose(&library, &swing_policy).unwrap();
    assert_eq!(
        chosen.running.as_ref().map(|r| r.run_id()).as_deref(),
        Some(entry.strategy_id.as_str())
    );

    // 2. Nightly SwingRebalancePlan replay: fails closed if basis_date bars are missing,
    //    succeeds when complete, orders sells before buys, and reports tracking diffs.
    let keys = vec![
        "NSE_EQ|SWING_A".to_owned(),
        "NSE_EQ|SWING_B".to_owned(),
        "NSE_EQ|SWING_X".to_owned(),
    ];
    let bar = |instrument, price| Bar {
        instrument,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: 100_000,
    };
    let d1_ms = ist_midnight_ms(anchor) + 15 * 3_600_000;
    let d2_ms = ist_midnight_ms(basis) + 15 * 3_600_000;
    // SWING_X is a lot the previous swing version bought. This version's
    // replay book never holds it, so its plan must still give it an exit.
    let live_holdings = BTreeMap::from([
        ("NSE_EQ|SWING_A".to_owned(), 40_u64),
        ("NSE_EQ|SWING_X".to_owned(), 25_u64),
    ]);
    let plan_input = SwingPlanInput {
        plan_date,
        anchor_date: anchor,
        basis_date: basis,
        strategy_id: &entry.strategy_id,
        source: swing_source,
        params: &params,
        capital: Amount::from_integer(150_000),
        costs: &cash_costs,
        sale_credit_bps: 8_000,
        wall_ms: 5_000,
        live_holdings: &live_holdings,
    };
    // Missing basis_date batch fails closed.
    let incomplete = replay_swing_plan_from_batches(
        &plan_input,
        &keys,
        &[(
            d1_ms,
            vec![bar(0, 100_000), bar(1, 100_000), bar(2, 40_000)],
        )],
    );
    assert_eq!(
        incomplete.unwrap_err().to_string(),
        "swing_plan_bars_incomplete"
    );
    // Complete bars through basis_date emit sell SWING_A before buy SWING_B + tracking diff (40 vs 50).
    // The orphan SWING_X lot is sold whole at the open against its basis close.
    let plan = replay_swing_plan_from_batches(
        &plan_input,
        &keys,
        &[
            (
                d1_ms,
                vec![bar(0, 100_000), bar(1, 100_000), bar(2, 40_000)],
            ),
            (
                d2_ms,
                vec![bar(0, 100_000), bar(1, 100_000), bar(2, 41_000)],
            ),
        ],
    )
    .unwrap();
    let orders: Vec<_> = plan
        .orders
        .iter()
        .map(|o| (o.side, o.symbol.as_str(), o.units, o.reference_paise))
        .collect();
    assert_eq!(
        orders,
        vec![
            (Side::Sell, "NSE_EQ|SWING_A", 50, 100_000),
            (Side::Sell, "NSE_EQ|SWING_X", 25, 41_000),
            (Side::Buy, "NSE_EQ|SWING_B", 30, 100_000),
        ]
    );
    let diffs: Vec<_> = plan
        .tracking_diffs
        .iter()
        .map(|d| (d.symbol.as_str(), d.live_units, d.replay_units))
        .collect();
    assert_eq!(
        diffs,
        vec![("NSE_EQ|SWING_A", 40, 50), ("NSE_EQ|SWING_X", 25, 0)]
    );

    // Catch-up buys: a fresh book (or strategy switch) holding 0 shares of a
    // symbol the replay holds (and is not exiting on basis_date) must receive
    // opening buy orders, scaled down if replay holdings appreciated past live
    // capital, instead of sitting idle with orders_total == 0.
    let hold_source = r#"
function on_bars(at_ms, split, bars, execution, params, state)
    state.calls = (state.calls or 0) + 1
    if state.calls == 1 then
        return { { id = 1, units = 50 }, { id = 2, units = 50 } }
    end
    return {}
end
"#;
    let d3_basis = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
    let d3_plan = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
    let d3_ms = ist_midnight_ms(d3_basis) + 15 * 3_600_000;
    let empty_live = BTreeMap::new();
    let catchup_input = SwingPlanInput {
        plan_date: d3_plan,
        anchor_date: anchor,
        basis_date: d3_basis,
        strategy_id: "fallback:swing_regime_trend",
        source: hold_source,
        params: &params,
        capital: Amount::from_integer(150_000),
        costs: &cash_costs,
        sale_credit_bps: 8_000,
        wall_ms: 5_000,
        live_holdings: &empty_live,
    };
    // d1 emits targets 50+50; d2 open fills both at Rs 1,000 (= Rs 100k <= Rs 150k);
    // d3 doubles price to Rs 2,000 (= Rs 200k > Rs 150k) with no new pending targets ->
    // catch-up buys scale proportionally to 37 shares each (37 * 2,000 * 2 = Rs 148k <= 150k).
    let catchup_plan = replay_swing_plan_from_batches(
        &catchup_input,
        &keys,
        &[
            (
                d1_ms,
                vec![bar(0, 100_000), bar(1, 100_000), bar(2, 40_000)],
            ),
            (
                d2_ms,
                vec![bar(0, 100_000), bar(1, 100_000), bar(2, 40_000)],
            ),
            (
                d3_ms,
                vec![bar(0, 200_000), bar(1, 200_000), bar(2, 41_000)],
            ),
        ],
    )
    .unwrap();
    let catchup_orders: Vec<_> = catchup_plan
        .orders
        .iter()
        .map(|o| (o.side, o.symbol.as_str(), o.units, o.reference_paise))
        .collect();
    assert_eq!(
        catchup_orders,
        vec![
            (Side::Buy, "NSE_EQ|SWING_A", 37, 200_000),
            (Side::Buy, "NSE_EQ|SWING_B", 37, 200_000),
        ]
    );
    // A partial live lot (11 of 50) receives only the delta buy to the scaled
    // target, so the next plan converges instead of stranding the sleeve.
    let partial_live = BTreeMap::from([("NSE_EQ|SWING_A".to_owned(), 11_u64)]);
    let partial_plan = replay_swing_plan_from_batches(
        &SwingPlanInput {
            plan_date: d3_plan,
            anchor_date: anchor,
            basis_date: d3_basis,
            strategy_id: "fallback:swing_regime_trend",
            source: hold_source,
            params: &params,
            capital: Amount::from_integer(150_000),
            costs: &cash_costs,
            sale_credit_bps: 8_000,
            wall_ms: 5_000,
            live_holdings: &partial_live,
        },
        &keys,
        &[
            (
                d1_ms,
                vec![bar(0, 100_000), bar(1, 100_000), bar(2, 40_000)],
            ),
            (
                d2_ms,
                vec![bar(0, 100_000), bar(1, 100_000), bar(2, 40_000)],
            ),
            (
                d3_ms,
                vec![bar(0, 200_000), bar(1, 200_000), bar(2, 41_000)],
            ),
        ],
    )
    .unwrap();
    assert_eq!(
        partial_plan
            .orders
            .iter()
            .map(|o| (o.side, o.symbol.as_str(), o.units))
            .collect::<Vec<_>>(),
        vec![
            (Side::Buy, "NSE_EQ|SWING_A", 26),
            (Side::Buy, "NSE_EQ|SWING_B", 37),
        ]
    );
    assert_eq!(
        partial_plan
            .tracking_diffs
            .iter()
            .map(|d| (d.symbol.as_str(), d.live_units, d.replay_units))
            .collect::<Vec<_>>(),
        vec![("NSE_EQ|SWING_A", 11, 50), ("NSE_EQ|SWING_B", 0, 50)]
    );

    // 3. Idempotent 09:15-09:45 open execution: sells first (80% BuyOnly credit
    //    scoped strictly to cash_swing), buys second, shortfall/circuit/window abandonments.
    let book_dir = dir.path().join("swing_book");
    std::fs::create_dir_all(&book_dir).unwrap();
    let mut c = config(&book_dir);
    c.session = basis;
    c.paper_costs = Some(cash_costs.clone());
    c.sleeves = serde_json::from_value(json!({
        "options": {
            "capital": "30000",
            "sizing": {"risk_per_trade_bps": 1000, "max_position_bps": 10000, "max_positions": 1, "min_order_rupees": "200"},
            "loss_bps": 1000,
            "drawdown_bps": 3000
        },
        "cash_intraday": {
            "capital": "20000",
            "sizing": {"risk_per_trade_bps": 50, "max_position_bps": 4000, "max_positions": 3, "min_order_rupees": "200"},
            "loss_bps": 1000,
            "drawdown_bps": 2000
        },
        "cash_swing": {
            "capital": "150000",
            "sizing": {"risk_per_trade_bps": 10000, "max_position_bps": 10000, "max_positions": 6, "min_order_rupees": "200"},
            "drawdown_bps": 2000,
            "sale_credit_bps": 8000,
            "max_shortfall_bps": 150,
            "open_from_minute": 555,
            "open_until_minute": 585
        }
    }))
    .unwrap();
    let inst = |key: &str, sym: &str| Instrument {
        key: key.into(),
        symbol: sym.into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let inst_a = inst("NSE_EQ|SWING_A", "SWING_A");
    let inst_b = inst("NSE_EQ|SWING_B", "SWING_B");
    let inst_c = inst("NSE_EQ|SWING_C", "SWING_C");
    let inst_d = inst("NSE_EQ|SWING_D", "SWING_D");
    let inst_e = inst("NSE_EQ|SWING_E", "SWING_E");
    let tradable = vec![
        inst_a.clone(),
        inst_b.clone(),
        inst_c.clone(),
        inst_d.clone(),
        inst_e.clone(),
    ];
    let tradable_by_key: BTreeMap<String, usize> = tradable
        .iter()
        .enumerate()
        .map(|(i, ins)| (ins.key.clone(), i))
        .collect();
    let mk_quote = |at: i64, bid: &str, ask: &str, bid_units: u64, ask_units: u64| Quote {
        bid: Price::parse(bid).unwrap(),
        ask: Price::parse(ask).unwrap(),
        bid_units,
        deeper_bids: Vec::new(),
        ask_units,
        source: at,
        receipt: at,
    };

    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::wide::load_wide(&mut db, &c).unwrap();
    // Buy 100 units of SWING_A @ ₹1,000 on `basis` (spends ~₹1,00,100 of ₹1,50,000 -> ~₹49,900 left).
    let d2_open = ist_midnight_ms(basis) + 9 * 3_600_000 + 20 * 60_000;
    p.execute_plan(
        d2_open,
        &inst_a,
        &mk_quote(d2_open, "999.95", "1000.00", 500, 500),
        nivra_core::execution::PlanOrder {
            sleeve: SleeveId::CashSwing,
            buy: true,
            units: 100,
            max_price: Price::parse("1001.00").unwrap(),
            exit: nivra_core::execution::ExitIntent::default(),
            decision: "day2-seed",
        },
    )
    .unwrap()
    .unwrap();
    persist(&mut db, &c, &p, d2_open, None, None, "swing_seed").unwrap();

    // Advance to plan_date (D+1): test plan with sell SWING_A (frees 80% = ~₹80,000 -> total spendable ~₹1,29,800),
    // buy SWING_B (₹1,00,000 — ONLY affordable thanks to sells-first + 80% BuyOnly credit!),
    // buy SWING_C (excessive shortfall -> abandoned_shortfall),
    // buy SWING_D (upper circuit ask_units=0 -> abandoned_circuit),
    // buy SWING_E (no quote until 09:45 -> abandoned_window).
    c.session = plan_date;
    let exec_plan = SwingRebalancePlan {
        plan_date,
        basis_date: basis,
        strategy_id: entry.strategy_id.clone(),
        bars_digest: plan.bars_digest.clone(),
        plan_digest: "e2e-swing-plan-digest".into(),
        orders: vec![
            SwingRebalanceOrder {
                symbol: inst_a.key.clone(),
                side: Side::Sell,
                units: 100,
                reference_paise: 100_000,
            },
            SwingRebalanceOrder {
                symbol: inst_b.key.clone(),
                side: Side::Buy,
                units: 100,
                reference_paise: 100_000,
            },
            SwingRebalanceOrder {
                symbol: inst_c.key.clone(),
                side: Side::Buy,
                units: 10,
                reference_paise: 100_000,
            },
            SwingRebalanceOrder {
                symbol: inst_d.key.clone(),
                side: Side::Buy,
                units: 10,
                reference_paise: 100_000,
            },
            SwingRebalanceOrder {
                symbol: inst_e.key.clone(),
                side: Side::Buy,
                units: 10,
                reference_paise: 100_000,
            },
        ],
        replay_holdings: plan.replay_holdings.clone(),
        replay_cash: plan.replay_cash,
        replay_unsettled: plan.replay_unsettled,
        tracking_diffs: Vec::new(),
    };
    let d3_0916 = ist_midnight_ms(plan_date) + 9 * 3_600_000 + 16 * 60_000;
    // The controller builds a plan only for a session with none stored, so a
    // session without one reads as unplanned.
    assert_eq!(
        crate::runtime::swing::stored_plan(&db, plan_date).unwrap(),
        None
    );
    let swing_entries_on =
        |db: &rusqlite::Connection, p: &nivra_core::execution::Portfolio, now, session| {
            crate::runtime::wide::controller::sleeves::rows(
                db,
                p,
                now,
                session,
                &json!({"enabled": false, "options": {"enabled": false}}),
                &crate::runtime::wide::controller::view::risk_status(p, now).unwrap(),
                "strategy_execution_off",
            )
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["sleeve"] == "cash_swing")
            .unwrap()["entries"]
                .clone()
        };
    let swing_entries = |db: &rusqlite::Connection, p: &nivra_core::execution::Portfolio, now| {
        swing_entries_on(db, p, now, plan_date)
    };
    assert_eq!(
        swing_entries(&db, &p, d3_0916)["reason"],
        "no_swing_plan_today"
    );
    assert!(crate::runtime::swing::store_plan(&mut db, &exec_plan, d3_0916).unwrap());
    assert_eq!(
        crate::runtime::swing::stored_plan(&db, plan_date)
            .unwrap()
            .map(|stored| stored.strategy_id),
        Some(entry.strategy_id.clone())
    );
    assert!(!crate::runtime::swing::store_plan(&mut db, &exec_plan, d3_0916).unwrap());
    let mut conflicting = exec_plan.clone();
    conflicting.plan_digest = "different-digest".into();
    assert_eq!(
        crate::runtime::swing::store_plan(&mut db, &conflicting, d3_0916)
            .unwrap_err()
            .to_string(),
        "swing_plan_conflict"
    );

    let mut scan = nivra_core::execution::Scanner::default();
    scan.samples
        .entry(inst_a.key.clone())
        .or_default()
        .executable = Some(mk_quote(d3_0916, "1000.00", "1000.05", 500, 500));
    scan.samples
        .entry(inst_b.key.clone())
        .or_default()
        .executable = Some(mk_quote(d3_0916, "999.95", "1000.00", 500, 500));
    // SWING_C gaps up +3% (300 bps > 150 bps max_shortfall_bps).
    scan.samples
        .entry(inst_c.key.clone())
        .or_default()
        .executable = Some(mk_quote(d3_0916, "1029.95", "1030.00", 500, 500));
    // SWING_D upper circuit: ask_units = 0.
    scan.samples
        .entry(inst_d.key.clone())
        .or_default()
        .executable = Some(mk_quote(d3_0916, "1000.00", "1000.00", 500, 0));

    let out1 = crate::runtime::swing::execute_open(
        &mut db,
        &c,
        &mut p,
        &scan,
        &tradable_by_key,
        &tradable,
        d3_0916,
        &mut crate::runtime::swing::persist_swing_fill,
    )
    .unwrap();
    assert!(out1.changed && !out1.complete);
    // The Overview's swing row names the accepted version whose plan opens
    // risk there, with no intraday or options strategy run in the book.
    let swing_row = swing_entries(&db, &p, d3_0916);
    assert_eq!(swing_row["status"], "active");
    assert_eq!(swing_row["writers"][0]["id"], json!(entry.strategy_id));
    assert!(!p.positions.contains_key(&inst_a.key));
    assert_eq!(p.positions[&inst_b.key].units, 100);
    // CashIntraday & Options cash untouched by CashSwing 80% credit!
    assert_eq!(
        p.sleeve_spendable_cash(SleeveId::CashIntraday, d3_0916)
            .unwrap(),
        Amount::from_integer(20_000)
    );
    assert_eq!(
        p.sleeve_spendable_cash(SleeveId::Options, d3_0916).unwrap(),
        Amount::from_integer(30_000)
    );
    // At 09:45, remaining SWING_E abandons cleanly as abandoned_window.
    let d3_0945 = ist_midnight_ms(plan_date) + 9 * 3_600_000 + 45 * 60_000;
    let out2 = crate::runtime::swing::execute_open(
        &mut db,
        &c,
        &mut p,
        &scan,
        &tradable_by_key,
        &tradable,
        d3_0945,
        &mut crate::runtime::swing::persist_swing_fill,
    )
    .unwrap();
    assert!(out2.changed && out2.complete);
    let summary = crate::runtime::swing::summary(&db, plan_date).unwrap();
    assert_eq!(summary["filled"], 2);
    assert_eq!(summary["abandoned_shortfall"], 1);
    assert_eq!(summary["abandoned_circuit"], 1);
    assert_eq!(summary["abandoned_window"], 1);
    assert_eq!(summary["pending"], 0);
    let orders = crate::runtime::swing::load_orders(&db, plan_date).unwrap();
    assert_eq!(
        orders
            .iter()
            .find(|r| r.order.symbol == inst_c.key)
            .unwrap()
            .state,
        SwingRebalanceState::AbandonedShortfall
    );

    // 4. Rollover corporate actions on held CNC lot SWING_B (Split 1:2, Bonus 2:1, ex-date Dividend ₹5):
    //    100 units -> 200 (split) -> 300 (bonus), entry divided proportionally, ₹1,500 dividend credited.
    let d4 = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
    let d4_open = ist_midnight_ms(d4) + 9 * 3_600_000;
    let cash_before_div = p.cash;
    let actions = vec![
        RecordedCorporateAction {
            instrument_key: inst_b.key.clone(),
            ex_date: d4,
            kind: ActionKind::Split,
            ratio: Some(ShareRatio {
                before: 1,
                after: 2,
            }),
            amount_paise: None,
            source: "nse".into(),
            payload_sha256: "split-1".into(),
        },
        RecordedCorporateAction {
            instrument_key: inst_b.key.clone(),
            ex_date: d4,
            kind: ActionKind::Bonus,
            ratio: Some(ShareRatio {
                before: 2,
                after: 3,
            }),
            amount_paise: None,
            source: "nse".into(),
            payload_sha256: "bonus-1".into(),
        },
        RecordedCorporateAction {
            instrument_key: inst_b.key.clone(),
            ex_date: d4,
            kind: ActionKind::Dividend,
            ratio: None,
            amount_paise: Some(500),
            source: "nse".into(),
            payload_sha256: "div-1".into(),
        },
    ];
    let applied =
        crate::runtime::swing::apply_corporate_actions_for_session(&mut p, d4, &actions, d4_open)
            .unwrap();
    assert_eq!(applied, 3);
    assert_eq!(p.positions[&inst_b.key].units, 300);
    assert_eq!(
        p.cash,
        cash_before_div
            .checked_add(Amount::from_integer(1500))
            .unwrap()
    );
    assert_eq!(
        p.corporate_adjustments.last().unwrap().note,
        "paper_simplification:ex_date_credit"
    );
    // Persist corporate adjustments to paper.sqlite v2, reload and verify reconcile_full!
    c.session = d4;
    persist(
        &mut db,
        &c,
        &p,
        d4_open,
        None,
        None,
        "swing_corporate_actions",
    )
    .unwrap();
    crate::runtime::book_db::reconcile(&db).unwrap();
    let reloaded = crate::runtime::wide::stored_portfolio(&db, &c)
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.positions[&inst_b.key].units, 300);
    assert_eq!(reloaded.corporate_adjustments.len(), 3);

    // 5. No version may run the next session (demoted, refused or stood
    //    down): the held lot still gets an exit. The protective plan sells
    //    it at the open against its last mark.
    let d5 = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
    let d5_0916 = ist_midnight_ms(d5) + 9 * 3_600_000 + 16 * 60_000;
    c.session = d5;
    let protective = crate::runtime::swing::protective_plan(&p, d5, d4)
        .unwrap()
        .unwrap();
    assert_eq!(
        protective.strategy_id,
        nivra_core::book::PROTECTIVE_SWING_PLAN
    );
    let [order] = &protective.orders[..] else {
        panic!("{protective:?}")
    };
    assert_eq!((order.side, order.units), (Side::Sell, 300));
    assert!(crate::runtime::swing::store_plan(&mut db, &protective, d5_0916).unwrap());
    // It opens no risk, so no version writes the sleeve.
    let protective_row = swing_entries_on(&db, &p, d5_0916, d5);
    assert_eq!(protective_row["reason"], "swing_protective_exits");
    assert_eq!(protective_row["writers"], json!([]));
    let mark = format!(
        "{}.{:02}",
        order.reference_paise / 100,
        order.reference_paise % 100
    );
    scan.samples
        .entry(inst_b.key.clone())
        .or_default()
        .executable = Some(mk_quote(d5_0916, &mark, &mark, 500, 500));
    let out = crate::runtime::swing::execute_open(
        &mut db,
        &c,
        &mut p,
        &scan,
        &tradable_by_key,
        &tradable,
        d5_0916,
        &mut crate::runtime::swing::persist_swing_fill,
    )
    .unwrap();
    assert!(out.changed && out.complete, "{out:?}");
    assert!(!p.positions.contains_key(&inst_b.key));
    assert!(
        crate::runtime::swing::protective_plan(&p, d5, d4)
            .unwrap()
            .is_none()
    );
}

#[test]
fn e2e_cash_swing_partial_fill_preserves_units_and_retries_residual() {
    use chrono::NaiveDate;
    use nivra_core::book::{SwingRebalanceOrder, SwingRebalancePlan, SwingRebalanceState};
    use nivra_core::execution::{Instrument, Quote, Scanner};
    use nivra_core::finance::{Amount, CostStack, Price, Side};
    use nivra_core::time::ist_midnight_ms;
    use std::collections::BTreeMap;

    let dir = tempfile::tempdir().unwrap();
    let costs_doc: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-costs.fragment.json"
    ))
    .unwrap();
    let cash_costs: CostStack = serde_json::from_value(costs_doc["paper_costs"].clone()).unwrap();
    let book_dir = dir.path().join("partial_book");
    std::fs::create_dir_all(&book_dir).unwrap();
    let mut c = config(&book_dir);
    let basis: NaiveDate = "2026-12-14".parse().unwrap();
    let plan_date: NaiveDate = "2026-12-15".parse().unwrap();
    c.session = plan_date;
    c.paper_costs = Some(cash_costs);
    c.sleeves = serde_json::from_value(json!({
        "options": {
            "capital": "30000",
            "sizing": {"risk_per_trade_bps": 1000, "max_position_bps": 10000, "max_positions": 1, "min_order_rupees": "200"},
            "loss_bps": 1000,
            "drawdown_bps": 3000
        },
        "cash_intraday": {
            "capital": "20000",
            "sizing": {"risk_per_trade_bps": 50, "max_position_bps": 4000, "max_positions": 3, "min_order_rupees": "200"},
            "loss_bps": 1000,
            "drawdown_bps": 2000
        },
        "cash_swing": {
            "capital": "150000",
            "sizing": {"risk_per_trade_bps": 10000, "max_position_bps": 10000, "max_positions": 6, "min_order_rupees": "200"},
            "drawdown_bps": 2000,
            "sale_credit_bps": 8000,
            "max_shortfall_bps": 150,
            "open_from_minute": 555,
            "open_until_minute": 585
        }
    }))
    .unwrap();
    let inst = Instrument {
        key: "NSE_EQ|GCSL".into(),
        symbol: "GCSL".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let tradable = vec![inst.clone()];
    let tradable_by_key = BTreeMap::from([(inst.key.clone(), 0)]);
    let mut db = open_book(&c).unwrap();
    let mut p = crate::runtime::wide::load_wide(&mut db, &c).unwrap();
    let plan = SwingRebalancePlan {
        plan_date,
        basis_date: basis,
        strategy_id: "fallback:swing_test".into(),
        bars_digest: "bars".into(),
        plan_digest: "partial-digest".into(),
        orders: vec![SwingRebalanceOrder {
            symbol: inst.key.clone(),
            side: Side::Buy,
            units: 19,
            reference_paise: 100_000,
        }],
        replay_holdings: BTreeMap::from([(inst.key.clone(), 19)]),
        replay_cash: Amount::from_integer(150_000),
        replay_unsettled: Amount::ZERO,
        tracking_diffs: Vec::new(),
    };
    let at = ist_midnight_ms(plan_date) + 9 * 3_600_000 + 16 * 60_000;
    assert!(crate::runtime::swing::store_plan(&mut db, &plan, at).unwrap());
    let quote = |at: i64, ask_units: u64| Quote {
        bid: Price::parse("999.95").unwrap(),
        ask: Price::parse("1000.00").unwrap(),
        bid_units: 500,
        deeper_bids: Vec::new(),
        ask_units,
        source: at,
        receipt: at,
    };
    let mut scan = Scanner::default();
    scan.samples.entry(inst.key.clone()).or_default().executable = Some(quote(at, 11));
    let out = crate::runtime::swing::execute_open(
        &mut db,
        &c,
        &mut p,
        &scan,
        &tradable_by_key,
        &tradable,
        at,
        &mut crate::runtime::swing::persist_swing_fill,
    )
    .unwrap();
    assert!(out.changed && !out.complete, "{out:?}");
    let orders = crate::runtime::swing::load_orders(&db, plan_date).unwrap();
    assert_eq!(orders[0].state, SwingRebalanceState::Pending);
    assert_eq!((orders[0].order.units, orders[0].filled_units), (19, 11));
    assert_eq!(p.positions[&inst.key].units, 11);
    let summary = crate::runtime::swing::summary(&db, plan_date).unwrap();
    assert_eq!(summary["ordered_units"], 19);
    assert_eq!(summary["filled_units"], 11);
    assert_eq!(
        (summary["pending"].clone(), summary["filled"].clone()),
        (json!(1), json!(0))
    );

    // The next pass has depth for the residual only once, not the whole order.
    scan.samples.get_mut(&inst.key).unwrap().executable = Some(quote(at + 1_000, 500));
    let out = crate::runtime::swing::execute_open(
        &mut db,
        &c,
        &mut p,
        &scan,
        &tradable_by_key,
        &tradable,
        at + 1_000,
        &mut crate::runtime::swing::persist_swing_fill,
    )
    .unwrap();
    assert!(out.changed && out.complete, "{out:?}");
    let orders = crate::runtime::swing::load_orders(&db, plan_date).unwrap();
    assert_eq!(orders[0].state, SwingRebalanceState::Filled);
    assert_eq!((orders[0].order.units, orders[0].filled_units), (19, 19));
    assert_eq!(p.positions[&inst.key].units, 19);
    let summary = crate::runtime::swing::summary(&db, plan_date).unwrap();
    assert_eq!(
        (summary["pending"].clone(), summary["filled"].clone()),
        (json!(0), json!(1))
    );

    // A later delta plan adds only the residual to an already-held lot.
    let next_date: NaiveDate = "2026-12-16".parse().unwrap();
    c.session = next_date;
    let delta = SwingRebalancePlan {
        plan_date: next_date,
        basis_date: plan_date,
        strategy_id: "fallback:swing_test".into(),
        bars_digest: "bars".into(),
        plan_digest: "delta-digest".into(),
        orders: vec![SwingRebalanceOrder {
            symbol: inst.key.clone(),
            side: Side::Buy,
            units: 4,
            reference_paise: 100_000,
        }],
        replay_holdings: BTreeMap::from([(inst.key.clone(), 23)]),
        replay_cash: Amount::from_integer(150_000),
        replay_unsettled: Amount::ZERO,
        tracking_diffs: Vec::new(),
    };
    let at_next = ist_midnight_ms(next_date) + 9 * 3_600_000 + 16 * 60_000;
    assert!(crate::runtime::swing::store_plan(&mut db, &delta, at_next).unwrap());
    scan.samples.get_mut(&inst.key).unwrap().executable = Some(quote(at_next, 500));
    let out = crate::runtime::swing::execute_open(
        &mut db,
        &c,
        &mut p,
        &scan,
        &tradable_by_key,
        &tradable,
        at_next,
        &mut crate::runtime::swing::persist_swing_fill,
    )
    .unwrap();
    assert!(out.changed && out.complete, "{out:?}");
    assert_eq!(p.positions[&inst.key].units, 23);
}

/// A sleeve's day is measured from the equity it opened with. A ₹50,000
/// transfer at 11:00 and a reviewed reset at 13:00 both move the risk
/// baseline; neither may show as a profit or zero the day, and the sealed
/// book writes the close the next day's history reads.
#[test]
fn e2e_sleeve_day_keeps_its_opening_through_a_transfer_and_a_review_reset() {
    use nivra_core::{finance::Amount, sleeve::Allocation};
    let dir = tempfile::tempdir().unwrap();
    let session: chrono::NaiveDate = "2026-10-16".parse().unwrap();
    let at = |hhmm: &str| {
        chrono::DateTime::parse_from_rfc3339(&format!("2026-10-16T{hhmm}:00+05:30"))
            .unwrap()
            .timestamp_millis()
    };
    let amount = |s: &str| s.parse::<Amount>().unwrap();
    let mut p = test_portfolio();
    p.risk = Some(
        nivra_core::risk::RiskState::new(
            nivra_core::time::ExchangeDate::parse("2026-10-16").unwrap(),
            &p.allocations,
        )
        .unwrap(),
    );
    let db = equity::open(dir.path()).unwrap();
    db.execute_batch(equity::DAY_SCHEMA).unwrap();
    let sample = |p: &nivra_core::execution::Portfolio, now: i64| {
        let marks = equity::sleeves(p, now).unwrap();
        equity::record_day(&db, session, p, &marks).unwrap()
    };
    let cash = SleeveId::CashIntraday;
    let open = sample(&p, at("09:15"));
    assert_eq!(open.opening.as_ref().unwrap()[&cash], amount("5000"));

    p.allocate(Allocation {
        at_ms: at("11:00"),
        sleeve: cash,
        amount: amount("50000"),
        reason: "owner_transfer".into(),
    })
    .unwrap();
    let moved = sample(&p, at("11:01"));
    assert_eq!(
        moved.opening, open.opening,
        "a transfer never moves the opening"
    );
    assert_eq!(moved.transfers[&cash], amount("50000"));

    let basis = p.book_equity().unwrap();
    p.risk
        .as_mut()
        .unwrap()
        .review_reset(basis.book, &basis.sleeves)
        .unwrap();
    let reset = sample(&p, at("13:00"));
    assert_eq!(
        reset.opening, open.opening,
        "a reviewed reset never moves the opening"
    );

    // What every page shows as today: equity - opening - transfers.
    let mut view = json!({"sleeves":[{"sleeve":"cash_intraday","equity":"55000"}]});
    equity::annotate_day(&mut view, &reset);
    let row = &view["sleeves"][0];
    assert_eq!(
        (
            row["opening_equity"].as_str(),
            row["day_transfers"].as_str()
        ),
        (Some("5000"), Some("50000"))
    );

    // A restarted builder reads the same opening back.
    assert_eq!(equity::stored_opening(&db, session).unwrap(), open.opening);

    let (close, transfers): (Option<String>, String) = db
        .query_row("SELECT close,transfers FROM sleeve_day", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(close, None, "no close before the seal");
    assert_eq!(transfers, r#"{"cash_intraday":"50000"}"#);
    p.closed = true;
    sample(&p, at("15:31"));
    p.closed = false;
    p.cash = p.cash.checked_add(amount("1")).unwrap();
    sample(&p, at("15:32"));
    let close: String = db
        .query_row("SELECT close FROM sleeve_day", [], |r| r.get(0))
        .unwrap();
    let close: serde_json::Value = serde_json::from_str(&close).unwrap();
    assert_eq!(
        close["cash_intraday"], "55000",
        "the seal's close is written once"
    );
}
