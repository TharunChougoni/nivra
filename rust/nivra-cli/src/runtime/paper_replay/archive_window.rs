use super::*;
use nivra_core::{
    corporate::{AppliedActions, PriceBasis, RecordedAction, adjust_paise, applied_for},
    execution::{BidLevel, Quote},
    finance::{Amount, CashOrderGrid, Price},
    historical::{Event, EventKind, Observation},
    time::ExchangeDate,
};
use nivra_store::market_archive::{
    ArchiveClient, QuoteReplayRows, ReplayQuote, corporate_actions, quote_replay_coverage,
    quote_watermark,
};
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, PoisonError};

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DailyWindow {
    pub from_minute: u32,
    pub to_minute: u32,
}

impl DailyWindow {
    pub(crate) fn validate(self) -> bool {
        self.from_minute < self.to_minute && self.to_minute <= 1440
    }
}

pub(crate) struct ArchiveWindow {
    pub max_days: i64,
    pub from_session: NaiveDate,
    pub to_session: NaiveDate,
    pub from_ms: i64,
    pub to_ms: i64,
    pub daily: Option<DailyWindow>,
    pub receipt_id: Option<i64>,
    /// The price scale the tape carries. The default restates the window using
    /// the recorded corporate actions inside it.
    pub price_basis: PriceBasis,
}

#[derive(Debug, Serialize)]
pub(crate) struct ArchiveWindowReport {
    pub as_of_receipt_id: i64,
    pub sessions: Vec<NaiveDate>,
    pub missing_sessions: Vec<NaiveDate>,
    /// The names the tape carries, so two windows stay comparable.
    pub universe: ArchiveUniverseReport,
    /// Exactly what one pass reads, measured before the strategy runs.
    pub receipts: usize,
    pub observations: usize,
}

/// The tape universe a replay used. A replay ranks this set, so a narrower set
/// is a different experiment even over the same dates.
#[derive(Debug, Serialize)]
pub(crate) struct ArchiveUniverseReport {
    pub names: usize,
    /// SHA-256 of the keys sorted by key, each followed by a newline.
    pub keys_sha256: String,
    /// How the set was chosen; absent for a caller-supplied universe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ranking: Option<UniverseRanking>,
}

/// The deterministic rule that chose a tape's names.
#[derive(Debug, Serialize)]
pub(crate) struct UniverseRanking {
    pub rule: &'static str,
    /// The session whose prepared daily bars ranked the names.
    pub before: NaiveDate,
    pub lookback_days: i64,
    pub min_sessions: u32,
    pub limit: usize,
}

impl ArchiveWindow {
    fn sessions(&self, c: &Config) -> std::result::Result<Vec<(NaiveDate, i64, i64)>, String> {
        if !(0..self.max_days).contains(&(self.to_session - self.from_session).num_days())
            || self.from_ms < 0
            || self.from_ms > self.to_ms
            || self.daily.is_some_and(|daily| !daily.validate())
        {
            return Err("candidate_archive_window_invalid".into());
        }
        let calendar = c
            .calendar_at(self.from_session)
            .map_err(|_| "candidate_archive_calendar_unavailable")?;
        let ist = nivra_core::time::ist_offset();
        let daily = self.daily.unwrap_or(DailyWindow {
            from_minute: 0,
            to_minute: 1440,
        });
        let mut sessions = Vec::new();
        for day in self
            .from_session
            .iter_days()
            .take_while(|d| *d <= self.to_session)
        {
            let date = ExchangeDate::parse(&day.to_string())
                .map_err(|_| "candidate_archive_calendar_unavailable")?;
            if calendar
                .hours(date)
                .map_err(|_| "candidate_archive_calendar_unavailable")?
                .is_none()
            {
                continue;
            }
            let midnight = day
                .and_hms_opt(0, 0, 0)
                .expect("midnight")
                .and_local_timezone(ist)
                .single()
                .expect("IST")
                .timestamp_millis();
            let from = self
                .from_ms
                .max(midnight + i64::from(daily.from_minute) * 60_000);
            let to = self
                .to_ms
                .min(midnight + i64::from(daily.to_minute) * 60_000 - 1);
            if from <= to {
                sessions.push((day, from, to));
            }
        }
        if sessions.is_empty() {
            return Err("candidate_archive_window_no_sessions".into());
        }
        Ok(sessions)
    }
}

