//! The nightly scoreboard. One row per version, sleeve, options slot and
//! session holds the shadow result the forward test reads. A swing version
//! also keeps its continuous shadow book between sessions.
use super::records::date;
use super::{Result, Store};
use chrono::NaiveDate;
use nivra_core::book::{SessionSlot, SleeveId};
use nivra_core::finance::Amount;
use nivra_core::qualification::{Evidence, ScoreboardRow};
use rusqlite::{OptionalExtension, Row, params};
use std::collections::BTreeSet;

/// A swing version's shadow book after `session`, as opaque JSON bytes the
/// engine owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwingShadow {
    pub session: NaiveDate,
    pub state: Vec<u8>,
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
        Self::write_score(&self.db, row)
    }
    fn write_score(db: &rusqlite::Connection, row: &ScoreboardRow) -> Result<()> {
        db.execute(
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

    /// One version's rows in one sleeve and slot, oldest session first.
    pub fn version_scores(
        &self,
        version: &str,
        sleeve: SleeveId,
        slot: Option<SessionSlot>,
    ) -> Result<Vec<ScoreboardRow>> {
        let mut statement = self.db.prepare(&format!(
            "{SCORE} WHERE version=?1 AND sleeve=?2 AND ifnull(slot,'')=?3 ORDER BY session"
        ))?;
        Ok(statement
            .query_map(
                params![
                    version,
                    sleeve.as_str(),
                    slot.map(SessionSlot::as_str).unwrap_or("")
                ],
                score_row,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The continuous shadow book of a swing version, if one was kept.
    pub fn swing_shadow(&self, version: &str) -> Result<Option<SwingShadow>> {
        Ok(self
            .db
            .query_row(
                "SELECT session, state FROM swing_shadow WHERE version=?1",
                [version],
                |r| {
                    Ok(SwingShadow {
                        session: date(r.get(0)?)?,
                        state: r.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    /// Keep a swing version's book after `session`. An older session never
    /// replaces a newer one, so a replayed step cannot rewind the book.
    pub fn record_swing_score(&mut self, row: &ScoreboardRow, state: &[u8]) -> Result<()> {
        if row.sleeve != SleeveId::CashSwing || row.evidence != Evidence::SwingDryRun {
            return Err(super::Error("swing_score_invalid"));
        }
        let tx = self.db.transaction()?;
        Self::write_score(&tx, row)?;
        let changed = tx.execute(
            "INSERT INTO swing_shadow(version, session, state, updated_ms) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(version) DO UPDATE SET session=excluded.session, state=excluded.state,
             updated_ms=excluded.updated_ms WHERE excluded.session>swing_shadow.session",
            params![
                row.version,
                row.session.to_string(),
                state,
                row.recorded_at_ms
            ],
        )?;
        if changed != 1 {
            return Err(super::Error("swing_shadow_stale"));
        }
        tx.commit()?;
        Ok(())
    }
}

impl Store {
    pub fn scoreboard_promotions(&self) -> Result<Vec<(crate::research_v3::Promotion, u32)>> {
        crate::research_v3::scoreboard_promotions(&self.db)
    }
    pub fn score_sessions(&self, limit: i64) -> Result<Vec<NaiveDate>> {
        Ok(self
            .db
            .prepare("SELECT DISTINCT session FROM scoreboard ORDER BY session DESC LIMIT ?")?
            .query_map([limit], |r| date(r.get(0)?))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn job_counts(&self) -> Result<std::collections::BTreeMap<String, i64>> {
        Ok(self
            .db
            .prepare("SELECT state,count(*) FROM lane_job WHERE state!='done' GROUP BY state")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
}

impl Store {
    /// Queue the seal for every arena before any replay can block or crash.
    pub fn queue_seal(&mut self, session: NaiveDate) -> Result<()> {
        let tx = self.db.transaction()?;
        for arena in nivra_core::research::ArenaId::ALL {
            tx.execute(
                "INSERT OR IGNORE INTO scoreboard_pending VALUES(?1,?2)",
                params![arena.as_str(), session.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn pending_scores(
        &self,
        arena: nivra_core::research::ArenaId,
        through: NaiveDate,
    ) -> Result<Vec<NaiveDate>> {
        let mut stmt = self.db.prepare("SELECT session FROM scoreboard_pending WHERE arena=?1 AND session<=?2 ORDER BY session")?;
        Ok(stmt
            .query_map(params![arena.as_str(), through.to_string()], |r| {
                date(r.get(0)?)
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn finish_scores(
        &self,
        arena: nivra_core::research::ArenaId,
        session: NaiveDate,
    ) -> Result<()> {
        self.db.execute(
            "DELETE FROM scoreboard_pending WHERE arena=?1 AND session=?2",
            params![arena.as_str(), session.to_string()],
        )?;
        Ok(())
    }
}
