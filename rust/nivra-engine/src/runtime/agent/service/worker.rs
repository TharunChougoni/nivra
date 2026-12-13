//! A lane worker: one thread that owns one pi process. The desk worker keeps
//! its process for the session; the background worker serves research,
//! review and the research loop in turn, starts its process on demand and
//! stops it after an idle timeout. A worker builds each turn's context and
//! brief itself, from the controller's snapshot and a read-only connection
//! to the book, so none of that work runs on the controller.
use super::super::brief::{self, Brief, Facts, SessionFacts};
use super::super::client::Agent;
use super::super::lanes::{self, LaneRunner, TurnContext};
use super::super::mailbox::DecisionTerms;
use super::super::protocol::{Fallback, FallbackReason, TurnStatus, Usage};
use super::super::triggers::{Phase, Trigger, TriggerKind};
use super::super::{AgentMode, AgentSettings, Lane, ModelSpec};
use super::{Clock, LaneBackend, LaneSnapshot, Notice, Shared, SpawnAgent, StopFlag};
use crate::runtime::planner::{self, PlannerConfig};
use crate::runtime::{Config, Result, autoresearch, decision_evidence};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, sync_channel};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerKind {
    Desk,
    Background,
}

impl WorkerKind {
    pub(crate) const fn of(lane: Lane) -> Self {
        match lane {
            Lane::Desk => Self::Desk,
            Lane::Research | Lane::Review => Self::Background,
        }
    }
    const fn name(self) -> &'static str {
        match self {
            Self::Desk => "nivra-lane-desk",
            Self::Background => "nivra-lane-background",
        }
    }
}

/// One batch of claimed jobs, as the coordinator hands it to a worker.
pub(super) struct WorkerJob {
    pub c: Arc<Config>,
    pub cfg: Arc<PlannerConfig>,
    pub lane: Lane,
    pub mode: AgentMode,
    /// The claimed `lane_job` ids; empty for a research-loop step.
    pub job_ids: Vec<i64>,
    pub triggers: Vec<Trigger>,
    pub task: Value,
    pub budget: brief::BudgetFacts,
    pub phase: Phase,
    /// The research loop's status, for a research brief.
    pub research: Option<Value>,
    /// One research-loop step instead of a lane turn: today's calendar facts.
    pub research_loop: Option<(bool, bool, chrono::NaiveDate)>,
    pub deadline_ms: i64,
    /// The breaker moved the lane to its fallback model for this batch.
    pub model: Option<ModelSpec>,
    pub snapshot: Arc<LaneSnapshot>,
}

/// One turn's ending, as the coordinator settles and journals it.
#[derive(Clone, Debug)]
pub(super) struct TurnEnd {
    pub summary: Value,
    pub ok: bool,
    pub error: Option<String>,
    pub provider: String,
    pub fallback: Option<Fallback>,
}

/// One finished batch.
pub(super) struct Finished {
    pub lane: Lane,
    pub job_ids: Vec<i64>,
    pub deadline_ms: i64,
    pub turns: Vec<TurnEnd>,
    pub review: Option<String>,
    /// The after-close research turn's closing text.
    pub after_close: Option<String>,
    pub error: Option<String>,
    /// When the agent may start again after a crash.
    pub retry_at_ms: Option<i64>,
    /// What a research-loop step did.
    pub loop_report: Option<autoresearch::StepReport>,
}

impl Finished {
    pub(super) fn research_loop(&self) -> bool {
        self.job_ids.is_empty()
    }
    /// The model provider each quota ending names: a fallback the agent took
    /// for a quota error parks the primary, a quota error on the turn parks
    /// the model it ran on.
    pub(super) fn quota_providers(&self) -> Vec<&str> {
        let mut providers = Vec::new();
        for turn in &self.turns {
            if let Some(fallback) = &turn.fallback
                && fallback.reason == FallbackReason::Quota
            {
                providers.push(fallback.from.provider.as_str());
            }
            if turn
                .error
                .as_deref()
                .is_some_and(super::super::breaker::is_quota)
            {
                providers.push(turn.provider.as_str());
            }
        }
        providers
    }
}

/// A started worker thread.
pub(super) struct Worker {
    pub kind: WorkerKind,
    jobs: Option<SyncSender<WorkerJob>>,
    handle: Option<JoinHandle<()>>,
    /// The batch handed over and not finished yet.
    pub running: Option<Running>,
    pub restarts: u32,
}

