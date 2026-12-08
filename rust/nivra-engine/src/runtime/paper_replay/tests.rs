//! Archive-window replays read pushed depth.
//!
//! The fixtures write one REST receipt with a 40-unit touch and one pushed Full
//! receipt for the same name with the same touch plus two deeper bid levels.
//! A protective exit can only fill from the pushed receipt: REST alone shows
//! less depth than the holding needs.
use super::*;
use crate::runtime::{
    market_archive::{self, test_settings},
    tests::config,
};
use nivra_core::{
    execution::{ExitIntent, Instrument, Portfolio},
    finance::{Amount, Price},
    historical::EventKind,
};
use nivra_store::market_archive::{
    FeedBatch, FeedBidLevel, FeedObservation, FeedPurpose, QuoteBatch, QuoteObservation,
    QuotePurpose, Receipt, init, quote_reference, write_feed_quotes, write_quotes,
};
use std::collections::BTreeMap;
use std::fs;

fn price(text: &str) -> Price {
    Price::parse(text).unwrap()
}

fn at(day: NaiveDate, hour: u32) -> i64 {
    day.and_hms_opt(hour, 0, 0)
        .unwrap()
        .and_local_timezone(nivra_core::time::ist_offset())
        .single()
        .unwrap()
        .timestamp_millis()
}

fn observation(instrument: &Instrument, source_ms: i64, volume: i64) -> QuoteObservation {
    QuoteObservation {
        instrument_key: instrument.key.clone(),
        source_ms,
        ltp: 10_000,
        bid: Some(10_000),
        ask: Some(10_005),
        bid_qty: Some(40),
        ask_qty: Some(100),
        volume,
        lower_circuit: 9_000,
        upper_circuit: 11_000,
        replay: Default::default(),
    }
}

/// A book holding 70 units with a 100.10 stop, entered before either receipt.
fn held_book(instrument: &Instrument, entered_at: i64) -> Portfolio {
    let mut book = Portfolio::with_capital(Amount::parse("20000").unwrap());
    book.costs = Some(
        serde_json::from_str(include_str!(
            "../../../../../fixtures/paper-costs-zero.json"
        ))
        .unwrap(),
    );
    book.model_led = true;
    let entry = Quote {
        bid: price("100.00"),
        ask: price("100.05"),
        bid_units: 100,
        deeper_bids: Vec::new(),
        ask_units: 100,
        source: entered_at,
        receipt: entered_at,
    };
    book.execute_plan(
        entered_at,
        instrument,
        &entry,
        true,
        70,
        price("100.05"),
        ExitIntent {
            stop: Some(price("100.10")),
            ..Default::default()
        },
        "entry",
    )
    .unwrap()
    .unwrap();
    book
}

/// Apply the tape's protection receipts in order and report the book.
fn replay_protection(book: &mut Portfolio, session: NaiveDate, tape: &ArchiveTape) -> Result<()> {
    for event in tape.events()? {
        let event = event?;
        if !matches!(event.kind, EventKind::Protection) {
            continue;
        }
        let quotes: BTreeMap<String, Quote> = event
            .observations
            .into_iter()
            .map(|observation| (observation.key, observation.quote))
            .collect();
        book.apply_at(session, event.at, &quotes, &[])?;
    }
    Ok(())
}

fn tape_limits() -> TapeLimits {
    TapeLimits {
        max_quote_events: 10_000,
        max_observations: 100_000,
        max_tape_bytes: 16 * 1024 * 1024,
    }
}

fn window(from_ms: i64, to_ms: i64, session: NaiveDate) -> ArchiveWindow {
    ArchiveWindow {
        max_days: 5,
        from_session: session,
        to_session: session,
        from_ms,
        to_ms,
        daily: None,
        receipt_id: None,
        price_basis: Default::default(),
    }
}