/// Average daily volume per universe key over the 35 calendar days before `before`,
/// from the archive's prepared daily bars, mirroring the live history
/// preparation (`history_avg_daily_volume_min_sessions`, default 10). A name
/// without enough prepared sessions stays absent and its `rel_volume_tod` is
/// missing, exactly as live (#52).
pub(super) fn prepared_daily_volumes(
    db: &mut nivra_store::market_archive::ArchiveClient,
    keys: &[&str],
    before: NaiveDate,
) -> std::result::Result<BTreeMap<String, nivra_cli::strategy_archive::AverageDailyVolume>, String>
{
    let mut start = before;
    for _ in 0..35 {
        start = start.pred_opt().ok_or("candidate_archive_window_invalid")?;
    }
    let end = before
        .pred_opt()
        .ok_or("candidate_archive_window_invalid")?;
    let bars = nivra_store::market_archive::daily_bars(db, keys, Some(start), Some(end))
        .map_err(|_| "archive_quote_read_failed".to_string())?;
    let mut volumes = BTreeMap::<String, (f64, u32)>::new();
    for bar in bars {
        let entry = volumes.entry(bar.key).or_default();
        entry.0 += bar.volume as f64;
        entry.1 += 1;
    }
    Ok(volumes
        .into_iter()
        .filter(|(_, (sum, sessions))| *sessions >= 10 && *sum > 0.0)
        .map(|(key, (sum, sessions))| {
            (
                key,
                nivra_cli::strategy_archive::AverageDailyVolume {
                    average: sum / f64::from(sessions),
                    sessions,
                },
            )
        })
        .collect())
}

struct SessionQuotes {
    from: i64,
    to: i64,
    instruments: BTreeMap<String, Instrument>,
}

/// What one pass over a tape reads, counted before the strategy sees it.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub(crate) struct TapeSize {
    pub receipts: usize,
    pub observations: usize,
}

/// A tape the configured bounds refuse. The code names the bound that broke
/// and the report carries the exact size, so the operator can narrow the
/// window instead of guessing.
#[derive(Debug)]
pub(crate) struct TapeRefusal {
    pub code: &'static str,
    pub limits: TapeLimits,
    pub archive_window: ArchiveWindowReport,
}

impl TapeRefusal {
    /// The `tape` block of a refusal answer: the measured report and the bounds.
    pub(crate) fn answer(&self) -> Value {
        json!({"archive_window": &self.archive_window, "limits": self.limits})
    }
}

/// Why an archive tape cannot be replayed.
#[derive(Debug)]
pub(crate) enum ArchiveTapeError {
    /// A failure with its snake_case code and no size to report.
    Failed(String),
    /// The measured tape is over a configured bound.
    OverLimit(Box<TapeRefusal>),
}

impl ArchiveTapeError {
    pub(crate) fn code(&self) -> &str {
        match self {
            Self::Failed(code) => code,
            Self::OverLimit(refusal) => refusal.code,
        }
    }
}

impl From<&'static str> for ArchiveTapeError {
    fn from(code: &'static str) -> Self {
        Self::Failed(code.into())
    }
}

impl From<String> for ArchiveTapeError {
    fn from(code: String) -> Self {
        Self::Failed(code)
    }
}

impl std::fmt::Display for ArchiveTapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for ArchiveTapeError {}

/// Days of prepared daily bars the universe ranking reads before the window.
const UNIVERSE_LOOKBACK_DAYS: i64 = 35;
/// Prepared sessions a ranked name needs, as the live volume baseline needs.
const UNIVERSE_MIN_SESSIONS: u32 = 10;
/// The rule the tape report names for a ranked universe.
const UNIVERSE_SELECTION: &str = "most_liquid_archived_cash_names_before_window";

/// The bound a measured tape breaks, if any. A tape exactly at a bound is
/// inside it.
pub(crate) fn tape_over_limit(size: TapeSize, limits: TapeLimits) -> Option<&'static str> {
    if size.observations > limits.max_observations {
        Some("strategy_replay_tape_observation_limit")
    } else if size.receipts > limits.max_quote_events {
        Some("strategy_replay_tape_receipt_limit")
    } else {
        None
    }
}

