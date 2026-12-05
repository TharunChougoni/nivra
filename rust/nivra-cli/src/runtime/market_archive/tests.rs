//! Archive schema upgrades against the disposable TimescaleDB.
use super::*;

/// Compressed chunks of the quote hypertable, so a migration can be shown to
/// leave compression as it found it.
fn compressed_chunks(db: &mut ArchiveClient) -> Result<i64> {
    Ok(db
        .query_one(
            "SELECT count(*) FROM timescaledb_information.chunks
              WHERE hypertable_name = 'quote_obs' AND is_compressed",
            &[],
        )?
        .get(0))
}

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn init_upgrades_every_older_archive_and_repeats() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let settings = test_settings(dir.path())?;
    let mut db = connect(&settings)?;
    market_archive::init(&mut db)?;
    for version in [1, 2, 3, 4, 5, 6] {
        restore_legacy_schema(&mut db, version)?;
        // A version-mismatched archive refuses to start until `archive init` runs.
        assert_eq!(
            market_archive::check(&mut db).unwrap_err().to_string(),
            "archive_schema_version_unsupported"
        );
        market_archive::init(&mut db)?;
        let upgraded = market_archive::check(&mut db)?;
        assert_eq!(upgraded.schema_version, 7, "from version {version}");
        assert_eq!(upgraded.feed_obs, 0, "from version {version}");
        // Repeating the command is a no-op, not a second migration attempt.
        market_archive::init(&mut db)?;
        assert_eq!(market_archive::check(&mut db)?, upgraded);
    }

    // A schema-6 archive stored the session VWAP as `double precision` and its
    // closed chunks were compressed. The upgrade reads the printed decimal,
    // writes whole paise, and leaves the chunk compressed.
    restore_legacy_schema(&mut db, 6)?;
    db.batch_execute(
        "INSERT INTO instruments (key) VALUES ('NSE_EQ|PAISE78');
         INSERT INTO receipts (kind, requested_ms, received_ms, sha256, body)
             VALUES (1, 1000, 1000, decode(repeat('7a', 32), 'hex'), 'legacy'::bytea);
         INSERT INTO quote_obs
             (instrument_id, receipt_ms, source_ms, purpose, ltp, bid, ask, bid_qty,
              ask_qty, volume, lower_circuit, upper_circuit, receipt_id, session_vwap)
         SELECT id, 1000, 1000, 1, 9923, 9900, 9950, 10, 10, 500, 5000, 15000,
                (SELECT max(id) FROM receipts), 99.23
           FROM instruments WHERE key = 'NSE_EQ|PAISE78'",
    )?;
    db.execute(
        "SELECT compress_chunk(chunk) FROM show_chunks('quote_obs') chunk",
        &[],
    )?;
    assert_eq!(compressed_chunks(&mut db)?, 1);
    market_archive::init(&mut db)?;
    assert_eq!(
        db.query_one("SELECT session_vwap FROM quote_obs", &[])?
            .get::<_, i64>(0),
        9_923,
        "the stored decimal converts to whole paise"
    );
    assert!(
        db.query_one(
            "SELECT atttypid = 'bigint'::regtype FROM pg_attribute
              WHERE attrelid = 'quote_obs'::regclass AND attname = 'session_vwap'",
            &[],
        )?
        .get::<_, bool>(0),
        "the column holds whole paise"
    );
    assert_eq!(
        compressed_chunks(&mut db)?,
        1,
        "the chunk is compressed again"
    );
    assert_eq!(market_archive::check(&mut db)?.schema_version, 7);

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
            nivra_core::time::ist_midnight_ms(day(previous)),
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

#[test]
fn option_replay_cli_validates_watermarks_and_inputs() -> Result<()> {
    use clap::Parser;
    use nivra_core::finance::Amount;
    use nivra_core::market::Segment;

    #[derive(Parser)]
    struct Wrapper {
        #[command(subcommand)]
        command: super::Command,
    }

    let parsed = Wrapper::try_parse_from([
        "archive",
        "option-replay",
        "--config",
        "/tmp/paper.json",
        "--session",
        "2026-10-19",
        "--session",
        "2026-10-20",
        "--watermark",
        "2026-10-19=42",
        "--decision-latency-ms",
        "250",
        "--max-events",
        "1000",
        "--max-observations",
        "50000",
    ])?;
    match parsed.command {
        super::Command::OptionReplay {
            sessions,
            watermarks,
            decision_latency_ms,
            max_events,
            max_observations,
            ..
        } => {
            let map = parse_watermarks(&watermarks, &sessions)?;
            assert_eq!(
                map.get(&chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap()),
                Some(&42)
            );
            assert_eq!(decision_latency_ms, 250);
            assert_eq!(max_events, 1000);
            assert_eq!(max_observations, 50_000);
        }
        _ => panic!("expected OptionReplay"),
    }

    let sessions = [chrono::NaiveDate::from_ymd_opt(2026, 10, 19).unwrap()];
    for bad in [
        "2026-10-19",
        "not-a-date=1",
        "2026-10-19=0",
        "2026-10-19=-5",
        "2026-10-20=1",
    ] {
        assert_eq!(
            parse_watermarks(&[bad.to_owned()], &sessions)
                .unwrap_err()
                .to_string(),
            "option_replay_watermark_invalid"
        );
    }
    assert_eq!(
        parse_watermarks(&["2026-10-19=1".into(), "2026-10-19=2".into()], &sessions)
            .unwrap_err()
            .to_string(),
        "option_replay_watermark_invalid"
    );

    let dir = tempfile::tempdir()?;
    let mut cfg = crate::runtime::tests::config(dir.path());
    cfg.sleeves.options.capital = Amount::from_integer(5_000);
    cfg.paper_costs_by_segment.insert(
        Segment::NseFo,
        serde_json::from_str(include_str!(
            "../../../../../fixtures/paper-costs-zero.json"
        ))?,
    );
    let (policy, mandate) = option_replay_inputs(&cfg)?;
    assert_eq!(policy.capital, Amount::from_integer(5_000));
    assert_eq!(mandate.underlying_key, "NSE_INDEX|Nifty 50");
    assert!(mandate.require_weekly);
    Ok(())
}

