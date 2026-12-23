//! Bounded reads for history planning, preparation and research.
use super::{CandleUnit, Client, Result};
use chrono::NaiveDate;
use std::collections::{BTreeMap, BTreeSet};

/// Serialize fetch passes sharing one archive. The connection owns the lock.
pub fn lock_history_download(db: &mut Client) -> Result<()> {
    if !db
        .query_one(
            "SELECT pg_try_advisory_lock($1)",
            &[&super::HISTORY_DOWNLOAD_LOCK],
        )?
        .get::<_, bool>(0)
    {
        return Err("history_download_locked".into());
    }
    Ok(())
}

/// All `NSE_EQ|` instrument keys already present in the archive.
pub fn equity_keys(db: &mut Client) -> Result<Vec<String>> {
    let rows = db.query(
        "SELECT key FROM instruments WHERE key LIKE 'NSE_EQ|%' ORDER BY key ASC",
        &[],
    )?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// Rank candidate instrument keys by recent average daily turnover (close * volume)
/// over the last 90 calendar days in `daily_bars`, returning up to `limit` keys.
pub fn top_liquid_keys(db: &mut Client, keys: &[&str], limit: usize) -> Result<Vec<String>> {
    if limit == 0 || keys.is_empty() {
        return Err("history_top_liquid_invalid".into());
    }
    let rows = db.query(
        "WITH cutoff AS (SELECT max(day) - 90 AS from_day FROM daily_bars)
         SELECT i.key
         FROM daily_bars d
         JOIN instruments i ON i.id = d.instrument_id
         CROSS JOIN cutoff
         WHERE i.key = ANY($1) AND cutoff.from_day IS NOT NULL AND d.day >= cutoff.from_day
         GROUP BY i.key
         HAVING count(*) >= 20
         ORDER BY avg(d.c::numeric * d.volume) DESC, i.key ASC
         LIMIT $2",
        &[&keys, &(limit as i64)],
    )?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

pub struct CoverageWindow<'a> {
    pub keys: &'a [&'a str],
    pub unit: CandleUnit,
    pub start: NaiveDate,
    pub end: NaiveDate,
    pub sessions: Option<&'a [NaiveDate]>,
    pub skip_unavailable: bool,
}

#[derive(Default)]
pub struct CoveredDays {
    pub answered: BTreeSet<NaiveDate>,
    pub excluded: BTreeSet<NaiveDate>,
}

const EXCLUDED_DAY: &str = "c.status <> 'observed' AND (c.status = 'unavailable' OR
     (c.unavailable_ms IS NOT NULL AND (c.receipt_id IS NULL OR c.unavailable_ms > c.attempted_ms)))";
/// A daily `empty` receipt is answered when the instrument has no bar in the
/// window, has a later observed bar, or was queried at/after 06:00 IST on the
/// next calendar day (well after NSE EOD candles settle).
const ANSWERED_EMPTY_DAY: &str = "status = 'empty' AND (last_bar IS NULL OR day < last_bar \
    OR attempted_ms >= (extract(epoch FROM (((day + 1)::timestamp + interval '6 hours') \
    AT TIME ZONE 'Asia/Kolkata')) * 1000)::bigint)";

/// Days a download can skip. Daily answers may leave an incomplete tail.
pub fn covered_days(
    db: &mut Client,
    window: &CoverageWindow<'_>,
) -> Result<BTreeMap<String, CoveredDays>> {
    let rows = db.query(
        &format!(
            "WITH evidence AS (
           SELECT i.key, c.day, c.status, c.attempted_ms,
                  ({EXCLUDED_DAY}) AS excluded,
                  max(c.day) FILTER (WHERE c.status = 'observed'
                                     AND ($5::date[] IS NULL OR c.day = ANY($5)))
                      OVER (PARTITION BY c.instrument_id) AS last_bar
           FROM instruments i JOIN coverage c ON c.instrument_id = i.id
           WHERE i.key = ANY($1) AND c.unit = $2 AND c.day BETWEEN $3 AND $4
         )
         SELECT key,
                coalesce(array_agg(day) FILTER (
                    WHERE ($5::date[] IS NULL OR day = ANY($5))
                      AND (status = 'observed'
                       OR ({ANSWERED_EMPTY_DAY}) OR ($2 = 3 AND status = 'empty'))
                ), ARRAY[]::date[]),
                coalesce(array_agg(day) FILTER (WHERE $6 AND excluded), ARRAY[]::date[])
         FROM evidence GROUP BY key"
        ),
        &[
            &window.keys,
            &(window.unit as i16),
            &window.start,
            &window.end,
            &window.sessions,
            &window.skip_unavailable,
        ],
    )?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let answered: Vec<NaiveDate> = row.get(1);
            let excluded: Vec<NaiveDate> = row.get(2);
            (
                row.get(0),
                CoveredDays {
                    answered: answered.into_iter().collect(),
                    excluded: excluded.into_iter().collect(),
                },
            )
        })
        .collect())
}

