//! Daily bars on one price scale per instrument.
//!
//! A provider restates its history for a later split or bonus. The archive is
//! append-only, so a restated download joined to older bars would leave two
//! scales side by side and a one-day crash that never happened. A daily write
//! is refused when a bar it adds breaks scale with an archived neighbour, and
//! the audit names every break already in the archive. The rule itself is
//! [`nivra_core::corporate::scale_break`].
use super::{CandleBatch, Client, Result};
use chrono::NaiveDate;
use nivra_core::corporate::{
    RecordedAction, ScaleBreak, SessionPrices, rescaled, scale_break, scale_breaks,
};
use postgres::{GenericClient, Transaction, fallible_iterator::FallibleIterator};
use serde::Serialize;
use std::collections::BTreeMap;

/// A daily download whose bars sit on another price scale than the archive's.
pub const SCALE_CONFLICT: &str = "archive_candle_scale_conflict";

/// One break the audit found, named by its instrument.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct InstrumentScaleBreak {
    pub instrument_key: String,
    #[serde(flatten)]
    pub at: ScaleBreak,
}

/// What `check-scales` read and found.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct DailyScaleCheck {
    pub instruments: usize,
    pub bars: usize,
    pub breaks: Vec<InstrumentScaleBreak>,
}

/// Every recorded action for `keys`, whatever its date.
fn recorded<C: GenericClient>(db: &mut C, keys: &[&str]) -> Result<Vec<RecordedAction>> {
    let first = NaiveDate::from_ymd_opt(1, 1, 1).ok_or("archive_date_invalid")?;
    let last = NaiveDate::from_ymd_opt(9999, 12, 31).ok_or("archive_date_invalid")?;
    super::corporate_actions(db, keys, first, last)?
        .iter()
        .map(super::RecordedCorporateAction::action)
        .collect()
}

/// True when a daily batch repeats an archived session on another scale. The
/// caller has already found that some repeated bar differs.
pub(super) fn overlap_rescaled(
    tx: &mut Transaction<'_>,
    batch: &CandleBatch<'_>,
    instrument_id: i32,
) -> Result<bool> {
    let days: Vec<NaiveDate> = batch.bars.iter().map(|bar| bar.day).collect();
    let archived: BTreeMap<NaiveDate, i64> = tx
        .query(
            "SELECT day, c FROM daily_bars WHERE instrument_id = $1 AND day = ANY($2)",
            &[&instrument_id, &days],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    Ok(batch.bars.iter().any(|bar| {
        archived
            .get(&bar.day)
            .is_some_and(|close| rescaled(*close, bar.c))
    }))
}

/// Refuse a daily write whose new bars break scale with an archived
/// neighbour. Runs after the insert, inside its transaction, so the refusal
/// rolls the whole receipt back.
pub(super) fn check_daily_write(
    tx: &mut Transaction<'_>,
    batch: &CandleBatch<'_>,
    instrument_id: i32,
    receipt_id: i64,
) -> Result<()> {
    // The batch window widened to the nearest archived bar on each side.
    let rows = tx.query(
        "WITH bounds AS (
             SELECT coalesce((SELECT max(day) FROM daily_bars
                              WHERE instrument_id = $1 AND day < $3), $3) AS first,
                    coalesce((SELECT min(day) FROM daily_bars
                              WHERE instrument_id = $1 AND day > $4), $4) AS last
         )
         SELECT b.day, b.o, b.c, b.receipt_id = $2
         FROM daily_bars b CROSS JOIN bounds
         WHERE b.instrument_id = $1 AND b.day BETWEEN bounds.first AND bounds.last
         ORDER BY b.day",
        &[&instrument_id, &receipt_id, &batch.start, &batch.end],
    )?;
    let series: Vec<(SessionPrices, bool)> = rows
        .iter()
        .map(|row| {
            (
                SessionPrices {
                    day: row.get(0),
                    open_paise: row.get(1),
                    close_paise: row.get(2),
                },
                row.get(3),
            )
        })
        .collect();
    let joins: Vec<_> = series
        .windows(2)
        .filter(|pair| pair[0].1 != pair[1].1)
        .map(|pair| (pair[0].0, pair[1].0))
        .collect();
    if joins.is_empty() {
        return Ok(());
    }
    let actions = recorded(tx, &[&batch.instrument_key])?;
    for (prior, next) in joins {
        if scale_break(prior, next, &actions)?.is_some() {
            return Err(SCALE_CONFLICT.into());
        }
    }
    Ok(())
}

fn flush(
    check: &mut DailyScaleCheck,
    key: &str,
    series: &[SessionPrices],
    actions: &BTreeMap<String, Vec<RecordedAction>>,
) -> Result<()> {
    if series.is_empty() {
        return Ok(());
    }
    check.instruments += 1;
    check.bars += series.len();
    let recorded = actions.get(key).map_or(&[][..], Vec::as_slice);
    check
        .breaks
        .extend(
            scale_breaks(series, recorded)?
                .into_iter()
                .map(|at| InstrumentScaleBreak {
                    instrument_key: key.to_owned(),
                    at,
                }),
        );
    Ok(())
}

/// Every daily scale break in the archive that no recorded action explains,
/// by instrument key and day. Bars stream one instrument at a time.
pub fn daily_scale_breaks(db: &mut Client) -> Result<DailyScaleCheck> {
    let mut tx = db.build_transaction().read_only(true).start()?;
    tx.batch_execute("SET LOCAL statement_timeout = '5min'")?;
    let keys: Vec<String> = tx
        .query(
            "SELECT DISTINCT i.key FROM corporate_actions a
             JOIN instruments i ON i.id = a.instrument_id",
            &[],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    let mut actions = BTreeMap::<String, Vec<RecordedAction>>::new();
    for action in recorded(&mut tx, &keys)? {
        actions.entry(action.key.clone()).or_default().push(action);
    }
    let mut check = DailyScaleCheck::default();
    let mut key = String::new();
    let mut series = Vec::new();
    {
        let mut rows = tx.query_raw(
            "SELECT i.key, b.day, b.o, b.c
             FROM daily_bars b JOIN instruments i ON i.id = b.instrument_id
             ORDER BY i.key, b.day",
            std::iter::empty::<i32>(),
        )?;
        while let Some(row) = rows.next()? {
            let row_key: &str = row.get(0);
            if row_key != key {
                flush(&mut check, &key, &series, &actions)?;
                series.clear();
                key = row_key.to_owned();
            }
            series.push(SessionPrices {
                day: row.get(1),
                open_paise: row.get(2),
                close_paise: row.get(3),
            });
        }
    }
    flush(&mut check, &key, &series, &actions)?;
    tx.commit()?;
    Ok(check)
}
