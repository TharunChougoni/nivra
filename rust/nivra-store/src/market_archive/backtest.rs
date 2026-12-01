//! Read timestamp-ordered cash bars from one read-only archive snapshot.
use super::{Client, Result};
use chrono::{Datelike, NaiveDate};
use postgres::{IsolationLevel, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// A row whose open, high, low or close is not a positive price. Such a row
/// cannot mark a holding, fill an order or divide a return, so replay drops
/// it at the read boundary and reports the count.
pub const ZERO_PRICE_BAR: &str = "archive_bars_zero_price_bar";

/// Bounds a coverage sample so one long window cannot exhaust the report.
const COVERAGE_SAMPLE: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BarUnit {
    Day,
    Minute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarWindow {
    pub unit: BarUnit,
    pub from: NaiveDate,
    pub to: NaiveDate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruments: Option<Vec<String>>,
}

impl BarWindow {
    pub fn validate(&self) -> bool {
        self.from <= self.to
            && ist_midnight(self.from) >= 0
            && self.to.succ_opt().is_some()
            && self.instruments.as_ref().is_none_or(|keys| {
                !keys.is_empty()
                    && keys.iter().all(|key| {
                        key.starts_with("NSE_EQ|")
                            && key.len() > "NSE_EQ|".len()
                            && key.len() <= 128
                            && !key.chars().any(char::is_control)
                    })
            })
    }
}

pub fn ist_midnight(day: NaiveDate) -> i64 {
    day.and_time(chrono::NaiveTime::MIN)
        .and_utc()
        .timestamp_millis()
        - 19_800_000
}

#[derive(Clone, Copy)]
pub struct Bar {
    pub instrument: usize,
    pub open: i64,
    pub high: i64,
    pub low: i64,
    pub close: i64,
    pub volume: i64,
}

impl Bar {
    /// Parse one archived OHLCV row for replay. Prices are paise; zero and
    /// negative prints are evidence errors, never tradable quotes.
    pub fn parse(
        instrument: usize,
        open: i64,
        high: i64,
        low: i64,
        close: i64,
        volume: i64,
    ) -> std::result::Result<Self, &'static str> {
        if open <= 0 || high <= 0 || low <= 0 || close <= 0 {
            return Err(ZERO_PRICE_BAR);
        }
        Ok(Self {
            instrument,
            open,
            high,
            low,
            close,
            volume,
        })
    }
}

/// What one ordered read actually used and what it could not use. The report
/// carries this so a gap is visible instead of looking like a flat session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarCoverage {
    pub unit: BarUnit,
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub requested_instruments: Option<usize>,
    pub observed_days: usize,
    pub bars: usize,
    pub first_day: Option<NaiveDate>,
    pub last_day: Option<NaiveDate>,
    /// Days with a bar for any archived instrument, including instruments the
    /// request did not name. Only measured for an explicit instrument filter.
    pub market_days: usize,
    /// Weekdays with no bar for any archived instrument. These are exchange
    /// holidays or a market-wide data gap, and are not charged to the request.
    pub closed_weekdays: usize,
    pub missing_days: Vec<NaiveDate>,
    pub missing_days_total: usize,
    pub partial_days: Vec<NaiveDate>,
    pub partial_days_total: usize,
    /// Rows dropped at parse, by snake_case reason.
    pub rejected: BTreeMap<String, usize>,
    pub complete: bool,
}

/// Identity and observed dates of one ordered archive read. Identical content
/// yields the same address across repeatable-read transactions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarSnapshot {
    pub ordered_sha256: String,
    pub dates: Vec<NaiveDate>,
    pub bars: usize,
}

#[derive(Default)]
pub struct BarSnapshotBuilder {
    hash: Sha256,
    dates: Vec<NaiveDate>,
    bars: usize,
}

impl BarSnapshotBuilder {
    pub fn push(&mut self, at: i64, keys: &[String], bars: &[Bar]) {
        let day = nivra_core::autoresearch::ist_day(at);
        if self.dates.last() != Some(&day) {
            self.dates.push(day);
        }
        self.bars += bars.len();
        self.hash.update(at.to_be_bytes());
        self.hash.update((bars.len() as u64).to_be_bytes());
        for bar in bars {
            let key = &keys[bar.instrument];
            self.hash.update((key.len() as u64).to_be_bytes());
            self.hash.update(key.as_bytes());
            for value in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
                self.hash.update(value.to_be_bytes());
            }
        }
    }

    pub fn finish(self) -> BarSnapshot {
        BarSnapshot {
            ordered_sha256: self
                .hash
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            dates: self.dates,
            bars: self.bars,
        }
    }
}

