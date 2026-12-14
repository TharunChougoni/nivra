use super::{ArchiveClient, Result};
use postgres::{
    Row,
    binary_copy::BinaryCopyInWriter,
    types::{Json, Type},
};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct ReplayQuoteFields {
    pub session_vwap: Option<i64>,
    pub total_buy_qty: Option<i64>,
    pub total_sell_qty: Option<i64>,
}

/// One replayable observation. `screening` rows come from a scanner or
/// shortlist receipt; the others are executable protection depth.
pub struct ReplayQuote {
    pub receipt_ms: i64,
    pub receipt_id: i64,
    pub key: String,
    pub source_ms: i64,
    pub screening: bool,
    /// True for a pushed Full receipt, false for a REST response.
    pub pushed: bool,
    pub bid: i64,
    pub ask: i64,
    pub bid_qty: i64,
    pub ask_qty: i64,
    pub volume: i64,
    /// Circuit bands come from a REST read. A pushed Full frame does not carry
    /// them, so its rows leave both absent instead of inventing a band.
    pub lower_circuit: Option<i64>,
    pub upper_circuit: Option<i64>,
    pub open_interest: Option<i64>,
    pub deeper_bids: Vec<super::FeedBidLevel>,
    pub fields: ReplayQuoteFields,
    pub receipt_sha256: [u8; 32],
}

pub struct QuoteReplayCoverage {
    pub first_ms: i64,
    pub last_ms: i64,
    pub max_gap_ms: i64,
    pub backfill_required: bool,
}

/// One page of either stream. Both cursors share the session's read-only
/// transaction, so a page is fetched only while more rows remain.
const PAGE: usize = 2048;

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

/// Which sessions in `sessions` have at least one replayable `quote_obs` row
/// at or before `watermark`.
pub fn quote_obs_sessions_in(
    db: &mut ArchiveClient,
    sessions: &[chrono::NaiveDate],
    watermark: i64,
) -> Result<Vec<chrono::NaiveDate>> {
    let stmt = db.prepare(
        "SELECT EXISTS (
             SELECT 1 FROM quote_obs
             WHERE receipt_ms BETWEEN $1 AND $2 AND receipt_id <= $3
               AND purpose IN (1, 2, 3) AND source_ms <= receipt_ms
             LIMIT 1
         )",
    )?;
    let mut present = Vec::new();
    for &day in sessions {
        let Some(next) = day.succ_opt() else {
            continue;
        };
        let from_ms = nivra_core::time::ist_midnight_ms(day);
        let to_ms = nivra_core::time::ist_midnight_ms(next) - 1;
        let has: bool = db.query_one(&stmt, &[&from_ms, &to_ms, &watermark])?.get(0);
        if has {
            present.push(day);
        }
    }
    Ok(present)
}

/// Own the connection so the iterator can outlive a call without borrowing
/// itself. Dropping it closes any open cursor and rolls back the read-only
/// transaction. REST and pushed receipts are merged by receipt clock, so a
/// replay reads one order without sorting either stream.
pub struct QuoteReplayRows {
    db: ArchiveClient,
    quotes: VecDeque<Row>,
    feeds: VecDeque<Row>,
    quotes_more: bool,
    feeds_more: bool,
    committed: bool,
    keys: HashMap<i32, String>,
    receipts: HashMap<i64, [u8; 32]>,
}

impl QuoteReplayRows {
    pub fn new(db: ArchiveClient) -> Self {
        Self {
            db,
            quotes: VecDeque::new(),
            feeds: VecDeque::new(),
            quotes_more: false,
            feeds_more: false,
            committed: false,
            keys: HashMap::new(),
            receipts: HashMap::new(),
        }
    }