pub struct DailyCoverage {
    pub key: String,
    pub observed: u32,
    pub average_volume: Option<f64>,
    pub covered_empty: usize,
    pub excluded: usize,
    pub missing: Vec<NaiveDate>,
}

/// Count genuine bars and classify missing sessions over the exact requested window.
pub fn daily_coverage(
    db: &mut Client,
    keys: &[&str],
    sessions: &[NaiveDate],
    skip_unavailable: bool,
) -> Result<Vec<DailyCoverage>> {
    let rows = db.query(
        &format!("WITH evidence AS (
           SELECT requested.key, dates.day, b.volume, c.status, c.attempted_ms,
                  ({EXCLUDED_DAY}) AS excluded,
                  max(b.day) OVER (PARTITION BY requested.key) AS last_bar
           FROM unnest($1::text[]) AS requested(key)
           CROSS JOIN unnest($2::date[]) AS dates(day)
           LEFT JOIN instruments i ON i.key = requested.key
           LEFT JOIN daily_bars b ON b.instrument_id = i.id AND b.day = dates.day AND b.day = ANY($2)
           LEFT JOIN coverage c ON c.instrument_id = i.id AND c.unit = 2 AND c.day = dates.day AND c.day = ANY($2)
         )
         SELECT key, count(volume)::int, avg(volume::double precision),
                count(*) FILTER (WHERE volume IS NULL AND ({ANSWERED_EMPTY_DAY}))::int,
                count(*) FILTER (WHERE $3 AND volume IS NULL AND excluded
                                 AND NOT ({ANSWERED_EMPTY_DAY}))::int,
                coalesce(array_agg(day ORDER BY day) FILTER (WHERE volume IS NULL), ARRAY[]::date[])
         FROM evidence GROUP BY key"),
        &[&keys, &sessions, &skip_unavailable],
    )?;
    Ok(rows
        .into_iter()
        .map(|row| DailyCoverage {
            key: row.get(0),
            observed: row.get::<_, i32>(1) as u32,
            average_volume: row.get(2),
            covered_empty: row.get::<_, i32>(3) as usize,
            excluded: row.get::<_, i32>(4) as usize,
            missing: row.get(5),
        })
        .collect())
}

pub struct DailyBar {
    pub key: String,
    pub day: NaiveDate,
    pub open_paise: i64,
    pub high_paise: i64,
    pub low_paise: i64,
    pub close_paise: i64,
    pub volume: i64,
}

impl DailyBar {
    fn from_row(row: postgres::Row) -> Self {
        Self {
            key: row.get(0),
            day: row.get(1),
            open_paise: row.get(2),
            high_paise: row.get(3),
            low_paise: row.get(4),
            close_paise: row.get(5),
            volume: row.get(6),
        }
    }
}

/// The newest session with any archived daily bar, the archive's bar
/// watermark. `None` for an empty archive.
pub fn last_daily_bar_day(db: &mut Client) -> Result<Option<NaiveDate>> {
    Ok(db.query_one("SELECT max(day) FROM daily_bars", &[])?.get(0))
}

pub fn last_minute_bar_day(db: &mut Client) -> Result<Option<NaiveDate>> {
    let max_ms: Option<i64> = db
        .query_one("SELECT max(bar_ms) FROM minute_bars", &[])?
        .get(0);
    Ok(max_ms.map(nivra_core::time::ist_date))
}

