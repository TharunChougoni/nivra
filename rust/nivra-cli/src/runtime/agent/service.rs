//! The controller's side of the pi lanes. Each scan cycle feeds the trigger
//! engine; a due lane turn runs on one worker thread that owns the agent
//! process. Option chain signals go to the archive and start no turn.
use super::brief::{self, Brief, Facts, RegimeFacts, SessionFacts};
use super::client::{Agent, AgentClient};
use super::lanes::{self, LaneRunner, TurnContext};
use super::protocol::{TurnStatus, Usage};
use super::requests::Requests;
use super::triggers::{
    Observation, Phase, Ranked, Trigger, TriggerEngine, TriggerKind, ranker_registry,
};
use super::{AgentMode, AgentSettings, Lane};
use crate::runtime::market_archive::options::OptionWriter;
use crate::runtime::options::{SpotQuote, chain, signal};
use crate::runtime::planner::{self, Backend, PlannerConfig};
use crate::runtime::strategy_library::{self, Library, choice};
use crate::runtime::strategy_rotation;
use crate::runtime::strategy_rotation::selection::SelectionRecord;
use crate::runtime::wide::strategy_run;
use crate::runtime::{Config, Connection, Result, autoresearch, decision_evidence};
use nivra_core::execution::{Instrument, Portfolio, Scanner};
use nivra_core::feature_store::FeatureStore;
use nivra_store::market_archive::options::OptionEvidence;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, channel, sync_channel};
use std::thread::JoinHandle;

const CONTEXT_RETRY_MS: i64 = 5_000;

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

/// The strategies the host may rotate to, in the planner's order: a runnable
/// accepted version, newest first, then the configured fallbacks.
pub(super) fn rotation_alternatives(
    c: &Config,
    policy: &choice::ChoicePolicy,
) -> Result<Vec<String>> {
    let library = Library::at(strategy_library::root(c)?);
    let choice = choice::choose(&library, policy)?;
    let mut alternatives: Vec<String> = choice
        .runnable(&library)
        .into_iter()
        .map(|entry| entry.strategy_id.clone())
        .collect();
    alternatives.extend(
        policy
            .fallback
            .iter()
            .map(|name| format!("fallback:{name}")),
    );
    Ok(alternatives)
}

/// Serves intraday context from the controller's frozen evidence snapshot.
/// It never calls a model: pi owns every model call.
pub(crate) struct LaneBackend(pub Option<decision_evidence::Snapshot>);

impl Backend for LaneBackend {
    fn intraday_context(&mut self, keys: &[String], at: i64) -> Option<Result<Value>> {
        self.0.as_ref().map(|snapshot| snapshot.read(keys, at))
    }
}

/// The live ranking from a discovery projection: its prospects, best first,
/// scored by the selected strategy or else the sampled move in bps.
pub(crate) fn ranking(projection: &Value) -> Vec<Ranked> {
    projection["prospects"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some(Ranked {
                instrument_key: row["instrument_key"].as_str()?.to_owned(),
                score: row["strategy_score"]
                    .as_f64()
                    .or_else(|| row["sample_change_bps"].as_f64())
                    .filter(|score| score.is_finite())?,
            })
        })
        .collect()
}

/// Everything one scan cycle offers the lanes.
pub(crate) struct Cycle<'a> {
    pub c: &'a Config,
    pub cfg: &'a PlannerConfig,
    pub now: i64,
    pub minute: u32,
    pub sealed: bool,
    pub portfolio: &'a Portfolio,
    pub instruments: &'a [Instrument],
    pub ranking: &'a [Ranked],
    pub decision_ready: bool,
    /// History, universe and book are ready for today's session, before or
    /// during it: the pre-open strategy choice may run.
    pub prepared: bool,
    pub scanner: &'a Scanner,
    /// Locked only while a turn's evidence snapshot is captured, so the
    /// strategy worker never waits on a model turn.
    pub store: &'a std::sync::Mutex<FeatureStore>,
    pub index: Option<Value>,
    pub regime: Option<RegimeFacts>,
    pub strategy_health: Option<&'a strategy_run::StrategyHealth>,
    /// The options executor's last published status, for the desk brief.
    pub options_status: Value,
    /// Fresh Nifty spot when the option universe is enabled.
    pub spot: Option<SpotQuote>,
    pub(in crate::runtime) option_archive: Option<&'a OptionWriter>,
}

/// A lane turn ready to hand the worker.
struct Prepared {
    job: Job,
    consumes_agenda: bool,
}

struct Job {
    c: Config,
    cfg: PlannerConfig,
    work: Work,
}

struct Work {
    lane: Lane,
    triggers: Vec<Trigger>,
    brief: Brief,
    context: TurnContext,
    /// One research-loop step instead of a lane turn: today's calendar facts.
    research_loop: Option<(bool, bool, chrono::NaiveDate)>,
}

/// One finished job, as the controller settles it.
struct Done {
    lane: Lane,
    triggers: Vec<Trigger>,
    turns: Vec<Value>,
    review: Option<String>,
    /// The after-close research turn's closing text.
    after_close: Option<String>,
    error: Option<String>,
    /// The agent is restarting; the batch may run again from this time.
    retry_at_ms: Option<i64>,
    /// What a research-loop step did.
    loop_report: Option<autoresearch::StepReport>,
}

/// One research-loop step on the lane worker, which owns the agent.
fn loop_step(
    runner: &mut LaneRunner<'_>,
    job: &mut Work,
    (trading_today, sealed_today, last_sealed): (bool, bool, chrono::NaiveDate),
) -> Result<autoresearch::StepReport> {
    let (c, cfg) = (runner.c, runner.cfg);
    let mut jobs = autoresearch::QueueJobs::new(c, cfg)?;
    let preempt = runner.preempt.clone();
    let stop = move || preempt.load(Ordering::Acquire) || autoresearch::cli::host_pressure();
    let owner = format!("controller:{}", std::process::id());
    let mut tape = |day| autoresearch::cli::archive_covers(c, day);
    let clock = crate::runtime::millis;
    autoresearch::step(&mut autoresearch::Step {
        c,
        cfg,
        owner: &owner,
        clock: &clock,
        turns: &mut autoresearch::cli::RunnerTurns {
            runner,
            context: &mut job.context,
        },
        jobs: &mut jobs,
        stop: &stop,
        tape: &mut tape,
        trading_today,
        sealed_today,
        last_sealed,
    })
}

