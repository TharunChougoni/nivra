use super::{ArchiveClient, Result, reader::decode};
use postgres::{Row, binary_copy::BinaryCopyInWriter, types::Type};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct ReplayQuoteFields {
    pub session_vwap: Option<f64>,
    pub total_buy_qty: Option<i64>,
    pub total_sell_qty: Option<i64>,
}

pub struct ReplayQuote {
    pub receipt_ms: i64,
    pub receipt_id: i64,
    pub key: String,
    pub source_ms: i64,
    pub screening: bool,
    pub bid: i64,
    pub ask: i64,
    pub bid_qty: i64,
    pub ask_qty: i64,
    pub volume: i64,
    pub lower_circuit: i64,
    pub upper_circuit: i64,
    pub fields: ReplayQuoteFields,
    pub receipt_sha256: [u8; 32],
}

pub struct QuoteReplayCoverage {
    pub first_ms: i64,
    pub last_ms: i64,
    pub max_gap_ms: i64,
    pub backfill_required: bool,
}

pub fn quote_replay_coverage(
    db: &mut ArchiveClient,
    from: i64,
    to: i64,
    watermark: i64,
) -> Result<Option<QuoteReplayCoverage>> {
    let row = db.query_one(
        "WITH clocks AS (
             SELECT receipt_ms, min(receipt_id) AS first_id
             FROM quote_obs
             WHERE receipt_ms BETWEEN $1 AND $2 AND receipt_id <= $3
               AND purpose IN (1, 2, 3) AND source_ms <= receipt_ms
             GROUP BY receipt_ms
         ), gaps AS (
             SELECT receipt_ms, receipt_ms - lag(receipt_ms) OVER (ORDER BY receipt_ms) AS gap
             FROM clocks
         )
         SELECT min(receipt_ms), max(receipt_ms), coalesce(max(gap), 0),
            EXISTS (
                SELECT FROM quote_replay_backfill b
                JOIN clocks c ON c.receipt_ms >= b.start_ms AND c.receipt_ms < b.end_ms
                             AND c.first_id <= b.through_id
                WHERE b.start_ms <= $2 AND b.end_ms > $1
            )
         FROM gaps",
        &[&from, &to, &watermark],
    )?;
    Ok(row
        .get::<_, Option<i64>>(0)
        .map(|first_ms| QuoteReplayCoverage {
            first_ms,
            last_ms: row.get(1),
            max_gap_ms: row.get(2),
            backfill_required: row.get(3),
        }))
}

/// Own the connection so the iterator can outlive a call without borrowing
/// itself. Dropping it closes any open cursor and rolls back the read-only transaction.
pub struct QuoteReplayRows {
    db: ArchiveClient,
    page: std::vec::IntoIter<Row>,
    more: bool,
    keys: HashMap<i32, String>,
    receipts: HashMap<i64, [u8; 32]>,
}

impl QuoteReplayRows {
    pub fn new(db: ArchiveClient) -> Self {
        Self {
            db,
            page: Vec::new().into_iter(),
            more: false,
            keys: HashMap::new(),
            receipts: HashMap::new(),
        }
    }

