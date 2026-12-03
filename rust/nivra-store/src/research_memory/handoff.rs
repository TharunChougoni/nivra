//! Persisted role-to-role handoffs for the three canonical model roles
//! (`researcher`, `reviewer`, `portfolio`).
//!
//! Each handoff records the campaign ID, source and params digests, allowed
//! evidence window, decision cutoff, verdict, run generation, expiry and
//! reason so briefs can be rebuilt from durable records after compaction,
//! recovery or model fallback.
use super::{Error, Result, Store};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// Canonical three-role split for pi model sessions.
///
/// Pre-cutover `gate` and `fno` lanes stay wired to their current options
/// mandate until a long-option algorithm qualifies in shadow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Researcher,
    Reviewer,
    Portfolio,
}

impl ModelRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Researcher => "researcher",
            Self::Reviewer => "reviewer",
            Self::Portfolio => "portfolio",
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        match text {
            "researcher" => Ok(Self::Researcher),
            "reviewer" => Ok(Self::Reviewer),
            "portfolio" => Ok(Self::Portfolio),
            _ => Err(Error("handoff_role_invalid")),
        }
    }
}

/// Input to persist one role-to-role handoff.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewHandoff {
    pub event_id: String,
    pub from_role: ModelRole,
    pub to_role: ModelRole,
    pub mandate: String,
    pub campaign_id: Option<i64>,
    pub source_digest: Option<String>,
    pub params_digest: Option<String>,
    pub evidence_from: Option<String>,
    pub evidence_to: Option<String>,
    pub decision_cutoff_ms: i64,
    pub verdict: Option<String>,
    pub run_generation: u64,
    pub expires_at_ms: Option<i64>,
    pub reason: String,
    pub created_at_ms: i64,
}

/// One persisted handoff record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRecord {
    pub id: i64,
    pub event_id: String,
    pub from_role: ModelRole,
    pub to_role: ModelRole,
    pub mandate: String,
    pub campaign_id: Option<i64>,
    pub source_digest: Option<String>,
    pub params_digest: Option<String>,
    pub evidence_from: Option<String>,
    pub evidence_to: Option<String>,
    pub decision_cutoff_ms: i64,
    pub verdict: Option<String>,
    pub run_generation: u64,
    pub expires_at_ms: Option<i64>,
    pub reason: String,
    pub created_at_ms: i64,
}

impl HandoffRecord {
    /// Validate that a persisted nomination/handoff is still valid to apply
    /// at `now_ms` under the sleeve's `current_generation`.
    pub fn validate_for_apply(
        &self,
        now_ms: i64,
        current_generation: u64,
    ) -> std::result::Result<(), &'static str> {
        if self.expires_at_ms.is_some_and(|exp| now_ms > exp) {
            return Err("handoff_nomination_expired");
        }
        if self.run_generation != current_generation {
            return Err("handoff_generation_stale");
        }
        Ok(())
    }
}

const HANDOFF_SELECT: &str = "SELECT id, event_id, from_role, to_role, mandate, campaign_id,
  source_digest, params_digest, evidence_from, evidence_to, decision_cutoff_ms,
  verdict, run_generation, expires_at_ms, reason, created_at_ms
  FROM handoff";

fn handoff_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HandoffRecord> {
    let from_text: String = row.get(2)?;
    let to_text: String = row.get(3)?;
    let from_role = ModelRole::parse(&from_text).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let to_role = ModelRole::parse(&to_text).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let generation: i64 = row.get(12)?;
    Ok(HandoffRecord {
        id: row.get(0)?,
        event_id: row.get(1)?,
        from_role,
        to_role,
        mandate: row.get(4)?,
        campaign_id: row.get(5)?,
        source_digest: row.get(6)?,
        params_digest: row.get(7)?,
        evidence_from: row.get(8)?,
        evidence_to: row.get(9)?,
        decision_cutoff_ms: row.get(10)?,
        verdict: row.get(11)?,
        run_generation: u64::try_from(generation).unwrap_or(0),
        expires_at_ms: row.get(13)?,
        reason: row.get(14)?,
        created_at_ms: row.get(15)?,
    })
}

impl Store {
    /// Persist one role-to-role handoff, deduplicating by `event_id`.
    /// Returns `Ok(None)` when `event_id` was already recorded.
    pub fn record_handoff(&self, handoff: &NewHandoff) -> Result<Option<HandoffRecord>> {
        if handoff.event_id.trim().is_empty()
            || handoff.mandate.trim().is_empty()
            || handoff.reason.trim().is_empty()
            || handoff.decision_cutoff_ms <= 0
        {
            return Err(Error("handoff_record_invalid"));
        }
        let generation =
            i64::try_from(handoff.run_generation).map_err(|_| Error("handoff_record_invalid"))?;
        let inserted = self.db.execute(
            "INSERT INTO handoff(
                event_id, from_role, to_role, mandate, campaign_id,
                source_digest, params_digest, evidence_from, evidence_to,
                decision_cutoff_ms, verdict, run_generation, expires_at_ms,
                reason, created_at_ms
             ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)
             ON CONFLICT(event_id) DO NOTHING",
            params![
                handoff.event_id,
                handoff.from_role.as_str(),
                handoff.to_role.as_str(),
                handoff.mandate,
                handoff.campaign_id,
                handoff.source_digest,
                handoff.params_digest,
                handoff.evidence_from,
                handoff.evidence_to,
                handoff.decision_cutoff_ms,
                handoff.verdict,
                generation,
                handoff.expires_at_ms,
                handoff.reason,
                handoff.created_at_ms,
            ],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        let id = self.db.last_insert_rowid();
        let record = self
            .db
            .query_row(
                &format!("{HANDOFF_SELECT} WHERE id = ?1"),
                params![id],
                handoff_row,
            )
            .optional()?;
        Ok(record)
    }

    fn has_handoff_table(&self) -> Result<bool> {
        let found: Option<String> = self
            .db
            .query_row(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'handoff'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// The newest persisted handoff targeted to `to_role` (and optional `mandate`).
    pub fn latest_handoff(
        &self,
        to_role: ModelRole,
        mandate: Option<&str>,
    ) -> Result<Option<HandoffRecord>> {
        if !self.has_handoff_table()? {
            return Ok(None);
        }
        let record = match mandate {
            Some(mandate) => self
                .db
                .query_row(
                    &format!(
                        "{HANDOFF_SELECT} WHERE to_role = ?1 AND mandate = ?2
                         ORDER BY created_at_ms DESC, id DESC LIMIT 1"
                    ),
                    params![to_role.as_str(), mandate],
                    handoff_row,
                )
                .optional()?,
            None => self
                .db
                .query_row(
                    &format!(
                        "{HANDOFF_SELECT} WHERE to_role = ?1
                         ORDER BY created_at_ms DESC, id DESC LIMIT 1"
                    ),
                    params![to_role.as_str()],
                    handoff_row,
                )
                .optional()?,
        };
        Ok(record)
    }

    /// Recent persisted handoffs targeted to `to_role`, newest first.
    pub fn handoffs_for_role(
        &self,
        to_role: ModelRole,
        limit: usize,
    ) -> Result<Vec<HandoffRecord>> {
        if !self.has_handoff_table()? {
            return Ok(Vec::new());
        }
        let cap = i64::try_from(limit.clamp(1, 50)).unwrap_or(50);
        let mut stmt = self.db.prepare(&format!(
            "{HANDOFF_SELECT} WHERE to_role = ?1
             ORDER BY created_at_ms DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![to_role.as_str(), cap], handoff_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}
