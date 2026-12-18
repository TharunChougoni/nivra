//! Reads and recovery writes the arena coordinator needs beside the
//! protocol transitions in the parent module.
use super::*;
use chrono::NaiveDate;
use promotion::parse;

#[derive(Clone, Debug)]
pub struct ActivePartition {
    pub id: i64,
    pub version: i64,
    pub spec: PartitionSpec,
    pub look_budget: u32,
    pub looks_used: u32,
    pub opened_ms: i64,
}
#[derive(Clone, Debug, serde::Serialize)]
pub struct CandidateRow {
    pub id: i64,
    pub arena: ArenaId,
    pub source_path: String,
    pub source_sha256: String,
    pub params_sha256: String,
    pub parent_id: Option<i64>,
    pub idea_id: Option<i64>,
    pub family: Option<i64>,
    pub family_hint: Option<String>,
    pub frozen_ms: i64,
}
#[derive(Clone, Debug, serde::Serialize)]
pub struct EvaluationRow {
    pub id: i64,
    pub candidate_id: i64,
    pub partition_id: i64,
    pub tier: Tier,
    pub engine_sha256: String,
    pub lease_generation: i64,
    pub state: String,
    pub sharpe: Option<f64>,
    pub net_pnl: Option<String>,
    pub max_drawdown_bps: Option<i64>,
    pub trades: Option<u64>,
    pub verdict: Option<String>,
    pub reason: Option<String>,
    #[serde(skip)]
    pub evidence_blob: Option<String>,
    pub updated_ms: i64,
}
#[derive(Clone, Debug, serde::Serialize)]
pub struct LookRow {
    pub partition_id: i64,
    pub candidate_id: i64,
    pub family: Option<i64>,
    pub passed: bool,
    pub reason: String,
    pub at_ms: i64,
}
const CANDIDATE: &str = "SELECT id, arena, source_path, source_sha256, params_sha256, parent_id,
    idea_id, family, family_hint, frozen_ms FROM candidate";
const EVALUATION: &str = "SELECT id, candidate_id, partition_id, tier, engine_sha256,
    lease_generation, state, sharpe, net_pnl, max_drawdown_bps, trades, verdict, reason,
    evidence_blob, updated_ms FROM evaluation";
