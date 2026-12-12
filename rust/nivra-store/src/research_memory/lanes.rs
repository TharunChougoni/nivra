//! Durable pi lane jobs and the desk's decision mailbox.
//!
//! A job moves `queued` → `running` → `done`, or back to `queued` for another
//! attempt, or ends `failed` or `expired`. Every `failed` or `expired` row
//! stays unalerted until its owner raises the alert, so no job ends silently.
use super::{Error, Result, Store};
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Done,
    Failed,
    Expired,
}

impl JobState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Expired => "expired",
        }
    }
    fn parse(raw: &str) -> rusqlite::Result<Self> {
        Ok(match raw {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "expired" => Self::Expired,
            _ => return Err(rusqlite::Error::InvalidQuery),
        })
    }
}

pub struct NewLaneJob<'a> {
    pub session: NaiveDate,
    pub lane: &'a str,
    pub kind: &'a str,
    /// Two triggers with one key are one job while it waits.
    pub idempotency_key: &'a str,
    /// The trigger as JSON.
    pub trigger: &'a str,
    pub max_attempts: u32,
    pub deadline_ms: i64,
    pub now_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LaneJob {
    pub id: i64,
    pub session: NaiveDate,
    pub lane: String,
    pub kind: String,
    pub idempotency_key: String,
    pub trigger: String,
    pub state: JobState,
    pub attempts: u32,
    pub max_attempts: u32,
    pub deadline_ms: i64,
    pub not_before_ms: i64,
    pub reason: Option<String>,
    pub alerted_ms: Option<i64>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

/// How a running job's attempt ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobEnd<'a> {
    Done,
    /// Run again from `not_before_ms` while attempts remain; `failed` after
    /// the last one.
    Retry {
        reason: &'a str,
        not_before_ms: i64,
    },
    /// Run again from `not_before_ms` without spending the attempt: the
    /// provider is parked or the agent is restarting.
    Park {
        reason: &'a str,
        not_before_ms: i64,
    },
    Fail {
        reason: &'a str,
    },
    Expire {
        reason: &'a str,
    },
}

const JOB: &str = "SELECT id,session,lane,kind,idempotency_key,trigger,state,attempts,max_attempts,
    deadline_ms,not_before_ms,reason,alerted_ms,created_ms,updated_ms FROM lane_job";

fn job_row(row: &Row<'_>) -> rusqlite::Result<LaneJob> {
    let session: String = row.get(1)?;
    Ok(LaneJob {
        id: row.get(0)?,
        session: session.parse().map_err(|_| rusqlite::Error::InvalidQuery)?,
        lane: row.get(2)?,
        kind: row.get(3)?,
        idempotency_key: row.get(4)?,
        trigger: row.get(5)?,
        state: JobState::parse(&row.get::<_, String>(6)?)?,
        attempts: row.get(7)?,
        max_attempts: row.get(8)?,
        deadline_ms: row.get(9)?,
        not_before_ms: row.get(10)?,
        reason: row.get(11)?,
        alerted_ms: row.get(12)?,
        created_ms: row.get(13)?,
        updated_ms: row.get(14)?,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionState {
    Pending,
    Applied,
    Refused,
}

impl DecisionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Refused => "refused",
        }
    }
    fn parse(raw: &str) -> rusqlite::Result<Self> {
        Ok(match raw {
            "pending" => Self::Pending,
            "applied" => Self::Applied,
            "refused" => Self::Refused,
            _ => return Err(rusqlite::Error::InvalidQuery),
        })
    }
}