    /// The cursors sort only their own rows. Instrument keys and receipt hashes
    /// come from small per-session maps instead of per-row joins, which keeps
    /// each sort narrow on a small host.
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
                 WHERE kind IN (1, 4) AND received_ms BETWEEN $1 AND $2 AND id <= $3",
                &[&from, &to, &watermark],
            )?
            .into_iter()
            .map(|row| Ok((row.get(0), row.get::<_, &[u8]>(1).try_into()?)))
            .collect::<Result<_>>()?;
        self.db.query_typed(
            "DECLARE nivra_quote_replay NO SCROLL CURSOR FOR
             SELECT q.receipt_ms, q.receipt_id, q.instrument_id, q.source_ms, q.purpose <> 2,
                    q.bid, q.ask, q.bid_qty, q.ask_qty, q.volume, q.lower_circuit,
                    q.upper_circuit, q.session_vwap, q.total_buy_qty, q.total_sell_qty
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
        self.db.query_typed(
            "DECLARE nivra_feed_replay NO SCROLL CURSOR FOR
             SELECT f.receipt_ms, f.receipt_id, f.instrument_id, f.source_ms, f.purpose <> 2,
                    f.bid, f.ask, f.bid_qty, f.ask_qty, f.volume, f.open_interest,
                    f.session_vwap, f.total_buy_qty, f.total_sell_qty, f.deeper_bids
             FROM feed_obs f
             WHERE f.receipt_ms BETWEEN $1 AND $2 AND f.receipt_id <= $3
               AND f.source_ms <= f.receipt_ms
               AND f.bid IS NOT NULL AND f.ask IS NOT NULL
             ORDER BY f.receipt_ms, f.receipt_id",
            &[
                (&from, Type::INT8),
                (&to, Type::INT8),
                (&watermark, Type::INT8),
            ],
        )?;
        self.quotes.clear();
        self.feeds.clear();
        self.quotes_more = true;
        self.feeds_more = true;
        self.committed = false;
        Ok(())
    }

    fn quote(&self, row: Row) -> Result<ReplayQuote> {
        Ok(ReplayQuote {
            receipt_ms: row.get(0),
            receipt_id: row.get(1),
            key: self.key(row.get(2))?,
            source_ms: row.get(3),
            screening: row.get(4),
            pushed: false,
            bid: row.get(5),
            ask: row.get(6),
            bid_qty: row.get(7),
            ask_qty: row.get(8),
            volume: row.get(9),
            lower_circuit: row.get(10),
            upper_circuit: row.get(11),
            open_interest: None,
            deeper_bids: Vec::new(),
            fields: ReplayQuoteFields {
                session_vwap: row.get(12),
                total_buy_qty: row.get(13),
                total_sell_qty: row.get(14),
            },
            receipt_sha256: self.sha256(row.get(1))?,
        })
    }

    fn feed(&self, row: Row) -> Result<ReplayQuote> {
        let levels: Json<Vec<super::FeedBidLevel>> = row.get(14);
        Ok(ReplayQuote {
            receipt_ms: row.get(0),
            receipt_id: row.get(1),
            key: self.key(row.get(2))?,
            source_ms: row.get(3),
            screening: row.get(4),
            pushed: true,
            bid: row.get(5),
            ask: row.get(6),
            bid_qty: row.get(7),
            ask_qty: row.get(8),
            volume: row.get(9),
            lower_circuit: None,
            upper_circuit: None,
            open_interest: row.get(10),
            deeper_bids: levels.0,
            fields: ReplayQuoteFields {
                session_vwap: row.get(11),
                total_buy_qty: row.get(12),
                total_sell_qty: row.get(13),
            },
            receipt_sha256: self.sha256(row.get(1))?,
        })
    }

    fn key(&self, instrument: i32) -> Result<String> {
        self.keys
            .get(&instrument)
            .cloned()
            .ok_or_else(|| "archive_quote_instrument_missing".into())
    }

    fn sha256(&self, receipt_id: i64) -> Result<[u8; 32]> {
        self.receipts
            .get(&receipt_id)
            .copied()
            .ok_or_else(|| "archive_quote_receipt_missing".into())
    }

    fn fetch(&mut self, feed: bool) -> Result<()> {
        let page = if feed {
            self.db.query("FETCH 2048 FROM nivra_feed_replay", &[])?
        } else {
            self.db.query("FETCH 2048 FROM nivra_quote_replay", &[])?
        };
        let more = page.len() == PAGE;
        if feed {
            self.feeds = page.into();
            self.feeds_more = more;
        } else {
            self.quotes = page.into();
            self.quotes_more = more;
        }
        Ok(())
    }

    /// The smaller clock of the two streams. A receipt belongs to exactly one
    /// table, so `(receipt_ms, receipt_id)` never ties across them.
    fn next_raw(&mut self) -> Result<Option<(bool, Row)>> {
        if self.quotes.is_empty() && self.quotes_more {
            self.fetch(false)?;
        }
        if self.feeds.is_empty() && self.feeds_more {
            self.fetch(true)?;
        }
        if self.quotes.is_empty() && self.feeds.is_empty() {
            if !self.committed {
                self.db.batch_execute("COMMIT")?;
                self.committed = true;
            }
            return Ok(None);
        }
        let order = |row: &Row| (row.get::<_, i64>(0), row.get::<_, i64>(1));
        let feed_first = match (self.quotes.front(), self.feeds.front()) {
            (Some(quote), Some(feed)) => order(quote) > order(feed),
            (None, Some(_)) => true,
            _ => false,
        };
        Ok(if feed_first {
            self.feeds.pop_front().map(|row| (true, row))
        } else {
            self.quotes.pop_front().map(|row| (false, row))
        })
    }

    pub fn next_row(&mut self) -> Result<Option<ReplayQuote>> {
        match self.next_raw()? {
            Some((true, row)) => self.feed(row).map(Some),
            Some((false, row)) => self.quote(row).map(Some),
            None => Ok(None),
        }
    }
}

