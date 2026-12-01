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