pub fn latest_daily_bars(
    db: &mut Client,
    keys: &[&str],
    before: NaiveDate,
    count: i64,
) -> Result<Vec<DailyBar>> {
    let mut tx = db.build_transaction().read_only(true).start()?;
    tx.batch_execute("SET LOCAL statement_timeout = '30s'")?;
    let rows = tx
        .query(
            "SELECT i.key, b.day, b.o, b.h, b.l, b.c, b.volume
             FROM instruments i CROSS JOIN LATERAL (
                 SELECT day, o, h, l, c, volume FROM daily_bars
                 WHERE instrument_id = i.id AND day < $2 ORDER BY day DESC LIMIT $3
             ) b
             WHERE i.key = ANY($1) ORDER BY i.key, b.day",
            &[&keys, &before, &count],
        )?
        .into_iter()
        .map(DailyBar::from_row)
        .collect();
    tx.commit()?;
    Ok(rows)
}

pub fn daily_bars(
    db: &mut Client,
    keys: &[&str],
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
) -> Result<Vec<DailyBar>> {
    Ok(db
        .query(
            "SELECT i.key, b.day, b.o, b.h, b.l, b.c, b.volume
             FROM instruments i JOIN daily_bars b ON b.instrument_id = i.id
             WHERE i.key = ANY($1)
               AND b.day BETWEEN coalesce($2::date, '-infinity') AND coalesce($3::date, 'infinity')
             ORDER BY i.key, b.day",
            &[&keys, &start, &end],
        )?
        .into_iter()
        .map(DailyBar::from_row)
        .collect())
}

