//! Read timestamp-ordered cash bars from one read-only archive snapshot.
use super::{
    AppliedBasis, Client, Result, corporate_actions,
    research_history::{ReleaseRef, read_daily_batches},
};
use chrono::{Datelike, NaiveDate};
use nivra_core::corporate::{AppliedActions, PriceBasis, RecordedAction, adjust_paise};
use postgres::{IsolationLevel, Transaction};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

mod copy;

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
    /// What price scale the read returns. The default restates the window onto
    /// its last session using the recorded corporate actions inside it; asking
    /// for source prices across a recorded ex-date is refused.
    #[serde(default)]
    pub price_basis: PriceBasis,
}

impl BarWindow {
    pub fn validate(&self) -> bool {
        self.from <= self.to
            && nivra_core::time::ist_midnight_ms(self.from) >= 0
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
    /// The price scale the returned bars are on and what was applied to reach
    /// it. A window with no recorded action reports an empty adjustment.
    #[serde(default)]
    pub price_basis: PriceBasis,
    #[serde(default)]
    pub corporate_actions: AppliedActions,
    /// Identity of the unadjusted source rows this read used. It equals the
    /// consumer's `ordered_sha256` whenever no action restated a price.
    #[serde(default)]
    pub source_sha256: String,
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
    hash: BatchHasher,
    dates: Vec<NaiveDate>,
    bars: usize,
}

/// SHA-256 over each batch's canonical encoding. A hash taken over the
/// source rows before a corporate action restates them keeps the meaning it
/// had before actions. A batch is encoded whole and hashed in one update,
/// since an update per value cost more than the hashing.
#[derive(Default)]
struct BatchHasher {
    hash: Sha256,
    encoded: Vec<u8>,
}

impl BatchHasher {
    fn push(&mut self, at: i64, keys: &[String], bars: &[Bar]) {
        let encoded = &mut self.encoded;
        encoded.clear();
        encoded.extend(at.to_be_bytes());
        encoded.extend((bars.len() as u64).to_be_bytes());
        for bar in bars {
            let key = &keys[bar.instrument];
            encoded.extend((key.len() as u64).to_be_bytes());
            encoded.extend(key.as_bytes());
            for value in [bar.open, bar.high, bar.low, bar.close, bar.volume] {
                encoded.extend(value.to_be_bytes());
            }
        }
        self.hash.update(&*encoded);
    }

    fn finish(self) -> String {
        nivra_core::hash::hex_encode(&self.hash.finalize())
    }
}

impl BarSnapshotBuilder {
    pub fn push(&mut self, at: i64, keys: &[String], bars: &[Bar]) {
        let day = nivra_core::time::ist_date(at);
        if self.dates.last() != Some(&day) {
            self.dates.push(day);
        }
        self.bars += bars.len();
        self.hash.push(at, keys, bars);
    }

