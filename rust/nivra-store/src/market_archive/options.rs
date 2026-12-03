//! Bounded option evidence. A poll stores the whole requested set together,
//! including empty touches, so replay can distinguish a gap from a price.
use super::{Client, Result};
use chrono::NaiveDate;
use nivra_core::{execution::Quote, finance::Price, market::OptionContract};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OptionSpot {
    pub key: String,
    pub price: Price,
    pub source_ms: i64,
    pub receipt_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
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

#[derive(Debug, Serialize, Deserialize)]
pub struct OptionPoll {
    pub requested_ms: i64,
    pub spot: Option<OptionSpot>,
    pub rows: Vec<OptionObservation>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GateCandidate {
    pub instrument_key: String,
    pub quote: Quote,
    pub offset: i64,
    pub spread_ticks: u64,
    pub depth_lots: u64,
    pub round_trip_cost_bps: f64,
    pub tradable: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GateObservation {
    pub spot: Option<OptionSpot>,
    pub candidates: Vec<GateCandidate>,
    /// Exact chain and triggers shown to the gate, with effective thresholds.
    pub input: Value,
    /// The recorded gate answer, with validated rank and dropped rows.
    pub verdict: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OptionGap {
    pub reason: String,
}

#[derive(Debug)]
pub enum OptionEvidence {
    Master(ContractMaster),
    Poll(OptionPoll),
    Held(OptionPoll),
    Gate(GateObservation),
    Gap(OptionGap),
    CaptureGap(OptionGap),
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

#[cfg(test)]
mod tests {
    use super::select_cohort_times;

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
}
