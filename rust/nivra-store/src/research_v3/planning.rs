use super::*;
use chrono::NaiveDate;
use serde_json::Value;

pub struct ResearchDay {
    pub night: ResearchNight,
    pub quotas: [ArenaQuota; 5],
    pub plan_state: Option<String>,
    pub plan_blob: Option<String>,
    pub replans: u32,
    pub stop_reason: Option<String>,
    pub counters: Value,
    pub updated_ms: i64,
}
pub struct ArenaIdea {
    pub night_id: Option<NaiveDate>,
    pub arena: ArenaId,
    pub path: Option<String>,
    pub family_hint: Option<String>,
    pub move_kind: ResearchMove,
    pub hypothesis: String,
    pub falsifier: String,
    pub parent_candidate: Option<i64>,
    pub grid: Option<Value>,
    pub max_variants: Option<u32>,
    pub status: IdeaStatus,
    pub note: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdeaStatus {
    Open,
    Testing,
    Promising,
    Exhausted,
    Blocked,
}
pub struct ResearchEvent<'a> {
    pub night_id: Option<NaiveDate>,
    pub arena: Option<ArenaId>,
    pub entity_kind: &'a str,
    pub entity_id: &'a str,
    pub event_kind: &'a str,
    pub reason: Option<&'a str>,
    pub body: Option<&'a Value>,
    pub at_ms: i64,
}
impl ArenaStore {
    pub fn upsert_day(&self, d: &ResearchDay) -> Result<()> {
        let n = &d.night;
        let sql = "INSERT INTO research_day VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)  ON
             CONFLICT(night_id) DO UPDATE SET quotas=excluded.quotas, plan_state=excluded.plan_state,
             plan_blob=excluded.plan_blob, replans=excluded.replans, stop_reason=excluded.stop_reason,
             counters=excluded.counters, updated_ms=excluded.updated_ms WHERE
             updated_ms<=excluded.updated_ms";
        if self.db.execute(
            sql,
            params![
                n.night_id.to_string(),
                n.kind.as_str(),
                n.open_ms,
                n.close_ms,
                serde_json::to_string(&d.quotas)?,
                d.plan_state,
                d.plan_blob,
                d.replans,
                d.stop_reason,
                d.counters.to_string(),
                d.updated_ms
            ],
        )? != 1
        {
            return Err(Error("research_day_stale"));
        }
        Ok(())
    }
    pub fn day(&self, id: NaiveDate) -> Result<Option<ResearchDay>> {
        let sql =
            "SELECT kind, window_open_ms, window_close_ms, quotas, plan_state, plan_blob, replans,
             stop_reason, counters, updated_ms FROM research_day WHERE night_id=?1";
        let mut stmt = self.db.prepare(sql)?;
        let mut rows = stmt.query([id.to_string()])?;
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(ResearchDay {
            night: ResearchNight {
                night_id: id,
                kind: parse(r, 0)?,
                open_ms: r.get(1)?,
                close_ms: r.get(2)?,
            },
            quotas: serde_json::from_str(&r.get::<_, String>(3)?)?,
            plan_state: r.get(4)?,
            plan_blob: r.get(5)?,
            replans: r.get(6)?,
            stop_reason: r.get(7)?,
            counters: serde_json::from_str(&r.get::<_, String>(8)?)?,
            updated_ms: r.get(9)?,
        }))
    }
    pub fn delete_day(&self, id: NaiveDate) -> Result<bool> {
        Ok(self.db.execute(
            "DELETE FROM research_day WHERE night_id=?1",
            [id.to_string()],
        )? == 1)
    }
    pub fn create_idea(&self, i: &ArenaIdea) -> Result<i64> {
        let status = serde_json::to_value(i.status)?;
        let sql =
            "INSERT INTO arena_idea(night_id, arena, path, family_hint, move_kind, hypothesis,
             falsifier, parent_candidate, grid_json, max_variants, status, note, created_ms,
             updated_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)";
        self.db.execute(
            sql,
            params![
                i.night_id.map(|d| d.to_string()),
                i.arena.as_str(),
                i.path,
                i.family_hint,
                i.move_kind.as_str(),
                i.hypothesis,
                i.falsifier,
                i.parent_candidate,
                i.grid.as_ref().map(Value::to_string),
                i.max_variants,
                status.as_str(),
                i.note,
                i.created_ms,
                i.updated_ms
            ],
        )?;
        Ok(self.db.last_insert_rowid())
    }
    pub fn idea(&self, id: i64) -> Result<Option<ArenaIdea>> {
        let sql = "SELECT night_id, arena, path, family_hint, move_kind, hypothesis, falsifier,
             parent_candidate, grid_json, max_variants, status, note, created_ms, updated_ms FROM
             arena_idea WHERE id=?1";
        let mut stmt = self.db.prepare(sql)?;
        let mut rows = stmt.query([id])?;
        let Some(r) = rows.next()? else {
            return Ok(None);
        };
        Ok(Some(ArenaIdea {
            night_id: r
                .get::<_, Option<String>>(0)?
                .map(|s| s.parse())
                .transpose()
                .map_err(|_| Error("invalid_night"))?,
            arena: parse(r, 1)?,
            path: r.get(2)?,
            family_hint: r.get(3)?,
            move_kind: parse(r, 4)?,
            hypothesis: r.get(5)?,
            falsifier: r.get(6)?,
            parent_candidate: r.get(7)?,
            grid: r
                .get::<_, Option<String>>(8)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?,
            max_variants: r.get(9)?,
            status: serde_json::from_value(Value::String(r.get(10)?))?,
            note: r.get(11)?,
            created_ms: r.get(12)?,
            updated_ms: r.get(13)?,
        }))
    }
    pub fn update_idea(
        &self,
        id: i64,
        status: IdeaStatus,
        note: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let sql = "UPDATE arena_idea SET status=?2, note=?3, updated_ms=?4 WHERE id=?1 AND updated_ms<=?4";
        if self.db.execute(
            sql,
            params![id, serde_json::to_value(status)?.as_str(), note, now],
        )? != 1
        {
            return Err(Error("idea_update_conflict"));
        }
        Ok(())
    }
    pub fn delete_idea(&self, id: i64) -> Result<bool> {
        Ok(self
            .db
            .execute("DELETE FROM arena_idea WHERE id=?1", [id])?
            == 1)
    }
    pub fn append_event(&self, e: &ResearchEvent<'_>) -> Result<i64> {
        let sql = "INSERT INTO research_event(night_id, arena, entity_kind, entity_id, event_kind, reason,
             body, at_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
        self.db.execute(
            sql,
            params![
                e.night_id.map(|d| d.to_string()),
                e.arena.map(ArenaId::as_str),
                e.entity_kind,
                e.entity_id,
                e.event_kind,
                e.reason,
                e.body.map(Value::to_string),
                e.at_ms
            ],
        )?;
        Ok(self.db.last_insert_rowid())
    }
}