fn candidate_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateRow> {
    Ok(CandidateRow {
        id: r.get(0)?,
        arena: parse(r, 1)?,
        source_path: r.get(2)?,
        source_sha256: r.get(3)?,
        params_sha256: r.get(4)?,
        parent_id: r.get(5)?,
        idea_id: r.get(6)?,
        family: r.get(7)?,
        family_hint: r.get(8)?,
        frozen_ms: r.get(9)?,
    })
}
fn evaluation_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EvaluationRow> {
    Ok(EvaluationRow {
        id: r.get(0)?,
        candidate_id: r.get(1)?,
        partition_id: r.get(2)?,
        tier: parse(r, 3)?,
        engine_sha256: r.get(4)?,
        lease_generation: r.get(5)?,
        state: r.get(6)?,
        sharpe: r.get(7)?,
        net_pnl: r.get(8)?,
        max_drawdown_bps: r.get(9)?,
        trades: r
            .get::<_, Option<i64>>(10)?
            .and_then(|value| u64::try_from(value).ok()),
        verdict: r.get(11)?,
        reason: r.get(12)?,
        evidence_blob: r.get(13)?,
        updated_ms: r.get(14)?,
    })
}
fn all<T>(
    db: &Connection,
    sql: &str,
    p: impl rusqlite::Params,
    f: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    Ok(db
        .prepare(sql)?
        .query_map(p, f)?
        .collect::<rusqlite::Result<_>>()?)
}
impl ArenaStore {
    /// A read-only view over an already migrated record. It never writes.
    pub fn read_only(db: Connection) -> Self {
        Self { db }
    }
    pub fn active_partition(&self, arena: ArenaId) -> Result<Option<ActivePartition>> {
        let sql =
            "SELECT p.id, p.version, p.spec, p.look_budget, p.looks_used, p.opened_ms FROM arena a
             JOIN partition p ON p.id=a.active_partition WHERE a.id=?1";
        let row: Option<(i64, i64, String, u32, u32, i64)> = self
            .db
            .query_row(sql, [arena.as_str()], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .optional()?;
        row.map(|(id, version, spec, look_budget, looks_used, opened_ms)| {
            Ok(ActivePartition {
                id,
                version,
                spec: serde_json::from_str(&spec)?,
                look_budget,
                looks_used,
                opened_ms,
            })
        })
        .transpose()
    }
    /// Lifetime explore trials and the effective trials earlier partitions
    /// carried forward. Neither ever decreases.
    pub fn arena_ledger(&self, arena: ArenaId) -> Result<(u32, f64)> {
        Ok(self.db.query_row(
            "SELECT lifetime_trials, prior_effective_trials FROM arena WHERE id=?1",
            [arena.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    }
    pub fn candidate(&self, id: i64) -> Result<Option<CandidateRow>> {
        Ok(self
            .db
            .query_row(&format!("{CANDIDATE} WHERE id=?1"), [id], candidate_row)
            .optional()?)
    }
    /// The candidate already frozen for an arena, source and params, if any.
    pub fn candidate_for(
        &self,
        arena: ArenaId,
        source_sha256: &str,
        params_sha256: &str,
    ) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row(
                "SELECT id FROM candidate WHERE arena=?1 AND source_sha256=?2 AND params_sha256=?3",
                params![arena.as_str(), source_sha256, params_sha256],
                |r| r.get(0),
            )
            .optional()?)
    }
    /// Distinct explore candidates attributed to an idea that count against
    /// its `max_variants`; a discarded behavioral duplicate spends none.
    pub fn idea_variants_used(&self, idea_id: i64) -> Result<u32> {
        Ok(self.db.query_row(
            "SELECT count(DISTINCT e.candidate_id) FROM evaluation e
             JOIN candidate c ON c.id=e.candidate_id
             WHERE c.idea_id=?1 AND e.tier='explore'
               AND NOT (e.state='invalid' AND e.reason LIKE 'duplicate_of_candidate:%')",
            [idea_id],
            |r| r.get(0),
        )?)
    }
    pub fn candidates(&self, ids: &[i64]) -> Result<Vec<CandidateRow>> {
        ids.iter()
            .filter_map(|id| self.candidate(*id).transpose())
            .collect()
    }
    pub fn evaluation(
        &self,
        candidate_id: i64,
        partition_id: i64,
        tier: Tier,
    ) -> Result<Option<EvaluationRow>> {
        Ok(self
            .db
            .query_row(
                &format!(
                    "{EVALUATION} WHERE candidate_id=?1 AND partition_id=?2 AND tier=?3
                     ORDER BY id DESC LIMIT 1"
                ),
                params![candidate_id, partition_id, tier.as_str()],
                evaluation_row,
            )
            .optional()?)
    }
    /// The candidate's newest scored evaluation of `tier` on any partition.
    pub fn latest_scored(&self, candidate_id: i64, tier: Tier) -> Result<Option<EvaluationRow>> {
        Ok(self
            .db
            .query_row(
                &format!(
                    "{EVALUATION} WHERE candidate_id=?1 AND tier=?2 AND state='scored'
                     ORDER BY id DESC LIMIT 1"
                ),
                params![candidate_id, tier.as_str()],
                evaluation_row,
            )
            .optional()?)
    }
    /// A pending validation becomes one spent look even if the strategy fails.
    /// Read both counts in one snapshot so settling a claim never counts twice.
    pub fn research_progress(&self) -> Result<(i64, i64)> {
        Ok(self.db.query_row(
            "SELECT (SELECT count(*) FROM evaluation WHERE tier='explore' AND state='scored'),
                    (SELECT count(*) FROM look) + (SELECT count(*) FROM evaluation
                     WHERE tier='validate' AND state IN ('reserved','running'))",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// Candidate, Sharpe and scoring time, without materializing the full curves.
    pub fn passing_explore(&self, partition: i64, engine: &str) -> Result<Vec<(i64, f64, i64)>> {
        all(
            &self.db,
            "SELECT candidate_id,sharpe,updated_ms FROM evaluation
             WHERE partition_id=?1 AND engine_sha256=?2 AND tier='explore'
               AND state='scored' AND verdict='pass' AND trades>0 AND sharpe IS NOT NULL
             ORDER BY id",
            params![partition, engine],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    }

    /// Small enough for every turn, including after session compaction.
    pub fn recent_explore(&self, partition: i64, engine: &str) -> Result<Vec<serde_json::Value>> {
        all(
            &self.db,
            "SELECT c.arena,c.id,c.parent_id,c.source_path,e.verdict,e.reason,e.trades,e.sharpe,
                    e.max_drawdown_bps,e.net_pnl,c.family
             FROM evaluation e JOIN candidate c ON c.id=e.candidate_id
             WHERE e.partition_id=?1 AND e.engine_sha256=?2 AND e.tier='explore' AND e.state='scored'
             ORDER BY e.updated_ms DESC,e.id DESC LIMIT 3",
            params![partition,engine],
            |r| {
                Ok(serde_json::json!({
                    "partition_id":partition, "arena":r.get::<_,String>(0)?, "candidate_id":r.get::<_,i64>(1)?,
                    "parent_candidate":r.get::<_,Option<i64>>(2)?, "source_path":r.get::<_,String>(3)?,
                    "verdict":r.get::<_,Option<String>>(4)?, "reason":r.get::<_,Option<String>>(5)?,
                    "trades":r.get::<_,Option<i64>>(6)?, "sharpe":r.get::<_,Option<f64>>(7)?,
                    "max_drawdown_bps":r.get::<_,Option<i64>>(8)?, "net_pnl":r.get::<_,Option<String>>(9)?,
                    "family":r.get::<_,Option<i64>>(10)?
                }))
            },
        )
    }

    /// Every scored evaluation of `tier` on a partition, oldest first.
    pub fn scored(&self, partition_id: i64, tier: Tier) -> Result<Vec<EvaluationRow>> {
        all(
            &self.db,
            &format!(
                "{EVALUATION} WHERE partition_id=?1 AND tier=?2 AND state='scored' ORDER BY id"
            ),
            params![partition_id, tier.as_str()],
            evaluation_row,
        )
    }
    /// Evaluations left `reserved` or `running` by an earlier lease holder.
    pub fn unfinished_evaluations(&self, generation: i64) -> Result<Vec<EvaluationRow>> {
        all(
            &self.db,
            &format!(
                "{EVALUATION} WHERE state IN ('reserved','running') AND lease_generation<>?1 ORDER BY id"
            ),
            [generation],
            evaluation_row,
        )
    }
    /// Validate reservations that are still queued, oldest first.
    pub fn queued_validations(&self) -> Result<Vec<EvaluationRow>> {
        all(
            &self.db,
            &format!("{EVALUATION} WHERE tier='validate' AND state='reserved' ORDER BY id"),
            [],
            evaluation_row,
        )
    }
    /// Hand a queued validation to the current lease holder. The look is
    /// still unspent, so the reservation keeps occupying the budget.
    pub fn adopt_validation(&self, id: i64, generation: i64, now: i64) -> Result<()> {
        let sql = "UPDATE evaluation SET lease_generation=?2, updated_ms=?3 WHERE id=?1
             AND tier='validate' AND state='reserved' AND EXISTS(SELECT 1 FROM lease
             WHERE name='coordinator' AND generation=?2 AND expires_at_ms>?3)";
        if self.db.execute(sql, params![id, generation, now])? != 1 {
            return Err(Error("validation_not_queued"));
        }
        Ok(())
    }
    /// End an evaluation without a score. A failed one may be reserved again
    /// without spending another trial; an invalid one is final.
    pub fn finish_unscored(
        &self,
        id: i64,
        generation: i64,
        state: &str,
        reason: &str,
        now: i64,
    ) -> Result<()> {
        if !matches!(state, "failed" | "invalid") {
            return Err(Error("evaluation_state_invalid"));
        }
        let sql = "UPDATE evaluation SET state=?2, reason=?3, updated_ms=?4 WHERE id=?1
             AND state IN ('reserved','running') AND lease_generation<=?5
             AND EXISTS(SELECT 1 FROM lease WHERE name='coordinator' AND generation=?5 AND expires_at_ms>?4)";
        if self
            .db
            .execute(sql, params![id, state, reason, now, generation])?
            != 1
        {
            return Err(Error("evaluation_not_reserved"));
        }
        Ok(())
    }
    /// The candidate's look on a partition, if it spent one.
    pub fn look(&self, partition_id: i64, candidate_id: i64) -> Result<Option<LookRow>> {
        Ok(self
            .db
            .query_row(
                "SELECT partition_id, candidate_id, family, passed, reason, at_ms FROM look
                 WHERE partition_id=?1 AND candidate_id=?2",
                params![partition_id, candidate_id],
                |r| {
                    Ok(LookRow {
                        partition_id: r.get(0)?,
                        candidate_id: r.get(1)?,
                        family: r.get(2)?,
                        passed: r.get(3)?,
                        reason: r.get(4)?,
                        at_ms: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }
    pub fn looks(&self, partition_id: i64) -> Result<Vec<LookRow>> {
        all(
            &self.db,
            "SELECT partition_id, candidate_id, family, passed, reason, at_ms FROM look
             WHERE partition_id=?1 ORDER BY id",
            [partition_id],
            |r| {
                Ok(LookRow {
                    partition_id: r.get(0)?,
                    candidate_id: r.get(1)?,
                    family: r.get(2)?,
                    passed: r.get(3)?,
                    reason: r.get(4)?,
                    at_ms: r.get(5)?,
                })
            },
        )
    }
    /// Every promotion, oldest first.
    pub fn promotions(&self) -> Result<Vec<Promotion>> {
        let sql = "SELECT candidate_id, arena, strategy_id, state, reason, expected_daily_net, expected_sd,
             since_ms, updated_ms FROM promotion ORDER BY candidate_id";
        all(&self.db, sql, [], promotion::promotion_row)
    }
    /// Champions per family that are not terminal, for the two-per-family cap.
    pub fn live_family_champions(&self, arena: ArenaId, family: i64) -> Result<u32> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM promotion p JOIN candidate c ON c.id=p.candidate_id
             WHERE p.arena=?1 AND c.family=?2 AND p.state NOT IN ('demoted','retired')",
            params![arena.as_str(), family],
            |r| r.get(0),
        )?)
    }
    /// The ideas of one arena in the given statuses, oldest first.
    pub fn ideas(
        &self,
        arena: Option<ArenaId>,
        statuses: &[IdeaStatus],
    ) -> Result<Vec<(i64, ArenaIdea)>> {
        let ids: Vec<i64> = all(
            &self.db,
            "SELECT id FROM arena_idea WHERE (?1 IS NULL OR arena=?1) ORDER BY id",
            [arena.map(ArenaId::as_str)],
            |r| r.get(0),
        )?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(idea) = self.idea(id)?
                && statuses.contains(&idea.status)
            {
                out.push((id, idea));
            }
        }
        Ok(out)
    }
    /// Newest-first events, optionally for one arena.
    pub fn events(&self, arena: Option<ArenaId>, limit: usize) -> Result<Vec<serde_json::Value>> {
        all(
            &self.db,
            "SELECT id, night_id, arena, entity_kind, entity_id, event_kind, reason, at_ms FROM research_event
             WHERE (?1 IS NULL OR arena=?1) ORDER BY id DESC LIMIT ?2",
            params![arena.map(ArenaId::as_str), limit as i64],
            |r| {
                Ok(serde_json::json!({"id":r.get::<_,i64>(0)?,"night":r.get::<_,Option<String>>(1)?,
                    "arena":r.get::<_,Option<String>>(2)?,"entity_kind":r.get::<_,String>(3)?,
                    "entity_id":r.get::<_,String>(4)?,"event":r.get::<_,String>(5)?,
                    "reason":r.get::<_,Option<String>>(6)?,"at_ms":r.get::<_,i64>(7)?}))
            },
        )
    }
    /// The newest research nights, newest first.
    pub fn recent_nights(&self, limit: usize) -> Result<Vec<NaiveDate>> {
        all(
            &self.db,
            "SELECT night_id FROM research_day ORDER BY night_id DESC LIMIT ?1",
            [limit as i64],
            |r| {
                r.get::<_, String>(0)?
                    .parse()
                    .map_err(|_| rusqlite::Error::InvalidQuery)
            },
        )
    }
    /// Validate ranges of every active partition: data no ad-hoc tool may read.
    pub fn sealed_ranges(&self) -> Result<Vec<(ArenaId, DateRange)>> {
        let mut out = Vec::new();
        for arena in ArenaId::ALL {
            if let Some(p) = self.active_partition(arena)? {
                out.extend(
                    p.spec
                        .validate
                        .iter()
                        .filter(|r| !p.spec.historical_challenge(**r))
                        .map(|r| (arena, *r)),
                );
            }
        }
        Ok(out)
    }
}

pub(crate) fn scoreboard_promotions(db: &Connection) -> Result<Vec<(Promotion, u32)>> {
    all(db,"SELECT p.candidate_id,p.arena,p.strategy_id,p.state,p.reason,p.expected_daily_net,p.expected_sd,
        p.since_ms,p.updated_ms,count(f.session) FROM promotion p LEFT JOIN forward_row f USING(candidate_id)
        GROUP BY p.candidate_id ORDER BY p.candidate_id",[],|r|Ok((promotion::promotion_row(r)?,r.get(9)?)))
}
