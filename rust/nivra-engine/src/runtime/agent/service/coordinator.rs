//! The lane coordinator thread. Each controller snapshot it fires triggers
//! and journals each as a `lane_job` before anything runs, rotates the
//! sleeves, and hands due batches to the desk and background workers. It
//! settles every finished batch: done, another attempt, parked by the
//! provider breaker, `failed` or `expired` with an alert. It restarts a dead
//! worker and runs that worker's batch again.
use super::super::breaker::{Breaker, Route};
use super::super::brief;
use super::super::jobs::{self, AttemptReport};
use super::super::lanes;
use super::super::protocol::Usage;
use super::super::requests::Requests;
use super::super::triggers::{Observation, Phase, Trigger, TriggerEngine, TriggerKind};
use super::super::{AgentSettings, Lane};
use super::worker::{self, Finished, Running, Spawn, Worker, WorkerJob, WorkerKind};
use super::{LaneSnapshot, Notice, Shared, Start, append};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::wide::strategy_run;
use crate::runtime::{Config, Connection, Result, autoresearch};
use nivra_store::research_memory::{JobEnd, LaneJob, Store};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long a context or store failure waits before the next try.
const RETRY_MS: i64 = 5_000;
/// How often the queued research requests are counted.
const REQUESTS_EVERY_MS: i64 = 5_000;

pub(super) fn spawn(
    start: Start,
    shared: Arc<Shared>,
) -> std::io::Result<(Sender<Notice>, JoinHandle<()>)> {
    let (notices, inbox) = channel();
    let own = notices.clone();
    let handle = std::thread::Builder::new()
        .name("nivra-agent-lanes".into())
        .spawn(move || match Coordinator::new(start, shared, own) {
            Ok(mut coordinator) => coordinator.run(&inbox),
            Err(error) => eprintln!(
                "agent_coordinator_unavailable reason={}",
                crate::runtime::failure_code(error.as_ref())
            ),
        })?;
    Ok((notices, handle))
}

/// The session phase the lanes see.
pub(super) fn phase(c: &Config, settings: &AgentSettings, s: &LaneSnapshot) -> Phase {
    let p = &s.portfolio;
    let in_session = crate::runtime::local(s.now).date_naive() == c.session;
    if (in_session && s.decision_ready) || s.sealed {
        Phase::at(
            s.minute,
            c.execution.session_start_minute,
            settings.triggers().desk.pre_close_minute,
            c.execution.session_end_minute,
            s.sealed,
        )
    } else if in_session
        && s.prepared
        && s.minute < c.execution.session_start_minute
        && !(p.closed || p.stopped)
    {
        Phase::PreOpen
    } else {
        Phase::Closed
    }
}

/// Files every pass reads, parsed again only after they change.
#[derive(Default)]
struct Reads {
    spend: lanes::SpendReader,
    supervision: strategy_run::SupervisionReader,
    research_loop: autoresearch::StatusReader,
}

/// What one pass of the coordinator reads.
pub(super) struct Pass<'a> {
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    pub s: &'a LaneSnapshot,
    pub book: &'a Connection,
}

pub(super) struct Coordinator {
    pub(super) c: Arc<Config>,
    cfg: Arc<PlannerConfig>,
    settings: AgentSettings,
    shared: Arc<Shared>,
    spawn: Spawn,
    desk: Worker,
    background: Worker,
    engine: TriggerEngine,
    store: Option<Store>,
    book: Option<Connection>,
    breaker: Breaker,
    agenda: Option<String>,
    /// The session and incumbent the host last queued a comparison for.
    pub(super) comparison_asked: Option<(chrono::NaiveDate, String, i64)>,
    /// When the host last checked the options sleeve's running version for a
    /// session loss.
    pub(super) options_rotation_at: i64,
    loop_next_ms: i64,
    loop_status: (i64, Value),
    requests: (i64, usize),
    reads: Reads,
    retry_at_ms: i64,
    failure: Option<String>,
    last: BTreeMap<WorkerKind, Value>,
    snapshot: Option<Arc<LaneSnapshot>>,
}