#[test]
fn backup_quotes_cli_and_maintenance_refusal_without_verified_backup() -> Result<()> {
    use clap::Parser;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    #[derive(Parser)]
    struct Wrapper {
        #[command(subcommand)]
        command: super::Command,
    }

    let export = Wrapper::try_parse_from([
        "archive",
        "backup-quotes",
        "--config",
        "/tmp/paper.json",
        "--out",
        "/tmp/quote-backups",
        "--session",
        "2026-11-18",
    ])?;
    match export.command {
        super::Command::BackupQuotes {
            config,
            out,
            sessions,
            verify,
        } => {
            assert_eq!(config.as_deref(), Some(Path::new("/tmp/paper.json")));
            assert_eq!(out.as_deref(), Some(Path::new("/tmp/quote-backups")));
            assert_eq!(
                sessions,
                vec![chrono::NaiveDate::from_ymd_opt(2026, 11, 18).unwrap()]
            );
            assert!(verify.is_none());
        }
        _ => panic!("expected BackupQuotes export"),
    }

    let verify =
        Wrapper::try_parse_from(["archive", "backup-quotes", "--verify", "/tmp/quote-backups"])?;
    match verify.command {
        super::Command::BackupQuotes { verify, out, .. } => {
            assert_eq!(verify.as_deref(), Some(Path::new("/tmp/quote-backups")));
            assert!(out.is_none());
        }
        _ => panic!("expected BackupQuotes verify"),
    }

    let maint = Wrapper::try_parse_from([
        "archive",
        "maintenance",
        "--config",
        "/tmp/paper.json",
        "--apply",
        "--require-verified-backup",
        "/tmp/quote-backups",
    ])?;
    match maint.command {
        super::Command::Maintenance {
            apply,
            require_verified_backup,
            ..
        } => {
            assert!(apply);
            assert_eq!(
                require_verified_backup.as_deref(),
                Some(Path::new("/tmp/quote-backups"))
            );
        }
        _ => panic!("expected Maintenance"),
    }

    // Maintenance refuses fail-closed before connecting when --require-verified-backup
    // points to a directory without a manifest or with a hash mismatch.
    let dir = tempfile::tempdir()?;
    let password_file = dir.path().join("archive-password");
    std::fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&password_file)?
        .write_all(b"unused")?;
    let mut cfg = crate::runtime::tests::config(dir.path());
    cfg.market_archive = Some(MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1/nivra_market".into(),
        password_file,
        retention: Default::default(),
    });
    let now_ms =
        nivra_core::time::ist_midnight_ms(chrono::NaiveDate::from_ymd_opt(2026, 11, 20).unwrap())
            + 12 * 3_600_000;

    let empty_backup = dir.path().join("empty-backup");
    std::fs::create_dir_all(&empty_backup)?;
    assert_eq!(
        maintenance::run(&cfg, now_ms, true, Some(&empty_backup))
            .unwrap_err()
            .to_string(),
        "archive_backup_manifest_missing"
    );

    let bad_backup = dir.path().join("bad-backup");
    let session_dir = bad_backup.join("sessions/2026-11-16");
    std::fs::create_dir_all(&session_dir)?;
    let mut files = Vec::new();
    for table in nivra_store::market_archive::BACKUP_TABLES {
        let rel = format!("sessions/2026-11-16/{table}.ndjson.zst");
        std::fs::write(bad_backup.join(&rel), b"tampered")?;
        files.push(nivra_store::market_archive::BackupFileEntry {
            table: table.into(),
            path: rel,
            rows: 0,
            bytes: 8,
            sha256: "0".repeat(64),
            uncompressed_bytes: 0,
            uncompressed_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                .into(),
        });
    }
    let manifest = nivra_store::market_archive::BackupManifest {
        version: nivra_store::market_archive::BACKUP_MANIFEST_VERSION,
        schema_version: 7,
        updated_at_ms: now_ms,
        sessions: vec![nivra_store::market_archive::SessionBackup {
            session: chrono::NaiveDate::from_ymd_opt(2026, 11, 16).unwrap(),
            backed_up_at_ms: now_ms,
            files,
        }],
    };
    std::fs::write(
        bad_backup.join("manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    assert_eq!(
        maintenance::run(&cfg, now_ms, true, Some(&bad_backup))
            .unwrap_err()
            .to_string(),
        "archive_backup_hash_mismatch"
    );
    Ok(())
}