/// The most liquid archived cash names before `before`, in rank order. It reads
/// the same prepared daily bars and ten-session minimum the live volume
/// baseline uses, so a name without history cannot enter the tape.
fn ranked_universe(
    db: &mut nivra_store::market_archive::ArchiveClient,
    universe: &BTreeMap<String, Instrument>,
    before: NaiveDate,
    limit: usize,
) -> std::result::Result<(Vec<String>, Option<UniverseRanking>), ArchiveTapeError> {
    let start = before - chrono::Days::new(UNIVERSE_LOOKBACK_DAYS as u64);
    let keys = universe.keys().map(String::as_str).collect::<Vec<_>>();
    let rows = db
        .query(
            "SELECT i.key FROM instruments i JOIN daily_bars b ON b.instrument_id = i.id
             WHERE b.day >= $1 AND b.day < $2 AND i.key = ANY($3)
             GROUP BY i.key HAVING count(*) >= $4
             ORDER BY avg(b.c::numeric * b.volume::numeric) DESC, i.key ASC LIMIT $5",
            &[
                &start,
                &before,
                &keys,
                &(UNIVERSE_MIN_SESSIONS as i64),
                &(limit as i64),
            ],
        )
        .map_err(|_| "archive_quote_read_failed")?;
    Ok((
        rows.iter().map(|row| row.get(0)).collect(),
        Some(UniverseRanking {
            rule: UNIVERSE_SELECTION,
            before,
            lookback_days: UNIVERSE_LOOKBACK_DAYS,
            min_sessions: UNIVERSE_MIN_SESSIONS,
            limit,
        }),
    ))
}

/// SHA-256 of a universe's keys sorted by key, each followed by a newline.
fn keys_sha256<'a>(keys: impl Iterator<Item = &'a String>) -> String {
    let mut text = String::new();
    for key in keys {
        text.push_str(key);
        text.push('\n');
    }
    nivra_core::replay::digest(text.as_bytes())
}

/// A pinned archive window. A tape whose events fit `max_tape_bytes` keeps the
/// events its measuring pass read, so a replay never reads the archive again;
/// a bigger one streams, holding one SQL page and one receipt.
pub(crate) struct ArchiveTape {
    pub manifest: Vec<u8>,
    body: TapeBody,
    held: Option<Vec<Event>>,
    /// A streamed tape's measuring connection, kept for its first replay pass
    /// so building and replaying the tape opens one archive connection.
    parked: Mutex<Option<Box<QuoteReplayRows>>>,
}

struct TapeBody {
    settings: crate::runtime::MarketArchiveSettings,
    sessions: Vec<SessionQuotes>,
    watermark: i64,
    /// The recorded actions every receipt before its ex-date is restated by.
    actions: BTreeMap<String, Vec<RecordedAction>>,
}

pub(crate) fn archive_window_tape(
    c: &Config,
    window: &ArchiveWindow,
    capital: Amount,
    limits: TapeLimits,
    universe_size: usize,
) -> std::result::Result<(Option<ArchiveTape>, ArchiveWindowReport), ArchiveTapeError> {
    archive_window_tape_with(
        c,
        window,
        capital,
        limits,
        |db, day| {
            nivra_store::market_archive::session_universe(db, day)
                .map_err(|_| "archive_quote_read_failed".to_string())?
                .ok_or_else(|| "candidate_archive_universe_unavailable".into())
        },
        |db, universe, before| ranked_universe(db, universe, before, universe_size),
    )
}

#[cfg(test)]
pub(crate) fn archive_window_tape_with_universe(
    c: &Config,
    window: &ArchiveWindow,
    capital: Amount,
    limits: TapeLimits,
    instruments: &[Instrument],
) -> std::result::Result<(Option<ArchiveTape>, ArchiveWindowReport), ArchiveTapeError> {
    archive_window_tape_with(
        c,
        window,
        capital,
        limits,
        |_, _| Ok(instruments.to_vec()),
        |_, universe, _| Ok((universe.keys().cloned().collect(), None)),
    )
}

