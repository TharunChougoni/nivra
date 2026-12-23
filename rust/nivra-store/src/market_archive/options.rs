//! Bounded option evidence. A poll stores the whole requested set together,
//! including empty touches, so a reader can distinguish a gap from a price.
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
    /// The exact chain and signals, with the thresholds in force.
    pub input: Value,
    /// A model's screen of this chain. Rows the host records without one carry
    /// `escalate: false`.
    pub verdict: Option<Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionGap {
    pub reason: String,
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
    let row = db.query_one(
        "SELECT count(*) FILTER (WHERE kind='master'), count(*) FILTER (WHERE kind='poll'),
                count(*) FILTER (WHERE kind='gate'),
                count(*) FILTER (WHERE kind IN ('gap','capture_gap')),
                coalesce(sum(quotes), 0), coalesce(sum(missing_quotes), 0),
                count(*) FILTER (WHERE kind='poll' AND NOT has_spot)
         FROM option_evidence WHERE session=$1",
        &[&session],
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

/// One session's recorded option tape: its contract masters (oldest first,
/// plus the newest as `master`) and every chain and held-lot poll, oldest
/// first, each at its archive time.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionTape {
    pub session: NaiveDate,
    pub master: Option<ContractMaster>,
    pub masters: Vec<TapeMaster>,
    pub polls: Vec<TapePoll>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TapeMaster {
    pub at_ms: i64,
    pub master: ContractMaster,
}

impl OptionTape {
    /// Latest recorded contract master effective at `at_ms` (falling back to
    /// the earliest recorded master or `self.master` when `masters` is empty).
    pub fn master_at(&self, at_ms: i64) -> Option<&ContractMaster> {
        self.masters
            .iter()
            .rev()
            .find(|m| m.at_ms <= at_ms)
            .or_else(|| self.masters.first())
            .map(|m| &m.master)
            .or(self.master.as_ref())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TapePoll {
    pub at_ms: i64,
    /// A read of the held lots' quotes, not the near-the-money chain.
    pub held: bool,
    pub poll: OptionPoll,
}

/// Read `session`'s option tape in one read-only snapshot.
pub fn option_tape(db: &mut Client, session: NaiveDate) -> Result<OptionTape> {
    let mut tx = db.build_transaction().read_only(true).start()?;
    tx.batch_execute("SET LOCAL statement_timeout = '60s'")?;
    let invalid = |_| "archive_option_evidence_invalid";
    let masters = tx
        .query(
            "SELECT at_ms, body FROM option_evidence WHERE session=$1 AND kind='master'
             ORDER BY at_ms ASC",
            &[&session],
        )?
        .into_iter()
        .map(|row| {
            Ok(TapeMaster {
                at_ms: row.get(0),
                master: serde_json::from_value::<ContractMaster>(row.get(1)).map_err(invalid)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let master = masters.last().map(|m| m.master.clone());
    let polls = tx
        .query(
            "SELECT at_ms, kind, body FROM option_evidence
             WHERE session=$1 AND kind IN ('poll','held') ORDER BY at_ms, kind",
            &[&session],
        )?
        .into_iter()
        .map(|row| {
            Ok(TapePoll {
                at_ms: row.get(0),
                held: row.get::<_, String>(1) == "held",
                poll: serde_json::from_value(row.get(2)).map_err(invalid)?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    tx.commit()?;
    Ok(OptionTape {
        session,
        master,
        masters,
        polls,
    })
}