impl Coordinator {
    fn new(start: Start, shared: Arc<Shared>, notices: Sender<Notice>) -> Result<Self> {
        let spawn = Spawn {
            settings: start.settings.clone(),
            spawn: start.spawn,
            clock: Arc::clone(&start.clock),
            stop: Arc::new(AtomicBool::new(false)),
            notices,
            shared: Arc::clone(&shared),
        };
        Ok(Self {
            engine: TriggerEngine::new(start.settings.triggers()),
            desk: Worker::start(WorkerKind::Desk, &spawn)?,
            background: Worker::start(WorkerKind::Background, &spawn)?,
            c: start.c,
            cfg: start.cfg,
            settings: start.settings,
            shared,
            spawn,
            store: None,
            book: None,
            breaker: Breaker::default(),
            agenda: None,
            comparison_asked: None,
            options_rotation_at: 0,
            loop_next_ms: 0,
            loop_status: (i64::MIN, Value::Null),
            requests: (i64::MIN, 0),
            reads: Reads::default(),
            retry_at_ms: 0,
            failure: None,
            last: BTreeMap::new(),
            snapshot: None,
        })
    }

    fn run(&mut self, inbox: &Receiver<Notice>) {
        loop {
            let result = match inbox.recv_timeout(Duration::from_secs(1)) {
                Ok(Notice::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Notice::Snapshot) => match self.shared.take_snapshot() {
                    Some(snapshot) => {
                        self.snapshot = Some(Arc::clone(&snapshot));
                        self.pass(&snapshot)
                    }
                    None => Ok(()),
                },
                Ok(Notice::Finished(kind, finished)) => self
                    .settle(kind, *finished)
                    .and_then(|()| self.after_settle()),
                Err(RecvTimeoutError::Timeout) => self.supervise((self.spawn.clock)()),
            };
            self.report(result);
        }
        self.spawn.stop.store(true, Ordering::Release);
        self.desk.stop();
        self.background.stop();
    }

    fn report(&mut self, result: Result<()>) {
        match result {
            Ok(()) => self.failure = None,
            Err(error) => {
                let reason = crate::runtime::failure_code(error.as_ref());
                if self.failure.as_deref() != Some(reason.as_str()) {
                    eprintln!("agent_lanes_failed reason={reason}");
                    crate::runtime::diagnostics::note(
                        &self.c.directory,
                        (self.spawn.clock)(),
                        "failure",
                        json!({"stage":"agent_lanes","reason":crate::runtime::diagnostics::code(&reason)}),
                    );
                    self.failure = Some(reason);
                }
            }
        }
        self.publish((self.spawn.clock)());
    }

    /// After a batch settles, start the next one without waiting for the
    /// next snapshot.
    fn after_settle(&mut self) -> Result<()> {
        match self.snapshot.clone() {
            Some(snapshot) => {
                let phase = phase(&self.c, &self.settings, &snapshot);
                let spent = self.reads.spend.read(&self.c).unwrap_or_default();
                self.dispatch(&snapshot, phase, &spent, None)
            }
            None => Ok(()),
        }
    }

    /// The research record, opened on first use. Opening it resumes this
    /// session's jobs a stopped controller left running and expires every
    /// earlier session's, and rebuilds which once-a-session triggers fired.
    fn store(&mut self, now: i64) -> Result<&mut Store> {
        if self.store.is_none() {
            if now < self.retry_at_ms {
                return Err("agent_lane_store_unavailable".into());
            }
            let opened = (|| -> Result<Store> {
                let mut store = Store::open(&autoresearch::research_root(&self.c)?)?;
                store.recover_jobs(self.c.session, now)?;
                let fired: Vec<Trigger> = store
                    .session_jobs(self.c.session)?
                    .iter()
                    .filter_map(jobs::trigger)
                    .collect();
                self.engine.restore(&fired);
                Ok(store)
            })();
            match opened {
                Ok(store) => self.store = Some(store),
                Err(error) => {
                    self.retry_at_ms = now.saturating_add(RETRY_MS);
                    return Err(error);
                }
            }
        }
        self.store
            .as_mut()
            .ok_or_else(|| "agent_lane_store_unavailable".into())
    }

    fn worker(&mut self, kind: WorkerKind) -> &mut Worker {
        match kind {
            WorkerKind::Desk => &mut self.desk,
            WorkerKind::Background => &mut self.background,
        }
    }