pub(crate) struct LaneService {
    mode: AgentMode,
    settings: AgentSettings,
    engine: TriggerEngine,
    jobs: Option<SyncSender<Job>>,
    done: Receiver<Done>,
    worker: Option<JoinHandle<()>>,
    preempt: Arc<AtomicBool>,
    busy: Option<Lane>,
    hold_until_ms: i64,
    agenda: Option<String>,
    option_signals: signal::SignalState,
    /// Why the chain could not be built, journalled once per change.
    chain_failure: Option<String>,
    /// This process claimed the after-close marker, so a requeued batch may
    /// still run its turn.
    after_close_claimed: bool,
    /// When the research loop may step next.
    loop_next_ms: i64,
    /// The loop state the dashboard reads, refreshed every few seconds.
    loop_status: (i64, Value),
    status: Value,
}

fn append(c: &Config, file: &str, line: &Value) -> Result<()> {
    let root = lanes::root(c);
    lanes::private_dir(&root)?;
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join(file))?;
    let mut bytes = serde_json::to_vec(line)?;
    bytes.push(b'\n');
    out.lock()?;
    out.write_all(&bytes)?;
    Ok(out.sync_all()?)
}

pub(super) fn record_selection(c: &Config, record: &SelectionRecord) -> Result<()> {
    if SelectionRecord::write(c, record)? {
        append(
            c,
            "triggers.ndjson",
            &json!({"event":"selection","lane":Lane::Desk,"at_ms":record.at_ms,"record":record}),
        )?;
    }
    Ok(())
}

fn primary(triggers: &[Trigger]) -> Value {
    let first = triggers.first();
    json!({"kind":first.map(|t| t.kind),"reason":first.map(|t| t.reason.as_str()),"triggers":triggers})
}

fn turn_summary(turn: &lanes::LaneTurn) -> Value {
    json!({"turn_id":turn.outcome.id,"lane":turn.outcome.lane,"status":turn.outcome.status,
        "error":turn.outcome.error,"usage":turn.outcome.usage,"model":turn.outcome.model,
        "provider":turn.outcome.provider,"fallback":turn.outcome.fallback,"tool_calls":turn.outcome.tool_calls.len(),
        "elapsed_ms":turn.outcome.elapsed_ms})
}