#[derive(Clone, Debug)]
pub(super) struct Running {
    pub lane: Lane,
    pub job_ids: Vec<i64>,
    pub since_ms: i64,
    pub deadline_ms: i64,
}

/// What every worker thread of a coordinator is started with.
#[derive(Clone)]
pub(super) struct Spawn {
    pub settings: AgentSettings,
    pub spawn: SpawnAgent,
    pub clock: Clock,
    pub stop: StopFlag,
    pub notices: Sender<Notice>,
    pub shared: Arc<Shared>,
}

impl Worker {
    pub(super) fn start(kind: WorkerKind, spawn: &Spawn) -> std::io::Result<Self> {
        let (jobs, inbox) = sync_channel(1);
        let spawn = spawn.clone();
        let handle = std::thread::Builder::new()
            .name(kind.name().into())
            .spawn(move || work(kind, spawn, inbox))?;
        Ok(Self {
            kind,
            jobs: Some(jobs),
            handle: Some(handle),
            running: None,
            restarts: 0,
        })
    }

    pub(super) fn idle(&self) -> bool {
        self.running.is_none()
    }

    /// The thread has exited: it panicked or lost its channel.
    pub(super) fn dead(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Hand over a batch; the batch comes back when the worker is gone.
    pub(super) fn send(&mut self, job: WorkerJob) -> std::result::Result<(), Box<WorkerJob>> {
        let running = Running {
            lane: job.lane,
            job_ids: job.job_ids.clone(),
            since_ms: crate::runtime::millis(),
            deadline_ms: job.deadline_ms,
        };
        let Some(jobs) = self.jobs.as_ref() else {
            return Err(Box::new(job));
        };
        match jobs.try_send(job) {
            Ok(()) => {
                self.running = Some(running);
                Ok(())
            }
            Err(std::sync::mpsc::TrySendError::Full(job))
            | Err(std::sync::mpsc::TrySendError::Disconnected(job)) => Err(Box::new(job)),
        }
    }

    /// Replace a dead thread with a new one. Returns the batch it was running.
    pub(super) fn restart(&mut self, spawn: &Spawn) -> std::io::Result<Option<Running>> {
        self.jobs = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let running = self.running.take();
        let restarts = self.restarts.saturating_add(1);
        *self = Self::start(self.kind, spawn)?;
        self.restarts = restarts;
        Ok(running)
    }

    /// Close the channel and wait for the thread; its agent shuts down.
    pub(super) fn stop(&mut self) {
        self.jobs = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn work(kind: WorkerKind, spawn: Spawn, jobs: Receiver<WorkerJob>) {
    let start = Arc::clone(&spawn.spawn);
    let mut agent = Agent::new(Box::new(move || start(kind)));
    let idle = match kind {
        WorkerKind::Desk => None,
        WorkerKind::Background => Some(Duration::from_millis(spawn.settings.background_idle_ms)),
    };
    loop {
        let job = match idle {
            Some(idle) => match jobs.recv_timeout(idle) {
                Ok(job) => job,
                Err(RecvTimeoutError::Timeout) => {
                    agent.stop_idle();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match jobs.recv() {
                Ok(job) => job,
                Err(_) => break,
            },
        };
        let finished = run(&mut agent, &spawn, job);
        if spawn
            .notices
            .send(Notice::Finished(kind, Box::new(finished)))
            .is_err()
        {
            break;
        }
    }
    let _ = agent.shutdown();
}

fn primary(triggers: &[Trigger]) -> Value {
    let first = triggers.first();
    json!({"kind":first.map(|t| t.kind),"reason":first.map(|t| t.reason.as_str()),"triggers":triggers})
}

fn turn_end(turn: &lanes::LaneTurn) -> TurnEnd {
    let outcome = &turn.outcome;
    TurnEnd {
        summary: json!({"turn_id":outcome.id,"lane":outcome.lane,"status":outcome.status,
            "error":outcome.error,"usage":outcome.usage,"model":outcome.model,
            "provider":outcome.provider,"fallback":outcome.fallback,
            "tool_calls":outcome.tool_calls.len(),"elapsed_ms":outcome.elapsed_ms}),
        ok: outcome.status == TurnStatus::Ok,
        error: outcome.error.clone(),
        provider: outcome.provider.clone(),
        fallback: outcome.fallback.clone(),
    }
}

/// The book as of now, read only, for briefs and tool evidence.
fn open_book(c: &Config) -> Result<Option<crate::runtime::Connection>> {
    let path = c.directory.join("paper.sqlite");
    if !path.exists() {
        return Ok(None);
    }
    let db = crate::runtime::open_book_current_read_only(&path)?;
    db.busy_timeout(Duration::from_millis(2_000))?;
    Ok(Some(db))
}

/// The evidence a turn's tools read: the call-time bundle and the intraday
/// snapshot over the scanner copy the controller shared.
fn context(job: &WorkerJob, book: Option<&crate::runtime::Connection>) -> Result<TurnContext> {
    let s = &*job.snapshot;
    let db = book.ok_or("agent_book_unavailable")?;
    let (bundle, _) =
        planner::call_time_input(&job.c, &job.cfg, &s.portfolio, &s.instruments, db, &|| {
            s.now
        })?;
    let evidence = match (&job.cfg.decision_evidence, &s.scanner) {
        (Some(settings), Some(scanner)) => {
            let store = s
                .features
                .lock()
                .map_err(|_| "feature_store_lock_poisoned")?;
            Some(decision_evidence::Snapshot::capture(
                settings,
                job.c.session,
                s.now,
                &s.instruments,
                scanner,
                &store,
                s.index.clone(),
            )?)
        }
        _ => None,
    };
    Ok(TurnContext {
        bundle,
        backend: Box::new(LaneBackend(evidence)),
        web: Box::new(crate::runtime::web_tools::Network),
    })
}

fn build_brief(job: &WorkerJob, book: Option<&crate::runtime::Connection>) -> Result<Brief> {
    let (c, s) = (&*job.c, &*job.snapshot);
    let memory = lanes::memory(c, job.lane);
    let facts = Facts {
        session: SessionFacts {
            date: c.session.to_string(),
            phase: job.phase,
            minute: s.minute,
            now_ms: s.now,
        },
        portfolio: &s.portfolio,
        ranking: &s.ranking,
        memory: memory.as_ref(),
        execution: if job.mode == AgentMode::Paper && job.research_loop.is_none() {
            "paper_strategies_execute"
        } else {
            "shadow_never_executed"
        },
        regime: s.regime.as_ref(),
    };
    let mut brief = Brief::build(&facts, job.budget.clone(), job.task.clone(), &job.triggers)?;
    match job.lane {
        Lane::Desk if job.research_loop.is_none() => {
            let db = book.ok_or("agent_book_unavailable")?;
            brief.desk_menu = super::menu::read(
                &super::coordinator::Pass {
                    c,
                    cfg: &job.cfg,
                    s,
                    book: db,
                },
                job.triggers.first().map_or("", |t| &t.reason),
            )?;
            brief.strategies = brief::strategy_facts(db, c, &job.cfg, &s.portfolio, s.now)?;
            if let Some(options) = brief
                .strategies
                .as_mut()
                .and_then(|strategies| strategies.options.as_mut())
            {
                options.status = s.options_status.clone();
            }
            brief.strategy_health = s.strategy_health.clone();
            brief.execution_refusals =
                crate::runtime::wide::recent_refusals(db, brief::MAX_REFUSALS)?;
        }
        Lane::Research => brief.research = job.research.clone(),
        Lane::Desk | Lane::Review => {}
    }
    Ok(brief)
}

/// Run one batch on this worker's agent. Research batches answer every
/// queued request; any other research trigger gets one turn about its task.
fn run(agent: &mut Agent, spawn: &Spawn, job: WorkerJob) -> Finished {
    let mut finished = Finished {
        lane: job.lane,
        job_ids: job.job_ids.clone(),

        deadline_ms: job.deadline_ms,
        turns: Vec::new(),
        review: None,
        after_close: None,
        error: None,
        retry_at_ms: None,
        loop_report: None,
    };
    let clock = Arc::clone(&spawn.clock);
    let (c, cfg) = (Arc::clone(&job.c), Arc::clone(&job.cfg));
    let mut runner = LaneRunner::new(agent, &spawn.settings, &c, &cfg, &*clock);
    runner.preempt = Arc::clone(&spawn.stop);
    runner.deadline_ms = Some(job.deadline_ms);
    runner.model_override = job.model.clone();
    let result = (|| -> Result<()> {
        if let Some(calendar) = job.research_loop {
            let mut context = TurnContext {
                bundle: json!({}),
                backend: Box::new(LaneBackend(None)),
                web: Box::new(crate::runtime::web_tools::Network),
            };
            finished.loop_report = Some(loop_step(&mut runner, &mut context, calendar)?);
            return Ok(());
        }
        let book = open_book(&c)?;
        let mut context = context(&job, book.as_ref())?;
        let brief = build_brief(&job, book.as_ref())?;
        let mut trigger = primary(&job.triggers);
        trigger["cutoff_ms"] = json!(brief.session.now_ms);
        match job.lane {
            Lane::Research => {
                if job.triggers.iter().any(|t| t.kind == TriggerKind::Request) {
                    for turn in runner.research_requests(&trigger, &brief, &mut context)? {
                        finished.turns.push(turn_end(&turn));
                    }
                }
                if job.triggers.iter().any(|t| t.kind != TriggerKind::Request)
                    && !runner.preempt.load(Ordering::Acquire)
                {
                    let turn = runner.turn(
                        Lane::Research,
                        trigger.clone(),
                        json!(brief.render()?),
                        &mut context,
                    )?;
                    finished.turns.push(turn_end(&turn));
                    if turn.outcome.status == TurnStatus::Ok
                        && job
                            .triggers
                            .iter()
                            .any(|t| t.kind == TriggerKind::AfterClose)
                    {
                        let text = crate::runtime::transcript::redact(&json!(turn.outcome.text));
                        finished.after_close = text.as_str().map(str::to_owned);
                    }
                }
            }
            Lane::Desk => {
                runner.decisions = Some(DecisionTerms {
                    job_id: job.job_ids.first().copied(),
                    trigger: job
                        .triggers
                        .first()
                        .map(|t| t.reason.clone())
                        .unwrap_or_default(),
                    menu_sha256: brief
                        .desk_menu
                        .as_ref()
                        .map(|menu| {
                            serde_json::to_vec(menu).map(|bytes| crate::runtime::digest(&bytes))
                        })
                        .transpose()?,
                    generations: DecisionTerms::read_generations(book.as_ref())?,
                    valid_until_ms: job.deadline_ms,
                });
                let turn = runner.desk(trigger, brief, &mut context)?;
                finished.turns.push(turn_end(&turn));
            }
            Lane::Review => {
                let turn = runner.review(trigger, &brief, &mut context)?;
                finished.turns.push(turn_end(&turn));
                if turn.outcome.status == TurnStatus::Ok {
                    let text = crate::runtime::transcript::redact(&json!(turn.outcome.text));
                    finished.review = text.as_str().map(str::to_owned);
                }
            }
        }
        Ok(())
    })();
    if runner.posted {
        spawn.shared.decision_posted();
    }
    if let Err(error) = result {
        let reason = error.to_string();
        if reason == "agent_restart_backoff" {
            finished.retry_at_ms = runner.agent.retry_at_ms();
        }
        finished.error = Some(reason);
    }
    if finished.retry_at_ms.is_none() {
        finished.retry_at_ms = runner.agent.retry_at_ms();
    }
    finished
}

/// One research-loop step on the background worker, which owns the agent.
fn loop_step(
    runner: &mut LaneRunner<'_>,
    context: &mut TurnContext,
    (_, sealed_today, last_sealed): (bool, bool, chrono::NaiveDate),
) -> Result<autoresearch::StepReport> {
    let (c, cfg) = (runner.c, runner.cfg);
    let preempt = runner.preempt.clone();
    let stop = move || preempt.load(Ordering::Acquire) || autoresearch::cli::host_pressure();
    let owner = format!("controller:{}", std::process::id());
    let clock = crate::runtime::millis;
    autoresearch::step(&mut autoresearch::Step {
        c,
        cfg,
        owner: &owner,
        clock: &clock,
        turns: &mut autoresearch::cli::RunnerTurns { runner, context },
        stop: &stop,
        runner: &autoresearch::runner::Archive,
        sealed_today,
        last_sealed,
    })
}

/// The usage a lane spent today, from the shared ledger.
pub(super) fn spent(spend: &std::collections::BTreeMap<String, Usage>, lane: Lane) -> Usage {
    spend.get(lane.as_str()).cloned().unwrap_or_default()
}