pub fn bar_snapshot(db: &mut Client, window: &BarWindow, budget: Duration) -> Result<BarSnapshot> {
    Ok(bar_snapshot_with_prefix(db, window, None, budget)?.0)
}

/// Read the expanded window and its discovery prefix from the same transaction.
pub fn bar_snapshot_with_prefix(
    db: &mut Client,
    window: &BarWindow,
    prefix_to: Option<NaiveDate>,
    budget: Duration,
) -> Result<(BarSnapshot, Option<BarSnapshot>)> {
    let deadline = std::time::Instant::now() + budget;
    let mut snapshot = BarSnapshotBuilder::default();
    let mut prefix = prefix_to.map(|_| BarSnapshotBuilder::default());
    read_bar_batches(db, window, budget, |at, keys, bars| {
        if std::time::Instant::now() >= deadline {
            return Err("archive_bars_wall_budget".into());
        }
        snapshot.push(at, keys, bars);
        if let Some((to, prefix)) = prefix_to.zip(prefix.as_mut())
            && nivra_core::autoresearch::ist_day(at) <= to
        {
            prefix.push(at, keys, bars);
        }
        Ok(())
    })?;
    Ok((snapshot.finish(), prefix.map(BarSnapshotBuilder::finish)))
}

/// Read the window and report what was usable. Rows with a non-positive price
/// are returned by neither the callback nor the snapshot; the coverage names
/// their count. Empty batches (every row rejected) are not dispatched, so a
/// date made only of bad prints never becomes an observed session.
pub fn read_bar_batches(
    db: &mut Client,
    window: &BarWindow,
    statement_budget: Duration,
    mut on_batch: impl FnMut(i64, &[String], &[Bar]) -> Result<()>,
) -> Result<BarCoverage> {
    if !window.validate() {
        return Err("archive_bars_window_invalid".into());
    }
    let mut tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    // Keep each fetch inside the research job's overall systemd wall limit.
    let timeout = format!("{}ms", statement_budget.as_millis().clamp(1, 600_000));
    tx.query_one(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&timeout],
    )?;
    let instruments = tx.query(
        "SELECT id, key FROM instruments
         WHERE starts_with(key, 'NSE_EQ|') AND ($1::text[] IS NULL OR key = ANY($1))
         ORDER BY key COLLATE \"C\"",
        &[&window.instruments],
    )?;
    let mut keys = Vec::with_capacity(instruments.len());
    let mut index = BTreeMap::new();
    for row in instruments {
        index.insert(row.get::<_, i32>(0), keys.len());
        keys.push(row.get::<_, String>(1));
    }
    let ids = index.keys().copied().collect::<Vec<_>>();
    match window.unit {
        BarUnit::Day => tx.execute(
            "DECLARE research_bars NO SCROLL CURSOR FOR
             SELECT day, instrument_id, o, h, l, c, volume FROM daily_bars
             WHERE day BETWEEN $1 AND $2 AND instrument_id = ANY($3)
             ORDER BY day, instrument_id",
            &[&window.from, &window.to, &ids],
        )?,
        BarUnit::Minute => tx.execute(
            "DECLARE research_bars NO SCROLL CURSOR FOR
             SELECT bar_ms, instrument_id, o, h, l, c, volume FROM minute_bars
             WHERE bar_ms >= $1 AND bar_ms < $2 AND instrument_id = ANY($3)
             ORDER BY bar_ms, instrument_id",
            &[
                &ist_midnight(window.from),
                &ist_midnight(window.to.succ_opt().expect("validated window")),
                &ids,
            ],
        )?,
    };
    let requested_keys = window.instruments.as_ref().map_or(keys.len(), Vec::len);
    let mut bars = Vec::new();
    let mut timestamp = None;
    let mut observed: BTreeMap<NaiveDate, BTreeSet<usize>> = BTreeMap::new();
    let mut bar_count = 0usize;
    let mut rejected: BTreeMap<String, usize> = BTreeMap::new();
    let mut dispatch = |at, bars: &mut Vec<Bar>| {
        bars.sort_unstable_by_key(|b| b.instrument);
        if !bars.is_empty() {
            let day = nivra_core::autoresearch::ist_day(at);
            observed
                .entry(day)
                .or_default()
                .extend(bars.iter().map(|bar| bar.instrument));
            bar_count += bars.len();
            on_batch(at, &keys, bars)?;
        }
        bars.clear();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    loop {
        let rows = tx.query("FETCH FORWARD 16384 FROM research_bars", &[])?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let at = match window.unit {
                BarUnit::Day => ist_midnight(row.get(0)),
                BarUnit::Minute => row.get(0),
            };
            if let Some(prior) = timestamp.filter(|prior| *prior != at) {
                dispatch(prior, &mut bars)?;
            }
            timestamp = Some(at);
            let instrument = *index
                .get(&row.get::<_, i32>(1))
                .ok_or("archive_bars_instrument_missing")?;
            match Bar::parse(
                instrument,
                row.get(2),
                row.get(3),
                row.get(4),
                row.get(5),
                row.get(6),
            ) {
                Ok(bar) => bars.push(bar),
                Err(code) => *rejected.entry(code.to_owned()).or_default() += 1,
            }
        }
    }
    if let Some(at) = timestamp {
        dispatch(at, &mut bars)?;
    }
    let coverage = classify_coverage(
        &mut tx,
        window,
        requested_keys,
        &observed,
        bar_count,
        rejected,
    )?;
    tx.commit()?;
    Ok(coverage)
}

