//! Issue #108: a provider download restated for a later bonus must not join
//! the archive's older bars on the old scale.
use super::isolated_database;
use chrono::NaiveDate;
use nivra_core::corporate::{ActionKind, ShareRatio};
use nivra_store::market_archive::{
    CandleBar, CandleBatch, CandleUnit, CorporateActionRow, CoverageWindow, Receipt, covered_days,
    daily_bars, daily_bars_adjusted, daily_coverage, daily_scale_breaks, import_corporate_actions,
    init, write_candles,
};
use postgres::Client;
use std::time::{SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn day(text: &str) -> NaiveDate {
    text.parse().unwrap()
}

fn bar(text: &str, open: i64, close: i64) -> CandleBar {
    let day = day(text);
    CandleBar {
        day,
        bar_ms: nivra_core::time::ist_midnight_ms(day),
        o: open,
        h: open.max(close) + 100,
        l: open.min(close) - 100,
        c: close,
        volume: 10_000,
        oi: 0,
    }
}

fn write(db: &mut Client, key: &str, body: &str, bars: Vec<CandleBar>) -> Result<bool> {
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    write_candles(
        db,
        &CandleBatch {
            receipt: Receipt::new(now - 10, now, body.as_bytes()),
            instrument_key: key.into(),
            unit: CandleUnit::Daily,
            start: bars.first().unwrap().day,
            end: bars.last().unwrap().day,
            bars,
        },
    )
}

fn closes(db: &mut Client, key: &str) -> Result<Vec<(NaiveDate, i64)>> {
    Ok(daily_bars(db, &[key], None, None)?
        .into_iter()
        .map(|bar| (bar.day, bar.close_paise))
        .collect())
}

fn bonus(key: &str, ex_date: &str) -> CorporateActionRow {
    CorporateActionRow {
        instrument_key: key.into(),
        ex_date: day(ex_date),
        kind: ActionKind::Bonus,
        ratio: Some(ShareRatio::new(1, 2).unwrap()),
        amount_paise: None,
        source: "synthetic NSE corporate actions".into(),
        payload_sha256: [3; 32],
        recorded_ms: 1_790_000_000_000,
    }
}

/// Run from `timescale_archive_round_trip` in its own database.
pub(super) fn a_restated_download_never_joins_older_bars_on_another_scale() -> Result<()> {
    let (mut db, _url) = isolated_database()?;
    init(&mut db)?;
    let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let key = format!("NSE_EQ|SYNTHETIC-SCALE-{nonce}");

    // Archived before the 1:1 bonus, on the old scale.
    let old = vec![
        bar("2026-10-28", 122_500, 122_800),
        bar("2026-10-29", 122_900, 123_060),
    ];
    assert!(write(&mut db, &key, &format!("old {nonce}"), old)?);

    // Downloaded after the bonus: the provider restated every day, so the
    // next session arrives at half the price. No action is recorded.
    let restated = || {
        vec![
            bar("2026-10-30", 61_600, 62_280),
            bar("2026-11-03", 62_300, 62_400),
        ]
    };
    assert_eq!(
        write(&mut db, &key, &format!("restated {nonce}"), restated())
            .unwrap_err()
            .to_string(),
        "archive_candle_scale_conflict"
    );
    // A window that repeats the archived day on the new scale is named the
    // same way, not as an ordinary restatement.
    let mut overlap = vec![bar("2026-10-29", 61_450, 61_530)];
    overlap.extend(restated());
    assert_eq!(
        write(&mut db, &key, &format!("overlap {nonce}"), overlap)
            .unwrap_err()
            .to_string(),
        "archive_candle_scale_conflict"
    );
    // A small revision of an archived bar stays an ordinary conflict.
    let mut revised = bar("2026-10-29", 122_900, 123_060);
    revised.volume += 1;
    assert_eq!(
        write(&mut db, &key, &format!("revised {nonce}"), vec![revised])
            .unwrap_err()
            .to_string(),
        "archive_candle_conflict"
    );
    assert_eq!(
        closes(&mut db, &key)?,
        [(day("2026-10-28"), 122_800), (day("2026-10-29"), 123_060)],
        "the archive keeps one scale"
    );
    assert!(daily_scale_breaks(&mut db)?.breaks.is_empty());

    // With the bonus recorded where the archive's scale changes, the read
    // restates the old bars and the restated download continues them.
    import_corporate_actions(&mut db, &[bonus(&key, "2026-10-30")])?;
    assert!(write(
        &mut db,
        &key,
        &format!("recorded {nonce}"),
        restated()
    )?);
    let read = daily_bars_adjusted(&mut db, &[&key], None, None)?;
    assert_eq!(
        read.bars
            .iter()
            .map(|bar| bar.close_paise)
            .collect::<Vec<_>>(),
        [61_400, 61_530, 62_280, 62_400]
    );
    let check = daily_scale_breaks(&mut db)?;
    assert_eq!((check.instruments, check.bars), (1, 4));
    assert!(check.breaks.is_empty());

    // An intra-batch mixed-scale write is also refused.
    let mixed = format!("NSE_EQ|SYNTHETIC-MIXED-{nonce}");
    let intra_err = write(
        &mut db,
        &mixed,
        &format!("mixed {nonce}"),
        vec![
            bar("2026-11-11", 8_700, 8_809),
            bar("2026-11-12", 3_300, 3_348),
        ],
    )
    .expect_err("intra-batch scale break must be refused");
    assert_eq!(intra_err.to_string(), "archive_candle_scale_conflict");

    // Seed a pre-existing mixed series directly to verify the audit catches it.
    db.execute("INSERT INTO instruments (key) VALUES ($1)", &[&mixed])?;
    let mixed_id: i32 = db
        .query_one("SELECT id FROM instruments WHERE key = $1", &[&mixed])?
        .get(0);
    let receipt_id: i64 = db.query_one("SELECT max(id) FROM receipts", &[])?.get(0);
    for b in [
        bar("2026-11-11", 8_700, 8_809),
        bar("2026-11-12", 3_300, 3_348),
    ] {
        db.execute(
            "INSERT INTO daily_bars (instrument_id, day, o, h, l, c, volume, oi, receipt_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            &[
                &mixed_id,
                &b.day,
                &b.o,
                &b.h,
                &b.l,
                &b.c,
                &b.volume,
                &b.oi,
                &receipt_id,
            ],
        )?;
    }
    let misdated = format!("NSE_EQ|SYNTHETIC-MISDATED-{nonce}");
    assert!(write(
        &mut db,
        &misdated,
        &format!("misdated {nonce}"),
        vec![
            bar("2026-11-03", 62_300, 62_400),
            bar("2026-11-04", 62_450, 62_500),
        ],
    )?);
    import_corporate_actions(&mut db, &[bonus(&misdated, "2026-11-04")])?;
    let check = daily_scale_breaks(&mut db)?;
    assert_eq!((check.instruments, check.bars), (3, 8));
    assert_eq!(
        check
            .breaks
            .iter()
            .map(|found| (found.instrument_key.as_str(), found.at.day))
            .collect::<Vec<_>>(),
        [
            (misdated.as_str(), day("2026-11-04")),
            (mixed.as_str(), day("2026-11-12")),
        ]
    );

    // Provider pre-ex-date restatement (CHOICEIN 1:1 bonus on 2026-12-18):
    // T-2 (12-16) was archived on the pre-bonus scale; overnight before ex-date
    // T (12-18) Upstox retroactively halved T-1 (12-17) as well. Once NSE's real
    // ex-date action (2026-12-18, 1:2) is recorded, writing 12-17..12-21 un-adjusts
    // only 12-17 back to pre-bonus scale while keeping the raw receipt verbatim.
    let choicein = format!("NSE_EQ|SYNTHETIC-CHOICEIN-{nonce}");
    assert!(write(
        &mut db,
        &choicein,
        &format!("choicein-old {nonce}"),
        vec![bar("2026-12-16", 77_895, 78_985)],
    )?);
    // Without the recorded action, the restated batch is still refused.
    let choicein_restated = || {
        vec![
            bar("2026-12-17", 39_710, 38_660),
            bar("2026-12-18", 39_500, 39_075),
            bar("2026-12-21", 38_990, 39_280),
        ]
    };
    assert_eq!(
        write(
            &mut db,
            &choicein,
            &format!("choicein-no-action {nonce}"),
            choicein_restated()
        )
        .unwrap_err()
        .to_string(),
        "archive_candle_scale_conflict"
    );
    // With NSE's true ex-date recorded, 12-17 is restored to pre-bonus scale (77_320)
    // and daily_bars_adjusted returns a continuous post-bonus series.
    import_corporate_actions(&mut db, &[bonus(&choicein, "2026-12-18")])?;
    assert!(write(
        &mut db,
        &choicein,
        &format!("choicein-after-action {nonce}"),
        choicein_restated()
    )?);
    assert_eq!(
        closes(&mut db, &choicein)?,
        [
            (day("2026-12-16"), 78_985),
            (day("2026-12-17"), 77_320),
            (day("2026-12-18"), 39_075),
            (day("2026-12-21"), 39_280),
        ]
    );
    let adjusted = daily_bars_adjusted(&mut db, &[&choicein], None, None)?;
    assert_eq!(
        adjusted
            .bars
            .iter()
            .map(|b| (b.day, b.close_paise))
            .collect::<Vec<_>>(),
        [
            (day("2026-12-16"), 39_493),
            (day("2026-12-17"), 38_660),
            (day("2026-12-18"), 39_075),
            (day("2026-12-21"), 39_280),
        ]
    );

    // Trailing empty daily coverage: a same-day pre-EOD empty receipt stays
    // retryable, while a next-morning (>= day+1 06:00 IST) empty receipt is
    // counted as covered_empty and skipped by covered_days.
    let thin = format!("NSE_EQ|SYNTHETIC-THIN-{nonce}");
    let d1 = day("2026-12-21");
    let d2 = day("2026-12-22");
    let same_day_ms = nivra_core::time::ist_midnight_ms(d2) + 16 * 3_600_000;
    assert!(write_candles(
        &mut db,
        &CandleBatch {
            receipt: Receipt::new(
                same_day_ms - 10,
                same_day_ms,
                format!("thin-early {nonce}").as_bytes()
            ),
            instrument_key: thin.clone(),
            unit: CandleUnit::Daily,
            start: d1,
            end: d2,
            bars: vec![bar("2026-12-21", 10_000, 10_100)],
        }
    )?);
    let early = daily_coverage(&mut db, &[&thin], &[d1, d2], true)?;
    assert_eq!(
        (
            early[0].observed,
            early[0].covered_empty,
            early[0].missing.len()
        ),
        (1, 0, 1)
    );
    let next_morning_ms = nivra_core::time::ist_midnight_ms(day("2026-12-23")) + 8 * 3_600_000;
    assert!(write_candles(
        &mut db,
        &CandleBatch {
            receipt: Receipt::new(
                next_morning_ms - 10,
                next_morning_ms,
                format!("thin-next-day {nonce}").as_bytes()
            ),
            instrument_key: thin.clone(),
            unit: CandleUnit::Daily,
            start: d2,
            end: d2,
            bars: Vec::new(),
        }
    )?);
    let settled = daily_coverage(&mut db, &[&thin], &[d1, d2], true)?;
    assert_eq!(
        (
            settled[0].observed,
            settled[0].covered_empty,
            settled[0].missing.len()
        ),
        (1, 1, 1)
    );
    let cov = covered_days(
        &mut db,
        &CoverageWindow {
            keys: &[&thin],
            unit: CandleUnit::Daily,
            start: d1,
            end: d2,
            sessions: Some(&[d1, d2]),
            skip_unavailable: true,
        },
    )?;
    assert!(cov[&thin].answered.contains(&d2));
    Ok(())
}
