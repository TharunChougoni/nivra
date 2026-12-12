//! The nightly scoreboard and the qualification it derives. One row per
//! version, sleeve, options slot and session holds the shadow result; one
//! row per version, sleeve and slot holds the rung code derived from those
//! rows, and since when.
use super::records::date;
use super::{Result, Store};
use chrono::NaiveDate;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::finance::Amount;
use nivra_core::qualification::{Evidence, Qualification, Rung, ScoreboardRow};
use rusqlite::{OptionalExtension, Row, params};
use std::collections::BTreeSet;

/// A version's derived rung as the store keeps it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QualificationRecord {
    pub version: String,
    pub sleeve: SleeveId,
    pub slot: Option<SessionSlot>,
    pub qualification: Qualification,
    /// When the version reached its current rung.
    pub at_ms: i64,
}

const SCORE: &str = "SELECT version,sleeve,slot,session,evidence,net_pnl,trades,drawdown_bps,
    actions,refusals,calls,failures,regime_tags,inconclusive,report_sha256,recorded_ms
    FROM scoreboard";

fn invalid<T>(_: T) -> rusqlite::Error {
    rusqlite::Error::InvalidQuery
}

fn slot(raw: Option<String>) -> rusqlite::Result<Option<SessionSlot>> {
    raw.map(|raw| raw.parse().map_err(invalid)).transpose()
}

fn score_row(r: &Row<'_>) -> rusqlite::Result<ScoreboardRow> {
    let count = |i| {
        r.get::<_, i64>(i)
            .and_then(|n| u64::try_from(n).map_err(invalid))
    };
    Ok(ScoreboardRow {
        version: r.get(0)?,
        sleeve: r.get::<_, String>(1)?.parse().map_err(invalid)?,
        slot: slot(r.get(2)?)?,
        session: date(r.get(3)?)?,
        evidence: Evidence::parse(&r.get::<_, String>(4)?).ok_or(rusqlite::Error::InvalidQuery)?,
        net_pnl: Amount::parse(&r.get::<_, String>(5)?).map_err(invalid)?,
        trades: count(6)?,
        drawdown_bps: count(7)?,
        actions: count(8)?,
        refusals: count(9)?,
        calls: count(10)?,
        failures: count(11)?,
        regime_tags: serde_json::from_str(&r.get::<_, String>(12)?).map_err(invalid)?,
        inconclusive: r.get(13)?,
        report_sha256: r.get(14)?,
        recorded_at_ms: r.get(15)?,
    })
}

fn count(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| super::Error("research_store_record_invalid"))
}