    fn fraction(&self, lane: Lane, spent: &BTreeMap<String, Usage>) -> f64 {
        let Ok(settings) = self.settings.lane(lane) else {
            return 1.0;
        };
        let used = worker::spent(spent, lane);
        (used.calls as f64 / settings.daily_calls as f64)
            .max(used.cost_usd / settings.daily_cost_usd)
            .clamp(0.0, 1.0)
    }

    /// One controller snapshot: fire and journal triggers, rotate the
    /// sleeves, start due batches and raise alerts for lost jobs.
    fn pass(&mut self, s: &Arc<LaneSnapshot>) -> Result<()> {
        let now = s.now;
        let c = Arc::clone(&self.c);
        let cfg = Arc::clone(&self.cfg);
        self.supervise(now)?;
        self.store(now)?;
        if now.saturating_sub(self.loop_status.0) >= 15_000 {
            self.loop_status = (now, self.reads.research_loop.read(&c, &cfg, now));
        }
        let spent = self.reads.spend.read(&c).unwrap_or_default();
        let phase = phase(&c, &self.settings, s);
        let research = self.settings.lanes.contains_key(&Lane::Research);
        if research && now.saturating_sub(self.requests.0) >= REQUESTS_EVERY_MS {
            let queued = Requests::new(&c, &self.engine.settings().research)
                .queued(now, 1)?
                .len();
            self.requests = (now, queued);
        }
        let supervision = self.reads.supervision.read(&c, &cfg);
        let regime = s.regime.clone().or_else(|| {
            s.scanner.as_ref().and_then(|scanner| {
                crate::runtime::wide::controller::market_regime(&cfg, scanner, &s.features, now)
            })
        });
        let store = self.store(now)?;
        let open: BTreeSet<TriggerKind> = store
            .open_kinds(c.session)?
            .iter()
            .filter_map(|kind| serde_json::from_value(json!(kind)).ok())
            .collect();
        let review_running = self
            .background
            .running
            .as_ref()
            .is_some_and(|running| running.lane == Lane::Review);
        // A trigger is spent only once its job is journalled.
        let unspent = self.engine.clone();
        let fired = self.engine.observe(&Observation {
            now,
            minute: s.minute,
            open_minute: c.execution.session_start_minute,
            phase,
            fills: s.portfolio.fills.len(),
            desk_budget_left: self.settings.lanes.contains_key(&Lane::Desk)
                && self.fraction(Lane::Desk, &spent) < 1.0,
            research_budget_left: research && self.fraction(Lane::Research, &spent) < 1.0,
            requests_queued: self.requests.1,
            after_close_due: research
                && phase == Phase::Sealed
                && !lanes::root(&c).join(lanes::AFTER_CLOSE_MARKER).exists(),
            review_running,
            open: &open,
            strategy_supervision: supervision.supervised,
            strategy_accepted: supervision.accepted(),
            strategy_health: s.strategy_health.as_ref().filter(|_| {
                supervision.supervised
                    && !(s.portfolio.halted || s.portfolio.stopped || s.portfolio.closed)
            }),
            regime: regime.as_ref().map(|r| r.label.as_str()),
        });
        let settings = self.engine.settings().clone();
        let mut journalled = 0;
        let store = self.store(now)?;
        let enqueued = fired.iter().try_for_each(|trigger| {
            jobs::enqueue(store, &c, &settings, trigger, now)?;
            journalled += 1;
            Result::Ok(())
        });
        if let Err(error) = enqueued {
            // The rest fire again on the next pass.
            self.engine = unspent;
            self.engine.restore(&fired[..journalled]);
            return Err(error);
        }
        self.store(now)?.expire_jobs(now)?;
        self.rotation(s, phase, &fired, supervision.active_id.as_deref())?;
        self.dispatch(s, phase, &spent, regime)?;
        let store = self.store(now)?;
        jobs::raise_alerts(store, &c, now)?;
        Ok(())
    }

    /// The host's sleeve rotation, on a read-only connection to the book.
    fn rotation(
        &mut self,
        s: &LaneSnapshot,
        phase: Phase,
        fired: &[Trigger],
        running: Option<&str>,
    ) -> Result<()> {
        let path = self.c.directory.join("paper.sqlite");
        if self.book.is_none() && path.exists() {
            let db = crate::runtime::open_book_current_read_only(&path)?;
            db.busy_timeout(Duration::from_millis(2_000))?;
            self.book = Some(db);
        }
        let Some(book) = self.book.take() else {
            return Ok(());
        };
        let (c, cfg) = (Arc::clone(&self.c), Arc::clone(&self.cfg));
        let pass = Pass {
            c: &c,
            cfg: &cfg,
            s,
            book: &book,
        };
        let rotated = self
            .rotate(&pass, phase, fired, running)
            .and_then(|()| self.rotate_options(&pass, phase));
        self.book = Some(book);
        rotated
    }