fn archive_window_tape_with(
    c: &Config,
    window: &ArchiveWindow,
    capital: Amount,
    limits: TapeLimits,
    mut resolve_universe: impl FnMut(
        &mut nivra_store::market_archive::ArchiveClient,
        NaiveDate,
    ) -> std::result::Result<Vec<Instrument>, ArchiveTapeError>,
    mut scope_universe: impl FnMut(
        &mut nivra_store::market_archive::ArchiveClient,
        &BTreeMap<String, Instrument>,
        NaiveDate,
    ) -> std::result::Result<
        (Vec<String>, Option<UniverseRanking>),
        ArchiveTapeError,
    >,
) -> std::result::Result<(Option<ArchiveTape>, ArchiveWindowReport), ArchiveTapeError> {
    if !limits.validate() {
        return Err("candidate_execution_tape_invalid".into());
    }
    let settings = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db =
        super::super::market_archive::connect(settings).map_err(|_| "archive_connection_failed")?;
    let latest = quote_watermark(&mut db).map_err(|_| "archive_quote_read_failed")?;
    let watermark = window.receipt_id.unwrap_or(latest);
    if !(0..=latest).contains(&watermark) {
        return Err("candidate_archive_watermark_invalid".into());
    }
    let mut report = ArchiveWindowReport {
        as_of_receipt_id: watermark,
        sessions: Vec::new(),
        missing_sessions: Vec::new(),
        universe: ArchiveUniverseReport {
            names: 0,
            keys_sha256: String::new(),
            ranking: None,
        },
        receipts: 0,
        observations: 0,
    };
    let mut covered = Vec::new();
    let mut union = BTreeMap::<String, Instrument>::new();
    let (mut max_gap_ms, mut previous_ms) = (0i64, None::<i64>);
    for (day, from, to) in window.sessions(c)? {
        report.sessions.push(day);
        let Some(coverage) = quote_replay_coverage(&mut db, from, to, watermark)
            .map_err(|_| "archive_quote_read_failed")?
        else {
            report.missing_sessions.push(day);
            continue;
        };
        if coverage.backfill_required {
            return Err("archive_quote_backfill_required".into());
        }
        let instruments = resolve_universe(&mut db, day)?;
        if instruments.is_empty() {
            return Err("candidate_archive_universe_unavailable".into());
        }
        let mut per_session = BTreeMap::new();
        for instrument in instruments {
            union
                .entry(instrument.key.clone())
                .or_insert_with(|| instrument.clone());
            per_session.insert(instrument.key.clone(), instrument);
        }
        if let Some(previous) = previous_ms {
            max_gap_ms = max_gap_ms.max(coverage.first_ms.saturating_sub(previous));
        }
        max_gap_ms = max_gap_ms.max(coverage.max_gap_ms);
        previous_ms = Some(coverage.last_ms);
        covered.push((from, to, per_session));
    }
    if covered.is_empty() {
        return Ok((None, report));
    }
    let first = report.sessions[0];
    let last = *report.sessions.last().expect("nonempty sessions");
    // Scope before checking metadata: a name a strategy can never be handed
    // must not refuse the tape when its metadata changes.
    let (ranked, ranking) = scope_universe(&mut db, &union, first)?;
    let mut universe = BTreeMap::<String, Instrument>::new();
    for key in ranked {
        if let Some(instrument) = union.get(&key) {
            universe.insert(key, instrument.clone());
        }
    }
    if universe.is_empty() {
        return Err("candidate_archive_replay_universe_unavailable".into());
    }
    let mut sessions = Vec::with_capacity(covered.len());
    for (from, to, per_session) in covered {
        let instruments = per_session
            .into_iter()
            .filter(|(key, _)| universe.contains_key(key))
            .map(|(key, instrument)| {
                if universe[&key] != instrument {
                    return Err("candidate_archive_instrument_changed".into());
                }
                Ok((key, instrument))
            })
            .collect::<std::result::Result<BTreeMap<_, _>, ArchiveTapeError>>()?;
        sessions.push(SessionQuotes {
            from,
            to,
            instruments,
        });
    }
    // The window's recorded actions restate every receipt printed before the
    // ex-date, so a split reads as continuity rather than a 50% drop.
    let keys = universe.keys().map(String::as_str).collect::<Vec<_>>();
    let recorded = corporate_actions(&mut db, &keys, first, last)
        .map_err(|_| "archive_quote_read_failed".to_string())?;
    let recorded = recorded
        .iter()
        .map(|row| {
            row.action()
                .map_err(|_| "corporate_action_rule_mismatch".to_string())
        })
        .collect::<std::result::Result<Vec<_>, String>>()?;
    let applied = applied_for(window.price_basis, &recorded).map_err(str::to_string)?;
    let summary = AppliedActions::of(applied);
    let mut actions = BTreeMap::<String, Vec<RecordedAction>>::new();
    for action in applied {
        actions
            .entry(action.key.clone())
            .or_default()
            .push(action.clone());
    }
    // Prepared average volumes feed `rel_volume_tod` as the live history
    // preparation does (#52).
    let avg_daily_volumes = prepared_daily_volumes(&mut db, &keys, first)?;
    report.universe = ArchiveUniverseReport {
        names: universe.len(),
        keys_sha256: keys_sha256(universe.keys()),
        ranking,
    };
    // Measure before building the manifest: a tape over a bound is refused
    // with the numbers, and the report it names is the one that ran.
    let body = TapeBody {
        settings: settings.clone(),
        sessions,
        watermark,
        actions,
    };
    // The measuring pass reads on the connection that resolved the window.
    let (size, held, rows) = body.measure(db, limits.max_tape_bytes)?;
    report.receipts = size.receipts;
    report.observations = size.observations;
    if let Some(code) = tape_over_limit(size, limits) {
        return Err(ArchiveTapeError::OverLimit(Box::new(TapeRefusal {
            code,
            limits,
            archive_window: report,
        })));
    }
    // Paper manifests use previous_session as the lower bound for event dates.
    let previous_session = if first < last {
        first
    } else {
        last.pred_opt().ok_or("candidate_execution_tape_invalid")?
    };
    let manifest = serde_json::to_vec(&ArchiveManifest {
        schema: 1,
        session: last,
        previous_session,
        capital,
        universe: universe.values().collect(),
        avg_daily_volumes: &avg_daily_volumes,
        synthetic: false,
        max_observation_gap_ms: max_gap_ms.max(1),
        paper_costs: None,
        execution: ArchiveExecution {
            session_start_minute: c.execution.session_start_minute,
            session_end_minute: c.execution.session_end_minute,
        },
        provenance: ArchiveProvenance {
            source: "market_archive_read_only",
            archive_window: &report,
            corporate_actions: CorporateActionProvenance {
                price_basis: window.price_basis.as_str(),
                count: summary.count,
                ex_dates: &summary.ex_dates,
                kinds: &summary.kinds,
            },
            research_capital_assumption: true,
            research_costs_assumption: true,
            account_funds_claim: false,
            legacy_quote_purpose_unknown: 0,
            max_observation_gap_ms_semantics: "observed_max_receipt_gap_not_an_engine_tolerance",
        },
    })
    .map_err(|_| "candidate_execution_tape_invalid".to_string())?;
    nivra_cli::strategy_archive::manifest_identity(&manifest)?;
    Ok((
        Some(ArchiveTape {
            manifest,
            parked: Mutex::new(held.is_none().then(|| Box::new(rows))),
            body,
            held,
        }),
        report,
    ))
}

