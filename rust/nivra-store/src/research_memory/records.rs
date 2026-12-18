//! The record's typed rows and the readers that map SQLite rows onto them.
use chrono::NaiveDate;
use serde::Serialize;

/// One immutable finding. `arena`, `candidate_id`, `idea_id` and `family`
/// name what it is about; all may be absent for an unattached observation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub id: i64,
    pub arena: Option<String>,
    pub candidate_id: Option<i64>,
    pub idea_id: Option<i64>,
    pub family: Option<i64>,
    pub kind: String,
    pub claim: String,
    pub scope: String,
    pub counterevidence: String,
    pub next_test: String,
    pub evidence_digest: Option<String>,
    pub created_at_ms: i64,
}

pub struct NewFinding<'a> {
    pub arena: Option<&'a str>,
    pub candidate_id: Option<i64>,
    pub idea_id: Option<i64>,
    pub family: Option<i64>,
    pub kind: &'a str,
    pub claim: &'a str,
    pub scope: &'a str,
    pub counterevidence: &'a str,
    pub next_test: &'a str,
    pub evidence_digest: Option<&'a str>,
    pub now: i64,
}

/// A bounded, newest-first finding read.
#[derive(Default)]
pub struct FindingQuery<'a> {
    pub kind: Option<&'a str>,
    pub arena: Option<&'a str>,
    pub family: Option<i64>,
    pub candidate_id: Option<i64>,
    pub before_id: Option<i64>,
    pub limit: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillRevision {
    pub name: String,
    pub digest: String,
    pub parent_digest: Option<String>,
    pub finding_ids: Vec<i64>,
    pub status: String,
    pub decision_reason: Option<String>,
    pub reviewer: Option<String>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub owner: String,
    pub generation: i64,
    pub expires_at_ms: i64,
}

pub(super) fn date(text: String) -> rusqlite::Result<NaiveDate> {
    text.parse().map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(super) fn finding_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Finding> {
    Ok(Finding {
        id: row.get(0)?,
        arena: row.get(1)?,
        candidate_id: row.get(2)?,
        idea_id: row.get(3)?,
        family: row.get(4)?,
        kind: row.get(5)?,
        claim: row.get(6)?,
        scope: row.get(7)?,
        counterevidence: row.get(8)?,
        next_test: row.get(9)?,
        evidence_digest: row.get(10)?,
        created_at_ms: row.get(11)?,
    })
}
pub(super) const FINDING: &str = "SELECT id,arena,candidate_id,idea_id,family,kind,claim,scope,counterevidence,next_test,evidence_digest,created_at_ms FROM finding";

pub(super) fn skill_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillRevision> {
    let ids: String = row.get(3)?;
    Ok(SkillRevision {
        name: row.get(0)?,
        digest: row.get(1)?,
        parent_digest: row.get(2)?,
        finding_ids: serde_json::from_str(&ids).map_err(|_| rusqlite::Error::InvalidQuery)?,
        status: row.get(4)?,
        decision_reason: row.get(5)?,
        reviewer: row.get(6)?,
        created_at_ms: row.get(7)?,
    })
}
pub(super) const SKILL: &str = "SELECT name,digest,parent_digest,finding_ids,status,decision_reason,reviewer,created_at_ms FROM skill_revision";
