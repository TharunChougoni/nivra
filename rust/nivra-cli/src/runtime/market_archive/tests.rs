//! Archive schema upgrades against the disposable TimescaleDB.
use super::*;

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn init_upgrades_every_older_archive_and_repeats() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let settings = test_settings(dir.path())?;
    let mut db = connect(&settings)?;
    market_archive::init(&mut db)?;
    for version in [1, 2, 3, 4, 5] {
        restore_legacy_schema(&mut db, version)?;
        // A version-mismatched archive refuses to start until `archive init` runs.
        assert_eq!(
            market_archive::check(&mut db).unwrap_err().to_string(),
            "archive_schema_version_unsupported"
        );
        market_archive::init(&mut db)?;
        let upgraded = market_archive::check(&mut db)?;
        assert_eq!(upgraded.schema_version, 6, "from version {version}");
        assert_eq!(upgraded.feed_obs, 0, "from version {version}");
        // Repeating the command is a no-op, not a second migration attempt.
        market_archive::init(&mut db)?;
        assert_eq!(market_archive::check(&mut db)?, upgraded);
    }

    // The upgraded archive accepts a pushed receipt.
    let body = br#"{"source":"upstox-feed-full-v1","purpose":"held"}"#;
    let batch = market_archive::FeedBatch {
        receipt: market_archive::Receipt::new(1_000, 1_000, body),
        purpose: market_archive::FeedPurpose::Held,
        observations: vec![market_archive::FeedObservation {
            instrument_key: "NSE_EQ|UPGRADE55".into(),
            source_ms: 1_000,
            ltp: 10_000,
            bid: Some(10_000),
            ask: Some(10_005),
            bid_qty: Some(40),
            ask_qty: Some(100),
            volume: 10,
            open_interest: Some(7),
            deeper_bids: vec![market_archive::FeedBidLevel {
                price: 9_995,
                units: 30,
            }],
            replay: Default::default(),
        }],
    };
    assert!(market_archive::write_feed_quotes(&mut db, &batch)?);
    assert_eq!(market_archive::check(&mut db)?.feed_obs, 1);
    Ok(())
}

#[test]
fn maintenance_floor_keeps_two_sessions_and_heavy_work_stays_out_of_the_controller() -> Result<()> {
    use chrono::NaiveDate;
    use serde_json::json;

    // The reviewed week: 2026-11-20 is a Friday and the 24th is a holiday.
    let calendar: nivra_core::market::Calendar = serde_json::from_value(json!({
        "source": "test-calendar/1",
        "valid_from": "2026-11-01",
        "valid_to": "2026-12-31",
        "holidays": ["2026-11-24"]
    }))?;
    let day = |text: &str| NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap();
    for (today, previous) in [
        // Monday: the previous session is Friday, never the weekend.
        ("2026-11-23", "2026-11-20"),
        // Holiday Tuesday: the two kept sessions are Monday and Friday.
        ("2026-11-24", "2026-11-20"),
        // Wednesday after a holiday Tuesday: the previous session is Monday.
        ("2026-11-25", "2026-11-23"),
    ] {
        let (floor, session) = maintenance::previous_session_floor(&calendar, day(today))?;
        assert_eq!(session, day(previous), "{today}");
        assert_eq!(
            floor,
            nivra_store::market_archive::ist_midnight(day(previous)),
            "{today}"
        );
    }

    // Retention window config defaults and bounds.
    let mut windows = nivra_store::market_archive::RetentionWindows::default();
    windows.validate()?;
    windows.quote_obs_days = 0;
    assert_eq!(
        windows.validate().unwrap_err().to_string(),
        "archive_retention_window_invalid"
    );
    windows.quote_obs_days = 36_501;
    assert_eq!(
        windows.validate().unwrap_err().to_string(),
        "archive_retention_window_invalid"
    );
    let parsed: crate::runtime::config::MarketArchiveSettings = serde_json::from_value(json!({
        "url": "postgresql://nivra@127.0.0.1/nivra_market",
        "password_file": "/tmp/archive-password"
    }))?;
    assert_eq!(
        parsed.retention,
        nivra_store::market_archive::RetentionWindows::default()
    );
    parsed.validate()?;

    // The controller's unit and its children refuse; a sibling scope does not.
    assert!(inside_unit(
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/nivra-paper.service",
        CONTROLLER_UNIT
    ));
    assert!(inside_unit(
        "4:memory:/user.slice/nivra-paper.service/child",
        CONTROLLER_UNIT
    ));
    assert!(!inside_unit(
        "0::/user.slice/user-1000.slice/user@1000.service/app.slice/nivra-backfill.scope",
        CONTROLLER_UNIT
    ));
    assert!(!inside_unit(
        "0::/user.slice/nivra-paper-worker.service",
        CONTROLLER_UNIT
    ));
    Ok(())
}
