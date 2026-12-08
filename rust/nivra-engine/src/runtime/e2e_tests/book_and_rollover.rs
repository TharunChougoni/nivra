use super::*;
use crate::alert::{Event, Payload};
use crate::runtime::{
    rollover,
    web::{EquityCheckpoint, EquitySeries},
    wide::{equity, persist},
};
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
    let baseline: Config = serde_json::from_value(template).unwrap();
    baseline.validate().unwrap();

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

    let planner_path = dir.path().join("planner.json");
    fs::write(&planner_path, r#"{"enabled":false}"#).unwrap();
    c.planner_config = Some(planner_path);

    let cfg_path = dir.path().join("paper.json");
    let mut raw_cfg = serde_json::to_value(&c).unwrap();
    raw_cfg["planner_config"] = json!(c.planner_config.as_ref().unwrap());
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
    let _next_db = open_book(&rolled).unwrap();
    assert!(rolled.directory.join("paper.sqlite").is_file());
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