    /// The cursor sorts only the quote rows themselves. Instrument keys and
    /// receipt hashes come from small per-session maps instead of per-row
    /// joins, which keeps the sort narrow on a small host.
    pub fn start_session(&mut self, from: i64, to: i64, watermark: i64) -> Result<()> {
        self.db.batch_execute(
            "BEGIN READ ONLY;
             SET LOCAL work_mem = '8MB';
             SET LOCAL max_parallel_workers_per_gather = 0;
             SET LOCAL statement_timeout = '5min'",
        )?;
        if self.keys.is_empty() {
            self.keys = self
                .db
                .query("SELECT id, key FROM instruments", &[])?
                .into_iter()
                .map(|row| (row.get(0), row.get(1)))
                .collect();
        }
        self.receipts = self
            .db
            .query(
                "SELECT id, sha256 FROM receipts
                 WHERE kind = 1 AND received_ms BETWEEN $1 AND $2 AND id <= $3",
                &[&from, &to, &watermark],
            )?
            .into_iter()
            .map(|row| Ok((row.get(0), row.get::<_, &[u8]>(1).try_into()?)))
            .collect::<Result<_>>()?;
        self.db.query_typed(
            "DECLARE nivra_quote_replay NO SCROLL CURSOR FOR
             SELECT q.receipt_ms, q.receipt_id, q.instrument_id, q.source_ms, q.purpose <> 2,
                    q.bid, q.ask, q.bid_qty, q.ask_qty, q.volume, q.lower_circuit, q.upper_circuit,
                    q.session_vwap, q.total_buy_qty, q.total_sell_qty
             FROM quote_obs q
             WHERE q.receipt_ms BETWEEN $1 AND $2 AND q.receipt_id <= $3
               AND q.purpose IN (1, 2, 3) AND q.source_ms <= q.receipt_ms
               AND q.bid IS NOT NULL AND q.ask IS NOT NULL
             ORDER BY q.receipt_ms, q.receipt_id",
            &[
                (&from, Type::INT8),
                (&to, Type::INT8),
                (&watermark, Type::INT8),
            ],
        )?;
        self.more = true;
        Ok(())
    }

    fn quote(&self, row: Row) -> Result<ReplayQuote> {
        let instrument: i32 = row.get(2);
        let receipt_id: i64 = row.get(1);
        Ok(ReplayQuote {
            receipt_ms: row.get(0),
            receipt_id,
            key: self
                .keys
                .get(&instrument)
                .ok_or("archive_quote_instrument_missing")?
                .clone(),
            source_ms: row.get(3),
            screening: row.get(4),
            bid: row.get(5),
            ask: row.get(6),
            bid_qty: row.get(7),
            ask_qty: row.get(8),
            volume: row.get(9),
            lower_circuit: row.get(10),
            upper_circuit: row.get(11),
            fields: ReplayQuoteFields {
                session_vwap: row.get(12),
                total_buy_qty: row.get(13),
                total_sell_qty: row.get(14),
            },
            receipt_sha256: *self
                .receipts
                .get(&receipt_id)
                .ok_or("archive_quote_receipt_missing")?,
        })
    }

    pub fn next_row(&mut self) -> Result<Option<ReplayQuote>> {
        if let Some(row) = self.page.next() {
            return self.quote(row).map(Some);
        }
        if !self.more {
            return Ok(None);
        }
        self.page = self
            .db
            .query("FETCH 2048 FROM nivra_quote_replay", &[])?
            .into_iter();
        self.more = self.page.len() == 2048;
        if !self.more {
            self.db.batch_execute("COMMIT")?;
        }
        match self.page.next() {
            Some(row) => self.quote(row).map(Some),
            None => Ok(None),
        }
    }
}