    pub fn finish(self) -> BarSnapshot {
        BarSnapshot {
            ordered_sha256: self.hash.finish(),
            dates: self.dates,
            bars: self.bars,
        }
    }
}

pub fn bar_snapshot(db: &mut Client, window: &BarWindow, budget: Duration) -> Result<BarSnapshot> {
    Ok(bar_snapshot_with_prefix(db, None, window, None, budget)?.0)
}

/// Read the expanded window and its discovery prefix from the same transaction
/// of one source: the live archive, or `release` when it names one.
pub fn bar_snapshot_with_prefix(
    db: &mut Client,
    release: Option<&ReleaseRef>,
    window: &BarWindow,
    prefix_to: Option<NaiveDate>,
    budget: Duration,
) -> Result<(BarSnapshot, Option<BarSnapshot>)> {
    let deadline = std::time::Instant::now() + budget;
    let mut snapshot = BarSnapshotBuilder::default();
    let mut prefix = prefix_to.map(|_| BarSnapshotBuilder::default());
    read_source_batches(db, release, window, budget, |at, keys, bars| {
        if std::time::Instant::now() >= deadline {
            return Err("archive_bars_wall_budget".into());
        }
        snapshot.push(at, keys, bars);
        if let Some((to, prefix)) = prefix_to.zip(prefix.as_mut())
            && nivra_core::time::ist_date(at) <= to
        {
            prefix.push(at, keys, bars);
        }
        Ok(())
    })?;
    Ok((snapshot.finish(), prefix.map(BarSnapshotBuilder::finish)))
}

/// Read a window from one research history release, or from the live archive
/// when `release` is absent. One series never mixes the two.
pub fn read_source_batches(
    db: &mut Client,
    release: Option<&ReleaseRef>,
    window: &BarWindow,
    statement_budget: Duration,
    on_batch: impl FnMut(i64, &[String], &[Bar]) -> Result<()>,
) -> Result<BarCoverage> {
    match release {
        Some(release) => Ok(read_daily_batches(db, release, window, statement_budget, on_batch)?.1),
        None => read_bar_batches(db, window, statement_budget, on_batch),
    }
}

/// Read the window and report what was usable. Rows with a non-positive price
/// are returned by neither the callback nor the snapshot; the coverage names
/// their count. Empty batches (every row rejected) are not dispatched, so a
/// date made only of bad prints never becomes an observed session.
pub fn read_bar_batches(
    db: &mut Client,
    window: &BarWindow,
    statement_budget: Duration,
    on_batch: impl FnMut(i64, &[String], &[Bar]) -> Result<()>,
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
    let ids = ids_literal(index.keys());
    let select = match window.unit {
        BarUnit::Day => format!(
            "SELECT day, instrument_id, o, h, l, c, volume FROM daily_bars
             WHERE day BETWEEN {} AND {} AND instrument_id = ANY({ids})
             ORDER BY day, instrument_id",
            date_literal(window.from),
            date_literal(window.to),
        ),
        BarUnit::Minute => format!(
            "SELECT bar_ms, instrument_id, o, h, l, c, volume FROM minute_bars
             WHERE bar_ms >= {} AND bar_ms < {} AND instrument_id = ANY({ids})
             ORDER BY bar_ms, instrument_id",
            nivra_core::time::ist_midnight_ms(window.from),
            nivra_core::time::ist_midnight_ms(window.to.succ_opt().expect("validated window")),
        ),
    };
    // The actions whose ex-date is inside the window restate the bars before
    // it. They are read inside the same snapshot as the bars, so the prices a
    // replay sees and the actions it applied describe one archive state.
    let key_refs = keys.iter().map(String::as_str).collect::<Vec<_>>();
    let mut actions = Vec::new();
    for row in corporate_actions(&mut tx, &key_refs, window.from, window.to)? {
        let instrument = keys
            .iter()
            .position(|key| *key == row.instrument_key)
            .ok_or("corporate_action_instrument_missing")?;
        actions.push((instrument, row.action()?));
    }
    let input = ReplayInput {
        keys,
        index,
        actions,
    };
    let coverage = replay_rows(
        &mut tx,
        window,
        input,
        &select,
        |tx, candidates| market_days(tx, window, candidates),
        on_batch,
    )?;
    tx.commit()?;
    Ok(coverage)
}

/// Regular-hours (09:15..15:30 IST) daily turnover (`SUM(close * volume)`) per
/// session and instrument over `from..=to`, used by `minute_replay` to rank
/// each session's top-N liquid universe before fetching only those instruments'
/// minute bars one session at a time.
pub fn minute_daily_turnover(
    db: &mut Client,
    from: NaiveDate,
    to: NaiveDate,
    instruments: &[String],
    statement_budget: Duration,
) -> Result<BTreeMap<NaiveDate, Vec<(String, i128)>>> {
    if from > to {
        return Err("archive_bars_window_invalid".into());
    }
    let Some(next) = to.succ_opt() else {
        return Err("archive_bars_window_invalid".into());
    };
    let mut tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    let timeout = format!("{}ms", statement_budget.as_millis().clamp(1, 600_000));
    tx.query_one(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&timeout],
    )?;
    let from_ms = nivra_core::time::ist_midnight_ms(from);
    let to_ms = nivra_core::time::ist_midnight_ms(next);
    let rows = tx.query(
        "SELECT g.day, i.key, g.turnover::text
         FROM (
           SELECT day, instrument_id, SUM(c::numeric * volume::numeric) AS turnover
           FROM minute_bars
           WHERE bar_ms >= $1 AND bar_ms < $2
             AND ((bar_ms + 19800000) % 86400000) >= 33300000
             AND ((bar_ms + 19800000) % 86400000) < 55800000
           GROUP BY day, instrument_id
         ) g
         JOIN instruments i ON i.id = g.instrument_id
         WHERE starts_with(i.key, 'NSE_EQ|') AND i.key = ANY($3)
         ORDER BY g.day, i.key COLLATE \"C\"",
        &[&from_ms, &to_ms, &instruments],
    )?;
    tx.commit()?;
    let mut out: BTreeMap<NaiveDate, Vec<(String, i128)>> = BTreeMap::new();
    for row in rows {
        let day: NaiveDate = row.get(0);
        let key: String = row.get(1);
        let raw: String = row.get(2);
        let turnover: i128 = raw.parse().map_err(|_| "minute_replay_turnover_overflow")?;
        out.entry(day).or_default().push((key, turnover));
    }
    Ok(out)
}