pub fn daily_instrument_keys(
    db: &mut Client,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<Vec<String>> {
    Ok(db
        .query(
            "SELECT i.key FROM instruments i WHERE EXISTS (
                 SELECT 1 FROM daily_bars b WHERE b.instrument_id = i.id AND b.day BETWEEN $1 AND $2
             ) ORDER BY i.key",
            &[&start, &end],
        )?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

#[derive(Debug, PartialEq, Eq)]
pub struct ArchiveMinuteBar {
    pub bar_ms: i64,
    pub open_paise: i64,
    pub high_paise: i64,
    pub low_paise: i64,
    pub close_paise: i64,
    pub tick_count: Option<i64>,
    pub volume: Option<i64>,
    pub from_quote: bool,
}

/// Bounded minute bars for one instrument from `minute_bars` where present or
/// `quote_obs` aggregated per minute with Timescale `time_bucket`.
/// Returns chronological bars and whether older bars were truncated by `limit`.
pub fn archive_minute_bars(
    db: &mut Client,
    key: &str,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
) -> Result<(Vec<ArchiveMinuteBar>, bool)> {
    let fetch_limit = i64::try_from(limit.max(1).saturating_add(1))?;
    let rows = db.query(
        "WITH inst AS MATERIALIZED (
             SELECT id FROM instruments WHERE key = $1
         ),
         quotes AS (
             SELECT
                 time_bucket(60000::bigint, q.receipt_ms) AS bar_ms,
                 first(q.ltp, q.receipt_ms) AS o,
                 max(q.ltp) AS h,
                 min(q.ltp) AS l,
                 last(q.ltp, q.receipt_ms) AS c,
                 count(*)::bigint AS tick_count
             FROM quote_obs q
             WHERE q.instrument_id = (SELECT id FROM inst)
               AND q.receipt_ms BETWEEN $2 AND $3
               -- A zero last-traded print is not a price. Ignore it rather
               -- than build a zero low or close into a displayed bar.
               AND q.ltp > 0
             GROUP BY 1
         ),
         bars AS (
             SELECT m.bar_ms, m.o, m.h, m.l, m.c, m.volume
             FROM minute_bars m
             WHERE m.instrument_id = (SELECT id FROM inst)
               AND m.bar_ms BETWEEN $2 AND $3
         )
         SELECT
             coalesce(b.bar_ms, q.bar_ms) AS bar_ms,
             coalesce(b.o, q.o) AS o,
             coalesce(b.h, q.h) AS h,
             coalesce(b.l, q.l) AS l,
             coalesce(b.c, q.c) AS c,
             q.tick_count,
             b.volume,
             (b.bar_ms IS NULL) AS from_quote
         FROM quotes q
         FULL OUTER JOIN bars b ON b.bar_ms = q.bar_ms
         ORDER BY bar_ms DESC
         LIMIT $4",
        &[&key, &from_ms, &to_ms, &fetch_limit],
    )?;
    let truncated = rows.len() > limit;
    let mut bars: Vec<ArchiveMinuteBar> = rows
        .into_iter()
        .take(limit)
        .map(|row| ArchiveMinuteBar {
            bar_ms: row.get(0),
            open_paise: row.get(1),
            high_paise: row.get(2),
            low_paise: row.get(3),
            close_paise: row.get(4),
            tick_count: row.get(5),
            volume: row.get(6),
            from_quote: row.get(7),
        })
        .collect();
    bars.reverse();
    Ok((bars, truncated))
}

/// Bounded daily bars for one instrument from `daily_bars`.
/// Returns chronological bars and whether older bars were truncated by `limit`.
pub fn archive_daily_bars(
    db: &mut Client,
    key: &str,
    start: NaiveDate,
    end: NaiveDate,
    limit: usize,
) -> Result<(Vec<DailyBar>, bool)> {
    let fetch_limit = i64::try_from(limit.max(1).saturating_add(1))?;
    let rows = db.query(
        "SELECT $1::text, b.day, b.o, b.h, b.l, b.c, b.volume
         FROM daily_bars b
         WHERE b.instrument_id = (SELECT id FROM instruments WHERE key = $1)
           AND b.day BETWEEN $2 AND $3
         ORDER BY b.day DESC
         LIMIT $4",
        &[&key, &start, &end, &fetch_limit],
    )?;
    let truncated = rows.len() > limit;
    let mut bars: Vec<DailyBar> = rows
        .into_iter()
        .take(limit)
        .map(DailyBar::from_row)
        .collect();
    bars.reverse();
    Ok((bars, truncated))
}

/// Identity of the unadjusted minute rows a read used, in read order.
pub fn minute_source_sha256(bars: &[ArchiveMinuteBar]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for bar in bars {
        hash.update(bar.bar_ms.to_be_bytes());
        for value in [
            bar.open_paise,
            bar.high_paise,
            bar.low_paise,
            bar.close_paise,
        ] {
            hash.update(value.to_be_bytes());
        }
        hash.update(bar.volume.unwrap_or(0).to_be_bytes());
        hash.update([u8::from(bar.from_quote)]);
    }
    nivra_core::hash::hex_encode(&hash.finalize())
}

/// A minute read on the recorded-action-adjusted basis.
pub struct AdjustedMinuteBars {
    pub bars: Vec<ArchiveMinuteBar>,
    pub truncated: bool,
    pub basis: super::AppliedBasis,
}

/// Minute bars for one instrument, restated onto the window's last session by
/// the recorded actions whose ex-date falls inside the window.
pub fn archive_minute_bars_adjusted(
    db: &mut Client,
    key: &str,
    from_ms: i64,
    to_ms: i64,
    limit: usize,
) -> Result<AdjustedMinuteBars> {
    let (bars, truncated) = archive_minute_bars(db, key, from_ms, to_ms, limit)?;
    let source_sha256 = minute_source_sha256(&bars);
    // Read through the window's own end: an action before the newest returned
    // bar still restates the earlier ones.
    let actions = if bars.is_empty() {
        Vec::new()
    } else {
        super::corporate_actions(
            db,
            &[key],
            nivra_core::time::ist_date(from_ms),
            nivra_core::time::ist_date(to_ms.max(from_ms)),
        )?
        .iter()
        .map(super::RecordedCorporateAction::action)
        .collect::<Result<Vec<_>>>()?
    };
    let mut applied = std::collections::BTreeSet::new();
    let mut adjusted = Vec::with_capacity(bars.len());
    for bar in bars {
        let day = nivra_core::time::ist_date(bar.bar_ms);
        let used = actions
            .iter()
            .enumerate()
            .filter(|(_, action)| action.ex_date > day && action.key == key)
            .map(|(position, _)| position)
            .collect::<Vec<_>>();
        let rules = used
            .iter()
            .map(|position| actions[*position].clone())
            .collect::<Vec<_>>();
        let price = |paise: i64| nivra_core::corporate::adjust_paise(paise, day, &rules);
        applied.extend(used);
        adjusted.push(ArchiveMinuteBar {
            bar_ms: bar.bar_ms,
            open_paise: price(bar.open_paise)?,
            high_paise: price(bar.high_paise)?,
            low_paise: price(bar.low_paise)?,
            close_paise: price(bar.close_paise)?,
            tick_count: bar.tick_count,
            volume: bar.volume,
            from_quote: bar.from_quote,
        });
    }
    let applied = applied
        .iter()
        .map(|position| actions[*position].clone())
        .collect::<Vec<_>>();
    Ok(AdjustedMinuteBars {
        bars: adjusted,
        truncated,
        basis: super::AppliedBasis {
            price_basis: nivra_core::corporate::PriceBasis::RecordedActionAdjusted,
            corporate_actions: nivra_core::corporate::AppliedActions::of(&applied),
            source_sha256,
        },
    })
}

/// A daily read on the recorded-action-adjusted basis.
pub struct AdjustedDailyBars {
    /// The bars a replay uses, restated onto the window's last session.
    pub bars: Vec<DailyBar>,
    /// True when the bounded read kept only the newest `limit` bars.
    pub truncated: bool,
    /// What the read applied and the identity of its unadjusted source rows.
    pub basis: super::AppliedBasis,
}

/// Identity of the unadjusted daily rows a read used, in read order. A read
/// that applied no action reports this same hash as its adjusted bars.
pub fn daily_source_sha256(bars: &[DailyBar]) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    for bar in bars {
        hash.update((bar.key.len() as u64).to_be_bytes());
        hash.update(bar.key.as_bytes());
        hash.update(nivra_core::time::ist_midnight_ms(bar.day).to_be_bytes());
        for value in [
            bar.open_paise,
            bar.high_paise,
            bar.low_paise,
            bar.close_paise,
            bar.volume,
        ] {
            hash.update(value.to_be_bytes());
        }
    }
    nivra_core::hash::hex_encode(&hash.finalize())
}