/// A paper tape manifest, typed so the bytes come from the fields rather than
/// an intermediate JSON tree.
#[derive(Serialize)]
struct ArchiveManifest<'a> {
    schema: u8,
    session: NaiveDate,
    previous_session: NaiveDate,
    capital: Amount,
    universe: Vec<&'a Instrument>,
    avg_daily_volumes: &'a BTreeMap<String, nivra_cli::strategy_archive::AverageDailyVolume>,
    synthetic: bool,
    max_observation_gap_ms: i64,
    paper_costs: Option<nivra_core::finance::CostStack>,
    execution: ArchiveExecution,
    provenance: ArchiveProvenance<'a>,
}

#[derive(Serialize)]
struct ArchiveExecution {
    session_start_minute: u32,
    session_end_minute: u32,
}

#[derive(Serialize)]
struct ArchiveProvenance<'a> {
    source: &'static str,
    archive_window: &'a ArchiveWindowReport,
    corporate_actions: CorporateActionProvenance<'a>,
    research_capital_assumption: bool,
    research_costs_assumption: bool,
    account_funds_claim: bool,
    legacy_quote_purpose_unknown: u32,
    max_observation_gap_ms_semantics: &'static str,
}

#[derive(Serialize)]
struct CorporateActionProvenance<'a> {
    price_basis: &'a str,
    count: usize,
    ex_dates: &'a [NaiveDate],
    kinds: &'a [String],
}