pub struct NewDeskDecision<'a> {
    pub session: NaiveDate,
    pub sleeve: &'a str,
    pub slot: Option<&'a str>,
    pub job_id: Option<i64>,
    pub turn_id: &'a str,
    /// The trigger kind the turn answered.
    pub trigger: &'a str,
    pub menu_sha256: Option<&'a str>,
    /// The chosen strategy id; `None` stands the sleeve down.
    pub choice: Option<&'a str>,
    pub rationale: &'a str,
    pub expected_outcome: Option<&'a str>,
    /// The sleeve's writer generation the desk read before it chose.
    pub generation: i64,
    /// What the sleeve ran when the choice was made; `None` when it ran
    /// nothing.
    pub incumbent: Option<&'a str>,
    pub valid_until_ms: i64,
    pub now_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeskDecision {
    pub id: i64,
    pub session: NaiveDate,
    pub sleeve: String,
    pub slot: Option<String>,
    pub job_id: Option<i64>,
    pub turn_id: String,
    pub trigger: String,
    pub menu_sha256: Option<String>,
    pub choice: Option<String>,
    pub rationale: String,
    pub expected_outcome: Option<String>,
    pub generation: i64,
    pub incumbent: Option<String>,
    pub valid_until_ms: i64,
    pub state: DecisionState,
    pub refusal: Option<String>,
    pub created_ms: i64,
    pub settled_ms: Option<i64>,
}

const DECISION: &str = "SELECT id,session,sleeve,slot,job_id,turn_id,trigger,menu_sha256,choice,
    rationale,expected_outcome,generation,valid_until_ms,state,refusal,created_ms,settled_ms,incumbent
    FROM desk_decision";

fn decision_row(row: &Row<'_>) -> rusqlite::Result<DeskDecision> {
    let session: String = row.get(1)?;
    Ok(DeskDecision {
        id: row.get(0)?,
        session: session.parse().map_err(|_| rusqlite::Error::InvalidQuery)?,
        sleeve: row.get(2)?,
        slot: row.get(3)?,
        job_id: row.get(4)?,
        turn_id: row.get(5)?,
        trigger: row.get(6)?,
        menu_sha256: row.get(7)?,
        choice: row.get(8)?,
        rationale: row.get(9)?,
        expected_outcome: row.get(10)?,
        generation: row.get(11)?,
        valid_until_ms: row.get(12)?,
        state: DecisionState::parse(&row.get::<_, String>(13)?)?,
        refusal: row.get(14)?,
        created_ms: row.get(15)?,
        settled_ms: row.get(16)?,
        incumbent: row.get(17)?,
    })
}

/// How the controller settled a pending decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionEnd<'a> {
    Applied,
    Refused(&'a str),
}