impl Store {
    /// Write one session's row, replacing an earlier write of the same key.
    pub fn record_score(&mut self, row: &ScoreboardRow) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO scoreboard(version,sleeve,slot,session,evidence,net_pnl,trades,
                drawdown_bps,actions,refusals,calls,failures,regime_tags,inconclusive,
                report_sha256,recorded_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
            params![
                row.version,
                row.sleeve.as_str(),
                row.slot.map(SessionSlot::as_str),
                row.session.to_string(),
                row.evidence.as_str(),
                row.net_pnl.to_string(),
                count(row.trades)?,
                count(row.drawdown_bps)?,
                count(row.actions)?,
                count(row.refusals)?,
                count(row.calls)?,
                count(row.failures)?,
                serde_json::to_string(&row.regime_tags)?,
                row.inconclusive,
                row.report_sha256,
                row.recorded_at_ms,
            ],
        )?;
        Ok(())
    }

    /// Every row of `sleeve`, oldest session first.
    pub fn scores(&self, sleeve: SleeveId) -> Result<Vec<ScoreboardRow>> {
        let mut statement = self.db.prepare(&format!(
            "{SCORE} WHERE sleeve=?1 ORDER BY session, version, ifnull(slot,'')"
        ))?;
        Ok(statement
            .query_map([sleeve.as_str()], score_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The versions, with their options slot, that already have a row for
    /// `sleeve` and `session`.
    pub fn scored(
        &self,
        sleeve: SleeveId,
        session: NaiveDate,
    ) -> Result<BTreeSet<(String, Option<SessionSlot>)>> {
        let mut statement = self
            .db
            .prepare("SELECT version, slot FROM scoreboard WHERE sleeve=?1 AND session=?2")?;
        Ok(statement
            .query_map(params![sleeve.as_str(), session.to_string()], |r| {
                Ok((r.get(0)?, slot(r.get(1)?)?))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Keep a version's derived rung. `at_ms` moves only when the rung
    /// changes. Returns whether the rung changed.
    pub fn set_qualification(
        &mut self,
        version: &str,
        sleeve: SleeveId,
        slot: Option<SessionSlot>,
        q: &Qualification,
        now: i64,
    ) -> Result<bool> {
        let tx = self.db.transaction()?;
        let previous: Option<String> = tx
            .query_row(
                "SELECT rung FROM qualification WHERE version=?1 AND sleeve=?2
                 AND ifnull(slot,'')=ifnull(?3,'')",
                params![version, sleeve.as_str(), slot.map(SessionSlot::as_str)],
                |r| r.get(0),
            )
            .optional()?;
        let changed = previous.as_deref() != Some(q.rung.as_str());
        tx.execute(
            "INSERT INTO qualification(version,sleeve,slot,rung,reason,clean_sessions,
                required_sessions,session,at_ms,updated_ms)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)
             ON CONFLICT(version,sleeve,ifnull(slot,'')) DO UPDATE SET
                rung=excluded.rung, reason=excluded.reason,
                clean_sessions=excluded.clean_sessions,
                required_sessions=excluded.required_sessions, session=excluded.session,
                at_ms=CASE WHEN rung=excluded.rung THEN at_ms ELSE excluded.at_ms END,
                updated_ms=excluded.updated_ms",
            params![
                version,
                sleeve.as_str(),
                slot.map(SessionSlot::as_str),
                q.rung.as_str(),
                q.reason,
                q.clean_sessions,
                q.required_sessions,
                q.session.map(|day| day.to_string()),
                now,
            ],
        )?;
        tx.commit()?;
        Ok(changed)
    }

    /// Every derived rung, by version.
    pub fn qualifications(&self) -> Result<Vec<QualificationRecord>> {
        let mut statement = self.db.prepare(
            "SELECT version,sleeve,slot,rung,reason,clean_sessions,required_sessions,session,at_ms
             FROM qualification ORDER BY version, sleeve, ifnull(slot,'')",
        )?;
        Ok(statement
            .query_map([], |r| {
                Ok(QualificationRecord {
                    version: r.get(0)?,
                    sleeve: r.get::<_, String>(1)?.parse().map_err(invalid)?,
                    slot: slot(r.get(2)?)?,
                    qualification: Qualification {
                        rung: Rung::parse(&r.get::<_, String>(3)?)
                            .ok_or(rusqlite::Error::InvalidQuery)?,
                        reason: r.get(4)?,
                        clean_sessions: r.get(5)?,
                        required_sessions: r.get(6)?,
                        session: r.get::<_, Option<String>>(7)?.map(date).transpose()?,
                    },
                    at_ms: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }
}

impl Store {
    pub fn score_sessions(&self, limit: i64) -> Result<Vec<NaiveDate>> {
        Ok(self
            .db
            .prepare("SELECT DISTINCT session FROM scoreboard ORDER BY session DESC LIMIT ?")?
            .query_map([limit], |r| date(r.get(0)?))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn recent_scores(
        &self,
        key: &QualificationRecord,
        limit: i64,
    ) -> Result<Vec<ScoreboardRow>> {
        Ok(self.db.prepare(&format!("{SCORE} WHERE version=? AND sleeve=? AND ifnull(slot,'')=? ORDER BY session DESC LIMIT ?"))?
          .query_map(params![key.version,key.sleeve.as_str(),key.slot.map(SessionSlot::as_str).unwrap_or(""),limit],score_row)?
          .collect::<rusqlite::Result<_>>()?)
    }

    /// The first session the scoreboard scored `key`; cells before it
    /// predate the version.
    pub fn first_score(&self, key: &QualificationRecord) -> Result<Option<NaiveDate>> {
        let first: Option<String> = self.db.query_row(
            "SELECT min(session) FROM scoreboard WHERE version=? AND sleeve=? AND ifnull(slot,'')=?",
            params![key.version, key.sleeve.as_str(), key.slot.map(SessionSlot::as_str).unwrap_or("")],
            |r| r.get(0),
        )?;
        first.map(date).transpose().map_err(Into::into)
    }

    pub fn job_counts(&self) -> Result<std::collections::BTreeMap<String, i64>> {
        Ok(self
            .db
            .prepare("SELECT state,count(*) FROM lane_job WHERE state!='done' GROUP BY state")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
}