/// What one bounded backfill pass did, and what a later pass would do.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct QuoteBackfill {
    pub completed_chunks: u64,
    /// Chunks whose replay fields are still pending. Their marker rows stay in
    /// `quote_replay_backfill`, so an interrupted run resumes from them.
    pub remaining_chunks: i64,
    pub remaining_rows: i64,
    pub done: bool,
}

/// Decode one page of receipts at a time into a disk-backed temporary table.
/// The chunk rewrite and progress update commit together, so a pass that
/// stops at `max_chunks` leaves every unfinished marker in place.
pub fn backfill_quotes(
    db: &mut ArchiveClient,
    max_chunks: usize,
    mut fields: impl FnMut(&str) -> Result<Vec<(String, ReplayQuoteFields)>>,
) -> Result<QuoteBackfill> {
    const BACKFILL_LOCK: i64 = 6_749_301_730_906_321_429;
    const PAGE_ROWS: i64 = 16;
    if max_chunks == 0 {
        return Err("archive_quote_backfill_bound_invalid".into());
    }
    let mut completed = 0_u64;
    loop {
        if completed >= max_chunks as u64 {
            break;
        }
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
            break;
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
                     session_vwap bigint, total_buy_qty bigint, total_sell_qty bigint
                 ) ON COMMIT DROP",
            )?;
            let mut last = 0_i64;
            loop {
                let page = tx.query(
                    "SELECT id, received_ms, sha256, body FROM receipts
                     WHERE kind = 1 AND received_ms >= $1 AND received_ms < $2
                        AND id > $3 AND id <= $4 ORDER BY id LIMIT $5",
                    &[&start, &end, &last, &through, &PAGE_ROWS],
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
                        Type::INT8,
                        Type::INT8,
                        Type::INT8,
                    ],
                );
                for row in &page {
                    last = row.get(0);
                    let received: i64 = row.get(1);
                    let hash = row.get::<_, &[u8]>(2).try_into()?;
                    let raw = super::reader::decode((hash, received), row.get(3))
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
    let (remaining_chunks, remaining_rows) = pending(db)?;
    Ok(QuoteBackfill {
        completed_chunks: completed,
        remaining_chunks,
        remaining_rows,
        done: remaining_chunks == 0,
    })
}

/// Pending markers and the rows they still cover. A marker is one chunk, so
/// each count reads one chunk and never the whole archive.
fn pending(db: &mut ArchiveClient) -> Result<(i64, i64)> {
    let ranges = db.query(
        "SELECT start_ms, end_ms, through_id FROM quote_replay_backfill",
        &[],
    )?;
    let mut rows = 0_i64;
    for range in &ranges {
        let count: i64 = db
            .query_one(
                "SELECT count(*) FROM quote_obs
                 WHERE receipt_ms >= $1 AND receipt_ms < $2 AND receipt_id <= $3",
                &[
                    &range.get::<_, i64>(0),
                    &range.get::<_, i64>(1),
                    &range.get::<_, i64>(2),
                ],
            )?
            .get(0);
        rows += count;
    }
    Ok((i64::try_from(ranges.len())?, rows))
}