/// Split the read into observed, missing and partial days. A weekday with no
/// bar for any instrument is a holiday or a market-wide gap; it is counted
/// apart. A weekday where the market traded but the request has no bar is
/// missing; a day where only some requested keys traded is partial.
fn classify_coverage(
    tx: &mut Transaction<'_>,
    window: &BarWindow,
    requested_keys: usize,
    observed: &BTreeMap<NaiveDate, BTreeSet<usize>>,
    bars: usize,
    rejected: BTreeMap<String, usize>,
) -> Result<BarCoverage> {
    let explicit = window.instruments.is_some();
    let candidates: Vec<NaiveDate> = window
        .from
        .iter_days()
        .take_while(|day| *day <= window.to)
        .filter(|day| day.weekday().number_from_monday() <= 5 && !observed.contains_key(day))
        .collect();
    let market = if explicit && !candidates.is_empty() {
        market_days(tx, window, &candidates)?
    } else {
        BTreeSet::new()
    };
    Ok(classify(
        window,
        requested_keys,
        observed,
        bars,
        rejected,
        &market,
    ))
}

fn classify(
    window: &BarWindow,
    requested_keys: usize,
    observed: &BTreeMap<NaiveDate, BTreeSet<usize>>,
    bars: usize,
    rejected: BTreeMap<String, usize>,
    market: &BTreeSet<NaiveDate>,
) -> BarCoverage {
    let explicit = window.instruments.is_some();
    let mut missing = Vec::new();
    let mut closed_weekdays = 0usize;
    for day in window.from.iter_days().take_while(|day| *day <= window.to) {
        if day.weekday().number_from_monday() > 5 || observed.contains_key(&day) {
            continue;
        }
        if market.contains(&day) {
            missing.push(day);
        } else {
            closed_weekdays += 1;
        }
    }
    let mut partial = Vec::new();
    if explicit {
        for (day, seen) in observed {
            if seen.len() != requested_keys {
                partial.push(*day);
            }
        }
    }
    let missing_days_total = missing.len();
    let partial_days_total = partial.len();
    missing.truncate(COVERAGE_SAMPLE);
    partial.truncate(COVERAGE_SAMPLE);
    let complete = missing_days_total == 0 && partial_days_total == 0 && rejected.is_empty();
    BarCoverage {
        unit: window.unit,
        from: window.from,
        to: window.to,
        requested_instruments: explicit.then_some(requested_keys),
        observed_days: observed.len(),
        bars,
        first_day: observed.keys().next().copied(),
        last_day: observed.keys().next_back().copied(),
        market_days: observed.len().max(if explicit { market.len() } else { 0 }),
        closed_weekdays,
        missing_days: missing,
        missing_days_total,
        partial_days: partial,
        partial_days_total,
        rejected,
        complete,
    }
}

