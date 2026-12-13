//! Settling a claimed batch: its ending is kept until the store records it,
//! with the triggers it starts, and a running job nothing holds is put back.

use super::super::super::jobs::{self, AttemptReport, Settle};
use super::super::super::triggers::{Trigger, TriggerKind};
use super::super::append;
use super::super::worker::{Finished, WorkerKind};
use super::{Coordinator, RETRY_MS};
use crate::runtime::Result;
use nivra_store::research_memory::LaneJob;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

/// How a claimed batch ended, kept until the store records it, so a busy
/// or failing record never drops a job's ending.
pub(super) struct Ending {
    job_ids: Vec<i64>,
    end: Settle,
    /// Triggers the ending starts, journalled after it.
    follow_ups: Vec<Trigger>,
}

impl Coordinator {
    /// End claimed jobs that will not run, each for its own reason. The
    /// ending is kept until the store records it.
    pub(super) fn end(&mut self, job_ids: Vec<i64>, end: Settle, now: i64) -> Result<()> {
        self.keep(job_ids, end);
        self.record_endings(now)
    }

    /// Keep an ending for the next time endings are recorded.
    pub(super) fn keep(&mut self, job_ids: Vec<i64>, end: Settle) {
        self.unsettled.push_back(Ending {
            job_ids,
            end,
            follow_ups: Vec::new(),
        });
    }

    /// A running job that no worker holds and no kept ending names lost its
    /// attempt between its claim and its hand-off, for example to an error
    /// on the way: it waits for its next attempt, or expires at its deadline.
    pub(super) fn requeue_unheld(&mut self, now: i64) -> Result<()> {
        let held: BTreeSet<i64> = [&self.desk, &self.background]
            .into_iter()
            .filter_map(|worker| worker.running.as_ref())
            .flat_map(|running| running.job_ids.iter().copied())
            .chain(
                self.unsettled
                    .iter()
                    .flat_map(|ending| ending.job_ids.iter().copied()),
            )
            .collect();
        let session = self.c.session;
        let unheld: Vec<i64> = self
            .store(now)?
            .running_jobs(session)?
            .into_iter()
            .filter(|id| !held.contains(id))
            .collect();
        if unheld.is_empty() {
            return Ok(());
        }
        self.end(unheld, retry("lane_job_unheld", now), now)
    }

    /// Record the kept endings, oldest first. One the store refuses stays
    /// kept, with the ones after it, for the next pass.
    pub(super) fn record_endings(&mut self, now: i64) -> Result<()> {
        while let Some(mut ending) = self.unsettled.pop_front() {
            if let Err(error) = self.record_ending(&mut ending, now) {
                self.unsettled.push_front(ending);
                return Err(error);
            }
        }
        Ok(())
    }

    /// The jobs' ending first, then each follow-up trigger, each dropped
    /// from the ending once it commits.
    fn record_ending(&mut self, ending: &mut Ending, now: i64) -> Result<()> {
        let c = Arc::clone(&self.c);
        let settings = self.engine.settings().clone();
        let store = self.store(now)?;
        if !ending.job_ids.is_empty() {
            store.end_jobs(&ending.job_ids, ending.end.end(), now)?;
            ending.job_ids.clear();
        }
        while let Some(trigger) = ending.follow_ups.first() {
            jobs::enqueue(store, &c, &settings, trigger, now)?;
            ending.follow_ups.remove(0);
        }
        Ok(())
    }

    /// Settle a finished batch: its jobs' attempt, the breaker, and what the
    /// turns left for the next ones.
    pub(super) fn settle(&mut self, kind: WorkerKind, f: Finished) -> Result<()> {
        let now = (self.spawn.clock)();
        self.worker(kind).running = None;
        if f.research_loop() {
            match f.error.as_deref() {
                Some(error) => {
                    let reason = crate::runtime::diagnostics::code(error).to_owned();
                    if self.loop_failure.as_deref() != Some(reason.as_str()) {
                        eprintln!("research_loop_worker_failed reason={reason}");
                        crate::runtime::diagnostics::note(
                            &self.c.directory,
                            now,
                            "failure",
                            json!({"stage":"research_loop_worker","reason":reason}),
                        );
                        self.loop_failure = Some(reason);
                    }
                }
                None => self.loop_failure = None,
            }
            let next = f
                .loop_report
                .as_ref()
                .map_or(now.saturating_add(RETRY_MS), |report| report.next_step_ms);
            self.loop_next_ms = next.max(now.saturating_add(1_000));
            self.last.insert(
                kind,
                json!({"lane":f.lane,"research_loop":f.loop_report,"error":f.error,"settled_ms":now}),
            );
            return Ok(());
        }
        let mut parked_until: Option<i64> = None;
        for provider in f.quota_providers() {
            let until = self.breaker.trip(provider, now);
            parked_until = Some(parked_until.map_or(until, |at| at.min(until)));
        }
        for turn in &f.turns {
            if turn.ok && turn.fallback.is_none() {
                self.breaker.close(&turn.provider);
            }
        }
        let turns: Vec<(bool, Option<String>)> = f
            .turns
            .iter()
            .map(|turn| (turn.ok, turn.error.clone()))
            .collect();
        let settled = jobs::settle(
            &AttemptReport {
                error: f.error.as_deref(),
                retry_at_ms: f.retry_at_ms,
                turns: &turns,
                deadline_ms: f.deadline_ms,
                now,
            },
            parked_until,
        );
        let mut follow_ups = Vec::new();
        if let Some(text) = &f.review {
            self.agenda = Some(text.chars().take(4_000).collect());
            follow_ups.push(Trigger::new(TriggerKind::Agenda, "review_agenda", now));
        }
        self.last.insert(
            kind,
            json!({"lane":f.lane,"jobs":f.job_ids,"turns":f.turns.iter().map(|t| &t.summary).collect::<Vec<_>>(),
                "error":f.error,"settled":format!("{settled:?}"),"settled_ms":now}),
        );
        self.unsettled.push_back(Ending {
            job_ids: f.job_ids,
            end: settled,
            follow_ups,
        });
        let c = Arc::clone(&self.c);
        for (file, text) in [("review.md", &f.review), ("after-close.md", &f.after_close)] {
            let Some(text) = text else { continue };
            let written = crate::runtime::workspace::WorkspaceRoot::research(&c, &self.cfg)
                .and_then(|root| {
                    crate::runtime::workspace::research::record_journal(
                        &root, c.session, file, text,
                    )
                });
            if let Err(error) = written {
                append(
                    &c,
                    "triggers.ndjson",
                    &json!({"event":"journal_write_failed","at_ms":now,"file":file,
                        "reason":crate::runtime::failure_code(error.as_ref())}),
                )?;
            }
        }
        self.record_endings(now)?;
        let store = self.store(now)?;
        jobs::raise_alerts(store, &c, now)?;
        Ok(())
    }
}

pub(super) fn ids(jobs: &[LaneJob]) -> Vec<i64> {
    jobs.iter().map(|job| job.id).collect()
}

/// Another attempt, from now.
pub(super) fn retry(reason: &str, now: i64) -> Settle {
    Settle::Retry {
        reason: reason.to_owned(),
        at_ms: now,
    }
}
