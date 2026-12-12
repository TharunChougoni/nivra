//! Immutable decision inputs and the nightly replay verdict.
use super::{Result, Store};
use chrono::NaiveDate;
use nivra_core::{execution::Portfolio, finance::Amount};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct DeskBasis {
    pub prior_refused: bool,
    pub incumbent: Option<String>,
    pub at_ms: i64,
    pub portfolio: Portfolio,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeskGrade {
    pub decision_id: i64,
    pub session: NaiveDate,
    pub action: String,
    pub incumbent: Option<String>,
    pub chosen: Option<String>,
    pub from_ms: i64,
    pub until_ms: i64,
    pub incumbent_net: Option<Amount>,
    pub chosen_net: Option<Amount>,
    pub advantage: Option<Amount>,
    pub verdict: String,
    pub reason: Option<String>,
}

impl Store {
    pub fn observe_regime(&self, session: NaiveDate, tag: &str) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO desk_regime(session,tag) VALUES(?,?)",
            params![session.to_string(), tag],
        )?;
        Ok(())
    }
    pub fn regime_tags(&self, session: NaiveDate) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare("SELECT tag FROM desk_regime WHERE session=? ORDER BY tag")?
            .query_map([session.to_string()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn freeze_desk_basis(
        &self,
        id: i64,
        incumbent: Option<&str>,
        prior_refused: bool,
        at: i64,
        p: &Portfolio,
    ) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO desk_basis(decision_id,incumbent,at_ms,portfolio)
             VALUES(?,?,?,?)",
            params![
                id,
                incumbent,
                at,
                serde_json::to_vec(&(p, p.options_authority, prior_refused))?
            ],
        )?;
        Ok(())
    }
    pub fn desk_basis(&self, id: i64) -> Result<Option<DeskBasis>> {
        let row: Option<(Option<String>, i64, Vec<u8>)> = self
            .db
            .query_row(
                "SELECT incumbent,at_ms,portfolio FROM desk_basis WHERE decision_id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        row.map(|(incumbent, at_ms, bytes)| {
            let (mut portfolio, authority, prior_refused): (Portfolio, _, bool) =
                serde_json::from_slice(&bytes)?;
            portfolio.options_authority = authority;
            Ok(DeskBasis {
                prior_refused,
                incumbent,
                at_ms,
                portfolio,
            })
        })
        .transpose()
    }
    pub fn record_grade(&self, grade: &DeskGrade) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO desk_grade(decision_id,session,verdict,body) VALUES(?,?,?,?)",
            params![
                grade.decision_id,
                grade.session.to_string(),
                grade.verdict,
                serde_json::to_string(grade)?
            ],
        )?;
        Ok(())
    }
    pub fn grade(&self, id: i64) -> Result<Option<DeskGrade>> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM desk_grade WHERE decision_id=?",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        body.map(|body| Ok(serde_json::from_str(&body)?))
            .transpose()
    }
    /// The comparable grades (a switch or stand-down with a replayed
    /// advantage) of the latest `sessions` sessions through `through` that
    /// have one. Keep-only days do not use up the window.
    pub fn comparable_grades(&self, through: NaiveDate, sessions: u32) -> Result<Vec<DeskGrade>> {
        const COMPARABLE: &str = "json_extract(body,'$.action')!='keep'
            AND json_extract(body,'$.advantage') IS NOT NULL";
        self.db
            .prepare(&format!(
                "SELECT body FROM desk_grade WHERE {COMPARABLE} AND session IN (
                    SELECT DISTINCT session FROM desk_grade WHERE session<=?1 AND {COMPARABLE}
                    ORDER BY session DESC LIMIT ?2
                ) ORDER BY decision_id"
            ))?
            .query_map(params![through.to_string(), sessions], |r| {
                r.get::<_, String>(0)
            })?
            .map(|row| Ok(serde_json::from_str(&row?)?))
            .collect()
    }
}