fn quote_envelope(received: i64, purpose: &str) -> String {
    let body = json!({
        "status": "success",
        "data": {"NSE_EQ:AAA": {
            "instrument_token": "NSE_EQ|AAA",
            "symbol": "AAA",
            "timestamp": received,
            "depth": {
                "buy": [{"price": 100.0, "quantity": 40}],
                "sell": [{"price": 100.05, "quantity": 100}]
            },
            "lower_circuit_limit": 90.0,
            "upper_circuit_limit": 110.0,
            "volume": 1_000
        }}
    });
    json!({
        "source": "upstox-readonly-v1",
        "purpose": purpose,
        "requested_ms": received - 1,
        "received_ms": received,
        "body": body.to_string()
    })
    .to_string()
}

fn session_book(directory: &Path, session: NaiveDate, rows: &[(i64, &str, String)]) -> Connection {
    fs::write(
        directory.join("wide-universe.json"),
        json!({
            "session": session,
            "instruments": [
                {"key": "NSE_EQ|AAA", "symbol": "AAA", "series": "EQ", "tick": "0.05"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let db = Connection::open(directory.join("paper.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE ticks(id INTEGER PRIMARY KEY, at INTEGER NOT NULL, receipt INTEGER, body TEXT, event TEXT NOT NULL);
         CREATE INDEX ticks_event_receipt_idx ON ticks(event, receipt, id);",
    )
    .unwrap();
    for (at, event, body) in rows {
        db.execute(
            "INSERT INTO ticks(at,receipt,body,event) VALUES(?1,?1,?2,?3)",
            rusqlite::params![at, body, event],
        )
        .unwrap();
    }
    db
}

fn receipt_rows(evidence: &QuoteEvidence) -> Vec<(i64, i64, QuotePurposeV1, Vec<&str>)> {
    evidence
        .receipts
        .iter()
        .map(|receipt| {
            let keys = receipt
                .observations
                .iter()
                .filter_map(|observation| observation["key"].as_str())
                .collect();
            (receipt.at_ms, receipt.receipt_ms, receipt.kind, keys)
        })
        .collect()
}

#[test]
fn journal_bodies_read_inline_receipts_and_refuse_archive_references_without_an_archive() {
    let directory = tempfile::tempdir().unwrap();
    let session: NaiveDate = "2026-10-16".parse().unwrap();
    let quoted = quote_envelope(1_002, "scanner_metadata");
    let db = session_book(
        directory.path(),
        session,
        &[
            (
                1_000,
                "wide_quotes",
                quote_envelope(1_000, "execution_or_protection"),
            ),
            (
                1_001,
                "archive_quote_gap",
                json!({"kind":"archive_quote_gap","received_ms":1_001}).to_string(),
            ),
            (1_002, "scanner_metadata", quoted.clone()),
        ],
    );
    let inline =
        quote_receipts_bounded(QuoteSource::new(directory.path(), None), session, 10, 1_500)
            .unwrap();
    assert_eq!(
        receipt_rows(&inline),
        [
            (1_000, 1_000, QuotePurposeV1::Protection, vec!["NSE_EQ|AAA"]),
            (1_002, 1_002, QuotePurposeV1::Screen, vec!["NSE_EQ|AAA"]),
        ]
    );

    db.execute(
        "UPDATE ticks SET body=?1 WHERE at=1002",
        [quote_reference("scanner_metadata", &quoted)],
    )
    .unwrap();
    drop(db);
    assert_eq!(
        quote_receipts_bounded(QuoteSource::new(directory.path(), None), session, 10, 1_500).err(),
        Some("archive_quote_read_failed".to_string())
    );
}

#[test]
fn frozen_journal_excludes_backdated_inserts_and_guarded_receipt_dates() {
    let directory = tempfile::tempdir().unwrap();
    let session: NaiveDate = "2026-10-16".parse().unwrap();
    let prior: NaiveDate = "2026-10-14".parse().unwrap();
    let start = nivra_core::time::ist_midnight_ms(session);
    let at = start + 34_200_000;
    let protected = at - 86_400_000;
    let db = session_book(
        directory.path(),
        session,
        &[
            (protected, "wide_quotes", "unreadable protected body".into()),
            (
                at,
                "wide_quotes",
                quote_envelope(at, "execution_or_protection"),
            ),
        ],
    );
    db.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?1,?2,'unreadable protected receipt','wide_quotes')",
        rusqlite::params![at + 1, protected],
    ).unwrap();
    let watermark = journal_watermark(directory.path()).unwrap().unwrap();
    db.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?1,?1,'unreadable backfill','wide_quotes')",
        [at + 2],
    ).unwrap();
    let tape = execution_tape_bounded_with_stop(
        QuoteSource::new(directory.path(), None),
        session,
        Some(prior),
        Amount::from_integer(5000),
        TapeLimits {
            max_quote_events: 1,
            max_observations: 10,
            max_tape_bytes: 10_000,
        },
        TapeBoundary::frozen(at + 3, watermark, prior, session),
        &|| None,
    )
    .unwrap();
    assert_eq!(tape.receipt_range, (at, at));
    let event: Value = serde_json::from_slice(&tape.events).unwrap();
    assert_eq!(event["at"], at);
    assert_eq!(event["available_at"], at);
}

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn a_replayed_protective_exit_walks_archived_pushed_depth() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    let settings = test_settings(dir.path())?;
    c.market_archive = Some(settings.clone());
    let mut db = market_archive::connect(&settings)?;
    init(&mut db)?;

    let session = c.session;
    let entered_at = at(session, 10);
    let rest_at = at(session, 11);
    let pushed_at = rest_at + 1_000;
    let instrument = Instrument {
        etf: false,
        key: "NSE_EQ|PUSH55".into(),
        symbol: "PUSH55".into(),
        series: "EQ".into(),
        tick: price("0.05"),
    };
    let rest = observation(&instrument, rest_at - 100, 1_000);
    write_quotes(
        &mut db,
        &QuoteBatch {
            receipt: Receipt::new(
                rest_at - 100,
                rest_at,
                br#"{"source":"upstox-readonly-v1","purpose":"execution_or_protection"}"#,
            ),
            purpose: QuotePurpose::ExecutionOrProtection,
            observations: vec![rest],
        },
    )?;
    let pushed = FeedObservation {
        instrument_key: instrument.key.clone(),
        source_ms: pushed_at - 100,
        ltp: 10_000,
        bid: Some(10_000),
        ask: Some(10_005),
        // The pushed touch is thinner than REST, so the exit must reach the
        // deeper level to close the remaining holding.
        bid_qty: Some(10),
        ask_qty: Some(100),
        volume: 2_000,
        open_interest: Some(1_234),
        deeper_bids: vec![FeedBidLevel {
            price: 9_995,
            units: 25,
        }],
        replay: Default::default(),
    };
    write_feed_quotes(
        &mut db,
        &FeedBatch {
            receipt: Receipt::new(
                pushed_at,
                pushed_at,
                br#"{"source":"upstox-feed-full-v1","purpose":"held"}"#,
            ),
            purpose: FeedPurpose::Held,
            observations: vec![pushed],
        },
    )?;

    // The REST receipt alone is one 40-unit level: the exit cannot sweep 70,
    // so 30 units stay held until a pushed receipt shows deeper depth.
    let rest_only = window(rest_at - 50, rest_at + 50, session);
    let (rest_tape, _) = archive_window_tape_with_universe(
        &c,
        &rest_only,
        Amount::parse("20000")?,
        tape_limits(),
        std::slice::from_ref(&instrument),
    )?;
    let mut rest_book = held_book(&instrument, entered_at);
    replay_protection(
        &mut rest_book,
        session,
        rest_tape.as_ref().expect("rest tape"),
    )?;
    let rest_exits: Vec<_> = rest_book.fills.iter().filter(|fill| !fill.buy).collect();
    assert_eq!(
        rest_exits
            .iter()
            .map(|fill| (fill.units, fill.expected_price))
            .collect::<Vec<_>>(),
        [(40, price("100.00"))]
    );
    // REST alone reaches only the touch, so 30 units stay unprotected.
    let held = rest_book.positions.get(&instrument.key).expect("holding");
    assert_eq!(held.units, 30);
    assert_eq!(rest_book.health, "held_exit_depth_insufficient");

    // The pushed receipt adds a deeper bid level, so the same exit walks the
    // touch and that level and closes the position.
    let both = window(rest_at - 50, pushed_at + 50, session);
    let (tape, _) = archive_window_tape_with_universe(
        &c,
        &both,
        Amount::parse("20000")?,
        tape_limits(),
        std::slice::from_ref(&instrument),
    )?;
    let tape = tape.expect("pushed tape");
    let mut book = held_book(&instrument, entered_at);
    replay_protection(&mut book, session, &tape)?;
    assert!(!book.positions.contains_key(&instrument.key));
    let exits: Vec<_> = book.fills.iter().filter(|fill| !fill.buy).collect();
    assert_eq!(
        exits
            .iter()
            .map(|fill| (fill.units, fill.expected_price))
            .collect::<Vec<_>>(),
        [
            (40, price("100.00")),
            (10, price("100.00")),
            (20, price("99.95")),
        ]
    );
    assert!(exits.iter().all(|fill| fill.exit_reason.is_some()));

    // The archive reports the pushed row it just proved.
    let check = nivra_store::market_archive::check(&mut db)?;
    assert_eq!((check.schema_version, check.feed_obs), (7, 1));
    Ok(())
}

#[test]
fn a_tape_over_a_bound_names_its_measured_size_and_the_bound() {
    let limits = TapeLimits {
        max_quote_events: 10_000,
        max_observations: 100_000,
        max_tape_bytes: 16 * 1024 * 1024,
    };
    // One streamed session of the full universe measured 678,064 quotes and
    // 5,070 receipts on the paper host (#57).
    assert_eq!(
        tape_over_limit(
            TapeSize {
                receipts: 5_070,
                observations: 678_064,
            },
            limits
        ),
        Some("strategy_replay_tape_observation_limit")
    );
    assert_eq!(
        tape_over_limit(
            TapeSize {
                receipts: 10_001,
                observations: 10,
            },
            limits
        ),
        Some("strategy_replay_tape_receipt_limit")
    );
    // A tape exactly at a bound is inside it.
    assert_eq!(
        tape_over_limit(
            TapeSize {
                receipts: 10_000,
                observations: 100_000,
            },
            limits
        ),
        None
    );
}

#[test]
fn pushed_depth_replay_defaults_and_ceilings_admit_multi_session_tapes() {
    use crate::runtime::harness::research::CandidateStrategySettings;

    // Omitting explicit bounds inherits pushed-depth multi-session defaults.
    let settings: CandidateStrategySettings = serde_json::from_value(json!({
        "enabled": true,
        "abi": crate::runtime::strategy::ABI,
    }))
    .unwrap();
    settings.validate().unwrap();
    assert_eq!(settings.max_quote_events, DEFAULT_TAPE_RECEIPTS);
    assert_eq!(settings.max_observations, DEFAULT_TAPE_OBSERVATIONS);
    assert_eq!(settings.max_tape_bytes, DEFAULT_TAPE_BYTES);

    // Ten pushed-depth sessions at ~32,000 receipts/session (issue #106) fit
    // cleanly inside the default bounds.
    let ten_session_pushed = TapeSize {
        receipts: 320_000,
        observations: 1_600_000,
    };
    assert_eq!(
        tape_over_limit(ten_session_pushed, settings.tape_limits()),
        None
    );

    // Validated ceilings admit large multi-session archives and refuse above.
    let at_ceiling = TapeLimits {
        max_quote_events: MAX_TAPE_RECEIPTS,
        max_observations: MAX_TAPE_OBSERVATIONS,
        max_tape_bytes: DEFAULT_TAPE_BYTES,
    };
    assert!(at_ceiling.validate());
    assert!(
        !TapeLimits {
            max_quote_events: MAX_TAPE_RECEIPTS + 1,
            ..at_ceiling
        }
        .validate()
    );
    assert!(
        !TapeLimits {
            max_observations: MAX_TAPE_OBSERVATIONS + 1,
            ..at_ceiling
        }
        .validate()
    );
    assert!(
        !TapeLimits {
            max_quote_events: 0,
            ..at_ceiling
        }
        .validate()
    );
}