impl TapeBody {
    /// A pass from the first session on `rows`, a connection whose earlier
    /// pass finished, or on a new connection.
    fn stream(
        &self,
        rows: Option<QuoteReplayRows>,
    ) -> std::result::Result<ArchiveStream<'_>, String> {
        let rows = match rows {
            Some(rows) => rows,
            None => QuoteReplayRows::new(
                super::super::market_archive::connect(&self.settings)
                    .map_err(|_| "archive_connection_failed")?,
            ),
        };
        Ok(ArchiveStream {
            tape: self,
            rows,
            session: 0,
            started: false,
            next: None,
            circuits: BTreeMap::new(),
        })
    }

    /// Count one full pass: the exact size the bounds are checked against,
    /// measured before the strategy runs. The pass keeps its events while
    /// their heap stays within `budget`, so the replay reads them instead of
    /// the archive; past it they are dropped and the rest of the pass only
    /// counts, running every check a built event runs without building it.
    /// The finished connection comes back for a replay pass to reuse.
    fn measure(
        &self,
        db: ArchiveClient,
        budget: u64,
    ) -> std::result::Result<(TapeSize, Option<Vec<Event>>, QuoteReplayRows), String> {
        let mut stream = self.stream(Some(QuoteReplayRows::new(db)))?;
        let mut size = TapeSize::default();
        let mut held = Some(Vec::new());
        let mut held_bytes = 0u64;
        loop {
            let mut observations = Vec::new();
            let Some(head) = stream.read_receipt(held.is_some().then_some(&mut observations))?
            else {
                break;
            };
            size.receipts += 1;
            size.observations += head.observations;
            if let Some(events) = &mut held {
                let event = head.event(observations);
                held_bytes = held_bytes.saturating_add(heap_bytes(&event));
                if held_bytes > budget {
                    held = None;
                } else {
                    events.push(event);
                }
            }
        }
        Ok((size, held, stream.rows))
    }
}

/// The heap one decoded event occupies, allocator overhead aside.
fn heap_bytes(event: &Event) -> u64 {
    let observations = event.observations.iter().map(|o| {
        std::mem::size_of::<Observation>()
            + o.key.capacity()
            + o.archive_sha256.as_ref().map_or(0, String::capacity)
            + o.purpose.as_ref().map_or(0, String::capacity)
            + o.quote.deeper_bids.capacity() * std::mem::size_of::<BidLevel>()
    });
    (std::mem::size_of::<Event>() + observations.sum::<usize>()) as u64
}

impl ArchiveTape {
    /// A fresh pass over the tape, in the measuring pass's order.
    pub(crate) fn events(&self) -> std::result::Result<ArchiveEvents<'_>, String> {
        Ok(match &self.held {
            Some(events) => ArchiveEvents::Held(events.iter()),
            None => {
                let parked = self
                    .parked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .map(|rows| *rows);
                ArchiveEvents::Streamed(Box::new(self.body.stream(parked)?))
            }
        })
    }

    /// Whether a replay reads the events the measuring pass kept.
    #[cfg(test)]
    pub(crate) fn held(&self) -> bool {
        self.held.is_some()
    }
}

/// One pass over a tape: the measured events, or a new archive read.
pub(crate) enum ArchiveEvents<'a> {
    Held(std::slice::Iter<'a, Event>),
    Streamed(Box<ArchiveStream<'a>>),
}

impl Iterator for ArchiveEvents<'_> {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Held(events) => events.next().cloned().map(Ok),
            Self::Streamed(stream) => stream.next(),
        }
    }
}

pub(crate) struct ArchiveStream<'a> {
    tape: &'a TapeBody,
    rows: QuoteReplayRows,
    session: usize,
    started: bool,
    next: Option<ReplayQuote>,
    /// The last REST circuit bands per key. A pushed frame carries none, and a
    /// screening receipt must not erase a band a live screen already knew.
    circuits: BTreeMap<String, (i64, i64)>,
}

/// A receipt with at least one usable row.
struct ReceiptHead {
    at: i64,
    screening: bool,
    observations: usize,
}

impl ReceiptHead {
    fn event(self, observations: Vec<Observation>) -> Event {
        Event {
            at: self.at,
            available_at: self.at,
            kind: if self.screening {
                EventKind::Screen
            } else {
                EventKind::Protection
            },
            observations,
        }
    }
}