/// Ask the archive whether any instrument traded on each candidate day. The
/// checks are bounded to the candidate dates, so a long minute window does not
/// scan every minute bar in the archive.
fn market_days(
    tx: &mut Transaction<'_>,
    window: &BarWindow,
    candidates: &[NaiveDate],
) -> Result<BTreeSet<NaiveDate>> {
    let mut days = BTreeSet::new();
    match window.unit {
        BarUnit::Day => {
            for row in tx.query(
                "SELECT DISTINCT day FROM daily_bars WHERE day = ANY($1)",
                &[&candidates],
            )? {
                days.insert(row.get(0));
            }
        }
        BarUnit::Minute => {
            for day in candidates {
                let end = day.succ_opt().ok_or("archive_bars_window_invalid")?;
                let exists: bool = tx
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM minute_bars WHERE bar_ms >= $1 AND bar_ms < $2
                         )",
                        &[&ist_midnight(*day), &ist_midnight(end)],
                    )?
                    .get(0);
                if exists {
                    days.insert(*day);
                }
            }
        }
    }
    Ok(days)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn window(from: &str, to: &str, explicit: bool) -> BarWindow {
        BarWindow {
            unit: BarUnit::Day,
            from: day(from),
            to: day(to),
            instruments: explicit.then(|| vec!["NSE_EQ|A".into(), "NSE_EQ|B".into()]),
        }
    }

    #[test]
    fn a_read_reports_what_it_used_and_what_it_rejected() {
        for prices in [
            (0, 10, 9, 10),
            (10, 0, 9, 10),
            (10, 11, 0, 10),
            (10, 11, 9, 0),
            (-1, 11, 9, 10),
        ] {
            let (open, high, low, close) = prices;
            assert_eq!(
                Bar::parse(0, open, high, low, close, 100).err(),
                Some(ZERO_PRICE_BAR)
            );
        }
        assert_eq!(
            Bar::parse(0, 10, 11, 9, 10, 100).expect("valid bar").close,
            10
        );

        let dates = [
            "2026-01-05",
            "2026-01-06",
            "2026-01-07",
            "2026-01-08",
            "2026-01-09",
        ];
        let mut observed = BTreeMap::new();
        observed.insert(day(dates[0]), BTreeSet::from([0, 1]));
        observed.insert(day(dates[2]), BTreeSet::from([0]));
        observed.insert(day(dates[3]), BTreeSet::from([0, 1]));
        let market = BTreeSet::from([day(dates[0]), day(dates[1]), day(dates[2]), day(dates[3])]);
        let coverage = classify(
            &window(dates[0], dates[4], true),
            2,
            &observed,
            4,
            BTreeMap::new(),
            &market,
        );
        assert_eq!(coverage.observed_days, 3);
        assert_eq!(coverage.missing_days, vec![day(dates[1])]);
        assert_eq!(coverage.missing_days_total, 1);
        assert_eq!(coverage.partial_days, vec![day(dates[2])]);
        assert_eq!(coverage.partial_days_total, 1);
        assert_eq!(coverage.closed_weekdays, 1);
        assert_eq!(coverage.market_days, 4);
        assert!(!coverage.complete);

        let rejected = classify(
            &window(dates[0], dates[1], true),
            2,
            &BTreeMap::from([(day(dates[0]), BTreeSet::from([0, 1]))]),
            2,
            BTreeMap::from([(ZERO_PRICE_BAR.into(), 2)]),
            &BTreeSet::from([day(dates[0])]),
        );
        assert!(!rejected.complete);
        assert_eq!(rejected.rejected.get(ZERO_PRICE_BAR), Some(&2));

        let complete = classify(
            &window(dates[0], dates[2], true),
            2,
            &dates[..3]
                .iter()
                .map(|date| (day(date), BTreeSet::from([0, 1])))
                .collect(),
            6,
            BTreeMap::new(),
            &dates[..3].iter().map(|date| day(date)).collect(),
        );
        assert!(complete.complete);
        assert!(complete.missing_days.is_empty());
        assert!(complete.partial_days.is_empty());

        let universe = classify(
            &window(dates[0], dates[2], false),
            2,
            &BTreeMap::from([
                (day(dates[0]), BTreeSet::from([0])),
                (day(dates[1]), BTreeSet::from([1])),
            ]),
            2,
            BTreeMap::new(),
            &BTreeSet::new(),
        );
        assert!(universe.partial_days.is_empty());
        assert_eq!(universe.requested_instruments, None);
        assert_eq!(universe.closed_weekdays, 1);
        assert!(universe.complete);
    }
}
