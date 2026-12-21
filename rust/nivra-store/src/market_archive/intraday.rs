//! A session's intraday prices as the controller observed them, so a restart
//! mid-session can rebuild its minute bars from what was archived.
use super::{Client, Result, options::OptionSpot};
use chrono::NaiveDate;
use std::collections::HashMap;
use std::sync::Arc;

/// How long a restart may spend reading one session's prices.
const RESTORE_TIMEOUT: &str = "SET LOCAL statement_timeout = '60s'";

/// Query window for one restore chunk. Larger 60-minute chunks eliminate
/// repeated TimescaleDB query planning (~300 ms per chunk) while still
/// bounding transient row memory to ~70k rows per window.
const RESTORE_CHUNK_MINUTES: i64 = 60;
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
    let mut tx = db.build_transaction().read_only(true).start()?;
    tx.batch_execute(RESTORE_TIMEOUT)?;
    let mut keys: HashMap<i32, Arc<str>> = HashMap::new();
    for row in tx.query("SELECT id, key FROM instruments", &[])? {
        let id: i32 = row.get(0);
        let key: &str = row.get(1);
        keys.insert(id, Arc::from(key));
    }
    let stmt = tx.prepare(
        "WITH obs AS (
             SELECT instrument_id, receipt_ms, ltp FROM quote_obs
             WHERE receipt_ms >= $1 AND receipt_ms < $2 AND ltp > 0 AND source_ms <= receipt_ms
             UNION ALL
             SELECT instrument_id, receipt_ms, ltp FROM feed_obs
             WHERE receipt_ms >= $1 AND receipt_ms < $2 AND ltp > 0 AND source_ms <= receipt_ms
         )
         SELECT instrument_id,
                min(receipt_ms) AS first_ms,
                first(ltp, receipt_ms) AS first_ltp,
                last(receipt_ms, ltp) AS high_ms,
                max(ltp) AS high_ltp,
                first(receipt_ms, ltp) AS low_ms,
                min(ltp) AS low_ltp,
                max(receipt_ms) AS last_ms,
                last(ltp, receipt_ms) AS last_ltp
         FROM obs
         GROUP BY instrument_id, receipt_ms / 60000
         ORDER BY receipt_ms / 60000, instrument_id",
    )?;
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
        let rows = tx.query(&stmt, &[&chunk_start, &chunk_end])?;
        for row in rows {
            let instrument_id: i32 = row.get(0);
            let Some(key) = keys.get(&instrument_id) else {
                continue;
            };
            let mut pts = [
                (row.get::<_, i64>(1), row.get::<_, i64>(2)),
                (row.get::<_, i64>(3), row.get::<_, i64>(4)),
                (row.get::<_, i64>(5), row.get::<_, i64>(6)),
                (row.get::<_, i64>(7), row.get::<_, i64>(8)),
            ];
            pts.sort_by_key(|&(ms, _)| ms);
            let mut last_ms: Option<i64> = None;
            for (receipt_ms, ltp_paise) in pts {
                if last_ms == Some(receipt_ms) {
                    continue;
                }
                last_ms = Some(receipt_ms);
                visit(IntradayPrice {
                    key: Arc::clone(key),
                    receipt_ms,
                    ltp_paise,
                })?;
            }
        }
        chunk_start = chunk_end;
    }
    tx.commit()?;
    Ok(())
}