impl ArchiveStream<'_> {
    /// The next receipt with a usable row. Its observations go to `out` in key
    /// order; without `out` the rows are checked and counted but not built.
    fn read_receipt(
        &mut self,
        mut out: Option<&mut Vec<Observation>>,
    ) -> std::result::Result<Option<ReceiptHead>, &'static str> {
        let failed = |_| "archive_quote_read_failed";
        let tape = self.tape;
        while let Some(session) = tape.sessions.get(self.session) {
            if !self.started {
                self.rows
                    .start_session(session.from, session.to, tape.watermark)
                    .map_err(failed)?;
                self.started = true;
            }
            let first = match self.next.take() {
                Some(row) => Some(row),
                None => self.rows.next_row().map_err(failed)?,
            };
            let Some(mut row) = first else {
                self.session += 1;
                self.started = false;
                continue;
            };
            let mut head = ReceiptHead {
                at: row.receipt_ms,
                screening: row.screening,
                observations: 0,
            };
            let receipt_id = row.receipt_id;
            let sha256 = out
                .is_some()
                .then(|| nivra_core::hash::hex_encode(&row.receipt_sha256));
            loop {
                let actions = tape
                    .actions
                    .get(&row.key)
                    .map_or([].as_slice(), Vec::as_slice);
                let circuits = self.circuits(&row);
                if let Some(i) = session.instruments.get(&row.key)
                    && let Some(checked) = check_observation(&row, i, circuits, actions)?
                {
                    head.observations += 1;
                    if let (Some(out), Some(sha256)) = (out.as_deref_mut(), &sha256) {
                        out.push(checked.observation(row, sha256));
                    }
                }
                match self.rows.next_row().map_err(failed)? {
                    Some(next) if next.receipt_id == receipt_id && next.receipt_ms == head.at => {
                        row = next;
                    }
                    next => {
                        self.next = next;
                        break;
                    }
                }
            }
            if head.observations > 0 {
                if let Some(out) = out {
                    // Rows arrive in receipt order; keys order them within one.
                    out.sort_by(|a, b| a.key.cmp(&b.key));
                }
                return Ok(Some(head));
            }
        }
        Ok(None)
    }
}

impl ArchiveStream<'_> {
    fn circuits(&mut self, row: &ReplayQuote) -> (i64, i64) {
        match (row.lower_circuit, row.upper_circuit) {
            (Some(lower), Some(upper)) => {
                match self.circuits.get_mut(&row.key) {
                    Some(known) => *known = (lower, upper),
                    None => {
                        self.circuits.insert(row.key.clone(), (lower, upper));
                    }
                }
                (lower, upper)
            }
            _ => self.circuits.get(&row.key).copied().unwrap_or((0, 0)),
        }
    }
}

impl Iterator for ArchiveStream<'_> {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut observations = Vec::new();
        match self.read_receipt(Some(&mut observations)) {
            Ok(head) => head.map(|head| Ok(head.event(observations))),
            Err(error) => {
                self.session = self.tape.sessions.len();
                Some(Err(error.into()))
            }
        }
    }
}

/// A pushed frame's deeper bids only reach the tape when the live book could
/// have executed on them: on the tick grid and no higher than the touch.
fn replay_deeper_bids(row: &ReplayQuote, grid: &CashOrderGrid, bid: Price) -> Vec<BidLevel> {
    let mut previous = bid;
    row.deeper_bids
        .iter()
        .filter_map(|level| {
            let price = Price::try_from(Amount::from_paise(level.price)).ok()?;
            let units = u64::try_from(level.units).ok().filter(|units| *units > 0)?;
            if price > previous || grid.validate(1, price).is_err() {
                return None;
            }
            previous = price;
            Some(BidLevel { price, units })
        })
        .take(4)
        .collect()
}

/// The restated figures of a row that passed every check a replayed
/// observation needs. Building one from them cannot fail.
struct CheckedRow {
    grid: CashOrderGrid,
    bid: Price,
    ask: Price,
    bid_units: u64,
    ask_units: u64,
    volume: u64,
    session_vwap: Option<Price>,
    lower_circuit_limit: Amount,
    upper_circuit_limit: Amount,
}