/// Run one job on the worker's agent. Research batches answer every queued
/// request; any other research trigger gets one turn about its task.
fn run(runner: &mut LaneRunner<'_>, job: &mut Work) -> Done {
    let mut trigger = primary(&job.triggers);
    trigger["cutoff_ms"] = json!(job.brief.session.now_ms);
    let mut done = Done {
        lane: job.lane,
        triggers: job.triggers.clone(),
        turns: Vec::new(),
        review: None,
        after_close: None,
        error: None,
        retry_at_ms: None,
        loop_report: None,
    };
    let result = (|| -> Result<()> {
        if let Some(calendar) = job.research_loop {
            done.loop_report = Some(loop_step(runner, job, calendar)?);
            return Ok(());
        }
        match job.lane {
            Lane::Research => {
                if job.triggers.iter().any(|t| t.kind == TriggerKind::Request) {
                    for turn in runner.research_requests(&trigger, &job.brief, &mut job.context)? {
                        done.turns.push(turn_summary(&turn));
                    }
                }
                if job.triggers.iter().any(|t| t.kind != TriggerKind::Request)
                    && !runner.preempt.load(Ordering::Acquire)
                {
                    let turn = runner.turn(
                        Lane::Research,
                        trigger.clone(),
                        json!(job.brief.render()?),
                        &mut job.context,
                    )?;
                    done.turns.push(turn_summary(&turn));
                    if turn.outcome.status == TurnStatus::Ok
                        && job
                            .triggers
                            .iter()
                            .any(|t| t.kind == TriggerKind::AfterClose)
                    {
                        let text = crate::runtime::transcript::redact(&json!(turn.outcome.text));
                        done.after_close = text.as_str().map(str::to_owned);
                    }
                }
            }
            Lane::Desk => {
                let turn = runner.desk(trigger, job.brief.clone(), &mut job.context)?;
                done.turns.push(turn_summary(&turn));
            }
            Lane::Review => {
                let turn = runner.review(trigger, &job.brief, &mut job.context)?;
                done.turns.push(turn_summary(&turn));
                if turn.outcome.status == TurnStatus::Ok {
                    let text = crate::runtime::transcript::redact(&json!(turn.outcome.text));
                    done.review = text.as_str().map(str::to_owned);
                }
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let reason = error.to_string();
        if reason == "agent_restart_backoff" {
            done.retry_at_ms = runner.agent.retry_at_ms();
        }
        done.error = Some(reason);
    }
    done
}

fn work(
    settings: AgentSettings,
    preempt: Arc<AtomicBool>,
    jobs: Receiver<Job>,
    out: std::sync::mpsc::Sender<Done>,
) {
    let spawn_settings = settings.clone();
    let mut agent = Agent::new(Box::new(move || AgentClient::spawn(&spawn_settings, &[])));
    let clock = crate::runtime::millis;
    for job in jobs {
        let Job { c, cfg, mut work } = job;
        let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
        runner.preempt = preempt.clone();
        let done = run(&mut runner, &mut work);
        drop(runner);
        if out.send(done).is_err() {
            break;
        }
    }
    let _ = agent.shutdown();
}

impl LaneService {
    /// `None` without a `planner.agent` block: no agent process, no triggers.
    pub(crate) fn start(cfg: &PlannerConfig) -> Option<Self> {
        let settings = cfg.agent.clone()?;
        let (jobs, inbox) = sync_channel(1);
        let (out, done) = channel();
        let preempt = Arc::new(AtomicBool::new(false));
        let worker_settings = settings.clone();
        let worker_preempt = preempt.clone();
        let worker = std::thread::Builder::new()
            .name("nivra-agent-lanes".into())
            .spawn(move || work(worker_settings, worker_preempt, inbox, out))
            .ok()?;
        Some(Self {
            mode: settings.mode,
            engine: TriggerEngine::new(settings.triggers()),
            settings,
            jobs: Some(jobs),
            done,
            worker: Some(worker),
            preempt,
            busy: None,
            hold_until_ms: 0,
            agenda: None,
            option_signals: signal::SignalState::default(),
            chain_failure: None,
            after_close_claimed: false,
            loop_next_ms: 0,
            loop_status: (i64::MIN, Value::Null),
            status: json!({"status":"idle"}),
        })
    }

    /// The research loop: its last step, budget left and latest verdict.
    pub(crate) fn research_loop_status(&self) -> Value {
        self.loop_status.1.clone()
    }

    pub(crate) fn status(&self) -> Value {
        self.status.clone()
    }

    /// Ranks of the live ranking that count as the top K.
    pub(crate) fn top_k(&self) -> usize {
        self.engine.settings().desk.top_k
    }

    fn spent(&self, c: &Config) -> BTreeMap<String, Usage> {
        lanes::spend(c)
    }

    fn fraction(&self, lane: Lane, spent: &BTreeMap<String, Usage>) -> f64 {
        let Ok(settings) = self.settings.lane(lane) else {
            return 1.0;
        };
        let used = spent.get(lane.as_str()).cloned().unwrap_or_default();
        (used.calls as f64 / settings.daily_calls as f64)
            .max(used.cost_usd / settings.daily_cost_usd)
            .clamp(0.0, 1.0)
    }

    /// One scan cycle: settle a finished turn, evaluate triggers and start the
    /// next due turn. Lane failures are journalled; they never stop trading.
    pub(crate) fn tick(&mut self, cycle: &Cycle<'_>, db: &mut Connection) -> Result<()> {
        let c = cycle.c;
        match self.done.try_recv() {
            Ok(done) => self.settle(cycle, done)?,
            Err(TryRecvError::Disconnected) if self.busy.is_some() => {
                self.busy = None;
                self.status = json!({"status":"unavailable","reason":"agent_worker_exited"});
            }
            Err(_) => {}
        }
        if cycle.now.saturating_sub(self.loop_status.0) >= 15_000 {
            self.loop_status = (cycle.now, autoresearch::status(c, cycle.cfg, cycle.now));
        }
        let spent = self.spent(c);
        let in_session = crate::runtime::local(cycle.now).date_naive() == c.session;
        let phase = if (in_session && cycle.decision_ready) || cycle.sealed {
            Phase::at(
                cycle.minute,
                c.execution.session_start_minute,
                self.engine.settings().desk.pre_close_minute,
                c.execution.session_end_minute,
                cycle.sealed,
            )
        } else if in_session
            && cycle.prepared
            && cycle.minute < c.execution.session_start_minute
            && !(cycle.portfolio.closed || cycle.portfolio.stopped)
        {
            Phase::PreOpen
        } else {
            Phase::Closed
        };
        let research = self.settings.lanes.contains_key(&Lane::Research);
        let requests = if research {
            Requests::new(c, &self.engine.settings().research)
                .queued(cycle.now, 1)?
                .len()
        } else {
            0
        };
        let supervision = strategy_run::supervision_state(c, cycle.cfg);
        let rankers = ranker_registry();
        let fired = self.engine.observe(&Observation {
            now: cycle.now,
            minute: cycle.minute,
            open_minute: c.execution.session_start_minute,
            phase,
            fills: cycle.portfolio.fills.len(),
            desk_budget_left: self.settings.lanes.contains_key(&Lane::Desk)
                && self.fraction(Lane::Desk, &spent) < 1.0,
            research_budget_left: research && self.fraction(Lane::Research, &spent) < 1.0,
            requests_queued: requests,
            rankers: &rankers,
            after_close_due: research
                && phase == Phase::Sealed
                && !lanes::root(c).join(lanes::AFTER_CLOSE_MARKER).exists(),
            review_running: self.busy == Some(Lane::Review),
            strategy_supervision: supervision.supervised,
            strategy_accepted: supervision.accepted(),
            strategy_health: cycle.strategy_health.filter(|_| {
                supervision.supervised
                    && !(cycle.portfolio.halted
                        || cycle.portfolio.stopped
                        || cycle.portfolio.closed)
            }),
            regime: cycle.regime.as_ref().map(|r| r.label.as_str()),
        });
        self.record_option_signals(cycle, phase)?;
        for trigger in &fired {
            append(
                c,
                "triggers.ndjson",
                &json!({"event":"fired","lane":trigger.kind.lane(),"trigger":trigger}),
            )?;
        }
        self.rotate_on_loss(cycle, db, phase, &fired, supervision.active_id.as_deref())?;
        // A running research or review turn yields to a waiting desk turn
        // that can run.
        let desk_due = self.settings.lanes.contains_key(&Lane::Desk)
            && self.fraction(Lane::Desk, &spent) < 1.0
            && self.engine.waiting(Lane::Desk);
        if self
            .busy
            .is_some_and(|lane| matches!(lane, Lane::Research | Lane::Review))
            && (phase.trading() || phase == Phase::PreOpen)
            && desk_due
        {
            self.preempt.store(true, Ordering::Release);
        }
        if self.busy.is_none() && cycle.now >= self.hold_until_ms {
            self.dispatch(cycle, db, phase, &spent)?;
        }
        // Lane turns go first; the loop takes the worker only when it is idle
        // and the book is not trading.
        if self.busy.is_none()
            && cycle.now >= self.hold_until_ms.max(self.loop_next_ms)
            && !phase.trading()
            && phase != Phase::PreOpen
            && self.settings.lanes.contains_key(&Lane::Research)
            && crate::runtime::autoresearch::enabled(cycle.cfg).is_some()
        {
            self.dispatch_loop(cycle, db, phase)?;
        }
        Ok(())
    }

    /// Hand the worker one research-loop step.
    fn dispatch_loop(
        &mut self,
        cycle: &Cycle<'_>,
        db: &mut Connection,
        phase: Phase,
    ) -> Result<()> {
        let c = cycle.c;
        let context = match self.context(cycle, db) {
            Ok(context) => context,
            Err(_) => {
                self.loop_next_ms = cycle.now.saturating_add(CONTEXT_RETRY_MS);
                return Ok(());
            }
        };
        let facts = Facts {
            session: SessionFacts {
                date: c.session.to_string(),
                phase,
                minute: cycle.minute,
                now_ms: cycle.now,
            },
            portfolio: cycle.portfolio,
            ranking: cycle.ranking,
            memory: None,
            execution: "shadow_never_executed",
            regime: cycle.regime.as_ref(),
        };
        let settings = self.settings.lane(Lane::Research)?;
        let budget = brief::budget(
            Lane::Research,
            &Usage::default(),
            settings.daily_calls,
            settings.daily_cost_usd,
        );
        let job = Job {
            c: c.clone(),
            cfg: cycle.cfg.clone(),
            work: Work {
                lane: Lane::Research,
                triggers: Vec::new(),
                brief: Brief::build(&facts, budget, Value::Null, &[])?,
                context,
                research_loop: Some(crate::runtime::autoresearch::cli::calendar(c, cycle.now)),
            },
        };
        let Some(jobs) = self.jobs.as_ref() else {
            return Ok(());
        };
        self.preempt.store(false, Ordering::Release);
        if jobs.try_send(job).is_err() {
            self.loop_next_ms = cycle.now.saturating_add(CONTEXT_RETRY_MS);
            return Ok(());
        }
        self.busy = Some(Lane::Research);
        self.status = json!({"status":"running","lane":Lane::Research,"since_ms":cycle.now,"research_loop":true,"mode":self.mode});
        Ok(())
    }

    fn skip(&self, c: &Config, lane: Lane, triggers: &[Trigger], reason: &str) -> Result<()> {
        append(
            c,
            "triggers.ndjson",
            &json!({"event":"skipped","lane":lane,"reason":reason,"triggers":triggers}),
        )
    }

    /// Evaluate loss rotation before dispatching a model turn. A completed
    /// comparison must name the challenger.
    fn rotate_on_loss(
        &mut self,
        cycle: &Cycle<'_>,
        db: &Connection,
        phase: Phase,
        fired: &[Trigger],
        running: Option<&str>,
    ) -> Result<()> {
        let session_boundary = !phase.trading();
        let losing = fired.iter().any(|trigger| {
            trigger.kind == TriggerKind::StrategyHealth && trigger.reason == "losing"
        });
        let prior = SelectionRecord::read(cycle.c, nivra_core::sleeve::Sleeve::Cash)?;
        let boundary_due = session_boundary
            && prior
                .as_ref()
                .is_none_or(|record| record.next_review <= cycle.c.session);
        let (true, Some(running), Ok(policy)) =
            (losing || boundary_due, running, cycle.cfg.strategy_policy())
        else {
            return Ok(());
        };
        let results = crate::runtime::decision_journal::strategy_results(
            db,
            cycle.c,
            cycle.portfolio,
            Some(running),
            cycle.now,
        )?;
        let evidence = crate::runtime::harness::research::comparison_evidence(
            cycle.c,
            cycle.c.session,
            Lane::Desk.as_str(),
        )
        .unwrap_or_else(|_| {
            strategy_rotation::Evidence::Refused("strategy_replay_jobs_unreadable".into())
        });
        // At a session boundary without a losing trigger, only act when there
        // is comparison evidence to review.
        if !losing && matches!(evidence, strategy_rotation::Evidence::None) {
            return Ok(());
        }
        let comparison_policy = crate::runtime::harness::research::comparison::policy_sha256(
            cycle.c,
            &policy.policy_sha256,
        )?;
        let alternatives = rotation_alternatives(cycle.c, &policy)?;
        let step = if losing {
            strategy_rotation::select_on_loss(
                running,
                &results,
                &alternatives,
                &evidence,
                cycle.c.session,
                &comparison_policy,
            )
        } else {
            match evidence.recommendation(Some(running), cycle.c.session, &comparison_policy) {
                strategy_rotation::Step::Rotate(target) if !alternatives.contains(&target) => {
                    strategy_rotation::Step::Hold {
                        reason: "comparison_challenger_unavailable".into(),
                        awaiting: Vec::new(),
                    }
                }
                step => step,
            }
        };
        // The per-sleeve selector is the authority over the rotation: it
        // ratifies the step with a durable record, or refuses it with a
        // reason the next scan, a restart and the dashboard all read. Cash is
        // the only sleeve for now.
        let library = Library::at(strategy_library::root(cycle.c)?);
        let selection_policy = nivra_core::selection::SelectionPolicy::frozen();
        let target_id = match &step {
            strategy_rotation::Step::Rotate(target) => Some(target.as_str()),
            _ => None,
        };
        let (challenger_mandate, current_hashes) =
            strategy_rotation::selection::target_mandate_and_hashes(&library, target_id);
        let risk_capacity_ok = !(cycle.portfolio.halted || cycle.portfolio.stopped)
            && cycle.c.sleeves.cash.capital > nivra_core::finance::Amount::ZERO;
        let selection = strategy_rotation::selection::Selection {
            sleeve: nivra_core::sleeve::Sleeve::Cash,
            authority: "host",
            turn_id: None,
            session: cycle.c.session,
            cutoff_ms: cycle.now,
            incumbent: Some(running),
            incumbent_blocked: None,
            eligible: &alternatives,
            evidence: &evidence,
            policy_sha256: &comparison_policy,
            selection_policy: &selection_policy,
            filters: nivra_core::selection::PolicyFilterInput {
                sleeve: nivra_core::sleeve::Sleeve::Cash,
                challenger_mandate,
                current_hashes,
                fresh_coverage: strategy_rotation::selection::evidence_fresh_coverage(&evidence),
                risk_capacity_ok,
                session: cycle.c.session,
                session_boundary,
                last_switch_session: prior.and_then(|record| record.last_switch_session),
                capital: cycle.c.sleeves.cash.capital,
            },
            owner_pinned: library.resolve_for(&policy)?.pinned.is_some(),
            proposal: step.clone(),
            stand_down: None,
            now_ms: cycle.now,
        };
        let decision = strategy_rotation::selection::select(&selection);
        let record = SelectionRecord::of(&selection, &decision);
        if !matches!(
            (&step, &decision),
            (
                strategy_rotation::Step::Rotate(_),
                strategy_rotation::selection::Decision::Switch { .. }
            )
        ) {
            record_selection(cycle.c, &record)?;
        }
        match step {
            strategy_rotation::Step::Keep => {
                strategy_rotation::Hold::clear(cycle.c, cycle.c.session)
            }
            strategy_rotation::Step::Hold { reason, awaiting } => {
                let hold = strategy_rotation::Hold {
                    running: running.to_owned(),
                    reason: reason.clone(),
                    awaiting: awaiting.clone(),
                    at_ms: cycle.now,
                };
                if !strategy_rotation::Hold::write(cycle.c, cycle.c.session, &hold)? {
                    return Ok(());
                }
                append(
                    cycle.c,
                    "triggers.ndjson",
                    &json!({"event":"rotation_held","lane":Lane::Desk,"at_ms":cycle.now,
                        "running":running,"reason":reason,"awaiting":awaiting}),
                )
            }
            strategy_rotation::Step::Rotate(target) => {
                match decision {
                    // The selector ratified the rotation: persist the switch
                    // record only after `select_by_lane` commits cleanly so a
                    // failed switch never arms the cooldown or advances review.
                    strategy_rotation::selection::Decision::Switch {
                        reason: ref decided,
                        ..
                    } => {
                        let comparison = record
                            .evidence
                            .as_ref()
                            .and_then(|evidence| evidence["plan_sha256"].as_str())
                            .unwrap_or_default();
                        let reason = if decided
                            == strategy_rotation::COMPARISON_UNAVAILABLE_FALLBACK
                        {
                            format!(
                                "host rotation: {running} lost this session with no usable comparison; {target} carries the sleeve ({decided})"
                            )
                        } else {
                            format!(
                                "host rotation: {target} led {running} after costs in comparison {comparison}"
                            )
                        };
                        match library.select_by_lane(
                            Some(&target),
                            &policy,
                            &reason,
                            None,
                            cycle.now,
                        ) {
                            Ok(resolved) => {
                                record_selection(cycle.c, &record)?;
                                strategy_rotation::Hold::clear(cycle.c, cycle.c.session)?;
                                append(
                                    cycle.c,
                                    "triggers.ndjson",
                                    &json!({"event":"rotation","lane":Lane::Desk,"at_ms":cycle.now,
                                    "from":running,"to":target,"reason":reason,"active":resolved.active}),
                                )
                            }
                            Err(error) => {
                                let code = crate::runtime::failure_code(error.as_ref());
                                let refused_decision =
                                    strategy_rotation::selection::Decision::Keep {
                                        reason: code.to_owned(),
                                        awaiting: Vec::new(),
                                    };
                                let refused_record =
                                    SelectionRecord::of(&selection, &refused_decision);
                                record_selection(cycle.c, &refused_record)?;
                                append(
                                    cycle.c,
                                    "triggers.ndjson",
                                    &json!({"event":"rotation_refused","lane":Lane::Desk,"at_ms":cycle.now,
                                        "from":running,"to":target,
                                        "error":code}),
                                )
                            }
                        }
                    }
                    // The selector refused: an owner pin holds the sleeve, the
                    // challenger cannot run here, or its evidence was not
                    // available at the cutoff. Nothing is owed any more: the
                    // record carries the reason.
                    _ => strategy_rotation::Hold::clear(cycle.c, cycle.c.session),
                }
            }
        }
    }

    /// Archive this scan's option chain when it moved past a signal threshold.
    /// Needs options enabled, the universe and a fresh spot.
    fn record_option_signals(&mut self, cycle: &Cycle<'_>, phase: Phase) -> Result<()> {
        let c = cycle.c;
        let (Some(catalog), Some(spot)) = (cycle.portfolio.options.as_ref(), &cycle.spot) else {
            return Ok(());
        };
        let settings = &self.engine.settings().fo;
        let chain = match chain::near_money(
            catalog,
            cycle.scanner,
            cycle.portfolio,
            spot,
            c.session,
            cycle.now,
            settings.strikes_near,
        ) {
            Ok(chain) => chain,
            Err(error) => {
                let failure = crate::runtime::harness::failure_reason(error.as_ref());
                if self.chain_failure.as_deref() != Some(failure.as_str()) {
                    append(
                        c,
                        "triggers.ndjson",
                        &json!({"event":"fo_chain_unavailable","at_ms":cycle.now,"reason":failure}),
                    )?;
                    self.chain_failure = Some(failure);
                }
                return Ok(());
            }
        };
        self.chain_failure = None;
        let signals = self.option_signals.observe(
            settings,
            &chain,
            cycle.now,
            cycle.minute,
            phase == Phase::Open,
        );
        if !signals.is_empty()
            && let Some(writer) = cycle.option_archive
        {
            let observation = signal::observation(settings, &chain, cycle.scanner, spot, &signals);
            writer.offer(c.session, cycle.now, OptionEvidence::Gate(observation));
        }
        Ok(())
    }

    fn dispatch(
        &mut self,
        cycle: &Cycle<'_>,
        db: &mut Connection,
        phase: Phase,
        spent: &BTreeMap<String, Usage>,
    ) -> Result<()> {
        let c = cycle.c;
        let Some(Prepared {
            job,
            consumes_agenda,
        }) = self.prepare(cycle, db, phase, spent)?
        else {
            return Ok(());
        };
        let (lane, triggers) = (job.work.lane, job.work.triggers.clone());
        let Some(jobs) = self.jobs.as_ref() else {
            return self.skip(c, lane, &triggers, "agent_worker_unavailable");
        };
        self.preempt.store(false, Ordering::Release);
        match jobs.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.engine.requeue(lane, triggers);
                return Ok(());
            }
            Err(TrySendError::Disconnected(_)) => {
                self.jobs = None;
                return self.skip(c, lane, &triggers, "agent_worker_unavailable");
            }
        }
        if consumes_agenda {
            self.agenda = None;
        }
        self.busy = Some(lane);
        self.status = json!({"status":"running","lane":lane,"since_ms":cycle.now,"triggers":triggers.len(),"mode":self.mode});
        append(
            c,
            "triggers.ndjson",
            &json!({"event":"dispatched","lane":lane,"at_ms":cycle.now,"triggers":triggers}),
        )
    }

    /// The next due turn, or `None` when it was skipped, deferred or nothing
    /// is due. Every skip is journalled.
    fn prepare(
        &mut self,
        cycle: &Cycle<'_>,
        db: &mut Connection,
        phase: Phase,
        spent: &BTreeMap<String, Usage>,
    ) -> Result<Option<Prepared>> {
        let c = cycle.c;
        let Some((lane, mut triggers)) = self.engine.next() else {
            return Ok(None);
        };
        let Ok(settings) = self.settings.lane(lane) else {
            return self
                .skip(c, lane, &triggers, "agent_lane_not_configured")
                .map(|()| None);
        };
        let p = cycle.portfolio;
        if lane == Lane::Desk
            && (!(phase.trading() || phase == Phase::PreOpen) || p.halted || p.stopped || p.closed)
        {
            return self
                .skip(c, lane, &triggers, "agent_book_not_trading")
                .map(|()| None);
        }
        if self.fraction(lane, spent) >= 1.0 {
            return self
                .skip(c, lane, &triggers, "agent_budget_exhausted")
                .map(|()| None);
        }
        if self.jobs.is_none() {
            return self
                .skip(c, lane, &triggers, "agent_worker_unavailable")
                .map(|()| None);
        }
        let context = match self.context(cycle, db) {
            Ok(context) => context,
            Err(error) => {
                self.hold_until_ms = cycle.now.saturating_add(CONTEXT_RETRY_MS);
                let entry = json!({"event":"deferred","lane":lane,"at_ms":cycle.now,
                    "reason":crate::runtime::harness::failure_reason(error.as_ref()),
                    "retry_at_ms":self.hold_until_ms,"triggers":triggers});
                self.engine.requeue(lane, triggers);
                return append(c, "triggers.ndjson", &entry).map(|()| None);
            }
        };
        if lane == Lane::Review && !lanes::claim(c, lanes::REVIEW_MARKER)? {
            return self
                .skip(c, lane, &triggers, "agent_review_already_ran")
                .map(|()| None);
        }
        let after_close = |t: &Trigger| t.kind == TriggerKind::AfterClose;
        if !self.after_close_claimed && triggers.iter().any(after_close) {
            if lanes::claim(c, lanes::AFTER_CLOSE_MARKER)? {
                self.after_close_claimed = true;
            } else {
                let (ran, rest): (Vec<_>, Vec<_>) = triggers.into_iter().partition(after_close);
                self.skip(c, lane, &ran, "agent_after_close_already_ran")?;
                if rest.is_empty() {
                    return Ok(None);
                }
                triggers = rest;
            }
        }
        let memory = lanes::memory(c, lane);
        let facts = Facts {
            session: SessionFacts {
                date: c.session.to_string(),
                phase,
                minute: cycle.minute,
                now_ms: cycle.now,
            },
            portfolio: p,
            ranking: cycle.ranking,
            memory: memory.as_ref(),
            execution: if self.mode == AgentMode::Paper {
                "paper_strategies_execute"
            } else {
                "shadow_never_executed"
            },
            regime: cycle.regime.as_ref(),
        };
        let used = spent.get(lane.as_str()).cloned().unwrap_or_default();
        let budget = brief::budget(lane, &used, settings.daily_calls, settings.daily_cost_usd);
        let consumes_agenda = lane == Lane::Research
            && triggers
                .iter()
                .any(|trigger| trigger.kind == TriggerKind::Agenda);
        let agenda = consumes_agenda.then_some(self.agenda.as_deref()).flatten();
        let task = match lane {
            Lane::Research if triggers.iter().any(after_close) => {
                json!({"kind":"after_close","session":c.session.to_string(),"review":agenda})
            }
            Lane::Research if consumes_agenda => {
                json!({"kind":"agenda","review":self.agenda})
            }
            Lane::Research
                if triggers
                    .iter()
                    .any(|t| t.kind == TriggerKind::StrategySearch) =>
            {
                strategy_search_task(c, cycle.cfg, cycle.now)
            }
            Lane::Research => json!({"kind":triggers[0].kind}),
            Lane::Desk => json!({"kind":triggers[0].kind,"reason":triggers[0].reason}),
            Lane::Review => json!({"kind":"review","session":c.session.to_string()}),
        };
        let mut brief = Brief::build(&facts, budget, task, &triggers)?;
        match lane {
            Lane::Desk => {
                brief.strategies =
                    brief::strategy_facts(db, c, cycle.cfg, cycle.portfolio, cycle.now)?;
                if let Some(options) = brief
                    .strategies
                    .as_mut()
                    .and_then(|strategies| strategies.options.as_mut())
                {
                    options.status = cycle.options_status.clone();
                }
                brief.strategy_health = cycle.strategy_health.cloned();
                brief.execution_refusals =
                    crate::runtime::wide::recent_refusals(db, brief::MAX_REFUSALS)?;
            }
            Lane::Research => brief.research = Some(self.loop_status.1.clone()),
            Lane::Review => {}
        }
        Ok(Some(Prepared {
            job: Job {
                c: c.clone(),
                cfg: cycle.cfg.clone(),
                work: Work {
                    lane,
                    triggers,
                    brief,
                    context,
                    research_loop: None,
                },
            },
            consumes_agenda,
        }))
    }

    fn context(&self, cycle: &Cycle<'_>, db: &Connection) -> Result<TurnContext> {
        let (bundle, _) = planner::call_time_input(
            cycle.c,
            cycle.cfg,
            cycle.portfolio,
            cycle.instruments,
            db,
            &|| cycle.now,
        )?;
        let snapshot = cycle
            .cfg
            .decision_evidence
            .as_ref()
            .map(|settings| {
                let store = cycle
                    .store
                    .lock()
                    .map_err(|_| "feature_store_lock_poisoned")?;
                decision_evidence::Snapshot::capture(
                    settings,
                    cycle.c.session,
                    cycle.now,
                    cycle.instruments,
                    cycle.scanner,
                    &store,
                    cycle.index.clone(),
                )
            })
            .transpose()?;
        Ok(TurnContext {
            bundle,
            backend: Box::new(LaneBackend(snapshot)),
            portfolio: cycle.portfolio.clone(),
            web: Box::new(crate::runtime::web_tools::Network),
        })
    }

    fn settle(&mut self, cycle: &Cycle<'_>, done: Done) -> Result<()> {
        let c = cycle.c;
        self.busy = None;
        self.preempt.store(false, Ordering::Release);
        if done.loop_report.is_some() || (done.triggers.is_empty() && done.error.is_some()) {
            // Back to back while it progresses; otherwise wait as it asked.
            let next = done
                .loop_report
                .as_ref()
                .map_or(cycle.now.saturating_add(CONTEXT_RETRY_MS), |report| {
                    report.next_step_ms
                });
            self.loop_next_ms = next.max(cycle.now.saturating_add(1_000));
            self.status = json!({"status":"idle","last":{"lane":done.lane,"research_loop":done.loop_report,
                "error":done.error,"settled_ms":cycle.now},"mode":self.mode});
            return Ok(());
        }
        if let Some(retry_at) = done.retry_at_ms {
            self.hold_until_ms = retry_at;
            self.engine.requeue(done.lane, done.triggers.clone());
        }
        for (file, text) in [
            ("review.md", &done.review),
            ("after-close.md", &done.after_close),
        ] {
            let Some(text) = text else { continue };
            let written = crate::runtime::workspace::WorkspaceRoot::research(c, cycle.cfg)
                .and_then(|root| {
                    crate::runtime::workspace::research::record_journal(
                        &root, c.session, file, text,
                    )
                });
            if let Err(error) = written {
                append(
                    c,
                    "triggers.ndjson",
                    &json!({"event":"journal_write_failed","at_ms":cycle.now,"file":file,
                        "reason":crate::runtime::failure_code(error.as_ref())}),
                )?;
            }
        }
        // Desk chooses again once research finished a strategy search.
        if done.lane == Lane::Research
            && done.error.is_none()
            && done.retry_at_ms.is_none()
            && done
                .triggers
                .iter()
                .any(|t| t.kind == TriggerKind::StrategySearch)
        {
            self.engine.push(Trigger::new(
                TriggerKind::Schedule,
                "strategy_search_done",
                cycle.now,
            ));
        }
        if let Some(text) = &done.review {
            self.agenda = Some(text.chars().take(4_000).collect());
            self.engine.push(Trigger::new(
                TriggerKind::Agenda,
                "review_agenda",
                cycle.now,
            ));
        }
        self.status = json!({"status":"idle","last":{"lane":done.lane,"turns":done.turns,
            "error":done.error,"settled_ms":cycle.now},"mode":self.mode});
        Ok(())
    }

    /// Abort a running turn and wait for the worker to shut down its agent.
    pub(crate) fn stop(mut self) {
        self.jobs = None;
        self.preempt.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod strategy_health;

    #[test]
    fn a_review_waits_for_context_before_claiming_the_seal() {
        let dir = tempfile::tempdir().unwrap();
        let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
        cfg.decision_evidence = Some(decision_evidence::Settings {
            max_age_ms: 0,
            ..Default::default()
        });
        let mut service = LaneService::start(&cfg).unwrap();
        let portfolio = crate::runtime::tests::test_portfolio();
        let scanner = Scanner::default();
        let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
        let cycle = Cycle {
            c: &c,
            cfg: &cfg,
            now: 20_000,
            minute: 930,
            sealed: true,
            portfolio: &portfolio,
            instruments: &[],
            ranking: &[],
            decision_ready: false,
            prepared: false,
            scanner: &scanner,
            store: &store,
            index: None,
            regime: None,
            strategy_health: None,
            options_status: Value::Null,
            spot: None,
            option_archive: None,
        };

        let mut db = Connection::open_in_memory().unwrap();
        service.tick(&cycle, &mut db).unwrap();

        assert!(service.busy.is_none());
        assert!(!lanes::root(&c).join("review-claimed.json").exists());
        assert_eq!(service.engine.next().unwrap().0, Lane::Review);
        let journal = std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap();
        let deferred: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
        assert_eq!(deferred["event"], "deferred");
        assert_eq!(deferred["retry_at_ms"], cycle.now + CONTEXT_RETRY_MS);
        service.stop();
    }

    #[test]
    fn a_prepared_book_chooses_its_strategy_at_nine() {
        let dir = tempfile::tempdir().unwrap();
        let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
        cfg.strategy_execution = Some(planner::StrategyExecution {
            enabled: true,
            fallback: vec!["vwap_trend".into()],
            ..Default::default()
        });
        let mut service = LaneService::start(&cfg).unwrap();
        let portfolio = crate::runtime::tests::test_portfolio();
        let scanner = Scanner::default();
        let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
        let nine = chrono::DateTime::parse_from_rfc3339(&format!("{}T09:00:00+05:30", c.session))
            .unwrap()
            .timestamp_millis();
        let cycle = |now: i64, minute, prepared| Cycle {
            c: &c,
            cfg: &cfg,
            now,
            minute,
            sealed: false,
            portfolio: &portfolio,
            instruments: &[],
            ranking: &[],
            decision_ready: false,
            prepared,
            scanner: &scanner,
            store: &store,
            index: None,
            regime: None,
            strategy_health: None,
            options_status: Value::Null,
            spot: None,
            option_archive: None,
        };
        let mut db = crate::runtime::open_book(&c).unwrap();
        // History not yet prepared: nothing fires, even at nine.
        service.tick(&cycle(nine, 540, false), &mut db).unwrap();
        assert!(service.busy.is_none());
        service
            .tick(&cycle(nine - 60_000, 539, true), &mut db)
            .unwrap();
        assert!(service.busy.is_none());
        service.tick(&cycle(nine, 540, true), &mut db).unwrap();
        assert_eq!(service.busy, Some(Lane::Desk));
        let journal = std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap();
        let events: Vec<Value> = journal
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let seen: Vec<(&str, &str)> = events
            .iter()
            .map(|e| {
                (
                    e["event"].as_str().unwrap(),
                    e["trigger"]["kind"]
                        .as_str()
                        .or(e["lane"].as_str())
                        .unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ("fired", "pre_open"),
                ("fired", "strategy_search"),
                ("dispatched", "desk"),
            ]
        );
        // The search waits for research's own turn after the choice.
        let (lane, batch) = service.engine.next().unwrap();
        assert_eq!(lane, Lane::Research);
        assert_eq!(batch[0].kind, TriggerKind::StrategySearch);
        service.stop();
    }

    /// 09:00 to 10:03 on one worker. An option chain move is archived with the
    /// exact candidates and starts no turn.
    #[test]
    fn a_session_runs_its_lanes_in_order_and_archives_option_signals_without_a_turn() {
        use crate::runtime::options::chain::tests::{allocated, catalog, depth, spot};
        let dir = tempfile::tempdir().unwrap();
        let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
        cfg.strategy_execution = Some(planner::StrategyExecution {
            enabled: true,
            fallback: vec!["vwap_trend".into()],
            ..Default::default()
        });
        let mut service = LaneService::start(&cfg).unwrap();
        // Hold the worker's channels so each turn is settled by hand.
        let (jobs, inbox) = sync_channel(1);
        let (out, done) = channel();
        service.jobs = Some(jobs);
        service.done = done;
        let (archive, mut recorded) = OptionWriter::fixture();
        let mut portfolio = allocated("5000", "15000");
        portfolio.options = Some(catalog("26040"));
        let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
        let at = |hh, mm| {
            chrono::DateTime::parse_from_rfc3339(&format!("{}T{hh:02}:{mm:02}:00+05:30", c.session))
                .unwrap()
                .timestamp_millis()
        };
        let mut db = crate::runtime::open_book(&c).unwrap();
        // One scan: a fresh at-the-money call quote and a fresh spot.
        let mut tick =
            |service: &mut LaneService, now: i64, minute: u32, bid: &str, index: &str| {
                let mut scanner = Scanner::default();
                let ask = format!("{bid}.20");
                depth(&mut scanner, "NSE_FO|26000CE", bid, &ask, now - 100);
                let cycle = Cycle {
                    c: &c,
                    cfg: &cfg,
                    now,
                    minute,
                    sealed: false,
                    portfolio: &portfolio,
                    instruments: &[],
                    ranking: &[],
                    decision_ready: minute >= c.execution.session_start_minute,
                    prepared: true,
                    scanner: &scanner,
                    store: &store,
                    index: None,
                    regime: None,
                    strategy_health: None,
                    options_status: Value::Null,
                    spot: Some(spot(index, now - 50)),
                    option_archive: Some(&archive),
                };
                service.tick(&cycle, &mut db).unwrap();
                inbox.try_recv().ok().map(|job| job.work)
            };
        let finish = |work: &Work| {
            out.send(Done {
                lane: work.lane,
                triggers: work.triggers.clone(),
                turns: Vec::new(),
                review: None,
                after_close: None,
                error: None,
                retry_at_ms: None,
                loop_report: None,
            })
            .unwrap();
        };
        let names = |work: &Work| {
            work.brief
                .playbooks
                .iter()
                .map(|b| b.name)
                .collect::<Vec<_>>()
        };

        // 09:00: the pre-open turn chooses the strategy. The chain only sets
        // references before the open.
        let pre_open = tick(&mut service, at(9, 0), 540, "100", "26040").unwrap();
        assert_eq!(pre_open.lane, Lane::Desk);
        assert_eq!(pre_open.brief.task["kind"], "pre_open");
        assert_eq!(names(&pre_open), ["pre_open"]);
        assert!(pre_open.brief.strategies.is_some());
        assert!(recorded().is_none());
        finish(&pre_open);

        // 10:01: spot +40 bps and the call premium +20 %. The chain goes to
        // the archive; the turn that starts is the queued strategy search.
        let search = tick(&mut service, at(10, 1), 601, "120", "26144").unwrap();
        assert_eq!(search.lane, Lane::Research);
        assert_eq!(names(&search), ["strategy_search"]);
        assert!(search.brief.research.is_some() && search.brief.strategies.is_none());
        let (seen_at, OptionEvidence::Gate(observed)) = recorded().unwrap() else {
            panic!("an option signal archives one gate observation");
        };
        assert_eq!(seen_at, at(10, 1));
        let reasons: Vec<_> = observed.input["signals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["reason"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(reasons, ["spot_move", "premium_move"]);
        let candidate = &observed.candidates[0];
        assert_eq!(candidate.instrument_key, "NSE_FO|26000CE");
        assert!(candidate.tradable);
        assert_eq!(candidate.quote.receipt, at(10, 1) - 100);
        assert_eq!(observed.spot.unwrap().receipt_ms, at(10, 1) - 50);
        assert_eq!(observed.verdict.unwrap()["escalate"], false);
        finish(&search);

        // 10:02: desk gets a turn to choose from the new library.
        let after = tick(&mut service, at(10, 2), 602, "120", "26144").unwrap();
        assert_eq!(after.lane, Lane::Desk);
        assert_eq!(after.brief.task["reason"], "strategy_search_done");
        assert_eq!(names(&after), ["schedule"]);
        assert!(recorded().is_none(), "an unchanged chain is not archived");
        let journal = std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap();
        let events: Vec<String> = journal
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|e| {
                let what = e["trigger"]["kind"].as_str().or(e["lane"].as_str());
                format!("{} {}", e["event"].as_str().unwrap(), what.unwrap_or(""))
            })
            .collect();
        assert_eq!(
            events,
            [
                "fired pre_open",
                "fired strategy_search",
                "dispatched desk",
                "dispatched research",
                "dispatched desk",
            ]
        );
        service.stop();
    }
}