/// Restate one read of daily bars onto its last bar's scale. The action set is
/// the archive's; nothing is derived from the price series itself.
pub fn adjust_daily_bars(
    bars: &[DailyBar],
    actions: &[super::RecordedCorporateAction],
) -> Result<AdjustedDailyBars> {
    let source_sha256 = daily_source_sha256(bars);
    let recorded = actions
        .iter()
        .map(|row| Ok((row.instrument_key.clone(), row.action()?)))
        .collect::<Result<Vec<_>>>()?;
    let mut applied = std::collections::BTreeSet::new();
    let mut adjusted = Vec::with_capacity(bars.len());
    for bar in bars {
        let mut prices = [
            bar.open_paise,
            bar.high_paise,
            bar.low_paise,
            bar.close_paise,
        ];
        let positions = recorded
            .iter()
            .enumerate()
            .filter(|(_, (key, action))| *key == bar.key && action.ex_date > bar.day)
            .map(|(position, _)| position)
            .collect::<Vec<_>>();
        let actions = positions
            .iter()
            .map(|position| recorded[*position].1.clone())
            .collect::<Vec<_>>();
        for price in &mut prices {
            *price = nivra_core::corporate::adjust_paise(*price, bar.day, &actions)?;
        }
        applied.extend(positions);
        adjusted.push(DailyBar {
            key: bar.key.clone(),
            day: bar.day,
            open_paise: prices[0],
            high_paise: prices[1],
            low_paise: prices[2],
            close_paise: prices[3],
            volume: bar.volume,
        });
    }
    let applied = applied
        .iter()
        .map(|position| recorded[*position].1.clone())
        .collect::<Vec<_>>();
    Ok(AdjustedDailyBars {
        bars: adjusted,
        truncated: false,
        basis: super::AppliedBasis {
            price_basis: nivra_core::corporate::PriceBasis::RecordedActionAdjusted,
            corporate_actions: nivra_core::corporate::AppliedActions::of(&applied),
            source_sha256,
        },
    })
}

