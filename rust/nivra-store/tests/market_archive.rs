use chrono::NaiveDate;
use nivra_core::corporate::{ActionKind, PriceBasis, ShareRatio};
use nivra_core::{execution::Instrument, finance::Price};
use nivra_store::market_archive::{
    BarUnit, BarWindow, CandleBar, CandleBatch, CandleUnit, CorporateActionRow, FailedAttempt,
    FeedBatch, FeedBidLevel, FeedObservation, FeedPurpose, MaintenanceRequest, QuoteBatch,
    QuoteObservation, QuotePurpose, QuoteReplayRows, Receipt, RetentionWindows,
    archive_daily_bars_adjusted, archive_minute_bars, check, daily_source_sha256,
    import_corporate_actions, init, maintenance, options::OptionEvidence, options::OptionGap,
    options::write_option_evidence, quote_watermark, read_bar_batches, session_universe,
    write_candles, write_failed_attempt, write_feed_quotes, write_quotes, write_session_universe,
};
use postgres::{Client, NoTls, error::SqlState};
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[path = "market_archive/daily_scale.rs"]
mod daily_scale;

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
    assert_eq!(after.schema_version, 7);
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
    // One response repeating a bar is not a conflict, new or archived.
    for pass in 0..2 {
        let body = format!("synthetic repeated bar {nonce} {pass}");
        let repeated = CandleBatch {
            receipt: Receipt::new(now - 10, now, body.as_bytes()),
            instrument_key: format!("{instrument}-repeated"),
            unit: CandleUnit::Daily,
            start: day,
            end: day,
            bars: vec![bar(), bar()],
        };
        assert!(write_candles(&mut db, &repeated)?);
    }
    let final_base = check(&mut db)?;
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
    assert_eq!(final_counts.daily_bars - before.daily_bars, 2);
    assert_eq!(final_counts.minute_bars - before.minute_bars, 1);
    assert_eq!(final_counts.coverage - before.coverage, 5);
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
    option_tape_reads_the_newest_master_and_every_poll_in_order(&mut db)?;
    daily_scale::a_restated_download_never_joins_older_bars_on_another_scale()?;
    Ok(())
}