/// Check one archived row against its instrument and restate its prices.
/// `None` drops the row from the tape; an error refuses the whole tape.
fn check_observation(
    row: &ReplayQuote,
    i: &Instrument,
    circuits: (i64, i64),
    actions: &[RecordedAction],
) -> std::result::Result<Option<CheckedRow>, &'static str> {
    let day = nivra_core::time::ist_date(row.receipt_ms);
    let price = |paise: i64| -> std::result::Result<Amount, &'static str> {
        Ok(Amount::from_paise(adjust_paise(paise, day, actions)?))
    };
    let Ok(bid) = price(row.bid)
        .and_then(|amount| Price::try_from(amount).map_err(|_| "corporate_action_price_invalid"))
    else {
        return Ok(None);
    };
    let Ok(ask) = price(row.ask)
        .and_then(|amount| Price::try_from(amount).map_err(|_| "corporate_action_price_invalid"))
    else {
        return Ok(None);
    };
    let grid = CashOrderGrid::new(1, i.tick).map_err(|_| "corporate_action_price_invalid")?;
    if bid > ask || grid.validate(1, bid).is_err() || grid.validate(1, ask).is_err() {
        return Ok(None);
    }
    let (Some(bid_units), Some(ask_units), Ok(volume)) = (
        u64::try_from(row.bid_qty).ok(),
        u64::try_from(row.ask_qty).ok(),
        u64::try_from(row.volume),
    ) else {
        return Ok(None);
    };
    // The archive stores whole paise, so the restated VWAP never leaves the
    // exact integer path an archived price already takes.
    let session_vwap = row
        .fields
        .session_vwap
        .filter(|paise| *paise > 0)
        .map(|paise| {
            Price::try_from(Amount::from_paise(adjust_paise(paise, day, actions)?))
                .map_err(|_| "corporate_action_price_invalid")
        })
        .transpose()?;
    // A pushed frame carries no circuit bands; it reuses the last REST read's,
    // which a split must restate the same way as a price. When neither the
    // frame nor an earlier REST read has a positive band, keep Amount::ZERO
    // (absent) instead of feeding 0 paise into corporate-action restatement.
    let band = |raw: Option<i64>, fallback: i64| -> std::result::Result<Amount, &'static str> {
        let paise = raw.filter(|value| *value > 0).unwrap_or(fallback);
        if paise <= 0 {
            return Ok(Amount::ZERO);
        }
        price(paise)
    };
    Ok(Some(CheckedRow {
        grid,
        bid,
        ask,
        bid_units,
        ask_units,
        volume,
        session_vwap,
        lower_circuit_limit: band(row.lower_circuit, circuits.0)?,
        upper_circuit_limit: band(row.upper_circuit, circuits.1)?,
    }))
}

impl CheckedRow {
    fn observation(self, row: ReplayQuote, sha256: &str) -> Observation {
        Observation {
            quote: Quote {
                bid: self.bid,
                ask: self.ask,
                bid_units: self.bid_units,
                deeper_bids: replay_deeper_bids(&row, &self.grid, self.bid),
                ask_units: self.ask_units,
                source: row.source_ms,
                receipt: row.receipt_ms,
            },
            lower_circuit_limit: self.lower_circuit_limit,
            upper_circuit_limit: self.upper_circuit_limit,
            volume: self.volume,
            session_vwap: self.session_vwap,
            total_buy_quantity: row.fields.total_buy_qty.and_then(|qty| qty.try_into().ok()),
            total_sell_quantity: row
                .fields
                .total_sell_qty
                .and_then(|qty| qty.try_into().ok()),
            archive_sha256: Some(sha256.to_owned()),
            event_at_ms: None,
            available_at_ms: None,
            purpose: Some(
                if row.screening {
                    "scanner"
                } else {
                    "execution_or_protection"
                }
                .into(),
            ),
            key: row.key,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_store::market_archive::ReplayQuoteFields;

    #[test]
    fn pushed_quote_without_prior_circuit_band_keeps_zero_instead_of_failing() {
        let row = ReplayQuote {
            receipt_ms: 1_796_631_000_000,
            receipt_id: 1,
            key: "NSE_EQ|INE002A01018".into(),
            source_ms: 1_796_630_999_500,
            screening: false,
            pushed: true,
            bid: 10_000,
            ask: 10_005,
            bid_qty: 100,
            ask_qty: 100,
            volume: 1_000,
            lower_circuit: None,
            upper_circuit: None,
            open_interest: None,
            deeper_bids: Vec::new(),
            fields: ReplayQuoteFields {
                session_vwap: None,
                total_buy_qty: None,
                total_sell_qty: None,
            },
            receipt_sha256: [0; 32],
        };
        let instrument = Instrument {
            key: row.key.clone(),
            symbol: "RELIANCE".into(),
            series: "EQ".into(),
            etf: false,
            tick: Price::try_from(Amount::from_paise(5)).unwrap(),
        };

        let obs = check_observation(&row, &instrument, (0, 0), &[])
            .expect("missing circuit band must not fail corporate-action adjustment")
            .expect("valid pushed quote must produce an observation")
            .observation(row, "deadbeef");
        assert_eq!(obs.lower_circuit_limit, Amount::ZERO);
        assert_eq!(obs.upper_circuit_limit, Amount::ZERO);
    }
}