    /// Restart a worker whose thread died and run its batch again.
    fn supervise(&mut self, now: i64) -> Result<()> {
        for kind in [WorkerKind::Desk, WorkerKind::Background] {
            if !self.worker(kind).dead() {
                continue;
            }
            let spawn = self.spawn.clone();
            let running = self.worker(kind).restart(&spawn)?;
            crate::runtime::diagnostics::note(
                &self.c.directory,
                now,
                "agent_worker_restarted",
                json!({"worker":kind,"lane":running.as_ref().map(|r| r.lane)}),
            );
            if let Some(Running { job_ids, .. }) = running {
                if job_ids.is_empty() {
                    self.loop_next_ms = now.saturating_add(RETRY_MS);
                } else {
                    self.store(now)?.end_jobs(
                        &job_ids,
                        JobEnd::Retry {
                            reason: "agent_worker_exited",
                            not_before_ms: now,
                        },
                        now,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn dispatch(
        &mut self,
        s: &Arc<LaneSnapshot>,
        phase: Phase,
        spent: &BTreeMap<String, Usage>,
        regime: Option<brief::RegimeFacts>,
    ) -> Result<()> {
        let s = &Arc::new(LaneSnapshot {
            regime: regime.or_else(|| s.regime.clone()),
            ..clone_snapshot(s)
        });
        if self.desk.idle() {
            self.start_lane(Lane::Desk, s, phase, spent)?;
        }
        if self.background.idle()
            && !self.start_lane(Lane::Research, s, phase, spent)?
            && !self.start_lane(Lane::Review, s, phase, spent)?
            && s.now >= self.loop_next_ms
            && !phase.trading()
            && phase != Phase::PreOpen
            && self.settings.lanes.contains_key(&Lane::Research)
            && autoresearch::enabled(&self.cfg).is_some()
        {
            self.start_loop(s, phase)?;
        }
        Ok(())
    }

    /// End claimed jobs that will not run, each for its own reason.
    fn end(&mut self, jobs: &[LaneJob], end: JobEnd<'_>, now: i64) -> Result<()> {
        let ids: Vec<i64> = jobs.iter().map(|job| job.id).collect();
        self.store(now)?.end_jobs(&ids, end, now)?;
        Ok(())
    }

    /// Claim a lane's due jobs and hand them to its worker as one batch.
    /// `false` when nothing was started.
    fn start_lane(
        &mut self,
        lane: Lane,
        s: &Arc<LaneSnapshot>,
        phase: Phase,
        spent: &BTreeMap<String, Usage>,
    ) -> Result<bool> {
        let c = Arc::clone(&self.c);
        let now = s.now;
        let route = match self.settings.lane(lane) {
            Ok(settings) => self.breaker.route(settings, now),
            Err(_) => Route::Primary,
        };
        if matches!(route, Route::Parked(_)) {
            return Ok(false);
        }
        let mut claimed = self.store(now)?.claim_jobs(c.session, lane.as_str(), now)?;
        if claimed.is_empty() {
            return Ok(false);
        }
        let Ok(settings) = self.settings.lane(lane).cloned() else {
            self.end(
                &claimed,
                JobEnd::Fail {
                    reason: "agent_lane_not_configured",
                },
                now,
            )?;
            return Ok(false);
        };
        let p = &s.portfolio;
        if lane == Lane::Desk
            && (!(phase.trading() || phase == Phase::PreOpen) || p.halted || p.stopped || p.closed)
        {
            self.end(
                &claimed,
                JobEnd::Expire {
                    reason: "agent_book_not_trading",
                },
                now,
            )?;
            return Ok(false);
        }
        if self.fraction(lane, spent) >= 1.0 {
            self.end(
                &claimed,
                JobEnd::Fail {
                    reason: "agent_budget_exhausted",
                },
                now,
            )?;
            return Ok(false);
        }
        // A once-a-session turn belongs to the job that claimed it, on every
        // attempt; for any other job it already ran and nothing was lost.
        let owner = |job: &LaneJob| format!("lane_job:{}", job.id);
        if lane == Lane::Review && !lanes::claim(&c, lanes::REVIEW_MARKER, &owner(&claimed[0]))? {
            self.end(&claimed, JobEnd::Done, now)?;
            return Ok(false);
        }
        let is_after_close = |job: &LaneJob| job.kind == "after_close";
        if let Some(job) = claimed.iter().find(|job| is_after_close(job))
            && !lanes::claim(&c, lanes::AFTER_CLOSE_MARKER, &owner(job))?
        {
            let (ran, rest): (Vec<_>, Vec<_>) = claimed.into_iter().partition(is_after_close);
            self.end(&ran, JobEnd::Done, now)?;
            if rest.is_empty() {
                return Ok(false);
            }
            claimed = rest;
        }
        let mut triggers: Vec<Trigger> = claimed.iter().filter_map(jobs::trigger).collect();
        triggers.sort_by_key(|trigger| trigger.kind);
        let Some(first) = triggers.first().cloned() else {
            self.end(
                &claimed,
                JobEnd::Fail {
                    reason: "lane_job_trigger_invalid",
                },
                now,
            )?;
            return Ok(false);
        };
        let consumes_agenda = lane == Lane::Research
            && triggers
                .iter()
                .any(|trigger| trigger.kind == TriggerKind::Agenda);
        let after_close = triggers.iter().any(|t| t.kind == TriggerKind::AfterClose);
        let task = match lane {
            Lane::Research if after_close => {
                json!({"kind":"after_close","session":c.session.to_string(),
                    "review":consumes_agenda.then_some(self.agenda.as_deref()).flatten()})
            }
            Lane::Research if consumes_agenda => json!({"kind":"agenda","review":self.agenda}),
            Lane::Research
                if triggers
                    .iter()
                    .any(|t| t.kind == TriggerKind::StrategySearch) =>
            {
                strategy_search_task(&c, &self.cfg, now)
            }
            Lane::Research => json!({"kind":first.kind}),
            Lane::Desk => json!({"kind":first.kind,"reason":first.reason}),
            Lane::Review => json!({"kind":"review","session":c.session.to_string()}),
        };
        if consumes_agenda {
            self.agenda = None;
        }
        let deadline_ms = claimed
            .iter()
            .map(|job| job.deadline_ms)
            .min()
            .unwrap_or(now);
        let job = WorkerJob {
            c: Arc::clone(&c),
            cfg: Arc::clone(&self.cfg),
            lane,
            mode: self.settings.mode,
            job_ids: claimed.iter().map(|job| job.id).collect(),
            triggers,
            task,
            budget: brief::budget(
                lane,
                &worker::spent(spent, lane),
                settings.daily_calls,
                settings.daily_cost_usd,
            ),
            phase,
            research: (lane == Lane::Research).then(|| self.loop_status.1.clone()),
            research_loop: None,
            deadline_ms,
            model: match route {
                Route::Fallback(model) => Some(model),
                Route::Primary | Route::Parked(_) => None,
            },
            snapshot: Arc::clone(s),
        };
        self.hand(WorkerKind::of(lane), job, now)
    }

    /// Hand a batch to its worker. A dead worker is started again and the
    /// batch's jobs wait for their next attempt.
    fn hand(&mut self, kind: WorkerKind, job: WorkerJob, now: i64) -> Result<bool> {
        let Err(job) = self.worker(kind).send(job) else {
            return Ok(true);
        };
        let spawn = self.spawn.clone();
        self.worker(kind).restart(&spawn)?;
        if !job.job_ids.is_empty() {
            self.store(now)?.end_jobs(
                &job.job_ids,
                JobEnd::Retry {
                    reason: "agent_worker_unavailable",
                    not_before_ms: now,
                },
                now,
            )?;
        }
        Ok(false)
    }

    /// Hand the background worker one research-loop step.
    fn start_loop(&mut self, s: &Arc<LaneSnapshot>, phase: Phase) -> Result<()> {
        let settings = self.settings.lane(Lane::Research)?.clone();
        let job = WorkerJob {
            c: Arc::clone(&self.c),
            cfg: Arc::clone(&self.cfg),
            lane: Lane::Research,
            mode: self.settings.mode,
            job_ids: Vec::new(),
            triggers: Vec::new(),
            task: Value::Null,
            budget: brief::budget(
                Lane::Research,
                &Usage::default(),
                settings.daily_calls,
                settings.daily_cost_usd,
            ),
            phase,
            research: None,
            research_loop: Some(autoresearch::cli::calendar(&self.c, s.now)),
            deadline_ms: i64::MAX,
            model: None,
            snapshot: Arc::clone(s),
        };
        if !self.hand(WorkerKind::Background, job, s.now)? {
            self.loop_next_ms = s.now.saturating_add(RETRY_MS);
        }
        Ok(())
    }

    /// Settle a finished batch: its jobs' attempt, the breaker, and what the
    /// turns left for the next ones.
    fn settle(&mut self, kind: WorkerKind, f: Finished) -> Result<()> {
        let now = (self.spawn.clock)();
        self.worker(kind).running = None;
        if f.research_loop() {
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
        let c = Arc::clone(&self.c);
        self.store(now)?.end_jobs(&f.job_ids, settled.end(), now)?;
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
        let settings = self.engine.settings().clone();
        // Desk chooses again once research finished a strategy search.
        if f.lane == Lane::Research
            && settled == jobs::Settle::Done
            && f.triggers
                .iter()
                .any(|t| t.kind == TriggerKind::StrategySearch)
        {
            let trigger = Trigger::new(TriggerKind::Schedule, "strategy_search_done", now);
            jobs::enqueue(self.store(now)?, &c, &settings, &trigger, now)?;
        }
        if let Some(text) = &f.review {
            self.agenda = Some(text.chars().take(4_000).collect());
            let trigger = Trigger::new(TriggerKind::Agenda, "review_agenda", now);
            jobs::enqueue(self.store(now)?, &c, &settings, &trigger, now)?;
        }
        self.last.insert(
            kind,
            json!({"lane":f.lane,"jobs":f.job_ids,"turns":f.turns.iter().map(|t| &t.summary).collect::<Vec<_>>(),
                "error":f.error,"settled":format!("{settled:?}"),"settled_ms":now}),
        );
        let store = self.store(now)?;
        jobs::raise_alerts(store, &c, now)?;
        Ok(())
    }

    fn publish(&mut self, now: i64) {
        let worker = |w: &Worker| {
            json!({"running":w.running.as_ref().map(|r| json!({"lane":r.lane,"jobs":r.job_ids,
                "since_ms":r.since_ms,"deadline_ms":r.deadline_ms})),
                "restarts":w.restarts,"last":self.last.get(&w.kind)})
        };
        let running = self
            .desk
            .running
            .as_ref()
            .or(self.background.running.as_ref());
        let status = json!({
            "status":if running.is_some() {"running"} else {"idle"},
            "lane":running.map(|r| r.lane),
            "mode":self.settings.mode,
            "workers":{"desk":worker(&self.desk),"background":worker(&self.background)},
            "parked":self.breaker.parked(now),
            "failure":self.failure,
        });
        self.shared.publish(status, self.loop_status.1.clone());
    }
}

fn clone_snapshot(s: &LaneSnapshot) -> LaneSnapshot {
    LaneSnapshot {
        now: s.now,
        minute: s.minute,
        sealed: s.sealed,
        decision_ready: s.decision_ready,
        prepared: s.prepared,
        portfolio: Arc::clone(&s.portfolio),
        instruments: Arc::clone(&s.instruments),
        ranking: Arc::clone(&s.ranking),
        scanner: s.scanner.clone(),
        features: Arc::clone(&s.features),
        index: s.index.clone(),
        regime: s.regime.clone(),
        strategy_health: s.strategy_health.clone(),
        options_status: s.options_status.clone(),
    }
}

fn strategy_search_task(c: &Config, cfg: &PlannerConfig, now: i64) -> Value {
    let window = cfg
        .research_tools
        .as_ref()
        .and_then(|r| r.candidate_compute.as_ref())
        .and_then(|candidate| candidate.strategy.as_ref())
        .map(|settings| {
            crate::runtime::harness::research::RecentArchiveWindow::resolve(c, settings, now)
                .map_or_else(
                    |reason| json!({"unavailable":reason}),
                    |window| json!(window),
                )
        });
    json!({"kind":"strategy_search","session":c.session.to_string(),"recent_archive":window})
}