/// The option evidence replay reads one session's tape: the newest master and
/// every chain and held poll, oldest first, with nothing from another session.
fn option_tape_reads_the_newest_master_and_every_poll_in_order(
    db: &mut Client,
) -> Result<(), Box<dyn std::error::Error>> {
    use nivra_core::{
        execution::Quote,
        market::{InstrumentKind, OptionContract},
        time::ExchangeDate,
    };
    use nivra_store::market_archive::options::{
        ContractMaster, OptionObservation, OptionPoll, OptionSpot, option_tape,
    };
    let session = NaiveDate::from_ymd_opt(2026, 12, 9).ok_or("date")?;
    let ms = session_at("2026-12-09");
    let key = "NSE_FO|TAPE-24500CE";
    let p = |text: &str| Price::parse(text);
    let spot = OptionSpot {
        key: "NSE_INDEX|Nifty 50".into(),
        price: p("24510")?,
        source_ms: ms,
        receipt_ms: ms,
    };
    let master = |sha: &str| -> Result<OptionEvidence, Box<dyn std::error::Error>> {
        Ok(OptionEvidence::Master(ContractMaster {
            contracts: vec![OptionContract {
                key: key.into(),
                symbol: "NIFTY 24500 CE".into(),
                underlying_key: spot.key.clone(),
                underlying_symbol: "NIFTY".into(),
                expiry: ExchangeDate::parse("2026-12-15")?,
                strike: p("24500")?,
                option: InstrumentKind::Call,
                lot_size: 65,
                tick: p("0.05")?,
                freeze_quantity: Some(1800),
                weekly: true,
            }],
            spot: spot.clone(),
            contract_sha256: sha.into(),
            bod_sha256: "b".repeat(64),
        }))
    };
    let poll = |at: i64| OptionPoll {
        requested_ms: at,
        spot: Some(spot.clone()),
        rows: vec![OptionObservation {
            instrument_key: key.into(),
            source_ms: Some(at),
            bid: None,
            ask: None,
            ltp: None,
            oi: None,
            quote: Some(Quote {
                bid: p("101.5").unwrap(),
                ask: p("102").unwrap(),
                bid_units: 650,
                deeper_bids: Vec::new(),
                ask_units: 975,
                source: at,
                receipt: at,
            }),
            gap: None,
        }],
    };
    write_option_evidence(db, session, ms, &master(&"1".repeat(64))?)?;
    write_option_evidence(db, session, ms + 60_000, &master(&"2".repeat(64))?)?;
    write_option_evidence(
        db,
        session,
        ms + 10_000,
        &OptionEvidence::Poll(poll(ms + 10_000)),
    )?;
    write_option_evidence(
        db,
        session,
        ms + 5_000,
        &OptionEvidence::Held(poll(ms + 5_000)),
    )?;
    let other = session.succ_opt().ok_or("date")?;
    write_option_evidence(db, other, ms + 86_400_000, &OptionEvidence::Poll(poll(ms)))?;
    let tape = option_tape(db, session)?;
    assert_eq!(
        tape.master.map(|master| master.contract_sha256),
        Some("2".repeat(64))
    );
    assert_eq!(
        tape.polls
            .iter()
            .map(|poll| (poll.at_ms, poll.held))
            .collect::<Vec<_>>(),
        vec![(ms + 5_000, true), (ms + 10_000, false)]
    );
    assert_eq!(tape.polls[1].poll, poll(ms + 10_000));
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

/// A day at 04:00 UTC, which is 09:30 IST inside a cash session.
fn session_at(day: &str) -> i64 {
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .unwrap()
        .and_hms_opt(4, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis()
}

fn write_session_day(db: &mut Client, day: &str) -> Result<i64, Box<dyn std::error::Error>> {
    let ms = session_at(day);
    let key = format!("NSE_EQ|RETENTION-{day}");
    let quote_body = format!("quote {day}");
    let quote = QuoteBatch {
        receipt: Receipt::new(ms - 100, ms, quote_body.as_bytes()),
        purpose: QuotePurpose::Scanner,
        observations: vec![QuoteObservation {
            instrument_key: key.clone(),
            source_ms: ms - 100,
            ltp: 10_000,
            bid: Some(9_995),
            ask: Some(10_005),
            bid_qty: Some(10),
            ask_qty: Some(12),
            volume: 1_000,
            lower_circuit: 8_000,
            upper_circuit: 12_000,
            replay: Default::default(),
        }],
    };
    assert!(write_quotes(db, &quote)?);
    let feed_body = format!("feed {day}");
    let feed = FeedBatch {
        receipt: Receipt::new(ms - 100, ms, feed_body.as_bytes()),
        purpose: FeedPurpose::Held,
        observations: vec![FeedObservation {
            instrument_key: key.clone(),
            source_ms: ms - 100,
            ltp: 10_000,
            bid: Some(9_995),
            ask: Some(10_005),
            bid_qty: Some(10),
            ask_qty: Some(12),
            volume: 1_000,
            open_interest: Some(7),
            deeper_bids: Vec::new(),
            replay: Default::default(),
        }],
    };
    assert!(write_feed_quotes(db, &feed)?);
    let date = NaiveDate::parse_from_str(day, "%Y-%m-%d")?;
    for (unit, bar_ms) in [(CandleUnit::Daily, 0), (CandleUnit::Minute, ms)] {
        let candle_body = format!("candle {day} {unit:?}");
        let candle = CandleBatch {
            receipt: Receipt::new(ms - 10, ms, candle_body.as_bytes()),
            instrument_key: key.clone(),
            unit,
            start: date,
            end: date,
            bars: vec![CandleBar {
                day: date,
                bar_ms,
                o: 10_000,
                h: 10_100,
                l: 9_900,
                c: 10_050,
                volume: 1_000,
                oi: 0,
            }],
        };
        assert!(write_candles(db, &candle)?);
    }
    assert!(write_session_universe(
        db,
        date,
        &[Instrument {
            etf: false,
            key,
            symbol: format!("R{day}"),
            series: "EQ".into(),
            tick: Price::parse("0.05")?,
        }]
    )?);
    write_option_evidence(
        db,
        date,
        ms,
        &OptionEvidence::Gap(OptionGap {
            reason: "retention_fixture".into(),
        }),
    )?;
    Ok(ms)
}

fn count(db: &mut Client, table: &str) -> Result<i64, Box<dyn std::error::Error>> {
    Ok(db
        .query_one(&format!("SELECT count(*) FROM {table}"), &[])?
        .get(0))
}

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn retention_drops_only_old_chunks_keeps_two_sessions_and_repeats()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut db, _url) = isolated_database()?;
    init(&mut db)?;
    for day in [
        "2026-11-16",
        "2026-11-17",
        "2026-11-18",
        "2026-11-19",
        "2026-11-20",
    ] {
        write_session_day(&mut db, day)?;
    }
    // Monday noon after the week. With a one-day window the session floor is
    // what decides: the previous session is Friday, so a pass may not touch
    // it or the current one even though the window would have reached further.
    let now_ms = session_at("2026-11-23") + 8 * 3_600_000;
    let floor_session = NaiveDate::from_ymd_opt(2026, 11, 20).unwrap();
    let windows = RetentionWindows {
        quote_obs_days: 1,
        feed_obs_days: 1,
        minute_bars_days: 1,
        option_evidence_days: 1,
        coverage_days: 1,
        session_universes_days: 1,
        receipt_days: 1,
    };
    let request = |apply| MaintenanceRequest {
        windows: &windows,
        now_ms,
        floor_ms: nivra_core::time::ist_midnight_ms(floor_session),
        floor_session,
        apply,
        require_verified_backup: None,
    };
    let before = (
        count(&mut db, "quote_obs")?,
        count(&mut db, "feed_obs")?,
        count(&mut db, "minute_bars")?,
        count(&mut db, "option_evidence")?,
        count(&mut db, "coverage")?,
        count(&mut db, "session_universes")?,
        count(&mut db, "receipts")?,
    );
    // A single-session replay window prunes to the one UTC-day chunk holding that session.
    let session_start = session_at("2026-11-18");
    let session_end = session_start + 6 * 3_600_000;
    let plan: Value = db
        .query_one(
            "EXPLAIN (FORMAT JSON)
             SELECT receipt_ms FROM quote_obs WHERE receipt_ms BETWEEN $1 AND $2",
            &[&session_start, &session_end],
        )?
        .get::<_, postgres::types::Json<Value>>(0)
        .0;
    let plan_text = plan.to_string();
    let chunk_scans = plan_text.matches("\"Relation Name\":\"_hyper_").count();
    assert_eq!(
        chunk_scans, 1,
        "expected 1 chunk in replay plan: {plan_text}"
    );
    assert!(!plan_text.contains("\"Append\""), "{plan_text}");

    let dry = maintenance(&mut db, &request(false))?;
    assert!(dry.dry_run);
    assert_eq!(dry.floor_session, "2026-11-20");
    assert!(
        dry.layout.iter().all(|table| table.action == "none"),
        "{:?}",
        dry.layout
    );
    fn table<'a>(
        report: &'a nivra_store::market_archive::MaintenanceReport,
        name: &str,
    ) -> &'a nivra_store::market_archive::TableRetention {
        report.tables.iter().find(|t| t.table == name).unwrap()
    }
    assert_eq!(table(&dry, "quote_obs").chunks, 3);
    assert_eq!(table(&dry, "feed_obs").chunks, 3);
    assert_eq!(table(&dry, "minute_bars").chunks, 3);
    assert_eq!(table(&dry, "option_evidence").chunks, 3);
    assert!(table(&dry, "quote_obs").chunk_bytes > 0);
    assert!(dry.freed_bytes > 0);
    assert_eq!(
        (
            count(&mut db, "quote_obs")?,
            count(&mut db, "feed_obs")?,
            count(&mut db, "minute_bars")?,
            count(&mut db, "option_evidence")?,
            count(&mut db, "coverage")?,
            count(&mut db, "session_universes")?,
            count(&mut db, "receipts")?,
        ),
        before,
        "a dry run deletes nothing"
    );

    let applied = maintenance(&mut db, &request(true))?;
    assert!(!applied.dry_run);
    assert_eq!(applied.floor_session, "2026-11-20");
    assert_eq!(table(&applied, "quote_obs").chunks, 3);
    assert_eq!(table(&applied, "coverage").rows, 8);
    assert_eq!(table(&applied, "session_universes").rows, 4);
    assert_eq!(table(&applied, "receipts").rows, 6);
    assert_eq!(table(&applied, "receipts").remaining_rows, 0);

    // Thursday and Friday keep their rows: Friday is the previous session and
    // Thursday its own predecessor. The three older chunks are gone.
    assert_eq!(count(&mut db, "quote_obs")?, 2);
    assert_eq!(count(&mut db, "feed_obs")?, 2);
    assert_eq!(count(&mut db, "minute_bars")?, 2);
    assert_eq!(count(&mut db, "option_evidence")?, 2);
    assert_eq!(count(&mut db, "coverage")?, 2);
    assert_eq!(count(&mut db, "session_universes")?, 1);
    // The quote and feed receipt bodies of the three dropped chunks are gone.
    // Candle receipts stay because their bars still name them.
    assert_eq!(count(&mut db, "receipts")?, 14);
    for stream in ["quote_obs", "feed_obs"] {
        let orphans: i64 = db
            .query_one(
                &format!(
                    "SELECT count(*) FROM {stream} s LEFT JOIN receipts r ON r.id = s.receipt_id
                      WHERE r.id IS NULL"
                ),
                &[],
            )?
            .get(0);
        assert_eq!(orphans, 0, "{stream} keeps every receipt it names");
    }
    let remaining: Vec<String> = db
        .query(
            "SELECT chunk_name FROM timescaledb_information.chunks
              WHERE hypertable_name = 'quote_obs' ORDER BY range_start_integer",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(remaining.len(), 2, "{remaining:?}");

    // Repeating the same pass finds nothing to release.
    let again = maintenance(&mut db, &request(true))?;
    assert_eq!(again.freed_bytes, 0);
    for table in &again.tables {
        assert_eq!(table.action, "none", "{}", table.table);
        assert_eq!(table.remaining_rows, 0, "{}", table.table);
    }
    assert_eq!(count(&mut db, "quote_obs")?, 2);
    println!("retention: dry run, one applied pass, and an idempotent repeat passed");
    Ok(())
}

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn bounded_backfill_resumes_from_its_pending_marker() -> Result<(), Box<dyn std::error::Error>> {
    use nivra_store::market_archive::{ReplayQuoteFields, backfill_quotes};
    let (mut db, _url) = isolated_database()?;
    init(&mut db)?;
    for day in ["2026-11-16", "2026-11-17", "2026-11-18"] {
        write_session_day(&mut db, day)?;
    }
    let through: i64 = db
        .query_one("SELECT max(id) FROM receipts WHERE kind = 1", &[])?
        .get(0);
    let ranges: Vec<(i64, i64)> = db
        .query(
            "SELECT range_start_integer, range_end_integer FROM timescaledb_information.chunks
              WHERE hypertable_name = 'quote_obs' ORDER BY range_start_integer",
            &[],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(ranges.len(), 3, "{ranges:?}");
    for (start, end) in &ranges {
        db.execute(
            "INSERT INTO quote_replay_backfill (start_ms, end_ms, through_id) VALUES ($1, $2, $3)",
            &[start, end, &through],
        )?;
    }
    let fill = |raw: &str| {
        Ok(vec![(
            format!("NSE_EQ|RETENTION-{}", raw.trim_start_matches("quote ")),
            ReplayQuoteFields {
                session_vwap: Some(950),
                total_buy_qty: Some(1),
                total_sell_qty: Some(2),
            },
        )])
    };
    assert_eq!(
        backfill_quotes(&mut db, 0, fill).unwrap_err().to_string(),
        "archive_quote_backfill_bound_invalid"
    );

    // One chunk per pass: the marker rows of the unfinished chunks stay, so
    // the next pass continues exactly where this one stopped.
    let first = backfill_quotes(&mut db, 1, fill)?;
    assert_eq!(
        (
            first.completed_chunks,
            first.remaining_chunks,
            first.remaining_rows,
            first.done
        ),
        (1, 2, 2, false)
    );
    let filled: i64 = db
        .query_one(
            "SELECT count(*) FROM quote_obs WHERE session_vwap = 950",
            &[],
        )?
        .get(0);
    assert_eq!(filled, 1);
    let second = backfill_quotes(&mut db, 1, fill)?;
    assert_eq!(
        (
            second.completed_chunks,
            second.remaining_chunks,
            second.remaining_rows
        ),
        (1, 1, 1)
    );
    let last = backfill_quotes(&mut db, 1, fill)?;
    assert_eq!(
        (last.completed_chunks, last.remaining_chunks, last.done),
        (1, 0, true)
    );
    let finished = backfill_quotes(&mut db, 4, fill)?;
    assert_eq!((finished.completed_chunks, finished.done), (0, true));
    let filled: i64 = db
        .query_one(
            "SELECT count(*) FROM quote_obs WHERE session_vwap = 950",
            &[],
        )?
        .get(0);
    assert_eq!(filled, 3);
    println!("backfill: bounded passes resumed from the marker and finished");
    Ok(())
}