/// Daily bars over a window on the recorded-action-adjusted basis. Actions
/// whose ex-date is after the first returned bar restate the prices before it.
pub fn daily_bars_adjusted(
    db: &mut Client,
    keys: &[&str],
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
) -> Result<AdjustedDailyBars> {
    let bars = daily_bars(db, keys, start, end)?;
    let first = start.or_else(|| bars.iter().map(|bar| bar.day).min());
    let last = end.or_else(|| bars.iter().map(|bar| bar.day).max());
    let (Some(first), Some(last)) = (first, last) else {
        return Ok(AdjustedDailyBars {
            truncated: false,
            basis: super::AppliedBasis {
                price_basis: nivra_core::corporate::PriceBasis::RecordedActionAdjusted,
                corporate_actions: Default::default(),
                source_sha256: daily_source_sha256(&[]),
            },
            bars,
        });
    };
    let actions = super::corporate_actions(db, keys, first, last)?;
    adjust_daily_bars(&bars, &actions)
}

/// Bounded daily bars for one instrument on the recorded-action-adjusted
/// basis, the same shape the dashboard's daily series reads.
pub fn archive_daily_bars_adjusted(
    db: &mut Client,
    key: &str,
    start: NaiveDate,
    end: NaiveDate,
    limit: usize,
) -> Result<AdjustedDailyBars> {
    let (bars, truncated) = archive_daily_bars(db, key, start, end, limit)?;
    let actions = if bars.is_empty() {
        Vec::new()
    } else {
        super::corporate_actions(db, &[key], start, end)?
    };
    let mut read = adjust_daily_bars(&bars, &actions)?;
    read.truncated = truncated;
    Ok(read)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::corporate::ShareRatio;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn bars() -> Vec<DailyBar> {
        [
            ("2026-02-09", 10_000),
            ("2026-02-10", 9_985),
            ("2026-02-11", 9_990),
        ]
        .into_iter()
        .map(|(day, close)| DailyBar {
            key: "NSE_EQ|SYNTHETIC".into(),
            day: day.parse().unwrap(),
            open_paise: close,
            high_paise: close + 5,
            low_paise: close - 5,
            close_paise: close,
            volume: 1_000,
        })
        .collect()
    }

    #[test]
    fn a_dividend_restates_the_daily_bars_before_its_ex_date_and_names_itself() {
        let action = super::super::RecordedCorporateAction {
            instrument_key: "NSE_EQ|SYNTHETIC".into(),
            ex_date: day("2026-02-10"),
            kind: nivra_core::corporate::ActionKind::Dividend,
            ratio: None,
            amount_paise: Some(15),
            source: "NSE corporate actions 2026-02-05".into(),
            payload_sha256: "7".repeat(64),
        };
        let read = adjust_daily_bars(&bars(), &[action]).unwrap();
        // 99.85 + 0.15 makes the day before the ex-date continue into it.
        assert_eq!(read.bars[0].close_paise, 9_985);
        assert_eq!(read.bars[0].low_paise, 9_980);
        assert_eq!(read.bars[0].high_paise, 9_990);
        assert_eq!(read.bars[1].close_paise, 9_985);
        assert_eq!(read.bars[2].close_paise, 9_990);
        // Volume is not restated by a cash dividend.
        assert!(read.bars.iter().all(|bar| bar.volume == 1_000));
        assert_eq!(
            read.basis.corporate_actions,
            nivra_core::corporate::AppliedActions {
                count: 1,
                ex_dates: vec![day("2026-02-10")],
                kinds: vec!["dividend".to_owned()],
            }
        );
        assert_eq!(
            read.basis.price_basis,
            nivra_core::corporate::PriceBasis::RecordedActionAdjusted
        );
        // The same hash names the rows before restatement.
        assert_eq!(read.basis.source_sha256, daily_source_sha256(&bars()));

        let split = super::super::RecordedCorporateAction {
            instrument_key: "NSE_EQ|SYNTHETIC".into(),
            ex_date: day("2026-02-10"),
            kind: nivra_core::corporate::ActionKind::Split,
            ratio: Some(ShareRatio::new(1, 2).unwrap()),
            amount_paise: None,
            source: "NSE corporate actions 2026-02-05".into(),
            payload_sha256: "8".repeat(64),
        };
        let read = adjust_daily_bars(&bars(), &[split]).unwrap();
        assert_eq!(read.bars[0].close_paise, 5_000);
        assert_eq!(read.bars[1].close_paise, 9_985);
        assert_eq!(read.basis.corporate_actions.kinds, vec!["split".to_owned()]);
    }
}
