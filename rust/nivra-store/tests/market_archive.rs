use chrono::NaiveDate;
use nivra_core::corporate::{ActionKind, PriceBasis, ShareRatio};
use nivra_core::{execution::Instrument, finance::Price};
use nivra_store::market_archive::{
    BarUnit, BarWindow, CandleBar, CandleBatch, CandleUnit, CorporateActionRow, FailedAttempt,
    FeedBatch, FeedBidLevel, FeedObservation, FeedPurpose, QuoteBatch, QuoteObservation,
    QuotePurpose, QuoteReplayRows, Receipt, archive_daily_bars_adjusted, archive_minute_bars,
    check, daily_source_sha256, import_corporate_actions, init, quote_watermark, read_bar_batches,
    session_universe, write_candles, write_failed_attempt, write_feed_quotes, write_quotes,
    write_session_universe,
};
use postgres::{Client, NoTls, error::SqlState};
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn timescale_archive_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let (mut db, url) = isolated_database()?;
    init(&mut db)?;
    let before = check(&mut db)?;
    init(&mut db)?;
    assert_eq!(check(&mut db)?, before);

    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let now = i64::try_from(nonce / 1_000_000)?;
    let instrument = format!("NSE_EQ|SYNTHETIC-{nonce}-0");
    let before_body = format!("synthetic receipt {nonce}");
    let mut single = QuoteBatch {
        receipt: Receipt::new(now - 10, now, before_body.as_bytes()),
        purpose: QuotePurpose::Scanner,
        observations: vec![observation(instrument.clone(), now)],
    };
    // A zero last-traded print is not a price. The display bar below must not
    // turn it into a zero low.
    single.observations[0].ltp = 0;
    assert!(write_quotes(&mut db, &single)?);
    assert!(!write_quotes(&mut db, &single)?);
    let stored: Vec<u8> = db
        .query_one(
            "SELECT body FROM receipts WHERE sha256 = $1",
            &[&single.receipt.sha256.as_slice()],
        )?
        .get(0);
    assert_eq!(
        zstd::bulk::decompress(&stored, before_body.len())?,
        before_body.as_bytes()
    );

    single.receipt.requested_ms += 1;
    assert_eq!(
        write_quotes(&mut db, &single).unwrap_err().to_string(),
        "archive_receipt_conflict"
    );
    single.receipt.body = b"conflicting bytes for the same hash";
    assert_eq!(
        write_quotes(&mut db, &single).unwrap_err().to_string(),
        "archive_receipt_conflict"
    );
    println!("init x2, verified retry, and receipt conflict passed");

    let observations: Vec<_> = (0..200)
        .map(|i| observation(format!("NSE_EQ|SYNTHETIC-{nonce}-{i}"), now))
        .collect();
    let example: Value = serde_json::from_str(include_str!(
        "../../../fixtures/upstox_full_quote_doc_example.json"
    ))?;
    let rows = observations
        .iter()
        .map(|observation| {
            let mut row = example["data"]["NSE_EQ:NHPC"].clone();
            row["instrument_token"] = json!(observation.instrument_key);
            row["timestamp"] = json!(observation.source_ms);
            (observation.instrument_key.clone(), row)
        })
        .collect::<serde_json::Map<_, _>>();
    let batch_body = json!({
        "source": "upstox-readonly-v1",
        "purpose": "scanner_metadata",
        "requested_ms": now + 1,
        "received_ms": now + 2,
        "body": json!({"status": "success", "data": rows}).to_string(),
    })
    .to_string();
    let mut batch = QuoteBatch {
        receipt: Receipt::new(now + 1, now + 2, batch_body.as_bytes()),
        purpose: QuotePurpose::ScannerMetadata,
        observations,
    };
    let start = Instant::now();
    assert!(write_quotes(&mut db, &batch)?);
    let elapsed = start.elapsed();
    let after = check(&mut db)?;
    assert_eq!(after.schema_version, 5);
    assert_eq!(after.receipts - before.receipts, 2);
    assert_eq!(after.instruments - before.instruments, 200);
    assert_eq!(after.quote_obs - before.quote_obs, 201);
    println!(
        "200-quote transaction: {:.3} ms (1 receipt and 200 quotes committed)",
        elapsed.as_secs_f64() * 1000.0
    );
    let (minute, truncated) =
        archive_minute_bars(&mut db, &instrument, now - 60_000, now + 60_000, 8)?;
    assert!(!truncated);
    assert!(!minute.is_empty());
    assert!(
        minute
            .iter()
            .all(|bar| bar.low_paise > 0 && bar.close_paise > 0),
        "{minute:?}"
    );

    // A REST touch and a pushed Full receipt on the same key, so the replay
    // reader has to merge two tables in receipt order.
    let mut rest = observation(instrument.clone(), now + 3);
    rest.ask = Some(5210);
    rest.ask_qty = Some(100);
    let rest_body = format!("synthetic merged REST receipt {nonce}");
    assert!(write_quotes(
        &mut db,
        &QuoteBatch {
            receipt: Receipt::new(now + 3, now + 3, rest_body.as_bytes()),
            purpose: QuotePurpose::ExecutionOrProtection,
            observations: vec![rest],
        }
    )?);
    let pushed_body = format!("synthetic pushed frame {nonce}");
    let pushed = FeedBatch {
        receipt: Receipt::new(now + 4, now + 4, pushed_body.as_bytes()),
        purpose: FeedPurpose::Held,
        observations: vec![FeedObservation {
            instrument_key: instrument.clone(),
            source_ms: now + 3,
            ltp: 5205,
            bid: Some(5205),
            ask: Some(5210),
            bid_qty: Some(40),
            ask_qty: Some(100),
            volume: 24_123_697,
            open_interest: Some(4_250_000),
            deeper_bids: vec![
                FeedBidLevel {
                    price: 5200,
                    units: 30,
                },
                FeedBidLevel {
                    price: 5195,
                    units: 25,
                },
            ],
            replay: Default::default(),
        }],
    };
    assert!(write_feed_quotes(&mut db, &pushed)?);
    assert!(!write_feed_quotes(&mut db, &pushed)?);
    let after_push = check(&mut db)?;
    assert_eq!(after_push.feed_obs - after.feed_obs, 1);
    assert_eq!(after_push.receipts - after.receipts, 2);
    // A pushed frame whose source clock is after its receipt is not archived.
    let shortlist_body = format!("synthetic pushed shortlist {nonce}");
    let mut impossible = FeedBatch {
        receipt: Receipt::new(now + 6, now + 6, shortlist_body.as_bytes()),
        purpose: FeedPurpose::Shortlist,
        observations: vec![FeedObservation {
            instrument_key: instrument.clone(),
            source_ms: now + 7,
            ltp: 5205,
            bid: Some(5205),
            ask: Some(5210),
            bid_qty: Some(40),
            ask_qty: Some(100),
            volume: 1,
            open_interest: None,
            deeper_bids: Vec::new(),
            replay: Default::default(),
        }],
    };
    assert!(write_feed_quotes(&mut db, &impossible).is_err());
    assert_eq!(check(&mut db)?, after_push);
    impossible.observations[0].source_ms = now + 6;
    assert!(write_feed_quotes(&mut db, &impossible)?);

    let watermark = quote_watermark(&mut db)?;
    let reader = Client::connect(&url, NoTls)?;
    let mut rows = QuoteReplayRows::new(reader);
    rows.start_session(now, now + 5, watermark)?;
    let mut merged = Vec::new();
    while let Some(row) = rows.next_row()? {
        if row.key == instrument {
            merged.push(row);
        }
    }
    assert_eq!(merged.len(), 2);
    assert!(!merged[0].pushed);
    assert!(merged[1].pushed);
    assert!(merged[0].deeper_bids.is_empty());
    assert_eq!(
        merged[1].deeper_bids,
        [
            FeedBidLevel {
                price: 5200,
                units: 30
            },
            FeedBidLevel {
                price: 5195,
                units: 25
            }
        ]
    );
    assert_eq!(merged[1].open_interest, Some(4_250_000));
    assert_eq!(
        (merged[1].source_ms, merged[1].receipt_ms),
        (now + 3, now + 4)
    );

    let before_bad = check(&mut db)?;
    let bad_body = format!("synthetic invalid quote receipt {nonce}");
    batch.receipt = Receipt::new(now + 1, now + 2, bad_body.as_bytes());
    batch.observations[0].ask = Some(1);
    batch.observations[0].ask_qty = Some(1);
    assert!(write_quotes(&mut db, &batch).is_err());
    assert_eq!(check(&mut db)?, before_bad);

    let final_base = check(&mut db)?;
    let day = NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
    let bar = || CandleBar {
        day,
        bar_ms: 1792089000000,
        o: 100,
        h: 110,
        l: 90,
        c: 101,
        volume: 200,
        oi: 0,
    };
    let daily_body = format!("synthetic daily receipt {nonce}");
    let mut candles = CandleBatch {
        receipt: Receipt::new(now - 10, now, daily_body.as_bytes()),
        instrument_key: instrument.clone(),
        unit: CandleUnit::Daily,
        start: day,
        end: day.succ_opt().unwrap(),
        bars: vec![bar()],
    };
    assert!(write_candles(&mut db, &candles)?);
    let overlap_body = format!("synthetic daily overlap {nonce}");
    candles.receipt = Receipt::new(now + 1, now + 2, overlap_body.as_bytes());
    assert!(write_candles(&mut db, &candles)?);
    let conflict_body = format!("synthetic daily conflict {nonce}");
    candles.receipt = Receipt::new(now + 3, now + 4, conflict_body.as_bytes());
    candles.bars[0].volume += 1;
    assert_eq!(
        write_candles(&mut db, &candles).unwrap_err().to_string(),
        "archive_candle_conflict"
    );

    let minute_body = format!("synthetic minute receipt {nonce}");
    candles.receipt = Receipt::new(now + 1, now + 2, minute_body.as_bytes());
    candles.unit = CandleUnit::Minute;
    candles.bars[0] = bar();
    assert!(write_candles(&mut db, &candles)?);
    write_failed_attempt(
        &mut db,
        &instrument,
        CandleUnit::Minute,
        day,
        now + 10,
        FailedAttempt::Retryable,
    )?;
    write_failed_attempt(
        &mut db,
        &instrument,
        CandleUnit::Minute,
        day.succ_opt().unwrap(),
        now + 10,
        FailedAttempt::Unavailable,
    )?;

    let coverage: Vec<(String, Option<i64>)> = db
        .query(
            "SELECT status, unavailable_ms FROM coverage c JOIN instruments i ON i.id = c.instrument_id
         WHERE i.key = $1 ORDER BY unit, day",
            &[&instrument],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        coverage,
        [
            ("observed".into(), None),
            ("empty".into(), None),
            // The minute print is at midnight, outside the cash session, so it
            // cannot claim the day as observed history.
            ("empty".into(), None),
            ("empty".into(), Some(now + 10)),
        ]
    );

    // A recorded split restates the daily bars before its ex-date, reports the
    // action it applied and pins the unadjusted source rows. A source-price
    // read across it refuses rather than handing a replay a false break.
    let split = CorporateActionRow {
        instrument_key: instrument.clone(),
        ex_date: day.succ_opt().unwrap(),
        kind: ActionKind::Split,
        ratio: Some(ShareRatio::new(1, 2).unwrap()),
        amount_paise: None,
        source: "synthetic NSE corporate actions".into(),
        payload_sha256: [9; 32],
        recorded_ms: now,
    };
    let imported = import_corporate_actions(&mut db, std::slice::from_ref(&split))?;
    assert_eq!((imported.inserted, imported.verified), (1, 0));
    let repeat = import_corporate_actions(&mut db, std::slice::from_ref(&split))?;
    assert_eq!((repeat.inserted, repeat.verified), (0, 1));
    let mut conflicting = split.clone();
    conflicting.payload_sha256 = [8; 32];
    assert_eq!(
        import_corporate_actions(&mut db, &[conflicting])
            .unwrap_err()
            .to_string(),
        "corporate_action_conflict"
    );
    // The read window ends on the ex-date, so the earlier bar is restated.
    let read = archive_daily_bars_adjusted(&mut db, &instrument, day, day.succ_opt().unwrap(), 8)?;
    assert_eq!(
        read.bars
            .iter()
            .map(|bar| (
                bar.open_paise,
                bar.high_paise,
                bar.low_paise,
                bar.close_paise
            ))
            .collect::<Vec<_>>(),
        vec![(50, 55, 45, 51)]
    );
    assert_eq!(read.basis.corporate_actions.count, 1);
    assert_eq!(read.basis.corporate_actions.kinds, vec!["split".to_owned()]);
    assert_eq!(read.basis.price_basis, PriceBasis::RecordedActionAdjusted);
    assert_eq!(
        read.basis.source_sha256,
        daily_source_sha256(&[nivra_store::market_archive::DailyBar {
            key: instrument.clone(),
            day,
            open_paise: 100,
            high_paise: 110,
            low_paise: 90,
            close_paise: 101,
            volume: 200,
        }])
    );
    let source_window = BarWindow {
        unit: BarUnit::Day,
        from: day,
        to: day.succ_opt().unwrap(),
        instruments: Some(vec![instrument.clone()]),
        price_basis: PriceBasis::Source,
    };
    assert_eq!(
        read_bar_batches(
            &mut db,
            &source_window,
            Duration::from_secs(5),
            |_, _, _| { Ok(()) }
        )
        .unwrap_err()
        .to_string(),
        "corporate_action_missing"
    );

    // The reader must name the missing weekday instead of treating it as a
    // flat session. Monday follows the Friday bar, so it is a weekday with no
    // bar for this instrument, and the archive has no other instrument either.
    let monday = day.checked_add_days(chrono::Days::new(3)).unwrap();
    for unit in [BarUnit::Day, BarUnit::Minute] {
        let window = BarWindow {
            unit,
            from: day,
            to: monday,
            instruments: Some(vec![instrument.clone()]),
            price_basis: Default::default(),
        };
        let read = read_bar_batches(&mut db, &window, Duration::from_secs(5), |_, _, _| Ok(()))?;
        assert_eq!(read.observed_days, 1, "{unit:?}");
        assert_eq!(read.bars, 1, "{unit:?}");
        assert_eq!(read.closed_weekdays, 1, "{unit:?}");
        assert_eq!(read.missing_days_total, 0, "{unit:?}");
        assert_eq!(read.partial_days_total, 0, "{unit:?}");
        assert!(read.complete, "{unit:?}");
    }

    let universe_day = NaiveDate::from_ymd_opt(2026, 10, 17).unwrap();
    let universe = vec![Instrument {
        etf: false,
        key: instrument.clone(),
        symbol: "SYNTH0".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05")?,
    }];
    assert_eq!(session_universe(&mut db, universe_day)?, None);
    assert!(write_session_universe(&mut db, universe_day, &universe)?);
    assert!(!write_session_universe(&mut db, universe_day, &universe)?);
    assert_eq!(
        session_universe(&mut db, universe_day)?,
        Some(universe.clone())
    );
    let mut conflicting = universe;
    conflicting[0].tick = Price::parse("0.10")?;
    assert_eq!(
        write_session_universe(&mut db, universe_day, &conflicting)
            .unwrap_err()
            .to_string(),
        "archive_session_universe_conflict"
    );

    let final_counts = check(&mut db)?;
    assert_eq!(final_counts.receipts - final_base.receipts, 3);
    assert_eq!(final_counts.daily_bars - before.daily_bars, 1);
    assert_eq!(final_counts.minute_bars - before.minute_bars, 1);
    assert_eq!(final_counts.coverage - before.coverage, 4);
    assert_eq!(final_counts.session_universes - before.session_universes, 1);
    for (table, field) in [
        ("receipts", "requested_ms"),
        ("quote_obs", "ltp"),
        ("feed_obs", "ltp"),
        ("daily_bars", "o"),
        ("minute_bars", "o"),
        ("session_universes", "instruments"),
    ] {
        for sql in [
            format!("UPDATE {table} SET {field} = {field}"),
            format!("DELETE FROM {table}"),
        ] {
            assert_eq!(
                db.execute(&sql, &[]).unwrap_err().code(),
                Some(&SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE)
            );
        }
    }
    println!("quote rollback, overlapping candles, coverage, and append-only triggers passed");
    Ok(())
}

