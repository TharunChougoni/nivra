//! Issue #108: a provider download restated for a later bonus must not join
//! the archive's older bars on the old scale.
use super::isolated_database;
use chrono::NaiveDate;
use nivra_core::corporate::{ActionKind, ShareRatio};
use nivra_store::market_archive::{
    CandleBar, CandleBatch, CandleUnit, CorporateActionRow, Receipt, daily_bars,
    daily_bars_adjusted, daily_scale_breaks, import_corporate_actions, init, write_candles,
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
    Ok(())
}