impl Store {
    /// Journal one trigger as a job. A job with the same key still waiting
    /// is superseded in place by the newer trigger and its deadline; the
    /// returned flag says so.
    pub fn enqueue_job(&mut self, new: &NewLaneJob<'_>) -> Result<(LaneJob, bool)> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let waiting: Option<i64> = tx
            .query_row(
                "SELECT id FROM lane_job WHERE session=?1 AND lane=?2 AND idempotency_key=?3
                 AND state='queued'",
                params![new.session.to_string(), new.lane, new.idempotency_key],
                |row| row.get(0),
            )
            .optional()?;
        let id = match waiting {
            Some(id) => {
                tx.execute(
                    "UPDATE lane_job SET trigger=?2, deadline_ms=max(deadline_ms, ?3),
                     max_attempts=?4, updated_ms=?5 WHERE id=?1",
                    params![
                        id,
                        new.trigger,
                        new.deadline_ms,
                        new.max_attempts,
                        new.now_ms
                    ],
                )?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO lane_job(session,lane,kind,idempotency_key,trigger,state,attempts,
                     max_attempts,deadline_ms,not_before_ms,created_ms,updated_ms)
                     VALUES(?1,?2,?3,?4,?5,'queued',0,?6,?7,?8,?8,?8)",
                    params![
                        new.session.to_string(),
                        new.lane,
                        new.kind,
                        new.idempotency_key,
                        new.trigger,
                        new.max_attempts,
                        new.deadline_ms,
                        new.now_ms
                    ],
                )?;
                tx.last_insert_rowid()
            }
        };
        let job = tx.query_row(&format!("{JOB} WHERE id=?1"), [id], job_row)?;
        tx.commit()?;
        Ok((job, waiting.is_some()))
    }

    /// Move a lane's due queued jobs to `running`, spending one attempt
    /// each, before any turn starts. Oldest first.
    pub fn claim_jobs(&mut self, session: NaiveDate, lane: &str, now: i64) -> Result<Vec<LaneJob>> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids: Vec<i64> = tx
            .prepare(
                "SELECT id FROM lane_job WHERE state='queued' AND session=?1 AND lane=?2
                 AND not_before_ms<=?3 ORDER BY id LIMIT CASE WHEN ?2='desk' THEN 1 ELSE -1 END",
            )?
            .query_map(params![session.to_string(), lane, now], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut jobs = Vec::with_capacity(ids.len());
        for id in ids {
            tx.execute(
                "UPDATE lane_job SET state='running', attempts=attempts+1, reason=NULL,
                 updated_ms=?2 WHERE id=?1",
                params![id, now],
            )?;
            jobs.push(tx.query_row(&format!("{JOB} WHERE id=?1"), [id], job_row)?);
        }
        tx.commit()?;
        Ok(jobs)
    }

    /// End the running attempt of each job. A job no longer running is left
    /// alone. Returns the rows as they are now.
    pub fn end_jobs(&mut self, ids: &[i64], end: JobEnd<'_>, now: i64) -> Result<Vec<LaneJob>> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut jobs = Vec::with_capacity(ids.len());
        for id in ids {
            let sql = match end {
                JobEnd::Done => {
                    "UPDATE lane_job SET state='done', reason=NULL, updated_ms=?2
                     WHERE id=?1 AND state='running'"
                }
                JobEnd::Retry { .. } => {
                    "UPDATE lane_job SET state=CASE WHEN attempts<max_attempts THEN 'queued'
                     ELSE 'failed' END, reason=?3, not_before_ms=?4, updated_ms=?2
                     WHERE id=?1 AND state='running'"
                }
                JobEnd::Park { .. } => {
                    "UPDATE lane_job SET state='queued', attempts=max(attempts-1, 0), reason=?3,
                     not_before_ms=?4, updated_ms=?2 WHERE id=?1 AND state='running'"
                }
                JobEnd::Fail { .. } => {
                    "UPDATE lane_job SET state='failed', reason=?3, updated_ms=?2
                     WHERE id=?1 AND state='running'"
                }
                JobEnd::Expire { .. } => {
                    "UPDATE lane_job SET state='expired', reason=?3, updated_ms=?2
                     WHERE id=?1 AND state='running'"
                }
            };
            let (reason, not_before) = match end {
                JobEnd::Done => (None, None),
                JobEnd::Retry {
                    reason,
                    not_before_ms,
                }
                | JobEnd::Park {
                    reason,
                    not_before_ms,
                } => (Some(reason), Some(not_before_ms)),
                JobEnd::Fail { reason } | JobEnd::Expire { reason } => (Some(reason), None),
            };
            let mut statement = tx.prepare(sql)?;
            match (reason, not_before) {
                (None, _) => statement.execute(params![id, now])?,
                (Some(reason), None) => statement.execute(params![id, now, reason])?,
                (Some(reason), Some(at)) => statement.execute(params![id, now, reason, at])?,
            };
            drop(statement);
            if let Some(job) = tx
                .query_row(&format!("{JOB} WHERE id=?1"), [id], job_row)
                .optional()?
            {
                jobs.push(job);
            }
        }
        tx.commit()?;
        Ok(jobs)
    }

    /// Expire queued jobs whose deadline passed.
    pub fn expire_jobs(&mut self, now: i64) -> Result<usize> {
        Ok(self.db.execute(
            "UPDATE lane_job SET state='expired', reason='lane_job_deadline_passed', updated_ms=?1
             WHERE state='queued' AND deadline_ms<=?1",
            [now],
        )?)
    }

    /// After a controller restart: this session's running jobs wait again
    /// without spending an attempt; any other session's open jobs expire.
    pub fn recover_jobs(&mut self, session: NaiveDate, now: i64) -> Result<usize> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let session = session.to_string();
        let resumed = tx.execute(
            "UPDATE lane_job SET state='queued', attempts=max(attempts-1, 0),
             reason='lane_job_restarted', updated_ms=?2 WHERE state='running' AND session=?1",
            params![session, now],
        )?;
        tx.execute(
            "UPDATE lane_job SET state='expired', reason='lane_job_session_ended', updated_ms=?2
             WHERE state IN ('queued','running') AND session<>?1",
            params![session, now],
        )?;
        tx.commit()?;
        Ok(resumed)
    }

    /// Every job of a session, oldest first.
    pub fn session_jobs(&self, session: NaiveDate) -> Result<Vec<LaneJob>> {
        Ok(self
            .db
            .prepare(&format!("{JOB} WHERE session=?1 ORDER BY id"))?
            .query_map([session.to_string()], job_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The trigger kinds of a session with a job still queued or running.
    pub fn open_kinds(&self, session: NaiveDate) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare(
                "SELECT DISTINCT kind FROM lane_job WHERE state IN ('queued','running')
                 AND session=?1",
            )?
            .query_map([session.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Ids of a session's running jobs, oldest first.
    pub fn running_jobs(&self, session: NaiveDate) -> Result<Vec<i64>> {
        Ok(self
            .db
            .prepare("SELECT id FROM lane_job WHERE state='running' AND session=?1 ORDER BY id")?
            .query_map([session.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn job(&self, id: i64) -> Result<Option<LaneJob>> {
        Ok(self
            .db
            .query_row(&format!("{JOB} WHERE id=?1"), [id], job_row)
            .optional()?)
    }

    /// Jobs that ended `failed` or `expired` and whose alert was not raised.
    pub fn unalerted_jobs(&self) -> Result<Vec<LaneJob>> {
        Ok(self
            .db
            .prepare(&format!(
                "{JOB} WHERE state IN ('failed','expired') AND alerted_ms IS NULL ORDER BY id"
            ))?
            .query_map([], job_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_job_alerted(&mut self, id: i64, now: i64) -> Result<()> {
        self.db.execute(
            "UPDATE lane_job SET alerted_ms=?2 WHERE id=?1 AND alerted_ms IS NULL",
            params![id, now],
        )?;
        Ok(())
    }

    pub fn post_decision(&mut self, new: &NewDeskDecision<'_>) -> Result<DeskDecision> {
        if new.generation < 0 || new.rationale.is_empty() {
            return Err(Error("research_store_record_invalid"));
        }
        self.db.execute(
            "INSERT INTO desk_decision(session,sleeve,slot,job_id,turn_id,trigger,menu_sha256,choice,
             rationale,expected_outcome,generation,valid_until_ms,state,created_ms,incumbent)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'pending',?13,?14)",
            params![
                new.session.to_string(),
                new.sleeve,
                new.slot,
                new.job_id,
                new.turn_id,
                new.trigger,
                new.menu_sha256,
                new.choice,
                new.rationale,
                new.expected_outcome,
                new.generation,
                new.valid_until_ms,
                new.now_ms,
                new.incumbent
            ],
        )?;
        let id = self.db.last_insert_rowid();
        Ok(self
            .db
            .query_row(&format!("{DECISION} WHERE id=?1"), [id], decision_row)?)
    }

    /// All decisions in this session, oldest first.
    pub fn session_decisions(&self, session: NaiveDate) -> Result<Vec<DeskDecision>> {
        Ok(self
            .db
            .prepare(&format!("{DECISION} WHERE session=?1 ORDER BY id"))?
            .query_map([session.to_string()], decision_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Pending decisions of every session, oldest first.
    pub fn pending_decisions(&self) -> Result<Vec<DeskDecision>> {
        Ok(self
            .db
            .prepare(&format!("{DECISION} WHERE state='pending' ORDER BY id"))?
            .query_map([], decision_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn decision(&self, id: i64) -> Result<Option<DeskDecision>> {
        Ok(self
            .db
            .query_row(&format!("{DECISION} WHERE id=?1"), [id], decision_row)
            .optional()?)
    }

    /// Settle a pending decision; `false` when it was already settled.
    pub fn settle_decision(&mut self, id: i64, end: DecisionEnd<'_>, now: i64) -> Result<bool> {
        let (state, refusal) = match end {
            DecisionEnd::Applied => (DecisionState::Applied, None),
            DecisionEnd::Refused(code) => (DecisionState::Refused, Some(code)),
        };
        Ok(self.db.execute(
            "UPDATE desk_decision SET state=?2, refusal=?3, settled_ms=?4
             WHERE id=?1 AND state='pending'",
            params![id, state.as_str(), refusal, now],
        )? == 1)
    }
}
