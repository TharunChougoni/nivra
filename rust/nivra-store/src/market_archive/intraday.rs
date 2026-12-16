//! A session's intraday prices as the controller observed them, so a restart
//! mid-session can rebuild its minute bars from what was archived.
use super::{Client, Result, options::OptionSpot};
use chrono::NaiveDate;
use std::collections::HashSet;
use std::sync::Arc;

/// How long a restart may spend reading one session's prices.
const RESTORE_TIMEOUT: &str = "SET LOCAL statement_timeout = '60s'";

/// Query window for one restore chunk. Chunking bounds both the database's
/// result set and the client's transient row memory across a full session.
const RESTORE_CHUNK_MINUTES: i64 = 15;
const MINUTE_MS: i64 = 60_000;

/// The index spot each option poll carried in `[from_ms, to_ms)`, oldest
/// receipt first, with its original receipt time.
pub fn option_spots(
    db: &mut Client,
    session: NaiveDate,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<OptionSpot>> {
    let mut tx = db.build_transaction().read_only(true).start()?;
    tx.batch_execute(RESTORE_TIMEOUT)?;
    let rows = tx.query(
        "SELECT body->'spot' FROM option_evidence
         WHERE session=$1 AND kind IN ('poll','held') AND has_spot
           AND at_ms >= $2 AND at_ms < $3
         ORDER BY at_ms",
        &[&session, &from_ms, &to_ms],
    )?;
    let mut spots = rows
        .into_iter()
        .map(|row| Ok(serde_json::from_value::<OptionSpot>(row.get(0))?))
        .collect::<Result<Vec<_>>>()?;
    tx.commit()?;
    spots.retain(|spot| (from_ms..to_ms).contains(&spot.receipt_ms));
    spots.sort_by_key(|spot| spot.receipt_ms);
    Ok(spots)
}

/// One archived last-trade price, in paise, at its original receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IntradayPrice {
    pub key: Arc<str>,
    pub receipt_ms: i64,
    pub ltp_paise: i64,
}

/// For each instrument minute in `[from_ms, to_ms)`, the receipts that carried
/// its first, highest, lowest and last trade price, from REST quotes and
/// pushed frames together, oldest first. Replaying them rebuilds the minute's
/// bar exactly from real receipts without reading every tick.
///
/// The session is queried in bounded 15-minute windows and each row is handed
/// to `visit` as it arrives. Instrument keys are deduplicated across all
/// chunks: one `Arc<str>` per instrument instead of one `String` per row.
pub fn cash_minute_prices<F>(db: &mut Client, from_ms: i64, to_ms: i64, mut visit: F) -> Result<()>
where
    F: FnMut(IntradayPrice) -> Result<()>,
{
    if from_ms >= to_ms {
        return Ok(());
    }
    let mut keys: HashSet<Arc<str>> = HashSet::new();
    let mut chunk_start = from_ms;
    while chunk_start < to_ms {
        let chunk_end = (chunk_start / MINUTE_MS)
            .saturating_add(RESTORE_CHUNK_MINUTES)
            .saturating_mul(MINUTE_MS)
            .min(to_ms);
        let chunk_end = if chunk_end <= chunk_start {
            to_ms
        } else {
            chunk_end
        };
        let rows = {
            let mut tx = db.build_transaction().read_only(true).start()?;
            tx.batch_execute(RESTORE_TIMEOUT)?;
            let rows = tx.query(
                "WITH obs AS (
                     SELECT instrument_id, receipt_ms, ltp FROM quote_obs
                     WHERE receipt_ms >= $1 AND receipt_ms < $2 AND ltp > 0 AND source_ms <= receipt_ms
                     UNION ALL
                     SELECT instrument_id, receipt_ms, ltp FROM feed_obs
                     WHERE receipt_ms >= $1 AND receipt_ms < $2 AND ltp > 0 AND source_ms <= receipt_ms
                 ), ranked AS (
                     SELECT instrument_id, receipt_ms, ltp,
                         row_number() OVER (w ORDER BY receipt_ms, ltp) AS first,
                         row_number() OVER (w ORDER BY receipt_ms DESC, ltp DESC) AS last,
                         row_number() OVER (w ORDER BY ltp DESC, receipt_ms) AS high,
                         row_number() OVER (w ORDER BY ltp, receipt_ms) AS low
                     FROM obs
                     WINDOW w AS (PARTITION BY instrument_id, receipt_ms / 60000)
                 )
                 SELECT i.key, r.receipt_ms, r.ltp
                 FROM ranked r JOIN instruments i ON i.id = r.instrument_id
                 WHERE r.first = 1 OR r.last = 1 OR r.high = 1 OR r.low = 1
                 ORDER BY r.receipt_ms, i.key",
                &[&chunk_start, &chunk_end],
            )?;
            tx.commit()?;
            rows
        };
        for row in rows {
            let key_text: &str = row.get(0);
            let key = match keys.get(key_text) {
                Some(key) => Arc::clone(key),
                None => {
                    let key: Arc<str> = Arc::from(key_text);
                    keys.insert(Arc::clone(&key));
                    key
                }
            };
            visit(IntradayPrice {
                key,
                receipt_ms: row.get(1),
                ltp_paise: row.get(2),
            })?;
        }
        chunk_start = chunk_end;
    }
    Ok(())
}