/// Decode one page of receipts at a time into a disk-backed temporary table.
/// The chunk rewrite and progress update commit together.
pub fn backfill_quotes(
    db: &mut ArchiveClient,
    mut fields: impl FnMut(&str) -> Result<Vec<(String, ReplayQuoteFields)>>,
) -> Result<u64> {
    const BACKFILL_LOCK: i64 = 6_749_301_730_906_321_429;
    const PAGE: i64 = 16;
    let mut completed = 0;
    loop {
        let mut tx = db.transaction()?;
        let locked: bool = tx
            .query_one("SELECT pg_try_advisory_xact_lock($1)", &[&BACKFILL_LOCK])?
            .get(0);
        if !locked {
            return Err("archive_quote_backfill_busy".into());
        }
        let Some(range) = tx.query_opt(
            "SELECT b.start_ms, b.end_ms, b.through_id,
                    CASE WHEN c.chunk_name IS NOT NULL
                        THEN format('%I.%I', c.chunk_schema, c.chunk_name) END
             FROM quote_replay_backfill b
             LEFT JOIN timescaledb_information.chunks c
                 ON c.hypertable_name = 'quote_obs' AND c.hypertable_schema = current_schema()
                 AND c.range_start_integer = b.start_ms
             ORDER BY b.start_ms LIMIT 1",
            &[],
        )?
        else {
            return Ok(completed);
        };
        let (start, end, through): (i64, i64, i64) = (range.get(0), range.get(1), range.get(2));
        let chunk: Option<String> = range.get(3);
        if let Some(chunk) = chunk {
            tx.batch_execute(
                "SET LOCAL work_mem = '8MB';
                 SET LOCAL maintenance_work_mem = '32MB';
                 SET LOCAL temp_buffers = '4MB';
                 SET LOCAL max_parallel_workers_per_gather = 0;
                 SET LOCAL statement_timeout = 0;
                 CREATE TEMP TABLE nivra_quote_fields (
                     receipt_ms bigint, receipt_id bigint, key text,
                     session_vwap double precision, total_buy_qty bigint, total_sell_qty bigint
                 ) ON COMMIT DROP",
            )?;
            let mut last = 0_i64;
            loop {
                let page = tx.query(
                    "SELECT id, received_ms, sha256, body FROM receipts
                     WHERE kind = 1 AND received_ms >= $1 AND received_ms < $2
                        AND id > $3 AND id <= $4 ORDER BY id LIMIT $5",
                    &[&start, &end, &last, &through, &PAGE],
                )?;
                if page.is_empty() {
                    break;
                }
                let writer = tx.copy_in("COPY nivra_quote_fields FROM STDIN BINARY")?;
                let mut copy = BinaryCopyInWriter::new(
                    writer,
                    &[
                        Type::INT8,
                        Type::INT8,
                        Type::TEXT,
                        Type::FLOAT8,
                        Type::INT8,
                        Type::INT8,
                    ],
                );
                for row in &page {
                    last = row.get(0);
                    let received: i64 = row.get(1);
                    let hash = row.get::<_, &[u8]>(2).try_into()?;
                    let raw = decode((hash, received), row.get(3))
                        .map_err(|_| "archive_quote_backfill_receipt_invalid")?;
                    for (key, values) in
                        fields(&raw).map_err(|_| "archive_quote_backfill_receipt_invalid")?
                    {
                        copy.write(&[
                            &received,
                            &last,
                            &key,
                            &values.session_vwap,
                            &values.total_buy_qty,
                            &values.total_sell_qty,
                        ])?;
                    }
                }
                copy.finish()?;
            }
            tx.batch_execute("ANALYZE nivra_quote_fields")?;
            let compressed: Option<String> = tx
                .query_one(
                    "SELECT decompress_chunk($1::text::regclass, true)::text",
                    &[&chunk],
                )?
                .get(0);
            let expected: i64 = tx
                .query_one(
                    "SELECT count(*) FROM quote_obs
                 WHERE receipt_ms >= $1 AND receipt_ms < $2 AND receipt_id <= $3",
                    &[&start, &end, &through],
                )?
                .get(0);
            tx.batch_execute("SET LOCAL nivra.quote_backfill = 'on'")?;
            let updated = tx.execute(
                "UPDATE quote_obs q
                 SET session_vwap = s.session_vwap, total_buy_qty = s.total_buy_qty,
                     total_sell_qty = s.total_sell_qty
                 FROM nivra_quote_fields s JOIN instruments i USING (key)
                 WHERE q.receipt_ms >= $1 AND q.receipt_ms < $2 AND q.receipt_id <= $3
                    AND (q.instrument_id, q.receipt_ms, q.receipt_id) =
                        (i.id, s.receipt_ms, s.receipt_id)",
                &[&start, &end, &through],
            )?;
            if updated != expected as u64 {
                return Err("archive_quote_backfill_rows_missing".into());
            }
            if compressed.is_some() {
                tx.query_one("SELECT compress_chunk($1::text::regclass)", &[&chunk])?;
            }
        }
        tx.execute(
            "DELETE FROM quote_replay_backfill WHERE start_ms = $1",
            &[&start],
        )?;
        tx.commit()?;
        completed += 1;
    }
}
