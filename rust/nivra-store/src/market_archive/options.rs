//! Bounded option evidence. A poll stores the whole requested set together,
//! including empty touches, so replay can distinguish a gap from a price.
use super::{Client, Result};
use chrono::NaiveDate;
use nivra_core::{execution::Quote, finance::Price, market::OptionContract};
use postgres::Row;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OptionSpot {
    pub key: String,
    pub price: Price,
    pub source_ms: i64,
    pub receipt_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContractMaster {
    pub contracts: Vec<OptionContract>,
    pub spot: OptionSpot,
    pub contract_sha256: String,
    pub bod_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OptionObservation {
    pub instrument_key: String,
    pub source_ms: Option<i64>,
    pub bid: Option<(Price, u64)>,
    pub ask: Option<(Price, u64)>,
    pub ltp: Option<Price>,
    pub oi: Option<u64>,
    /// The same validated two-sided touch the scanner admits.
    pub quote: Option<Quote>,
    pub gap: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OptionPoll {
    pub requested_ms: i64,
    pub spot: Option<OptionSpot>,
    pub rows: Vec<OptionObservation>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateCandidate {
    pub instrument_key: String,
    pub quote: Quote,
    pub offset: i64,
    pub spread_ticks: u64,
    pub depth_lots: u64,
    pub round_trip_cost_bps: f64,
    pub tradable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GateObservation {
    pub spot: Option<OptionSpot>,
    pub candidates: Vec<GateCandidate>,
    /// Exact chain and triggers shown to the gate, with effective thresholds.
    pub input: Value,
    /// The recorded gate answer, with validated rank and dropped rows.
    pub verdict: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionGap {
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionEvidenceKind {
    Master,
    Held,
    Poll,
    Gate,
    Gap,
    CaptureGap,
}

impl OptionEvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Master => "master",
            Self::Held => "held",
            Self::Poll => "poll",
            Self::Gate => "gate",
            Self::Gap => "gap",
            Self::CaptureGap => "capture_gap",
        }
    }

    /// Deterministic as-of tie-breaker when different event kinds share `at_ms`.
    pub fn order_rank(self) -> u8 {
        match self {
            Self::Master => 0,
            Self::Held => 1,
            Self::Poll => 2,
            Self::Gate => 3,
            Self::Gap => 4,
            Self::CaptureGap => 5,
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "master" => Ok(Self::Master),
            "held" => Ok(Self::Held),
            "poll" => Ok(Self::Poll),
            "gate" => Ok(Self::Gate),
            "gap" => Ok(Self::Gap),
            "capture_gap" => Ok(Self::CaptureGap),
            _ => Err("option_evidence_kind_invalid".into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "body", rename_all = "snake_case")]
pub enum OptionEvidence {
    Master(ContractMaster),
    Poll(OptionPoll),
    Held(OptionPoll),
    Gate(GateObservation),
    Gap(OptionGap),
    CaptureGap(OptionGap),
}

impl OptionEvidence {
    pub fn kind(&self) -> OptionEvidenceKind {
        match self {
            Self::Master(_) => OptionEvidenceKind::Master,
            Self::Poll(_) => OptionEvidenceKind::Poll,
            Self::Held(_) => OptionEvidenceKind::Held,
            Self::Gate(_) => OptionEvidenceKind::Gate,
            Self::Gap(_) => OptionEvidenceKind::Gap,
            Self::CaptureGap(_) => OptionEvidenceKind::CaptureGap,
        }
    }

    pub fn observation_count(&self) -> usize {
        match self {
            Self::Poll(poll) | Self::Held(poll) => poll.rows.len(),
            Self::Gate(_) | Self::Master(_) | Self::Gap(_) | Self::CaptureGap(_) => 0,
        }
    }
}

pub fn write_option_evidence(
    db: &mut Client,
    session: NaiveDate,
    at_ms: i64,
    evidence: &OptionEvidence,
) -> Result<()> {
    let (quotes, missing_quotes, has_spot) = match evidence {
        OptionEvidence::Poll(poll) | OptionEvidence::Held(poll) => {
            let quotes = poll.rows.iter().filter(|row| row.quote.is_some()).count();
            (
                i32::try_from(quotes)?,
                i32::try_from(poll.rows.len() - quotes)?,
                poll.spot.is_some(),
            )
        }
        _ => (0, 0, false),
    };
    let (kind, body) = match evidence {
        OptionEvidence::Master(v) => ("master", serde_json::to_value(v)?),
        OptionEvidence::Poll(v) => ("poll", serde_json::to_value(v)?),
        OptionEvidence::Held(v) => ("held", serde_json::to_value(v)?),
        OptionEvidence::Gate(v) => ("gate", serde_json::to_value(v)?),
        OptionEvidence::Gap(v) => ("gap", serde_json::to_value(v)?),
        OptionEvidence::CaptureGap(v) => ("capture_gap", serde_json::to_value(v)?),
    };
    let inserted = db.execute(
        "INSERT INTO option_evidence (session,at_ms,kind,body,quotes,missing_quotes,has_spot)
         VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
        &[
            &session,
            &at_ms,
            &kind,
            &body,
            &quotes,
            &missing_quotes,
            &has_spot,
        ],
    )?;
    if inserted == 0
        && !db
            .query_one(
                "SELECT body=$4 FROM option_evidence WHERE session=$1 AND at_ms=$2 AND kind=$3",
                &[&session, &at_ms, &kind, &body],
            )?
            .get::<_, bool>(0)
    {
        return Err("archive_option_evidence_conflict".into());
    }
    Ok(())
}

/// The most gate observations one replay cohort holds. A normal session
/// records one gate turn per F&O signal, far more than this, so the reader
/// keeps a deterministic sample rather than refusing the session. The bound
/// keeps a replay's gate, contract and exit reads proportional to the cap and
/// not to the session's signal count.
pub const MAX_GATE_OBSERVATIONS: usize = 128;

/// One bounded gate cohort: the chosen observations in time order and how many
/// eligible observations the cap left out.
pub struct GateCohort {
    pub observations: Vec<(i64, GateObservation)>,
    pub dropped: usize,
}

/// Keep one observation per holding window, then at most `cap` of those,
/// evenly spaced from the first to the last so the sample covers the session.
/// An input already inside the cap keeps every observation.
fn select_cohort_times(times: &[i64], min_gap_ms: i64, cap: usize) -> (Vec<i64>, usize) {
    let mut eligible = Vec::new();
    let mut next = 0;
    for at in times {
        if *at < next {
            continue;
        }
        next = at.saturating_add(min_gap_ms);
        eligible.push(*at);
    }
    if eligible.len() <= cap {
        return (eligible, 0);
    }
    let dropped = eligible.len() - cap;
    if cap == 0 {
        return (Vec::new(), eligible.len());
    }
    if cap == 1 {
        return (vec![eligible[0]], dropped);
    }
    let last = eligible.len() - 1;
    let kept = (0..cap)
        .map(|index| eligible[index * last / (cap - 1)])
        .collect();
    (kept, dropped)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OptionCoverage {
    pub masters: i64,
    pub polls: i64,
    pub gates: i64,
    pub gaps: i64,
    pub quotes: i64,
    pub missing_quotes: i64,
    pub polls_without_spot: i64,
}

pub fn option_coverage(db: &mut Client, session: NaiveDate) -> Result<OptionCoverage> {
    option_coverage_at(db, session, i64::MAX)
}

pub fn option_coverage_at(
    db: &mut Client,
    session: NaiveDate,
    watermark: i64,
) -> Result<OptionCoverage> {
    let row = db.query_one(
        "SELECT count(*) FILTER (WHERE kind='master'), count(*) FILTER (WHERE kind='poll'),
                count(*) FILTER (WHERE kind='gate'),
                count(*) FILTER (WHERE kind IN ('gap','capture_gap')),
                coalesce(sum(quotes), 0), coalesce(sum(missing_quotes), 0),
                count(*) FILTER (WHERE kind='poll' AND NOT has_spot)
         FROM option_evidence WHERE session=$1 AND id <= $2",
        &[&session, &watermark],
    )?;
    Ok(OptionCoverage {
        masters: row.get(0),
        polls: row.get(1),
        gates: row.get(2),
        gaps: row.get(3),
        quotes: row.get(4),
        missing_quotes: row.get(5),
        polls_without_spot: row.get(6),
    })
}

/// The visible tail of a session when its research cohort was sealed.
pub fn option_watermark(db: &mut Client, session: NaiveDate) -> Result<i64> {
    Ok(db
        .query_one(
            "SELECT coalesce(max(id),0) FROM option_evidence WHERE session=$1",
            &[&session],
        )?
        .get(0))
}

/// One sealed session's gate cohort, bounded by `MAX_GATE_OBSERVATIONS`.
/// Only the chosen bodies are read, so memory follows the cap rather than the
/// session. The selection is pure and deterministic: a replay and its later
/// verification choose the same observations from the same rows.
pub fn option_gate_cohort(
    db: &mut Client,
    session: NaiveDate,
    watermark: i64,
    min_gap_ms: i64,
) -> Result<GateCohort> {
    let times = db.query(
        "SELECT at_ms FROM option_evidence WHERE session=$1 AND kind='gate' AND id <= $2
         ORDER BY at_ms",
        &[&session, &watermark],
    )?;
    let times = times
        .into_iter()
        .map(|row| row.get::<_, i64>(0))
        .collect::<Vec<_>>();
    let (kept, dropped) = select_cohort_times(&times, min_gap_ms, MAX_GATE_OBSERVATIONS);
    if kept.is_empty() {
        return Ok(GateCohort {
            observations: Vec::new(),
            dropped,
        });
    }
    let rows = db.query(
        "SELECT at_ms,body FROM option_evidence
         WHERE session=$1 AND kind='gate' AND id <= $2 AND at_ms = ANY($3)
         ORDER BY at_ms",
        &[&session, &watermark, &kept],
    )?;
    if rows.len() != kept.len() {
        return Err("option_gate_cohort_incomplete".into());
    }
    Ok(GateCohort {
        observations: rows
            .into_iter()
            .map(|row| Ok((row.get(0), serde_json::from_value(row.get(1))?)))
            .collect::<Result<_>>()?,
        dropped,
    })
}

pub fn option_master(
    db: &mut Client,
    session: NaiveDate,
    observed_ms: i64,
    watermark: i64,
) -> Result<Option<ContractMaster>> {
    db.query_opt(
        "SELECT body FROM option_evidence WHERE session=$1 AND kind='master' AND at_ms <= $2 AND id <= $3
         ORDER BY at_ms DESC LIMIT 1",
        &[&session, &observed_ms, &watermark],
    )?
    .map(|row| Ok(serde_json::from_value(row.get(0))?))
    .transpose()
}

/// Read only the causal entry/exit neighborhood. A gap remains visible.
pub fn option_window(
    db: &mut Client,
    session: NaiveDate,
    from_ms: i64,
    to_ms: i64,
    watermark: i64,
) -> Result<Option<Vec<(i64, OptionPoll)>>> {
    const LIMIT: i64 = 64;
    let rows = db.query(
        "SELECT at_ms, kind, body FROM option_evidence
         WHERE session=$1 AND kind IN ('poll','gap','capture_gap') AND at_ms BETWEEN $2 AND $3 AND id <= $4
         ORDER BY at_ms,kind LIMIT $5",
        &[&session, &from_ms, &to_ms, &watermark, &(LIMIT + 1)],
    )?;
    if rows.len() as i64 > LIMIT || rows.iter().any(|row| row.get::<_, &str>(1) != "poll") {
        return Ok(None);
    }
    Ok(Some(
        rows.into_iter()
            .map(|row| Ok((row.get(0), serde_json::from_value(row.get(2))?)))
            .collect::<Result<_>>()?,
    ))
}

/// Default per-session cap on archived option evidence rows read into one tape.
pub const DEFAULT_MAX_TAPE_EVENTS: usize = 65_536;
/// Default per-session cap on decoded option poll/held row observations.
pub const DEFAULT_MAX_TAPE_OBSERVATIONS: usize = 2_000_000;
/// Bounded cursor page size for full-session option tape streaming.
const OPTION_TAPE_PAGE: usize = 256;

/// Explicit safety bounds for reading a full-session option tape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionTapeBounds {
    pub max_events: usize,
    pub max_observations: usize,
}

impl Default for OptionTapeBounds {
    fn default() -> Self {
        Self {
            max_events: DEFAULT_MAX_TAPE_EVENTS,
            max_observations: DEFAULT_MAX_TAPE_OBSERVATIONS,
        }
    }
}

impl OptionTapeBounds {
    pub fn validate(self) -> Result<()> {
        if self.max_events == 0 || self.max_observations == 0 {
            return Err("option_tape_bounds_invalid".into());
        }
        Ok(())
    }
}

/// Bounded per-session count and clock summary up to a frozen watermark.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionTapeSummary {
    pub session: NaiveDate,
    pub watermark: i64,
    pub masters: i64,
    pub polls: i64,
    pub held: i64,
    pub gates: i64,
    pub gaps: i64,
    pub capture_gaps: i64,
    pub events: i64,
    pub observations: i64,
    pub quotes: i64,
    pub missing_quotes: i64,
    pub polls_without_spot: i64,
    pub first_at_ms: Option<i64>,
    pub last_at_ms: Option<i64>,
}

impl OptionTapeSummary {
    pub fn check_bounds(&self, bounds: OptionTapeBounds) -> Result<()> {
        bounds.validate()?;
        let events = usize::try_from(self.events).map_err(|_| "option_tape_event_limit")?;
        if events > bounds.max_events {
            return Err("option_tape_event_limit".into());
        }
        let observations =
            usize::try_from(self.observations).map_err(|_| "option_tape_observation_limit")?;
        if observations > bounds.max_observations {
            return Err("option_tape_observation_limit".into());
        }
        Ok(())
    }
}

/// One typed event from `option_evidence`, bound to its archive sequence `id` and `at_ms`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OptionTapeEvent {
    pub id: i64,
    pub session: NaiveDate,
    pub at_ms: i64,
    pub evidence: OptionEvidence,
}

impl OptionTapeEvent {
    pub fn kind(&self) -> OptionEvidenceKind {
        self.evidence.kind()
    }

    pub fn observation_count(&self) -> usize {
        self.evidence.observation_count()
    }
}

/// Materialized bounded full-session option tape in deterministic as-of order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OptionSessionTape {
    pub session: NaiveDate,
    pub watermark: i64,
    pub summary: OptionTapeSummary,
    pub events: Vec<OptionTapeEvent>,
}

impl OptionSessionTape {
    /// Validate, bound, summarize, and sort a session's events into deterministic
    /// as-of replay order `(at_ms, kind_order, id)`.
    pub fn from_events(
        session: NaiveDate,
        watermark: i64,
        mut events: Vec<OptionTapeEvent>,
        bounds: OptionTapeBounds,
    ) -> Result<Self> {
        bounds.validate()?;
        if watermark < 0 {
            return Err("option_tape_watermark_invalid".into());
        }
        let mut summary = OptionTapeSummary {
            session,
            watermark,
            ..OptionTapeSummary::default()
        };
        for event in &events {
            if event.session != session || event.at_ms <= 0 || event.id <= 0 || event.id > watermark
            {
                return Err("option_tape_watermark_invalid".into());
            }
            summary.events += 1;
            summary.first_at_ms = Some(
                summary
                    .first_at_ms
                    .map_or(event.at_ms, |first| first.min(event.at_ms)),
            );
            summary.last_at_ms = Some(
                summary
                    .last_at_ms
                    .map_or(event.at_ms, |last| last.max(event.at_ms)),
            );
            match &event.evidence {
                OptionEvidence::Master(_) => summary.masters += 1,
                OptionEvidence::Poll(poll) => {
                    summary.polls += 1;
                    let q = poll.rows.iter().filter(|row| row.quote.is_some()).count();
                    summary.quotes += i64::try_from(q)?;
                    summary.missing_quotes += i64::try_from(poll.rows.len() - q)?;
                    summary.observations += i64::try_from(poll.rows.len())?;
                    if poll.spot.is_none() {
                        summary.polls_without_spot += 1;
                    }
                }
                OptionEvidence::Held(poll) => {
                    summary.held += 1;
                    let q = poll.rows.iter().filter(|row| row.quote.is_some()).count();
                    summary.quotes += i64::try_from(q)?;
                    summary.missing_quotes += i64::try_from(poll.rows.len() - q)?;
                    summary.observations += i64::try_from(poll.rows.len())?;
                }
                OptionEvidence::Gate(_) => summary.gates += 1,
                OptionEvidence::Gap(_) => summary.gaps += 1,
                OptionEvidence::CaptureGap(_) => summary.capture_gaps += 1,
            }
        }
        summary.check_bounds(bounds)?;
        events.sort_by_key(|event| (event.at_ms, event.kind().order_rank(), event.id));
        Ok(Self {
            session,
            watermark,
            summary,
            events,
        })
    }
}

/// Decode one `option_evidence` `(kind, body)` pair into a typed `OptionEvidence`.
pub fn decode_option_evidence(kind: &str, body: Value) -> Result<OptionEvidence> {
    Ok(match OptionEvidenceKind::parse(kind)? {
        OptionEvidenceKind::Master => OptionEvidence::Master(serde_json::from_value(body)?),
        OptionEvidenceKind::Held => OptionEvidence::Held(serde_json::from_value(body)?),
        OptionEvidenceKind::Poll => OptionEvidence::Poll(serde_json::from_value(body)?),
        OptionEvidenceKind::Gate => OptionEvidence::Gate(serde_json::from_value(body)?),
        OptionEvidenceKind::Gap => OptionEvidence::Gap(serde_json::from_value(body)?),
        OptionEvidenceKind::CaptureGap => OptionEvidence::CaptureGap(serde_json::from_value(body)?),
    })
}

/// Measure one sealed session's option evidence up to `watermark` without loading bodies.
pub fn option_tape_summary(
    db: &mut Client,
    session: NaiveDate,
    watermark: i64,
) -> Result<OptionTapeSummary> {
    if watermark < 0 {
        return Err("option_tape_watermark_invalid".into());
    }
    let row = db.query_one(
        "SELECT
            count(*) FILTER (WHERE kind = 'master'),
            count(*) FILTER (WHERE kind = 'poll'),
            count(*) FILTER (WHERE kind = 'held'),
            count(*) FILTER (WHERE kind = 'gate'),
            count(*) FILTER (WHERE kind = 'gap'),
            count(*) FILTER (WHERE kind = 'capture_gap'),
            count(*),
            coalesce(sum(quotes + missing_quotes) FILTER (WHERE kind IN ('poll', 'held')), 0),
            coalesce(sum(quotes) FILTER (WHERE kind IN ('poll', 'held')), 0),
            coalesce(sum(missing_quotes) FILTER (WHERE kind IN ('poll', 'held')), 0),
            count(*) FILTER (WHERE kind = 'poll' AND NOT has_spot),
            min(at_ms),
            max(at_ms)
         FROM option_evidence
         WHERE session = $1 AND id <= $2",
        &[&session, &watermark],
    )?;
    Ok(OptionTapeSummary {
        session,
        watermark,
        masters: row.get(0),
        polls: row.get(1),
        held: row.get(2),
        gates: row.get(3),
        gaps: row.get(4),
        capture_gaps: row.get(5),
        events: row.get(6),
        observations: row.get(7),
        quotes: row.get(8),
        missing_quotes: row.get(9),
        polls_without_spot: row.get(10),
        first_at_ms: row.get(11),
        last_at_ms: row.get(12),
    })
}

/// Bounded streaming cursor over one session's `option_evidence` up to a frozen
/// watermark, ordered strictly as-of `(at_ms, kind_order, id)`.
pub struct OptionTapeReader {
    db: Option<Client>,
    session: NaiveDate,
    watermark: i64,
    bounds: OptionTapeBounds,
    summary: OptionTapeSummary,
    page: VecDeque<Row>,
    more: bool,
    in_tx: bool,
    events_read: usize,
    observations_read: usize,
}

impl OptionTapeReader {
    pub fn open(
        mut db: Client,
        session: NaiveDate,
        watermark: i64,
        bounds: OptionTapeBounds,
    ) -> Result<Self> {
        bounds.validate()?;
        let summary = option_tape_summary(&mut db, session, watermark)?;
        summary.check_bounds(bounds)?;
        let has_rows = summary.events > 0;
        if has_rows {
            db.batch_execute(
                "BEGIN READ ONLY;
                 SET LOCAL work_mem = '8MB';
                 SET LOCAL max_parallel_workers_per_gather = 0;
                 SET LOCAL statement_timeout = '5min'",
            )?;
            if let Err(err) = db.query(
                "DECLARE nivra_option_tape NO SCROLL CURSOR FOR
                 SELECT id, at_ms, kind, body
                 FROM option_evidence
                 WHERE session = $1 AND id <= $2
                 ORDER BY at_ms,
                     CASE kind
                         WHEN 'master' THEN 0
                         WHEN 'held' THEN 1
                         WHEN 'poll' THEN 2
                         WHEN 'gate' THEN 3
                         WHEN 'gap' THEN 4
                         WHEN 'capture_gap' THEN 5
                         ELSE 6
                     END,
                     id",
                &[&session, &watermark],
            ) {
                let _ = db.batch_execute("ROLLBACK");
                return Err(err.into());
            }
        }
        Ok(Self {
            db: Some(db),
            session,
            watermark,
            bounds,
            summary,
            page: VecDeque::new(),
            more: has_rows,
            in_tx: has_rows,
            events_read: 0,
            observations_read: 0,
        })
    }

    pub fn summary(&self) -> &OptionTapeSummary {
        &self.summary
    }

    fn fetch_page(&mut self) -> Result<()> {
        let Some(db) = self.db.as_mut() else {
            return Err("option_tape_reader_closed".into());
        };
        let rows = db.query(
            &format!("FETCH {OPTION_TAPE_PAGE} FROM nivra_option_tape"),
            &[],
        )?;
        self.more = rows.len() == OPTION_TAPE_PAGE;
        self.page = rows.into();
        Ok(())
    }

    pub fn next_event(&mut self) -> Result<Option<OptionTapeEvent>> {
        if self.page.is_empty() && self.more {
            self.fetch_page()?;
        }
        let Some(row) = self.page.pop_front() else {
            if self.in_tx
                && let Some(db) = self.db.as_mut()
            {
                db.batch_execute("CLOSE nivra_option_tape; COMMIT")?;
                self.in_tx = false;
            }
            return Ok(None);
        };
        let id: i64 = row.get(0);
        let at_ms: i64 = row.get(1);
        let kind: &str = row.get(2);
        let body: Value = row.get(3);
        if id <= 0 || id > self.watermark || at_ms <= 0 {
            return Err("option_tape_watermark_invalid".into());
        }
        let evidence = decode_option_evidence(kind, body)?;
        self.events_read = self
            .events_read
            .checked_add(1)
            .filter(|count| *count <= self.bounds.max_events)
            .ok_or("option_tape_event_limit")?;
        self.observations_read = self
            .observations_read
            .checked_add(evidence.observation_count())
            .filter(|count| *count <= self.bounds.max_observations)
            .ok_or("option_tape_observation_limit")?;
        Ok(Some(OptionTapeEvent {
            id,
            session: self.session,
            at_ms,
            evidence,
        }))
    }

    /// Close any open cursor and return the underlying archive connection for reuse.
    pub fn finish(mut self) -> Result<Client> {
        let mut db = self.db.take().ok_or("option_tape_reader_closed")?;
        if self.in_tx {
            db.batch_execute("CLOSE nivra_option_tape; COMMIT")?;
            self.in_tx = false;
        }
        Ok(db)
    }
}

impl Drop for OptionTapeReader {
    fn drop(&mut self) {
        if self.in_tx
            && let Some(db) = self.db.as_mut()
        {
            let _ = db.batch_execute("ROLLBACK");
            self.in_tx = false;
        }
    }
}

/// Materialize one bounded full-session option tape up to `watermark` and return
/// both the tape and the archive connection.
pub fn read_option_tape(
    db: Client,
    session: NaiveDate,
    watermark: i64,
    bounds: OptionTapeBounds,
) -> Result<(OptionSessionTape, Client)> {
    let mut reader = OptionTapeReader::open(db, session, watermark, bounds)?;
    let capacity = usize::try_from(reader.summary().events).unwrap_or(0);
    let mut events = Vec::with_capacity(capacity.min(bounds.max_events));
    while let Some(event) = reader.next_event()? {
        events.push(event);
    }
    let summary = reader.summary().clone();
    let db = reader.finish()?;
    Ok((
        OptionSessionTape {
            session,
            watermark,
            summary,
            events,
        },
        db,
    ))
}

#[cfg(test)]
mod tests {
    use super::{
        ContractMaster, GateObservation, OptionEvidence, OptionGap, OptionObservation, OptionPoll,
        OptionSessionTape, OptionSpot, OptionTapeBounds, OptionTapeEvent, decode_option_evidence,
        select_cohort_times,
    };
    use chrono::NaiveDate;
    use nivra_core::{
        execution::Quote,
        finance::Price,
        market::{InstrumentKind, OptionContract},
        time::ExchangeDate,
    };
    use serde_json::json;

    /// The cohort rule a replay and its later verification share: one
    /// observation per holding window, then an evenly spaced sample from the
    /// first to the last, with the dropped count kept.
    #[test]
    fn gate_cohort_selection_is_bounded_deterministic_and_spread() {
        let gap = 14_001;
        let times: Vec<i64> = (0..300).map(|index| 1_000 + 30_000 * index).collect();
        let (kept, dropped) = select_cohort_times(&times, gap, 128);
        assert_eq!(kept.len(), 128);
        assert_eq!(dropped, 300 - 128);
        assert_eq!(kept[0], times[0]);
        assert_eq!(kept[127], times[299]);
        assert!(kept.windows(2).all(|pair| pair[1] - pair[0] >= gap));
        assert_eq!(select_cohort_times(&times, gap, 128), (kept, dropped));

        // Overlapping observations are not eligible, and a session already
        // inside the cap keeps every eligible observation.
        let sparse = select_cohort_times(&[1_000, 2_000, 20_000], gap, 8);
        assert_eq!(sparse, (vec![1_000, 20_000], 0));
        let exact = select_cohort_times(&times[..128], gap, 128);
        assert_eq!(exact.0.len(), 128);
        assert_eq!(exact.1, 0);
    }

    #[test]
    fn option_tape_orders_as_of_enforces_bounds_and_watermarks() {
        let session = NaiveDate::from_ymd_opt(2026, 10, 16).unwrap();
        let price = |v: &str| Price::parse(v).unwrap();
        let spot = OptionSpot {
            key: "NSE_INDEX|Nifty 50".into(),
            price: price("26000"),
            source_ms: 1_000,
            receipt_ms: 1_000,
        };
        let contract = OptionContract {
            key: "NSE_FO|26000CE".into(),
            symbol: "NIFTY 26000 CE 20 OCT 26".into(),
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            expiry: ExchangeDate::parse("2026-10-20").unwrap(),
            strike: price("26000"),
            option: InstrumentKind::Call,
            lot_size: 65,
            tick: price("0.05"),
            freeze_quantity: Some(1800),
            weekly: true,
        };
        let quote = Quote {
            bid: price("50"),
            ask: price("50.05"),
            bid_units: 65,
            deeper_bids: Vec::new(),
            ask_units: 65,
            source: 1_000,
            receipt: 1_000,
        };
        let obs = OptionObservation {
            instrument_key: contract.key.clone(),
            source_ms: Some(1_000),
            bid: Some((price("50"), 65)),
            ask: Some((price("50.05"), 65)),
            ltp: Some(price("50")),
            oi: Some(100),
            quote: Some(quote),
            gap: None,
        };
        let master = OptionEvidence::Master(ContractMaster {
            contracts: vec![contract],
            spot: spot.clone(),
            contract_sha256: "a".repeat(64),
            bod_sha256: "b".repeat(64),
        });
        let held = OptionEvidence::Held(OptionPoll {
            requested_ms: 990,
            spot: None,
            rows: vec![obs.clone()],
        });
        let poll = OptionEvidence::Poll(OptionPoll {
            requested_ms: 995,
            spot: Some(spot.clone()),
            rows: vec![obs],
        });
        let gate = OptionEvidence::Gate(GateObservation {
            spot: Some(spot),
            candidates: Vec::new(),
            input: json!({}),
            verdict: None,
        });
        let gap = OptionEvidence::Gap(OptionGap {
            reason: "option_duplicate_quote".into(),
        });
        let capture_gap = OptionEvidence::CaptureGap(OptionGap {
            reason: "option_capture_gap".into(),
        });

        // Verify decode_option_evidence round-trips every kind and rejects unknown kinds.
        assert_eq!(
            decode_option_evidence(
                "master",
                serde_json::to_value(match &master {
                    OptionEvidence::Master(v) => v,
                    _ => unreachable!(),
                })
                .unwrap()
            )
            .unwrap(),
            master
        );
        assert_eq!(
            decode_option_evidence(
                "held",
                serde_json::to_value(match &held {
                    OptionEvidence::Held(v) => v,
                    _ => unreachable!(),
                })
                .unwrap()
            )
            .unwrap(),
            held
        );
        assert_eq!(
            decode_option_evidence(
                "capture_gap",
                serde_json::to_value(match &capture_gap {
                    OptionEvidence::CaptureGap(v) => v,
                    _ => unreachable!(),
                })
                .unwrap()
            )
            .unwrap(),
            capture_gap
        );
        assert_eq!(
            decode_option_evidence("unknown", json!({}))
                .unwrap_err()
                .to_string(),
            "option_evidence_kind_invalid"
        );

        // Unsorted same-timestamp events must sort strictly as-of: master -> held -> poll -> gate -> gap -> capture_gap.
        let events = vec![
            OptionTapeEvent {
                id: 6,
                session,
                at_ms: 1_000,
                evidence: capture_gap,
            },
            OptionTapeEvent {
                id: 5,
                session,
                at_ms: 1_000,
                evidence: gap,
            },
            OptionTapeEvent {
                id: 4,
                session,
                at_ms: 1_000,
                evidence: gate,
            },
            OptionTapeEvent {
                id: 3,
                session,
                at_ms: 1_000,
                evidence: poll,
            },
            OptionTapeEvent {
                id: 2,
                session,
                at_ms: 1_000,
                evidence: held,
            },
            OptionTapeEvent {
                id: 1,
                session,
                at_ms: 1_000,
                evidence: master,
            },
        ];
        let tape =
            OptionSessionTape::from_events(session, 6, events.clone(), OptionTapeBounds::default())
                .unwrap();
        let kinds: Vec<_> = tape.events.iter().map(|e| e.kind().as_str()).collect();
        assert_eq!(
            kinds,
            vec!["master", "held", "poll", "gate", "gap", "capture_gap"]
        );
        assert_eq!(tape.summary.events, 6);
        assert_eq!(tape.summary.observations, 2);
        assert_eq!(tape.summary.quotes, 2);

        // Watermark and bounds enforcement fail closed with deterministic codes.
        assert_eq!(
            OptionSessionTape::from_events(session, 5, events.clone(), OptionTapeBounds::default())
                .unwrap_err()
                .to_string(),
            "option_tape_watermark_invalid"
        );
        assert_eq!(
            OptionSessionTape::from_events(
                session,
                6,
                events.clone(),
                OptionTapeBounds {
                    max_events: 5,
                    max_observations: 10
                },
            )
            .unwrap_err()
            .to_string(),
            "option_tape_event_limit"
        );
        assert_eq!(
            OptionSessionTape::from_events(
                session,
                6,
                events,
                OptionTapeBounds {
                    max_events: 10,
                    max_observations: 1
                },
            )
            .unwrap_err()
            .to_string(),
            "option_tape_observation_limit"
        );
    }
}