/// Authoritative append-only watermark of the public archive tables read by
/// bar backtests (`minute_bars`, `daily_bars`, `instruments`, `corporate_actions`).
/// Because bar and corporate-action tables reject UPDATE/DELETE via `append_only`
/// triggers and every bar write requires a monotonically increasing `receipts.id`,
/// an unchanged watermark across a repeatable-read snapshot guarantees identical
/// archive contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveBarWatermark {
    pub database: String,
    pub max_receipt_id: i64,
    pub max_instrument_id: i32,
    pub instrument_count: i64,
    pub corporate_action_count: i64,
    pub max_corporate_action_ms: i64,
    pub minute_chunk_count: i64,
    pub minute_chunk_min_ms: i64,
    pub minute_chunk_max_ms: i64,
}

/// Read the current public archive bar watermark inside a single repeatable-read
/// snapshot. Used to key and validate verified on-disk bar caches.
pub fn bar_watermark(db: &mut Client) -> Result<ArchiveBarWatermark> {
    let mut tx = db
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;
    tx.query_one(
        "SELECT set_config('statement_timeout', '10000ms', true)",
        &[],
    )?;
    let row = tx.query_one(
        "SELECT
            current_database(),
            (SELECT COALESCE(max(id), 0) FROM receipts),
            (SELECT COALESCE(max(id), 0) FROM instruments),
            (SELECT count(*) FROM instruments),
            (SELECT count(*) FROM corporate_actions),
            (SELECT COALESCE(max(recorded_ms), 0) FROM corporate_actions),
            (SELECT count(*) FROM timescaledb_information.chunks
             WHERE hypertable_schema = current_schema() AND hypertable_name = 'minute_bars'),
            (SELECT COALESCE(min(range_start_integer), 0) FROM timescaledb_information.chunks
             WHERE hypertable_schema = current_schema() AND hypertable_name = 'minute_bars'),
            (SELECT COALESCE(max(range_end_integer), 0) FROM timescaledb_information.chunks
             WHERE hypertable_schema = current_schema() AND hypertable_name = 'minute_bars')",
        &[],
    )?;
    tx.commit()?;
    Ok(ArchiveBarWatermark {
        database: row.get(0),
        max_receipt_id: row.get(1),
        max_instrument_id: row.get(2),
        instrument_count: row.get(3),
        corporate_action_count: row.get(4),
        max_corporate_action_ms: row.get(5),
        minute_chunk_count: row.get(6),
        minute_chunk_min_ms: row.get(7),
        minute_chunk_max_ms: row.get(8),
    })
}

