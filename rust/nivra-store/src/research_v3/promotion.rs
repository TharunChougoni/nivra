use super::*;
use chrono::NaiveDate;
use std::str::FromStr;

#[derive(Debug, Clone)]
pub struct Promotion {
    pub candidate_id: i64,
    pub arena: ArenaId,
    pub strategy_id: String,
    pub state: PromotionState,
    pub reason: String,
    pub expected_daily_net: Amount,
    pub expected_sd: Amount,
    pub since_ms: i64,
    pub updated_ms: i64,
}
pub(super) fn promotion_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Promotion> {
    Ok(Promotion {
        candidate_id: r.get(0)?,
        arena: parse(r, 1)?,
        strategy_id: r.get(2)?,
        state: parse(r, 3)?,
        reason: r.get(4)?,
        expected_daily_net: parse(r, 5)?,
        expected_sd: parse(r, 6)?,
        since_ms: r.get(7)?,
        updated_ms: r.get(8)?,
    })
}
pub(super) fn parse<T: FromStr>(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<T> {
    r.get::<_, String>(i)?
        .parse()
        .map_err(|_| rusqlite::Error::InvalidQuery)
}
impl ArenaStore {
    /// First insert is always Forward. A retry cannot reset registered state,
    /// change the pinned expectation or bring a terminal version back.
    pub fn upsert_promotion(&mut self, p: &Promotion) -> Result<()> {
        use PromotionEvent::*;
        use PromotionState::*;
        if p.expected_sd < Amount::ZERO {
            return Err(Error("promotion_sd_invalid"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<PromotionState> = tx
            .query_row(
                "SELECT state FROM promotion WHERE candidate_id=?1",
                [p.candidate_id],
                |r| parse(r, 0),
            )
            .optional()?;
        match old {
            None if p.state != Forward => return Err(Error("promotion_must_start_forward")),
            None if !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM arena a JOIN look l ON l.partition_id=a.active_partition
                 WHERE a.id=?1 AND l.candidate_id=?2 AND l.passed=1)",
                params![p.arena.as_str(),p.candidate_id],|r|r.get::<_,bool>(0))? => {
                return Err(Error("promotion_validation_required"));
            }
            Some(state) if state != p.state => {
                let event = match p.state {
                    Forward => return Err(Error("promotion_transition_invalid")),
                    Eligible if state == Probation => Recover,
                    Eligible => Graduate,
                    Probation => Warn,
                    Demoted => Demote,
                    Retired => Retire,
                };
                transition(state, event).map_err(Error)?;
            }
            _ => (),
        }
        let sql = "INSERT INTO promotion(candidate_id, arena, strategy_id, state, reason,
             expected_daily_net, expected_sd, since_ms, updated_ms)  SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7,
             ?8, ?9 FROM candidate WHERE id=?1 AND arena=?2  ON CONFLICT(candidate_id) DO UPDATE SET
             state=excluded.state, reason=excluded.reason,   since_ms=CASE WHEN
             promotion.state=excluded.state THEN promotion.since_ms ELSE excluded.since_ms END,
             updated_ms=excluded.updated_ms WHERE promotion.strategy_id=excluded.strategy_id AND
             promotion.updated_ms<=excluded.updated_ms  AND
             promotion.expected_daily_net=excluded.expected_daily_net AND
             promotion.expected_sd=excluded.expected_sd";
        let n = tx.execute(
            sql,
            params![
                p.candidate_id,
                p.arena.as_str(),
                p.strategy_id,
                p.state.as_str(),
                p.reason,
                p.expected_daily_net.to_string(),
                p.expected_sd.to_string(),
                p.since_ms,
                p.updated_ms
            ],
        )?;
        if n != 1 {
            return Err(Error("promotion_conflict"));
        }
        tx.commit()?;
        Ok(())
    }
    pub fn pending_library_registrations(&self) -> Result<Vec<Promotion>> {
        let sql = "SELECT candidate_id, arena, strategy_id, state, reason, expected_daily_net, expected_sd,
             since_ms, updated_ms FROM promotion WHERE registered_in_library=0 AND state NOT IN
             ('retired', 'demoted') ORDER BY candidate_id";
        Ok(self
            .db
            .prepare(sql)?
            .query_map([], promotion_row)?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn mark_registered_in_library(&self, id: i64, now: i64) -> Result<()> {
        let sql =
            "UPDATE promotion SET registered_in_library=1, updated_ms=max(updated_ms, ?2) WHERE
             candidate_id=?1 AND state NOT IN ('retired', 'demoted')";
        if self.db.execute(sql, params![id, now])? != 1 {
            return Err(Error("promotion_not_pending"));
        }
        Ok(())
    }
    pub fn forward_capacity_count(&self, arena: ArenaId) -> Result<u32> {
        Ok(self.db.query_row(
            "SELECT count(*) FROM promotion WHERE arena=?1 AND state='forward'",
            [arena.as_str()],
            |r| r.get(0),
        )?)
    }
    pub fn record_forward_row(
        &self,
        id: i64,
        row: &ForwardSessionRow,
        evidence_blob: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let sql = "INSERT INTO forward_row SELECT ?1, arena, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10 FROM
             promotion WHERE candidate_id=?1 AND state IN ('forward', 'eligible', 'probation') AND NOT
             EXISTS(SELECT 1 FROM forward_row WHERE candidate_id=?1 AND protocol_sha256<>?3) ON
             CONFLICT DO NOTHING";
        if self.db.execute(
            sql,
            params![
                id,
                row.session.to_string(),
                row.protocol_sha256,
                row.net_pnl.to_string(),
                row.max_drawdown_bps,
                sql_count(row.trades)?,
                sql_count(row.failures)?,
                sql_count(row.refusals)?,
                evidence_blob,
                now
            ],
        )? != 1
        {
            return Err(Error("forward_row_conflict"));
        }
        Ok(())
    }
    pub fn forward_rows_for_candidate(&self, id: i64) -> Result<Vec<ForwardSessionRow>> {
        let sql =
            "SELECT session, protocol_sha256, net_pnl, max_drawdown_bps, trades, failures, refusals
             FROM forward_row WHERE candidate_id=?1 ORDER BY session";
        Ok(self
            .db
            .prepare(sql)?
            .query_map([id], forward_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// One ordered scan for all versions in a status projection.
    pub fn forward_histories(
        &self,
    ) -> Result<std::collections::BTreeMap<i64, Vec<ForwardSessionRow>>> {
        let mut histories = std::collections::BTreeMap::<i64, Vec<_>>::new();
        let mut stmt=self.db.prepare("SELECT session, protocol_sha256, net_pnl, max_drawdown_bps, trades, failures, refusals, candidate_id
             FROM forward_row ORDER BY candidate_id,session")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            histories
                .entry(row.get(7)?)
                .or_default()
                .push(forward_row(row)?);
        }
        Ok(histories)
    }
}
fn forward_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<ForwardSessionRow> {
    Ok(ForwardSessionRow {
        session: parse::<NaiveDate>(r, 0)?,
        protocol_sha256: r.get(1)?,
        net_pnl: parse(r, 2)?,
        max_drawdown_bps: r.get(3)?,
        trades: count(r, 4)?,
        failures: count(r, 5)?,
        refusals: count(r, 6)?,
    })
}
fn count(r: &rusqlite::Row<'_>, i: usize) -> rusqlite::Result<u64> {
    let n: i64 = r.get(i)?;
    n.try_into()
        .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(i, n))
}