/// A private database, so repeat runs and parallel tests never share rows.
fn isolated_database() -> Result<(Client, String), Box<dyn std::error::Error>> {
    let url = std::env::var("NIVRA_ARCHIVE_TEST_URL")?;
    let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
    let (auth, location) = rest.rsplit_once('@').ok_or("fixture_url")?;
    let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
    let host = location.split_once('/').map_or(location, |(host, _)| host);
    let database = format!(
        "nivra_test_{}_{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let mut admin = Client::connect(
        &format!("{scheme}://{user}:{password}@{host}/postgres"),
        NoTls,
    )?;
    // CREATE DATABASE waits for a checkpoint, which can outlast the client timeout.
    admin.batch_execute("SET statement_timeout = 0")?;
    admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
    let database_url = format!("{scheme}://{user}:{password}@{host}/{database}");
    Ok((Client::connect(&database_url, NoTls)?, database_url))
}

fn observation(instrument_key: String, source_ms: i64) -> QuoteObservation {
    QuoteObservation {
        instrument_key,
        source_ms,
        ltp: 5205,
        bid: Some(5205),
        ask: None,
        bid_qty: Some(6917),
        ask_qty: None,
        volume: 24123697,
        lower_circuit: 4250,
        upper_circuit: 6370,
        replay: Default::default(),
    }
}