/// A `date` literal for a `COPY` select, which takes no parameters.
pub(super) fn date_literal(day: NaiveDate) -> String {
    format!("DATE '{day}'")
}

/// An `integer[]` literal for a `COPY` select.
pub(super) fn ids_literal<'a>(ids: impl IntoIterator<Item = &'a i32>) -> String {
    let ids = ids.into_iter().map(i32::to_string).collect::<Vec<_>>();
    format!("ARRAY[{}]::integer[]", ids.join(","))
}

/// What one ordered read replays: the instrument keys in replay order, each
/// stored id's position among them, and the recorded actions whose ex-date is
/// inside the window, by position.
pub(super) struct ReplayInput {
    pub keys: Vec<String>,
    pub index: BTreeMap<i32, usize>,
    pub actions: Vec<(usize, RecordedAction)>,
}

/// Read `select` as binary `COPY`, restate each batch onto the window's last
/// session and report coverage. `select` yields
/// `(day | bar_ms, instrument_id, o, h, l, c, volume)` ordered by time, then
/// instrument, and holds only typed literals, since `COPY` takes no
/// parameters. `market_days` names which candidate weekdays any instrument
/// traded on, from the same source as `select`.
pub(super) fn replay_rows(
    tx: &mut Transaction<'_>,
    window: &BarWindow,
    input: ReplayInput,
    select: &str,
    market_days: impl FnOnce(&mut Transaction<'_>, &[NaiveDate]) -> Result<BTreeSet<NaiveDate>>,
    mut on_batch: impl FnMut(i64, &[String], &[Bar]) -> Result<()>,
) -> Result<BarCoverage> {
    let ReplayInput {
        keys,
        index,
        actions,
    } = input;
    if window.price_basis == PriceBasis::Source && !actions.is_empty() {
        // A source-price replay would compare a pre-split entry with a
        // post-split quote. Refuse instead of reporting the false break.
        return Err("corporate_action_missing".into());
    }
    // Each instrument's recorded positions and actions, in recorded order.
    // `adjust_paise` skips an action on or before the bar's day itself.
    let mut by_instrument: Vec<(Vec<usize>, Vec<RecordedAction>)> =
        vec![Default::default(); keys.len()];
    let mut recorded = Vec::with_capacity(actions.len());
    for (instrument, action) in actions {
        let (positions, list) = by_instrument
            .get_mut(instrument)
            .ok_or("corporate_action_instrument_missing")?;
        positions.push(recorded.len());
        list.push(action.clone());
        recorded.push(action);
    }
    let explicit = window.instruments.is_some();
    let requested_keys = window.instruments.as_ref().map_or(keys.len(), Vec::len);
    let mut bars = Vec::new();
    let mut adjusted = Vec::new();
    let mut timestamp = None;
    // Which instruments traded each day. Only an explicit request reads the
    // sets, to find partial days.
    let mut observed: BTreeMap<NaiveDate, BTreeSet<usize>> = BTreeMap::new();
    let mut bar_count = 0usize;
    let mut rejected: BTreeMap<String, usize> = BTreeMap::new();
    let mut applied: BTreeSet<usize> = BTreeSet::new();
    let mut source = BatchHasher::default();
    let mut dispatch = |at, bars: &mut Vec<Bar>| {
        bars.sort_unstable_by_key(|b| b.instrument);
        if !bars.is_empty() {
            let day = nivra_core::time::ist_date(at);
            source.push(at, &keys, bars);
            adjusted.clear();
            for bar in bars.iter() {
                let mut prices = [bar.open, bar.high, bar.low, bar.close];
                let (positions, list) = &by_instrument[bar.instrument];
                let mut restated = false;
                for position in positions {
                    if recorded[*position].ex_date > day {
                        applied.insert(*position);
                        restated = true;
                    }
                }
                if restated {
                    for price in &mut prices {
                        *price = adjust_paise(*price, day, list)?;
                    }
                }
                adjusted.push(Bar {
                    instrument: bar.instrument,
                    open: prices[0],
                    high: prices[1],
                    low: prices[2],
                    close: prices[3],
                    volume: bar.volume,
                });
            }
            let seen = observed.entry(day).or_default();
            if explicit {
                seen.extend(adjusted.iter().map(|bar| bar.instrument));
            }
            bar_count += adjusted.len();
            on_batch(at, &keys, &adjusted)?;
        }
        bars.clear();
        Ok::<_, Box<dyn std::error::Error>>(())
    };
    copy::copy_rows(tx, select, window.unit, |row| {
        if let Some(prior) = timestamp.filter(|prior| *prior != row.at) {
            dispatch(prior, &mut bars)?;
        }
        timestamp = Some(row.at);
        let instrument = *index
            .get(&row.instrument_id)
            .ok_or("archive_bars_instrument_missing")?;
        let [open, high, low, close, volume] = row.ohlcv;
        match Bar::parse(instrument, open, high, low, close, volume) {
            Ok(bar) => bars.push(bar),
            Err(code) => *rejected.entry(code.to_owned()).or_default() += 1,
        }
        Ok(())
    })?;
    if let Some(at) = timestamp {
        dispatch(at, &mut bars)?;
    }
    let basis = AppliedBasis {
        price_basis: window.price_basis,
        corporate_actions: AppliedActions::of(
            &applied
                .iter()
                .map(|position| recorded[*position].clone())
                .collect::<Vec<_>>(),
        ),
        source_sha256: source.finish(),
    };
    // A weekday with no bar for any instrument is a holiday or a market-wide
    // gap; only an explicit request asks the source whether others traded.
    let candidates: Vec<NaiveDate> = window
        .from
        .iter_days()
        .take_while(|day| *day <= window.to)
        .filter(|day| day.weekday().number_from_monday() <= 5 && !observed.contains_key(day))
        .collect();
    let market = if window.instruments.is_some() && !candidates.is_empty() {
        market_days(tx, &candidates)?
    } else {
        BTreeSet::new()
    };
    Ok(classify(
        window,
        requested_keys,
        &observed,
        bar_count,
        rejected,
        &market,
        &basis,
    ))
}

/// Split the read into observed, missing and partial days. A weekday with no
/// bar for any instrument is a holiday or a market-wide gap; it is counted
/// apart. A weekday where the market traded but the request has no bar is
/// missing; a day where only some requested keys traded is partial.
fn classify(
    window: &BarWindow,
    requested_keys: usize,
    observed: &BTreeMap<NaiveDate, BTreeSet<usize>>,
    bars: usize,
    rejected: BTreeMap<String, usize>,
    market: &BTreeSet<NaiveDate>,
    basis: &AppliedBasis,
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
        price_basis: basis.price_basis,
        corporate_actions: basis.corporate_actions.clone(),
        source_sha256: basis.source_sha256.clone(),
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
                        &[
                            &nivra_core::time::ist_midnight_ms(*day),
                            &nivra_core::time::ist_midnight_ms(end),
                        ],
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
            price_basis: PriceBasis::default(),
        }
    }

    fn basis() -> AppliedBasis {
        AppliedBasis {
            price_basis: PriceBasis::RecordedActionAdjusted,
            corporate_actions: AppliedActions::default(),
            source_sha256: "0".repeat(64),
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
            &basis(),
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
            &basis(),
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
            &basis(),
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
            &basis(),
        );
        assert!(universe.partial_days.is_empty());
        assert_eq!(universe.requested_instruments, None);
        assert_eq!(universe.closed_weekdays, 1);
        assert!(universe.complete);
    }
}
