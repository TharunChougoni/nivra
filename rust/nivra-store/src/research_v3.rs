//! Additive research protocol. The coordinator holds the existing named lease.
use crate::research_memory::{Error, Result};
use nivra_core::{finance::Amount, research::*};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

mod dashboard;
mod migrate;
mod planning;
mod promotion;
mod queries;
pub use dashboard::*;
pub use migrate::*;
pub use planning::*;
pub use promotion::*;
pub use queries::*;
#[cfg(test)]
mod tests;

pub struct ArenaStore {
    db: Connection,
}
pub struct Candidate<'a> {
    pub arena: ArenaId,
    pub source_path: &'a str,
    pub source_sha256: &'a str,
    pub params_sha256: &'a str,
    pub parent_id: Option<i64>,
    pub idea_id: Option<i64>,
    pub family_hint: Option<&'a str>,
    pub frozen_ms: i64,
}
#[derive(Clone, Copy)]
pub struct EvaluationKey<'a> {
    pub candidate_id: i64,
    pub partition_id: i64,
    pub engine_sha256: &'a str,
    pub lease_generation: i64,
}
/// Not deserializable. Validation authority is tied to a passing explore
/// evaluation, its engine, partition, lease and the approved gate settings.
pub struct TierGrant<'a> {
    key: EvaluationKey<'a>,
    policy: Option<Gates>,
}
impl<'a> TierGrant<'a> {
    pub fn explore(key: EvaluationKey<'a>) -> Self {
        Self { key, policy: None }
    }
    pub fn tier(&self) -> Tier {
        if self.policy.is_some() {
            Tier::Validate
        } else {
            Tier::Explore
        }
    }
}
pub struct Score<'a> {
    pub net_pnl: Amount,
    pub sharpe: Option<f64>,
    pub max_drawdown_bps: i64,
    pub trades: u64,
    pub evidence_blob: &'a str,
    pub result: &'a GateResult,
}
fn dataset(arena: ArenaId) -> &'static str {
    match arena {
        ArenaId::CashSwing => "daily_bars",
        ArenaId::CashIntraday => "minute_bars",
        _ => "option_bars",
    }
}
fn expose(db: &Connection, spec: &PartitionSpec, tier: Tier, now: i64) -> Result<()> {
    let ranges = match tier {
        Tier::Explore => std::slice::from_ref(&spec.explore),
        Tier::Validate => &spec.validate[..],
    };
    for range in ranges {
        db.execute(
            "INSERT INTO data_exposure VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT DO NOTHING",
            params![
                spec.arena.as_str(),
                dataset(spec.arena),
                range.from.to_string(),
                range.to.to_string(),
                tier.as_str(),
                now
            ],
        )?;
    }
    Ok(())
}
fn active(db: &Connection, key: EvaluationKey<'_>, now: i64) -> Result<PartitionSpec> {
    let sql = "SELECT p.spec FROM candidate c JOIN arena a ON a.id=c.arena JOIN partition p ON
             p.id=a.active_partition AND p.arena=c.arena JOIN lease l ON l.name='coordinator' WHERE
             c.id=?1 AND p.id=?2 AND l.generation=?3 AND l.expires_at_ms>?4";
    let spec: String = db
        .query_row(
            sql,
            params![
                key.candidate_id,
                key.partition_id,
                key.lease_generation,
                now
            ],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error("inactive_partition_or_stale_lease"))?;
    Ok(serde_json::from_str(&spec)?)
}
fn check_look(db: &Connection, key: EvaluationKey<'_>, g: &Gates) -> Result<(i64, f64)> {
    let sql = "SELECT c.family, p.look_budget, p.looks_used FROM candidate c JOIN evaluation e ON
             c.id=e.candidate_id JOIN partition p ON p.id=e.partition_id WHERE c.id=?1 AND p.id=?2 AND
             e.engine_sha256=?3 AND e.tier='explore' AND e.state='scored' AND e.verdict='pass' AND
             c.family IS NOT NULL";
    let (family, budget, used): (i64, u32, u32) = db
        .query_row(
            sql,
            params![key.candidate_id, key.partition_id, key.engine_sha256],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(Error("validation_not_authorized"))?;
    // Outstanding reservations also occupy budget, even if the worker crashes.
    let sql = "WITH claims AS (  SELECT l.candidate_id, c.family, 0 AS pending FROM look l JOIN candidate c ON c.id=l.candidate_id WHERE
             partition_id=?1  UNION ALL SELECT c.id, c.family, 1 FROM evaluation e JOIN candidate c ON
             c.id=e.candidate_id  WHERE e.partition_id=?1 AND e.tier='validate' AND e.state IN ('reserved','running','scored') AND c.id<>?2  AND NOT
             EXISTS (SELECT 1 FROM look WHERE partition_id=?1 AND candidate_id=c.id))  SELECT
             coalesce(sum(pending), 0), count(*) FILTER(WHERE family=?3), count(*) FILTER(WHERE
             candidate_id=?2)>0 FROM claims";
    let (pending, family_count, spent): (u32, u32, bool) = db.query_row(
        sql,
        params![key.partition_id, key.candidate_id, family],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if spent {
        return Err(Error("look_already_used"));
    }
    if used + pending >= budget {
        return Err(Error("look_budget_exhausted"));
    }
    let alpha = g.alpha(budget).map_err(Error)?;
    if f64::from(family_count + 1) > g.max_family_look_share * f64::from(budget) {
        return Err(Error("family_look_limit"));
    }
    Ok((family, alpha))
}
impl ArenaStore {
    /// Caller owns the backup decision for an existing connection. Use
    /// migrate_file before opening an installed v2 database.
    pub fn new(mut db: Connection) -> Result<Self> {
        migrate_v2_to_v3(&mut db)?;
        Ok(Self { db })
    }
    pub fn into_connection(self) -> Connection {
        self.db
    }
    pub fn freeze_candidate(&self, c: &Candidate<'_>) -> Result<i64> {
        let sql = "INSERT INTO candidate(arena, source_path, source_sha256, params_sha256, parent_id,
             idea_id, family_hint, frozen_ms)  SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8 WHERE (?5 IS NULL
             OR EXISTS(SELECT 1 FROM candidate WHERE id=?5 AND arena=?1)) AND (?6 IS NULL OR
             EXISTS(SELECT 1 FROM arena_idea WHERE id=?6 AND arena=?1)) ON CONFLICT DO NOTHING";
        self.db.execute(
            sql,
            params![
                c.arena.as_str(),
                c.source_path,
                c.source_sha256,
                c.params_sha256,
                c.parent_id,
                c.idea_id,
                c.family_hint,
                c.frozen_ms
            ],
        )?;
        Ok(self.db.query_row(
            "SELECT id FROM candidate WHERE arena=?1 AND source_sha256=?2 AND params_sha256=?3",
            params![c.arena.as_str(), c.source_sha256, c.params_sha256],
            |r| r.get(0),
        )?)
    }
    /// Both tiers count as prior exposure. The caller can label a historical
    /// challenge without treating it as untouched holdout data.
    pub fn was_exposed(&self, arena: ArenaId, range: DateRange) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM data_exposure
            WHERE arena=?1 AND dataset=?2 AND from_day<=?3 AND to_day>=?4)",
            params![
                arena.as_str(),
                dataset(arena),
                range.to.to_string(),
                range.from.to_string()
            ],
            |r| r.get(0),
        )?)
    }
    pub fn roll_partition(&mut self, spec: &PartitionSpec, reason: &str, now: i64) -> Result<i64> {
        spec.validate().map_err(Error)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let arena = spec.arena.as_str();
        let sql = "SELECT coalesce(max(p.version), 0), count(DISTINCT coalesce(c.family, -c.id)) FROM
             partition p LEFT JOIN evaluation e ON e.partition_id=p.id AND e.tier='explore' LEFT JOIN
             candidate c ON c.id=e.candidate_id WHERE p.arena=?1 AND p.retired_ms IS NULL";
        let (version, prior): (i64, i64) =
            tx.query_row(sql, [arena], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let sql =
            "UPDATE partition SET retired_ms=?2, retired_reason=?3 WHERE arena=?1 AND retired_ms IS
             NULL";
        tx.execute(sql, params![arena, now, reason])?;
        let sql =
            "INSERT INTO partition(arena, version, spec, spec_sha256, look_budget, costs_sha256,
             gate_version, opened_ms) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
        tx.execute(
            sql,
            params![
                arena,
                version + 1,
                serde_json::to_string(spec)?,
                spec.canonical_sha256(),
                spec.look_budget,
                spec.costs_sha256,
                spec.gate_version,
                now
            ],
        )?;
        let id = tx.last_insert_rowid();
        let sql =
            "UPDATE arena SET active_partition=?2, prior_effective_trials=prior_effective_trials+?3
             WHERE id=?1";
        tx.execute(sql, params![arena, id, prior])?;
        // A label is only meaningful on its original partition.
        tx.execute("UPDATE candidate SET family=NULL WHERE arena=?1", [arena])?;
        expose(&tx, spec, Tier::Explore, now)?;
        tx.commit()?;
        Ok(id)
    }
    pub fn authorize_validate<'a>(
        &self,
        key: EvaluationKey<'a>,
        g: &Gates,
        now: i64,
    ) -> Result<TierGrant<'a>> {
        active(&self.db, key, now)?;
        check_look(&self.db, key, g)?;
        Ok(TierGrant {
            key,
            policy: Some(g.clone()),
        })
    }
    pub fn record_exposure(&mut self, grant: &TierGrant<'_>, now: i64) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let spec = active(&tx, grant.key, now)?;
        if grant.policy.is_some() {
            require_reservation(&tx, grant.key)?;
        }
        expose(&tx, &spec, grant.tier(), now)?;
        tx.commit()?;
        Ok(())
    }
    pub fn reserve_evaluation(&mut self, grant: &TierGrant<'_>, now: i64) -> Result<i64> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = grant.key;
        let spec = active(&tx, k, now)?;
        let tier = grant.tier();
        if let Some(g) = &grant.policy {
            check_look(&tx, k, g)?;
        }
        // A failed run is infrastructure, not evidence: the same frozen
        // evaluation runs again without spending another trial.
        let retried = tx.execute(
            "UPDATE evaluation SET state='reserved', lease_generation=?5, reason=NULL, updated_ms=?6
             WHERE candidate_id=?1 AND partition_id=?2 AND tier=?3 AND engine_sha256=?4 AND state='failed'",
            params![
                k.candidate_id,
                k.partition_id,
                tier.as_str(),
                k.engine_sha256,
                k.lease_generation,
                now
            ],
        )?;
        if retried == 1 {
            let id = tx.query_row(
                "SELECT id FROM evaluation WHERE candidate_id=?1 AND partition_id=?2 AND tier=?3 AND engine_sha256=?4",
                params![k.candidate_id, k.partition_id, tier.as_str(), k.engine_sha256],
                |r| r.get(0),
            )?;
            expose(&tx, &spec, tier, now)?;
            tx.commit()?;
            return Ok(id);
        }
        let sql = "INSERT INTO evaluation(candidate_id, partition_id, tier, engine_sha256, lease_generation,
             state, created_ms, updated_ms) VALUES(?1, ?2, ?3, ?4, ?5, 'reserved', ?6, ?6) ON CONFLICT
             DO NOTHING";
        let changed = tx.execute(
            sql,
            params![
                k.candidate_id,
                k.partition_id,
                tier.as_str(),
                k.engine_sha256,
                k.lease_generation,
                now
            ],
        )?;
        if changed == 0 {
            return Err(Error("evaluation_duplicate"));
        }
        let id = tx.last_insert_rowid();
        if tier == Tier::Explore {
            let sql = "UPDATE arena SET lifetime_trials=lifetime_trials+1 WHERE id=?1 AND NOT EXISTS(SELECT 1
             FROM evaluation WHERE candidate_id=?2 AND tier='explore' AND id<>?3)";
            tx.execute(sql, params![spec.arena.as_str(), k.candidate_id, id])?;
        } else if tx.query_row(
            "SELECT count(*)>1 FROM evaluation
            WHERE partition_id=?1 AND candidate_id=?2 AND tier='validate'",
            params![k.partition_id, k.candidate_id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(Error("validation_already_reserved"));
        }
        expose(&tx, &spec, tier, now)?;
        tx.commit()?;
        Ok(id)
    }
    pub fn score_evaluation(
        &mut self,
        grant: &TierGrant<'_>,
        score: &Score<'_>,
        now: i64,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = grant.key;
        active(&tx, k, now)?;
        let sql =
            "UPDATE evaluation SET state='scored', net_pnl=?6, sharpe=?7, max_drawdown_bps=?8,
             trades=?9, evidence_blob=?10, verdict=?11, reason=?12, updated_ms=?13 WHERE
             candidate_id=?1 AND partition_id=?2 AND tier=?3 AND engine_sha256=?4 AND
             lease_generation=?5 AND state IN ('reserved', 'running')";
        let changed = tx.execute(
            sql,
            params![
                k.candidate_id,
                k.partition_id,
                grant.tier().as_str(),
                k.engine_sha256,
                k.lease_generation,
                score.net_pnl.to_string(),
                score.sharpe,
                score.max_drawdown_bps,
                sql_count(score.trades)?,
                score.evidence_blob,
                if score.result.passed {
                    "pass"
                } else {
                    "reject"
                },
                score.result.reason,
                now
            ],
        )?;
        if changed != 1 {
            return Err(Error("evaluation_not_reserved"));
        }
        if grant.policy.is_some() {
            Self::record_look(&tx, grant, score.result, now)?;
        }
        tx.commit()?;
        Ok(())
    }
    /// A behavioral duplicate never became a trial: retire its reserved
    /// explore evaluation and keep the arena's lifetime trial count flat.
    pub fn discard_duplicate_evaluation(
        &mut self,
        grant: &TierGrant<'_>,
        duplicate_of: i64,
        now: i64,
    ) -> Result<()> {
        if grant.policy.is_some() {
            return Err(Error("evaluation_not_reserved"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let k = grant.key;
        let spec = active(&tx, k, now)?;
        let reason = format!("duplicate_of_candidate:{duplicate_of}");
        let changed = tx.execute(
            "UPDATE evaluation SET state='invalid', reason=?5, updated_ms=?6
             WHERE candidate_id=?1 AND partition_id=?2 AND tier='explore' AND engine_sha256=?3
             AND lease_generation=?4 AND state IN ('reserved','running')",
            params![
                k.candidate_id,
                k.partition_id,
                k.engine_sha256,
                k.lease_generation,
                reason,
                now
            ],
        )?;
        if changed != 1 {
            return Err(Error("evaluation_not_reserved"));
        }
        let others: i64 = tx.query_row(
            "SELECT count(*) FROM evaluation WHERE candidate_id=?1 AND tier='explore'
             AND NOT (partition_id=?2 AND engine_sha256=?3)",
            params![k.candidate_id, k.partition_id, k.engine_sha256],
            |r| r.get(0),
        )?;
        if others == 0 {
            tx.execute(
                "UPDATE arena SET lifetime_trials=lifetime_trials-1
                 WHERE id=?1 AND lifetime_trials>0",
                [spec.arena.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    /// A strategy failure also spends its look. Infrastructure interruptions
    /// leave the reservation queued instead.
    pub fn invalidate_validation(
        &mut self,
        grant: &TierGrant<'_>,
        reason: &str,
        now: i64,
    ) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let key = grant.key;
        active(&tx, key, now)?;
        Self::record_look(
            &tx,
            grant,
            &GateResult {
                passed: false,
                reason: "validation_run_invalid",
                diagnostics: serde_json::Value::Null,
            },
            now,
        )?;
        if tx.execute(
            "UPDATE evaluation SET state='invalid',reason=?5,updated_ms=?6
            WHERE candidate_id=?1 AND partition_id=?2 AND engine_sha256=?3 AND lease_generation=?4
            AND tier='validate' AND state IN ('reserved','running')",
            params![
                key.candidate_id,
                key.partition_id,
                key.engine_sha256,
                key.lease_generation,
                reason,
                now
            ],
        )? != 1
        {
            return Err(Error("validation_not_reserved"));
        }
        tx.commit()?;
        Ok(())
    }
    fn record_look(
        tx: &Connection,
        grant: &TierGrant<'_>,
        result: &GateResult,
        now: i64,
    ) -> Result<()> {
        let k = grant.key;
        let (family, alpha) = check_look(
            tx,
            k,
            grant
                .policy
                .as_ref()
                .ok_or(Error("validation_not_authorized"))?,
        )?;
        require_reservation(tx, k)?;
        let sql =
            "INSERT INTO look(partition_id, candidate_id, family, alpha, passed, reason, at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)";
        tx.execute(
            sql,
            params![
                k.partition_id,
                k.candidate_id,
                family,
                alpha,
                result.passed,
                result.reason,
                now
            ],
        )?;
        tx.execute(
            "UPDATE partition SET looks_used=looks_used+1 WHERE id=?1",
            [k.partition_id],
        )?;
        Ok(())
    }
}
fn require_reservation(db: &Connection, k: EvaluationKey<'_>) -> Result<()> {
    let sql =
        "SELECT 1 FROM evaluation WHERE partition_id=?1 AND candidate_id=?2 AND engine_sha256=?3
             AND lease_generation=?4 AND tier='validate'";
    db.query_row(
        sql,
        params![
            k.partition_id,
            k.candidate_id,
            k.engine_sha256,
            k.lease_generation
        ],
        |_| Ok(()),
    )
    .optional()?
    .ok_or(Error("validation_not_reserved"))
}

impl ArenaStore {
    /// Recompute labels from the entire scored cohort for this partition and
    /// evaluator. Missing returns must not shrink the multiple-testing penalty.
    pub fn cluster_ledger(
        &mut self,
        key: EvaluationKey<'_>,
        series: &[(i64, Vec<(chrono::NaiveDate, f64)>)],
        now: i64,
    ) -> Result<Ledger> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let spec = active(&tx, key, now)?;
        let (lifetime, prior): (u32, f64) = tx.query_row(
            "SELECT lifetime_trials,prior_effective_trials FROM arena WHERE id=?1",
            [spec.arena.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let sql =
            "SELECT candidate_id, sharpe FROM evaluation WHERE partition_id=?1 AND engine_sha256=?2
             AND tier='explore' AND state='scored' ORDER BY candidate_id";
        let scored = tx
            .prepare(sql)?
            .query_map(params![key.partition_id, key.engine_sha256], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<f64>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut ids: Vec<_> = series.iter().map(|r| r.0).collect();
        ids.sort();
        if !ids.iter().copied().eq(scored.iter().map(|r| r.0)) {
            return Err(Error("cluster_cohort_incomplete"));
        }
        let groups = cluster_returns(series, CORRELATION_THRESHOLD);
        for group in &groups {
            for id in group {
                tx.execute(
                    "UPDATE candidate SET family=?1 WHERE id=?2",
                    params![group[0], id],
                )?;
            }
        }
        tx.commit()?;
        Ok(Ledger::clustered(
            lifetime,
            prior,
            &groups,
            scored.into_iter().filter_map(|r| r.1).collect(),
        ))
    }
}
fn sql_count(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error("research_count_overflow"))
}
