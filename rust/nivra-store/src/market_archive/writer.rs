use super::Result;
use chrono::NaiveDate;
use postgres::{
    Client, Transaction,
    types::{Json, Type},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub struct Receipt<'a> {
    pub requested_ms: i64,
    pub received_ms: i64,
    pub sha256: [u8; 32],
    /// Original archived envelope, including the untouched provider body.
    pub body: &'a [u8],
}

impl<'a> Receipt<'a> {
    pub fn new(requested_ms: i64, received_ms: i64, body: &'a [u8]) -> Self {
        Self {
            requested_ms,
            received_ms,
            sha256: Sha256::digest(body).into(),
            body,
        }
    }

    fn compress(&self) -> Result<Vec<u8>> {
        if self.requested_ms < 0 || self.requested_ms > self.received_ms || self.body.is_empty() {
            return Err("archive_receipt_invalid".into());
        }
        if self.sha256 != <[u8; 32]>::from(Sha256::digest(self.body)) {
            return Err("archive_receipt_conflict".into());
        }
        // The provider already bounds each response. Level 1 keeps writes inexpensive.
        Ok(zstd::bulk::compress(self.body, 1)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum QuotePurpose {
    Scanner = 1,
    ExecutionOrProtection = 2,
    ScannerMetadata = 3,
    ResearchObservation = 4,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct QuoteObservation {
    pub instrument_key: String,
    pub source_ms: i64,
    pub ltp: i64,
    pub bid: Option<i64>,
    pub ask: Option<i64>,
    pub bid_qty: Option<i64>,
    pub ask_qty: Option<i64>,
    pub volume: i64,
    pub lower_circuit: i64,
    pub upper_circuit: i64,
    #[serde(flatten)]
    pub replay: super::ReplayQuoteFields,
}

pub struct QuoteBatch<'a> {
    pub receipt: Receipt<'a>,
    pub purpose: QuotePurpose,
    pub observations: Vec<QuoteObservation>,
}

/// Why the feed carried a pushed receipt: held protection or the strategy
/// shortlist. The values are stable so a replay can read the width of a row
/// that no REST receipt can carry.
pub struct FeedBatch<'a> {
    pub receipt: Receipt<'a>,
    pub purpose: FeedPurpose,
    pub observations: Vec<FeedObservation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum FeedPurpose {
    Shortlist = 1,
    Held = 2,
}

/// One deeper bid level from the frame, in paise and units.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedBidLevel {
    pub price: i64,
    pub units: i64,
}

/// What one pushed Full frame carried for one key. The touch is already the
/// best bid and ask; `deeper_bids` is the rest of the same frame's bid book.
#[derive(Debug, PartialEq, Serialize)]
pub struct FeedObservation {
    pub instrument_key: String,
    pub source_ms: i64,
    pub ltp: i64,
    pub bid: Option<i64>,
    pub ask: Option<i64>,
    pub bid_qty: Option<i64>,
    pub ask_qty: Option<i64>,
    pub volume: i64,
    pub open_interest: Option<i64>,
    pub deeper_bids: Vec<FeedBidLevel>,
    #[serde(flatten)]
    pub replay: super::ReplayQuoteFields,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i16)]
pub enum CandleUnit {
    Daily = 2,
    Minute = 3,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct CandleBar {
    pub day: NaiveDate,
    pub bar_ms: i64,
    pub o: i64,
    pub h: i64,
    pub l: i64,
    pub c: i64,
    pub volume: i64,
    pub oi: i64,
}

pub struct CandleBatch<'a> {
    pub receipt: Receipt<'a>,
    pub instrument_key: String,
    pub unit: CandleUnit,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub bars: Vec<CandleBar>,
}

#[derive(Clone, Copy)]
pub enum FailedAttempt {
    Unavailable,
    Retryable,
}

/// Return the new receipt id or verify that the existing evidence is identical.
fn insert_or_verify(
    tx: &mut Transaction<'_>,
    kind: i16,
    receipt: &Receipt<'_>,
    compressed: &[u8],
) -> Result<Option<i64>> {
    let hash = receipt.sha256.as_slice();
    let inserted = tx.query_typed_opt(
        "INSERT INTO receipts (kind, requested_ms, received_ms, sha256, body)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT (sha256) DO NOTHING RETURNING id",
        &[
            (&kind, Type::INT2),
            (&receipt.requested_ms, Type::INT8),
            (&receipt.received_ms, Type::INT8),
            (&hash, Type::BYTEA),
            (&compressed, Type::BYTEA),
        ],
    )?;
    if let Some(row) = inserted {
        return Ok(Some(row.get(0)));
    }
    // After ON CONFLICT waits for a concurrent insert, the next statement sees it.
    let existing = tx.query_typed_one(
        "SELECT kind, requested_ms, received_ms, body FROM receipts WHERE sha256 = $1",
        &[(&hash, Type::BYTEA)],
    )?;
    let body: &[u8] = existing.get(3);
    if existing.get::<_, i16>(0) != kind
        || existing.get::<_, i64>(1) != receipt.requested_ms
        || existing.get::<_, i64>(2) != receipt.received_ms
        || zstd::bulk::decompress(body, receipt.body.len())? != receipt.body
    {
        return Err("archive_receipt_conflict".into());
    }
    Ok(None)
}

pub(super) fn insert_instruments(tx: &mut Transaction<'_>, keys: &[&str]) -> Result<()> {
    // A common lock order prevents deadlocks when two new batches overlap.
    tx.execute_typed(
        "INSERT INTO instruments (key)
         SELECT DISTINCT key FROM unnest($1::text[]) AS incoming(key) ORDER BY key
         ON CONFLICT (key) DO NOTHING",
        &[(&keys, Type::TEXT_ARRAY)],
    )?;
    Ok(())
}

/// Insert one complete quote receipt. Returns false on a verified retry.
pub fn write_quotes(db: &mut Client, batch: &QuoteBatch<'_>) -> Result<bool> {
    let compressed = batch.receipt.compress()?;
    let mut tx = db.transaction()?;
    let (_, inserted) = insert_quotes(&mut tx, batch, &compressed)?;
    tx.commit()?;
    Ok(inserted)
}

/// Bind a closed book's tick to the exact receipt in the same transaction.
pub fn import_quotes(
    db: &mut Client,
    batch: &QuoteBatch<'_>,
    binding: &str,
    tick_id: i64,
    event_ms: i64,
) -> Result<bool> {
    let compressed = batch.receipt.compress()?;
    let mut tx = db.transaction()?;
    let (receipt_id, inserted) = insert_quotes(&mut tx, batch, &compressed)?;
    let input: &[&(dyn postgres::types::ToSql + Sync)] =
        &[&binding, &tick_id, &event_ms, &receipt_id];
    if tx.execute(
        "INSERT INTO book_quote_imports (book_binding, tick_id, event_ms, receipt_id)
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
        input,
    )? == 0
        && tx.query_opt(
            "SELECT 1 FROM book_quote_imports WHERE (book_binding, tick_id, event_ms, receipt_id)
             = ($1, $2, $3, $4)",
            input,
        )?.is_none()
    {
        return Err("archive_receipt_conflict".into());
    }
    tx.commit()?;
    Ok(inserted)
}

fn insert_quotes(
    tx: &mut Transaction<'_>,
    batch: &QuoteBatch<'_>,
    compressed: &[u8],
) -> Result<(i64, bool)> {
    // Quote IDs must become visible in order for a committed ID to pin a
    // replay while capture and book imports run concurrently.
    tx.query_one(
        "SELECT pg_advisory_xact_lock($1)",
        &[&super::QUOTE_ORDER_LOCK],
    )?;
    let Some(receipt_id) = insert_or_verify(tx, 1, &batch.receipt, compressed)? else {
        let row = tx.query_one(
            "SELECT id FROM receipts WHERE sha256 = $1",
            &[&batch.receipt.sha256.as_slice()],
        )?;
        return Ok((row.get(0), false));
    };
    let keys: Vec<&str> = batch
        .observations
        .iter()
        .map(|row| row.instrument_key.as_str())
        .collect();
    insert_instruments(tx, &keys)?;
    let rows = Json(&batch.observations);
    tx.execute_typed(
        "INSERT INTO quote_obs
            (instrument_id, receipt_ms, source_ms, purpose, ltp, bid, ask, bid_qty, ask_qty,
             volume, lower_circuit, upper_circuit, receipt_id, session_vwap, total_buy_qty, total_sell_qty)
         SELECT i.id, $2, q.source_ms, $3, q.ltp, q.bid, q.ask, q.bid_qty, q.ask_qty,
                q.volume, q.lower_circuit, q.upper_circuit, $4, q.session_vwap, q.total_buy_qty, q.total_sell_qty
         FROM jsonb_to_recordset($1) AS q(
            instrument_key text, source_ms bigint, ltp bigint, bid bigint, ask bigint,
            bid_qty bigint, ask_qty bigint, volume bigint, lower_circuit bigint, upper_circuit bigint,
            session_vwap bigint, total_buy_qty bigint, total_sell_qty bigint
         )
         JOIN instruments i ON i.key = q.instrument_key",
        &[
            (&rows, Type::JSONB),
            (&batch.receipt.received_ms, Type::INT8),
            (&(batch.purpose as i16), Type::INT2),
            (&receipt_id, Type::INT8),
        ],
    )?;
    Ok((receipt_id, true))
}

/// A pushed Full receipt is a market-data feed frame, never a REST response.
const FEED_RECEIPT_KIND: i16 = 4;

/// Insert one complete pushed receipt. Returns false on a verified retry.
pub fn write_feed_quotes(db: &mut Client, batch: &FeedBatch<'_>) -> Result<bool> {
    Ok(write_feed_quotes_batch(db, &[batch])? > 0)
}

/// Insert multiple pushed receipts in a single transaction with one advisory
/// lock and one deduplicated instrument upsert. Returns how many new receipts
/// were inserted (verified duplicate retries return 0 for that entry).
pub fn write_feed_quotes_batch(db: &mut Client, batches: &[&FeedBatch<'_>]) -> Result<usize> {
    if batches.is_empty() {
        return Ok(0);
    }
    let mut compressed = Vec::with_capacity(batches.len());
    for batch in batches {
        compressed.push(batch.receipt.compress()?);
    }
    let mut tx = db.transaction()?;
    // A pinned watermark must always imply every pushed row below it committed,
    // so feed rows take the same order lock as REST quotes.
    tx.query_one(
        "SELECT pg_advisory_xact_lock($1)",
        &[&super::QUOTE_ORDER_LOCK],
    )?;
    let mut all_keys: Vec<&str> = Vec::new();
    let mut to_insert: Vec<(&FeedBatch<'_>, i64)> = Vec::with_capacity(batches.len());
    for (batch, bytes) in batches.iter().zip(&compressed) {
        if let Some(receipt_id) =
            insert_or_verify(&mut tx, FEED_RECEIPT_KIND, &batch.receipt, bytes)?
        {
            for row in &batch.observations {
                all_keys.push(row.instrument_key.as_str());
            }
            to_insert.push((batch, receipt_id));
        }
    }
    if to_insert.is_empty() {
        tx.commit()?;
        return Ok(0);
    }
    all_keys.sort_unstable();
    all_keys.dedup();
    insert_instruments(&mut tx, &all_keys)?;
    let insert_stmt = tx.prepare_typed(
        "INSERT INTO feed_obs
            (instrument_id, receipt_ms, source_ms, purpose, ltp, bid, ask, bid_qty, ask_qty,
             volume, open_interest, receipt_id, session_vwap, total_buy_qty, total_sell_qty,
             deeper_bids)
         SELECT i.id, $2, q.source_ms, $3, q.ltp, q.bid, q.ask, q.bid_qty, q.ask_qty,
                q.volume, q.open_interest, $4, q.session_vwap, q.total_buy_qty,
                q.total_sell_qty, q.deeper_bids
         FROM jsonb_to_recordset($1) AS q(
            instrument_key text, source_ms bigint, ltp bigint, bid bigint, ask bigint,
            bid_qty bigint, ask_qty bigint, volume bigint, open_interest bigint,
            session_vwap bigint, total_buy_qty bigint, total_sell_qty bigint,
            deeper_bids jsonb
         )
         JOIN instruments i ON i.key = q.instrument_key",
        &[Type::JSONB, Type::INT8, Type::INT2, Type::INT8],
    )?;
    for (batch, receipt_id) in &to_insert {
        let rows = Json(&batch.observations);
        tx.execute(
            &insert_stmt,
            &[
                &rows,
                &batch.receipt.received_ms,
                &(batch.purpose as i16),
                receipt_id,
            ],
        )?;
    }
    tx.commit()?;
    Ok(to_insert.len())
}

const CANDLE_COLUMNS: &str =
    "day date, bar_ms bigint, o bigint, h bigint, l bigint, c bigint, volume bigint, oi bigint";

fn insert_bars(
    tx: &mut Transaction<'_>,
    unit: CandleUnit,
    bars: &[super::CandleBar],
    instrument_id: i32,
    receipt_id: i64,
) -> Result<()> {
    let (table, time_column, minute_column) = match unit {
        CandleUnit::Daily => ("daily_bars", "day", ""),
        CandleUnit::Minute => ("minute_bars", "bar_ms", ", bar_ms"),
    };
    let rows = Json(bars);
    let inserted = tx.execute(
        &format!("INSERT INTO {table} (instrument_id, receipt_id, day, o, h, l, c, volume, oi{minute_column})
                  SELECT $1, $2, day, o, h, l, c, volume, oi{minute_column}
                  FROM jsonb_to_recordset($3) AS b({CANDLE_COLUMNS}) ORDER BY {time_column}
                  ON CONFLICT (instrument_id, {time_column}) DO NOTHING"),
        &[&instrument_id, &receipt_id, &rows],
    )?;
    if inserted == bars.len() as u64 {
        return Ok(());
    }
    // Overlapping history windows may repeat a bar. Compare its values while
    // preserving the first receipt as provenance.
    let matches: i64 = tx
        .query_one(
            &format!(
                "SELECT count(*) FROM jsonb_to_recordset($2) AS b({CANDLE_COLUMNS}) JOIN {table} t
                  ON t.instrument_id = $1 AND t.{time_column} = b.{time_column}
                  AND (t.day, t.o, t.h, t.l, t.c, t.volume, t.oi) =
                      (b.day, b.o, b.h, b.l, b.c, b.volume, b.oi)"
            ),
            &[&instrument_id, &rows],
        )?
        .get(0);
    if matches as usize != bars.len() {
        if unit == CandleUnit::Daily && super::scale::overlap_rescaled(tx, bars, instrument_id)? {
            return Err(super::scale::SCALE_CONFLICT.into());
        }
        return Err("archive_candle_conflict".into());
    }
    Ok(())
}

/// Insert a candle receipt, its bars, and coverage for the inclusive request window.
pub fn write_candles(db: &mut Client, batch: &CandleBatch<'_>) -> Result<bool> {
    let mut tx = db.transaction()?;
    let inserted = insert_candles(&mut tx, batch)?;
    tx.commit()?;
    Ok(inserted)
}

/// A minute print only proves its day observed when it printed in the cash
/// session. A lone overnight or off-grid row is not a day of history.
fn in_cash_session(bar_ms: i64) -> bool {
    const OPEN_MINUTE: u32 = 540;
    const CLOSE_MINUTE: u32 = 960;
    (OPEN_MINUTE..CLOSE_MINUTE).contains(&nivra_core::time::ist_minute(bar_ms))
}

fn insert_candles(tx: &mut Transaction<'_>, batch: &CandleBatch<'_>) -> Result<bool> {
    let days = batch.end.signed_duration_since(batch.start).num_days();
    if !(0..3660).contains(&days)
        || batch
            .bars
            .iter()
            .any(|bar| bar.day < batch.start || bar.day > batch.end)
    {
        return Err("archive_candle_range_invalid".into());
    }
    let compressed = batch.receipt.compress()?;
    let Some(receipt_id) = insert_or_verify(tx, batch.unit as i16, &batch.receipt, &compressed)?
    else {
        return Ok(false);
    };
    insert_instruments(tx, &[&batch.instrument_key])?;
    let instrument_id: i32 = tx
        .query_one(
            if batch.unit == CandleUnit::Daily {
                "SELECT id FROM instruments WHERE key = $1 FOR UPDATE"
            } else {
                "SELECT id FROM instruments WHERE key = $1"
            },
            &[&batch.instrument_key],
        )?
        .get(0);
    let prepared = if batch.unit == CandleUnit::Daily {
        super::scale::prepare_daily_bars(tx, batch, instrument_id)?
    } else {
        None
    };
    let bars = prepared.as_deref().unwrap_or(batch.bars.as_slice());
    insert_bars(tx, batch.unit, bars, instrument_id, receipt_id)?;
    if batch.unit == CandleUnit::Daily {
        super::scale::check_daily_write(tx, batch, instrument_id)?;
    }
    let mut observed: Vec<NaiveDate> = batch
        .bars
        .iter()
        .filter(|bar| batch.unit == CandleUnit::Daily || in_cash_session(bar.bar_ms))
        .map(|bar| bar.day)
        .collect();
    observed.sort_unstable();
    observed.dedup();
    tx.execute(
        "INSERT INTO coverage (instrument_id, unit, day, status, attempted_ms, receipt_id)
         SELECT $1, $2, $3::date + offset_days,
                CASE WHEN $3::date + offset_days = ANY($5) THEN 'observed' ELSE 'empty' END,
                $6, $7
         FROM generate_series(0, $4::date - $3::date) AS offset_days
         ON CONFLICT (instrument_id, unit, day) DO UPDATE
         SET status = EXCLUDED.status, attempted_ms = EXCLUDED.attempted_ms,
             receipt_id = EXCLUDED.receipt_id,
             unavailable_ms = CASE WHEN EXCLUDED.status <> 'observed' THEN coverage.unavailable_ms END
         WHERE coverage.receipt_id IS NULL
            OR (EXCLUDED.status = 'observed', EXCLUDED.attempted_ms)
             > (coverage.status = 'observed', coverage.attempted_ms)",
        &[&instrument_id, &(batch.unit as i16), &batch.start, &batch.end,
          &observed, &batch.receipt.requested_ms, &receipt_id],
    )?;
    Ok(true)
}

/// Record a provider failure without claiming that a candle body was received.
pub fn write_failed_attempt(
    db: &mut Client,
    key: &str,
    unit: CandleUnit,
    day: NaiveDate,
    attempted_ms: i64,
    failure: FailedAttempt,
) -> Result<()> {
    write_failed_range(db, (key, unit, day, day), attempted_ms, failure)
}

pub fn write_failed_range(
    db: &mut Client,
    range: (&str, CandleUnit, NaiveDate, NaiveDate),
    attempted_ms: i64,
    failure: FailedAttempt,
) -> Result<()> {
    let mut tx = db.transaction()?;
    insert_failed_range(&mut tx, range, attempted_ms, failure)?;
    tx.commit()?;
    Ok(())
}

fn insert_failed_range(
    tx: &mut Transaction<'_>,
    (key, unit, start, end): (&str, CandleUnit, NaiveDate, NaiveDate),
    attempted_ms: i64,
    failure: FailedAttempt,
) -> Result<()> {
    if !(0..3660).contains(&end.signed_duration_since(start).num_days()) {
        return Err("archive_candle_range_invalid".into());
    }
    let status = match failure {
        FailedAttempt::Unavailable => "unavailable",
        FailedAttempt::Retryable => "failed_retryable",
    };
    insert_instruments(tx, &[key])?;
    tx.execute(
        "INSERT INTO coverage (instrument_id, unit, day, status, attempted_ms, unavailable_ms)
         SELECT id, $2, $3::date + offset_days, $5::text, $6::bigint,
                CASE WHEN $5 = 'unavailable' THEN $6 END
         FROM instruments CROSS JOIN generate_series(0, $4::date - $3::date) AS offset_days
         WHERE key = $1
         ON CONFLICT (instrument_id, unit, day) DO UPDATE
         SET status = CASE WHEN coverage.receipt_id IS NULL
                           AND (EXCLUDED.attempted_ms, EXCLUDED.status = 'unavailable')
                             >= (coverage.attempted_ms, coverage.status = 'unavailable')
                           THEN EXCLUDED.status ELSE coverage.status END,
             attempted_ms = CASE WHEN coverage.receipt_id IS NULL
                                 THEN greatest(EXCLUDED.attempted_ms, coverage.attempted_ms)
                                 ELSE coverage.attempted_ms END,
             unavailable_ms = greatest(coverage.unavailable_ms, EXCLUDED.unavailable_ms)
         WHERE coverage.status <> 'observed'",
        &[&key, &(unit as i16), &start, &end, &status, &attempted_ms],
    )?;
    Ok(())
}

/// Bind immutable import bytes to the source range and write the evidence atomically.
fn import(
    db: &mut Client,
    range_id: &str,
    kind: &str,
    hash: &[u8],
    write: impl FnOnce(&mut Transaction<'_>) -> Result<bool>,
) -> Result<bool> {
    let mut tx = db.transaction()?;
    let inserted = tx.execute(
        "INSERT INTO history_imports VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        &[&range_id, &kind, &hash],
    )?;
    let result = if inserted == 0 {
        let prior: Vec<u8> = tx
            .query_one(
                "SELECT sha256 FROM history_imports WHERE range_id = $1 AND kind = $2",
                &[&range_id, &kind],
            )?
            .get(0);
        if prior != hash {
            return Err("archive_history_import_conflict".into());
        }
        false
    } else {
        write(&mut tx)?
    };
    tx.commit()?;
    Ok(result)
}

pub fn import_candles(db: &mut Client, range_id: &str, batch: &CandleBatch<'_>) -> Result<bool> {
    import(db, range_id, "receipt", &batch.receipt.sha256, |tx| {
        insert_candles(tx, batch)
    })
}

pub fn import_unavailable(
    db: &mut Client,
    range_id: &str,
    range: (&str, CandleUnit, NaiveDate, NaiveDate),
    attempted_ms: i64,
    bytes: &[u8],
) -> Result<bool> {
    import(db, range_id, "unavailable", &Sha256::digest(bytes), |tx| {
        insert_failed_range(tx, range, attempted_ms, FailedAttempt::Unavailable)?;
        Ok(true)
    })
}
