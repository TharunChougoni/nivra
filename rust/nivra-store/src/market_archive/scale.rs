//! Daily bars on one price scale per instrument.
//!
//! A provider restates its history for a later split or bonus. The archive is
//! append-only, so a restated download joined to older bars would leave two
//! scales side by side and a one-day crash that never happened. A daily write
//! is refused when a bar it adds breaks scale with an archived neighbour, and
//! the audit names every break already in the archive. The rule itself is
//! [`nivra_core::corporate::scale_break`].
use super::{CandleBar, CandleBatch, Client, Result};
use chrono::NaiveDate;
use nivra_core::corporate::{
    RecordedAction, Rule, ScaleBreak, SessionPrices, rescaled, scale_break, scale_breaks,
    unadjust_paise, unadjust_volume,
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
    bars: &[CandleBar],
    instrument_id: i32,
) -> Result<bool> {
    let days: Vec<NaiveDate> = bars.iter().map(|bar| bar.day).collect();
    let archived: BTreeMap<NaiveDate, i64> = tx
        .query(
            "SELECT day, c FROM daily_bars WHERE instrument_id = $1 AND day = ANY($2)",
            &[&instrument_id, &days],
        )?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    Ok(bars.iter().any(|bar| {
        archived
            .get(&bar.day)
            .is_some_and(|close| rescaled(*close, bar.c))
    }))
}

fn has_scale_break(
    existing: &BTreeMap<NaiveDate, SessionPrices>,
    bars: &[CandleBar],
    actions: &[RecordedAction],
) -> Result<bool> {
    let mut combined = existing.clone();
    for bar in bars {
        combined.entry(bar.day).or_insert(SessionPrices {
            day: bar.day,
            open_paise: bar.o,
            close_paise: bar.c,
        });
    }
    let series: Vec<SessionPrices> = combined.into_values().collect();
    for pair in series.windows(2) {
        if scale_break(pair[0], pair[1], actions)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn unadjust_bars(bars: &[CandleBar], actions: &[RecordedAction]) -> Result<Vec<CandleBar>> {
    bars.iter()
        .map(|bar| {
            Ok(CandleBar {
                day: bar.day,
                bar_ms: bar.bar_ms,
                o: unadjust_paise(bar.o, bar.day, actions)?,
                h: unadjust_paise(bar.h, bar.day, actions)?,
                l: unadjust_paise(bar.l, bar.day, actions)?,
                c: unadjust_paise(bar.c, bar.day, actions)?,
                volume: unadjust_volume(bar.volume, bar.day, actions)?,
                oi: bar.oi,
            })
        })
        .collect()
}

/// If a daily batch arrives after a recorded split/bonus has taken effect and
/// the provider has already retroactively restated pre-ex-date bars onto the
/// post-action scale, un-adjust only those pre-ex-date bars back to the
/// as-traded scale so `daily_bars` keeps one consistent pre/post ex-date scale
/// and `daily_bars_adjusted` does not double-adjust them.
///
/// Only uses committed `corporate_actions` rows and only accepts the un-adjusted
/// bars when the raw batch breaks scale and un-adjusting eliminates every scale
/// break against archived neighbours and within the batch. The raw provider
/// receipt stays verbatim in `receipts`.
pub(super) fn prepare_daily_bars(
    tx: &mut Transaction<'_>,
    batch: &CandleBatch<'_>,
    instrument_id: i32,
) -> Result<Option<Vec<CandleBar>>> {
    if batch.bars.is_empty() {
        return Ok(None);
    }
    let actions = recorded(tx, &[&batch.instrument_key])?;
    let cutoff = batch
        .end
        .max(nivra_core::time::ist_date(batch.receipt.received_ms));
    let restating: Vec<RecordedAction> = actions
        .iter()
        .filter(|action| {
            matches!(action.rule, Rule::Shares(_))
                && action.ex_date <= cutoff
                && batch.bars.iter().any(|bar| bar.day < action.ex_date)
        })
        .cloned()
        .collect();
    if restating.is_empty() {
        return Ok(None);
    }
    let rows = tx.query(
        "WITH bounds AS (
             SELECT coalesce((SELECT max(day) FROM daily_bars
                              WHERE instrument_id = $1 AND day < $2), $2) AS first,
                    coalesce((SELECT min(day) FROM daily_bars
                              WHERE instrument_id = $1 AND day > $3), $3) AS last
         )
         SELECT b.day, b.o, b.c
         FROM daily_bars b CROSS JOIN bounds
         WHERE b.instrument_id = $1 AND b.day BETWEEN bounds.first AND bounds.last
         ORDER BY b.day",
        &[&instrument_id, &batch.start, &batch.end],
    )?;
    let existing: BTreeMap<NaiveDate, SessionPrices> = rows
        .iter()
        .map(|row| {
            let day: NaiveDate = row.get(0);
            (
                day,
                SessionPrices {
                    day,
                    open_paise: row.get(1),
                    close_paise: row.get(2),
                },
            )
        })
        .collect();
    if !has_scale_break(&existing, &batch.bars, &actions)? {
        return Ok(None);
    }
    if let Ok(unadjusted) = unadjust_bars(&batch.bars, &restating)
        && !has_scale_break(&existing, &unadjusted, &actions)?
    {
        return Ok(Some(unadjusted));
    }
    Ok(None)
}

/// Refuse a daily write whose bars break scale with an archived neighbour or
/// within the batch itself. Runs after the insert, inside its transaction, so
/// the refusal rolls the whole receipt back.
pub(super) fn check_daily_write(
    tx: &mut Transaction<'_>,
    batch: &CandleBatch<'_>,
    instrument_id: i32,
) -> Result<()> {
    // The batch window widened to the nearest archived bar on each side.
    let rows = tx.query(
        "WITH bounds AS (
             SELECT coalesce((SELECT max(day) FROM daily_bars
                              WHERE instrument_id = $1 AND day < $2), $2) AS first,
                    coalesce((SELECT min(day) FROM daily_bars
                              WHERE instrument_id = $1 AND day > $3), $3) AS last
         )
         SELECT b.day, b.o, b.c
         FROM daily_bars b CROSS JOIN bounds
         WHERE b.instrument_id = $1 AND b.day BETWEEN bounds.first AND bounds.last
         ORDER BY b.day",
        &[&instrument_id, &batch.start, &batch.end],
    )?;
    let series: Vec<SessionPrices> = rows
        .iter()
        .map(|row| SessionPrices {
            day: row.get(0),
            open_paise: row.get(1),
            close_paise: row.get(2),
        })
        .collect();
    if series.len() < 2 {
        return Ok(());
    }
    let actions = recorded(tx, &[&batch.instrument_key])?;
    for pair in series.windows(2) {
        if scale_break(pair[0], pair[1], &actions)?.is_some() {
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
