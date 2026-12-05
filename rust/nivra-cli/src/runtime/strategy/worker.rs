//! Persistent strategy worker: a hardened `nivra strategy-worker` process with
//! one I/O thread, bounded binary frames via `nivra_sandbox::stream::Stream`, a
//! monotonic per-call deadline, backoff and quarantine.
use super::{Failure, accept};
use crate::runtime::{
    controller_events::{Event, Notify},
    harness::research::worker_program,
    millis,
};
use nivra_core::execution::Instrument;
use nivra_sandbox::{
    Failure as Transport,
    hardening::kill_process_group,
    luau::action::{
        ActionBudget, ActionOutput, ActionWorkerInit, action_runner_sha256, decode_ready,
        decode_reply, max_reply_bytes,
    },
    stream::Stream,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::VecDeque,
    os::unix::process::CommandExt,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Time for the pipe and the scheduler on top of the script's own deadline, so
/// that a slow script reports its line before the worker is killed.
const REPLY_GRACE: Duration = Duration::from_millis(25);
/// How long past a deadline a silent I/O thread counts as wedged.
const WEDGED_GRACE: Duration = Duration::from_millis(50);
const MAX_SOURCE_BYTES: usize = 262_144;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(crate) struct WorkerKey {
    pub source_sha256: String,
    pub params_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct WorkerConfig {
    pub call_deadline_ms: u64,
    pub startup_timeout_ms: u64,
    pub backoff_base_ms: i64,
    pub backoff_max_ms: i64,
    pub quarantine_failures: u32,
    pub quarantine_window_ms: i64,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            call_deadline_ms: 250,
            startup_timeout_ms: 2_000,
            backoff_base_ms: 1_000,
            backoff_max_ms: 60_000,
            quarantine_failures: 5,
            quarantine_window_ms: 60_000,
        }
    }
}

impl WorkerConfig {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if !(10..=30_000).contains(&self.call_deadline_ms)
            || !(100..=30_000).contains(&self.startup_timeout_ms)
        {
            return Err("strategy_worker_config_invalid");
        }
        Ok(())
    }

    /// The wall time a script gets, in a worker and in a replay alike.
    pub(crate) fn budget(&self) -> ActionBudget {
        ActionBudget {
            startup: Duration::from_millis(self.startup_timeout_ms),
            call: Duration::from_millis(self.call_deadline_ms),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WorkerState {
    Starting,
    Ready,
    Busy {
        seq: u64,
        deadline: Instant,
    },
    Failed {
        reason: &'static str,
        retry_at_ms: i64,
        consecutive_failures: u32,
    },
    Quarantined {
        reason: &'static str,
    },
}

struct WorkerRequest {
    seq: u64,
    /// The encoded observation.
    frame: Vec<u8>,
}

enum WorkerEvent {
    Ready {
        generation: u64,
    },
    Reply {
        generation: u64,
        seq: u64,
        received_at_ms: Option<i64>,
        outcome: Result<CallResult, Failure>,
    },
    Failed {
        generation: u64,
        failure: Failure,
    },
}

struct CallResult {
    actions: Vec<ActionOutput>,
    elapsed_us: u64,
}

pub(crate) struct WorkerReply {
    pub seq: u64,
    pub received_at_ms: Option<i64>,
    pub outcome: Result<Vec<ActionOutput>, &'static str>,
}

impl WorkerReply {
    /// The actions the decision cycle may judge.
    pub(crate) fn actions(self, instruments: &[Instrument]) -> Result<Vec<Value>, &'static str> {
        accept(self.outcome?, instruments)
    }
}

struct RunningProcess {
    req_tx: Option<SyncSender<WorkerRequest>>,
    event_rx: Receiver<WorkerEvent>,
    pgid: Arc<AtomicI32>,
    reap_lock: Arc<Mutex<()>>,
    io_thread: Option<JoinHandle<()>>,
}

impl RunningProcess {
    fn terminate(&mut self) {
        self.req_tx.take();
        {
            let _guard = self.reap_lock.lock();
            let pid = self.pgid.load(Ordering::Acquire);
            kill_process_group(pid);
        }
        if let Some(handle) = self.io_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

fn transport(failure: Transport) -> Failure {
    Failure::from(match failure {
        Transport::Config => "strategy_worker_config",
        Transport::Input => "strategy_input_limit",
        Transport::Setup => "strategy_worker_setup",
        Transport::Unavailable => "strategy_worker_unavailable",
        Transport::Exit => "strategy_exit",
        Transport::WallTimeout => "strategy_wall_timeout",
        Transport::OutputLimit => "strategy_output_limit",
        Transport::OutputInvalid => "strategy_output_invalid",
    })
}

fn load(stream: &mut Stream, init: &ActionWorkerInit, reply: &mut Vec<u8>) -> Result<(), Failure> {
    let mut frame = Vec::new();
    init.encode(&mut frame);
    stream
        .exchange_frame(&frame, reply, max_reply_bytes(), init.budget.startup)
        .map_err(transport)?;
    let (runner, loaded) = decode_ready(reply).map_err(|_| "strategy_output_invalid")?;
    // An upgrade replaced the binary under this process.
    if runner != action_runner_sha256() {
        return Err("strategy_worker_build_changed".into());
    }
    Ok(loaded?)
}

fn spawn_process(
    source: &[u8],
    params: &Value,
    config: &WorkerConfig,
    generation: u64,
    on_event: impl Fn() + Send + 'static,
) -> Result<RunningProcess, &'static str> {
    config.validate()?;
    if source.is_empty() || source.len() > MAX_SOURCE_BYTES {
        return Err("strategy_input_limit");
    }
    let init = ActionWorkerInit {
        source: String::from_utf8(source.to_vec()).map_err(|_| "strategy_input_limit")?,
        params_json: params.to_string(),
        budget: config.budget(),
    };
    let program = worker_program().map_err(|_| "strategy_worker_unavailable")?;
    let child = Command::new(program)
        .arg("strategy-worker")
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "strategy_worker_unavailable"
            } else {
                "strategy_worker_setup"
            }
        })?;
    let pgid = Arc::new(AtomicI32::new(child.id() as i32));
    let reap_lock = Arc::new(Mutex::new(()));
    let mut stream =
        Stream::from_pipes(child, init.budget.call).map_err(|_| "strategy_worker_setup")?;

    let (req_tx, req_rx) = mpsc::sync_channel::<WorkerRequest>(1);
    let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
    let io_pgid = pgid.clone();
    let io_reap_lock = reap_lock.clone();
    let io_thread = thread::Builder::new()
        .name(format!("strategy-io-{generation}"))
        .spawn(move || {
            let publish = |event| {
                if event_tx.send(event).is_ok() {
                    on_event();
                }
            };
            let mut reply = Vec::new();
            if let Err(failure) = load(&mut stream, &init, &mut reply) {
                {
                    let _guard = io_reap_lock.lock();
                    io_pgid.store(0, Ordering::Release);
                    drop(stream);
                }
                publish(WorkerEvent::Failed {
                    generation,
                    failure,
                });
                return;
            }
            publish(WorkerEvent::Ready { generation });

            while let Ok(req) = req_rx.recv() {
                let exchange = stream
                    .exchange_frame(
                        &req.frame,
                        &mut reply,
                        max_reply_bytes(),
                        init.budget.call + REPLY_GRACE,
                    )
                    .map_err(transport);
                let received_at_ms = exchange.is_ok().then(millis);
                let outcome = exchange.and_then(|()| {
                    let reply = decode_reply(&reply).map_err(|_| "strategy_output_invalid")?;
                    Ok(CallResult {
                        actions: reply.outcome?,
                        elapsed_us: reply.elapsed_us,
                    })
                });
                let failed = outcome.is_err();
                publish(WorkerEvent::Reply {
                    generation,
                    seq: req.seq,
                    received_at_ms,
                    outcome,
                });
                if failed {
                    break;
                }
            }
            let _guard = io_reap_lock.lock();
            io_pgid.store(0, Ordering::Release);
            drop(stream);
        })
        .map_err(|_| "strategy_worker_setup")?;

    Ok(RunningProcess {
        req_tx: Some(req_tx),
        event_rx,
        pgid,
        reap_lock,
        io_thread: Some(io_thread),
    })
}

type SpawnResult = Result<RunningProcess, &'static str>;

struct PendingStart {
    result: Receiver<SpawnResult>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PendingStart {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

/// One persistent strategy worker owning a `nivra strategy-worker` process.
pub(crate) struct Worker {
    source: Vec<u8>,
    params: Value,
    config: WorkerConfig,
    generation: u64,
    next_seq: u64,
    state: WorkerState,
    pending_reply: Option<WorkerReply>,
    failure_times: VecDeque<i64>,
    /// What the script or the worker said when it last failed.
    error: String,
    process: Option<RunningProcess>,
    pending_start: Option<PendingStart>,
    startup_gate: Option<Arc<Mutex<()>>>,
    notify: Option<Notify>,
    last_elapsed_us: Option<u64>,
}

impl Worker {
    pub(crate) fn start(
        source: Vec<u8>,
        params: Value,
        config: WorkerConfig,
        now_ms: i64,
        notify: Option<Notify>,
    ) -> Self {
        let mut worker = Self::new(source, params, config, notify, None);
        worker.spawn_next(now_ms);
        worker
    }

    /// Prepare the process off the book thread. The host serializes startup
    /// so a cancelled launch is reaped before a replacement can spawn.
    pub(super) fn start_background(
        source: Vec<u8>,
        params: Value,
        config: WorkerConfig,
        now_ms: i64,
        notify: Option<Notify>,
        startup_gate: Arc<Mutex<()>>,
    ) -> Self {
        let mut worker = Self::new(source, params, config, notify, Some(startup_gate));
        worker.spawn_next(now_ms);
        worker
    }

    fn new(
        source: Vec<u8>,
        params: Value,
        config: WorkerConfig,
        notify: Option<Notify>,
        startup_gate: Option<Arc<Mutex<()>>>,
    ) -> Self {
        Self {
            source,
            params,
            config,
            generation: 0,
            next_seq: 0,
            state: WorkerState::Starting,
            pending_reply: None,
            failure_times: VecDeque::new(),
            error: String::new(),
            process: None,
            pending_start: None,
            startup_gate,
            notify,
            last_elapsed_us: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn state(&self) -> &WorkerState {
        &self.state
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> Option<i32> {
        Some(self.process.as_ref()?.pgid.load(Ordering::Acquire))
    }

    pub(crate) fn error(&self) -> &str {
        &self.error
    }

    /// Time the last answered call spent inside the script's VM.
    pub(crate) fn last_call_us(&self) -> Option<u64> {
        self.last_elapsed_us
    }

    /// Peak resident set of the current child worker process, in KiB.
    pub(crate) fn peak_rss_kib(&self) -> Option<u64> {
        let pid = self.process.as_ref()?.pgid.load(Ordering::Acquire);
        if pid <= 0 {
            return None;
        }
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))?;
        line.trim().strip_suffix(" kB")?.trim().parse().ok()
    }

    fn spawn_next(&mut self, now_ms: i64) {
        self.generation += 1;
        let Some(startup_gate) = self.startup_gate.clone() else {
            let notify = self.notify.clone();
            let result = spawn_process(
                &self.source,
                &self.params,
                &self.config,
                self.generation,
                move || {
                    if let Some(notify) = &notify {
                        notify.signal(Event::Strategy);
                    }
                },
            );
            self.accept_start(result, now_ms);
            return;
        };
        let (send, result) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = cancelled.clone();
        let source = self.source.clone();
        let params = self.params.clone();
        let config = self.config.clone();
        let generation = self.generation;
        let notify = self.notify.clone();
        let start = thread::Builder::new()
            .name("strategy-start".into())
            .spawn(move || {
                let _slot = startup_gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                // Ready can arrive before process ownership moves to the host.
                // Defer that notification until the host can read both results.
                const SPAWN_PUBLISHED: u8 = 1;
                const EVENT_PENDING: u8 = 2;
                let publication = Arc::new(AtomicU8::new(0));
                let process_publication = publication.clone();
                let process_notify = notify.clone();
                let started = spawn_process(&source, &params, &config, generation, move || {
                    if let Some(notify) = &process_notify
                        && process_publication.fetch_or(EVENT_PENDING, Ordering::AcqRel)
                            & SPAWN_PUBLISHED
                            != 0
                    {
                        notify.signal(Event::Strategy);
                    }
                });
                let failed = started.is_err();
                if send.send(started).is_ok()
                    && let Some(notify) = notify
                    && (failed
                        || publication.fetch_or(SPAWN_PUBLISHED, Ordering::AcqRel) & EVENT_PENDING
                            != 0)
                {
                    notify.signal(Event::Strategy);
                }
            });
        match start {
            Ok(_) => {
                self.state = WorkerState::Starting;
                self.pending_start = Some(PendingStart { result, cancelled });
            }
            Err(_) => self.record_failure("strategy_worker_setup", now_ms),
        }
    }

    fn accept_start(&mut self, result: SpawnResult, now_ms: i64) {
        match result {
            Ok(process) => {
                self.process = Some(process);
                self.state = WorkerState::Starting;
            }
            Err(reason) => self.record_failure(reason, now_ms),
        }
    }

    fn record_script_failure(&mut self, failure: Failure, now_ms: i64) -> &'static str {
        self.record_failure(failure.code, now_ms);
        self.error = failure.message;
        failure.code
    }

    fn record_failure(&mut self, reason: &'static str, now_ms: i64) {
        self.error.clear();
        if let Some(mut process) = self.process.take() {
            process.terminate();
        }
        let consecutive = match self.state {
            WorkerState::Failed {
                consecutive_failures,
                ..
            } => consecutive_failures.saturating_add(1),
            WorkerState::Quarantined { .. } => self.config.quarantine_failures,
            _ => 1,
        };
        self.failure_times.push_back(now_ms);
        let cutoff = now_ms.saturating_sub(self.config.quarantine_window_ms);
        while self.failure_times.front().is_some_and(|&at| at < cutoff) {
            self.failure_times.pop_front();
        }
        if self.config.quarantine_failures > 0
            && self.failure_times.len() >= self.config.quarantine_failures as usize
        {
            self.state = WorkerState::Quarantined { reason };
            return;
        }
        let backoff = if self.config.backoff_base_ms <= 0 {
            0
        } else {
            self.config
                .backoff_base_ms
                .saturating_mul(1_i64 << consecutive.saturating_sub(1).min(6))
                .min(self.config.backoff_max_ms)
        };
        self.state = WorkerState::Failed {
            reason,
            retry_at_ms: now_ms.saturating_add(backoff),
            consecutive_failures: consecutive,
        };
    }

    /// Non-blocking internal drain of worker events into `state` / `pending_reply`.
    fn drain_events(&mut self, now_ms: i64) {
        if let Some(start) = &self.pending_start {
            let result = match start.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err("strategy_worker_setup"),
            };
            self.pending_start = None;
            self.accept_start(result, now_ms);
        }
        let mut last_failed = false;
        while let Some(next) = self
            .process
            .as_ref()
            .map(|process| process.event_rx.try_recv())
        {
            let ev = match next {
                Ok(ev) => {
                    last_failed = matches!(
                        ev,
                        WorkerEvent::Failed { .. }
                            | WorkerEvent::Reply {
                                outcome: Err(_),
                                ..
                            }
                    );
                    ev
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if last_failed {
                        break;
                    }
                    last_failed = true;
                    WorkerEvent::Failed {
                        generation: self.generation,
                        failure: "strategy_exit".into(),
                    }
                }
            };
            match ev {
                WorkerEvent::Ready { generation } if generation == self.generation => {
                    if matches!(self.state, WorkerState::Starting) {
                        self.state = WorkerState::Ready;
                    }
                }
                WorkerEvent::Reply {
                    generation,
                    seq,
                    received_at_ms,
                    outcome,
                } if generation == self.generation => {
                    let WorkerState::Busy { seq: expected, .. } = self.state else {
                        continue;
                    };
                    let outcome = if seq == expected {
                        outcome
                    } else {
                        Err("strategy_output_invalid".into())
                    };
                    let outcome = match outcome {
                        Ok(result) => {
                            self.last_elapsed_us = Some(result.elapsed_us);
                            self.state = WorkerState::Ready;
                            self.error.clear();
                            Ok(result.actions)
                        }
                        Err(failure) => Err(self.record_script_failure(failure, now_ms)),
                    };
                    self.pending_reply = Some(WorkerReply {
                        seq: expected,
                        received_at_ms,
                        outcome,
                    });
                }
                WorkerEvent::Failed {
                    generation,
                    failure,
                } if generation == self.generation => {
                    if let WorkerState::Busy { seq, .. } = self.state {
                        let reason = self.record_script_failure(failure, now_ms);
                        self.pending_reply = Some(WorkerReply {
                            seq,
                            received_at_ms: None,
                            outcome: Err(reason),
                        });
                    } else if !matches!(self.state, WorkerState::Quarantined { .. }) {
                        self.record_script_failure(failure, now_ms);
                    }
                }
                _ => {}
            }
        }
        // Guard against a wedged I/O thread past deadline + small grace.
        if let WorkerState::Busy { seq, deadline } = self.state
            && Instant::now() >= deadline + WEDGED_GRACE
        {
            self.record_failure("strategy_wall_timeout", now_ms);
            self.pending_reply = Some(WorkerReply {
                seq,
                received_at_ms: None,
                outcome: Err("strategy_wall_timeout"),
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn is_call_finished(&mut self, now_ms: i64) -> bool {
        self.drain_events(now_ms);
        self.pending_reply.is_some() || !matches!(self.state, WorkerState::Busy { .. })
    }

    /// Non-blocking poll for ready or reply events. Returns `Some(...)` if an
    /// active in-flight call finished on this poll.
    pub(crate) fn poll(&mut self, now_ms: i64) -> Option<WorkerReply> {
        self.drain_events(now_ms);
        self.pending_reply.take()
    }

    /// Ensure the worker is ready (restarting if backoff elapsed). Returns
    /// `Ok(true)` when ready to accept a call, `Ok(false)` while starting/busy,
    /// or `Err(reason)` if quarantined or waiting on backoff.
    pub(crate) fn ensure_ready(&mut self, now_ms: i64) -> Result<bool, &'static str> {
        self.drain_events(now_ms);
        match self.state {
            WorkerState::Ready => Ok(true),
            WorkerState::Starting | WorkerState::Busy { .. } => Ok(false),
            WorkerState::Quarantined { reason } => Err(reason),
            WorkerState::Failed {
                reason,
                retry_at_ms,
                ..
            } => {
                if now_ms < retry_at_ms {
                    Err(reason)
                } else {
                    self.spawn_next(now_ms);
                    Ok(false)
                }
            }
        }
    }

    pub(crate) fn time_until_due(&self, now_ms: i64) -> Option<Duration> {
        match self.state {
            WorkerState::Busy { deadline, .. } => {
                Some((deadline + WEDGED_GRACE).saturating_duration_since(Instant::now()))
            }
            WorkerState::Failed { retry_at_ms, .. } => Some(Duration::from_millis(
                retry_at_ms.saturating_sub(now_ms).max(0) as u64,
            )),
            _ => None,
        }
    }

    /// Submit one encoded observation non-blockingly.
    pub(crate) fn submit(&mut self, frame: Vec<u8>, now_ms: i64) -> Result<u64, &'static str> {
        let _ = self.poll(now_ms);
        if !matches!(self.state, WorkerState::Ready) {
            return Err(match self.state {
                WorkerState::Failed { reason, .. } | WorkerState::Quarantined { reason } => reason,
                _ => "strategy_worker_busy",
            });
        }
        let seq = self.next_seq + 1;
        self.next_seq = seq;
        let deadline = Instant::now() + self.config.budget().call;
        let Some(process) = &self.process else {
            self.record_failure("strategy_worker_unavailable", now_ms);
            return Err("strategy_worker_unavailable");
        };
        let Some(tx) = &process.req_tx else {
            self.record_failure("strategy_exit", now_ms);
            return Err("strategy_exit");
        };
        match tx.try_send(WorkerRequest { seq, frame }) {
            Ok(()) => {
                self.state = WorkerState::Busy { seq, deadline };
                Ok(seq)
            }
            Err(_) => {
                self.record_failure("strategy_worker_busy", now_ms);
                Err("strategy_worker_busy")
            }
        }
    }

    /// Block until a starting worker is ready or has failed.
    #[cfg(test)]
    pub(crate) fn wait_ready(&mut self, now_ms: i64) -> Result<(), &'static str> {
        while !self.ensure_ready(now_ms)? {
            if matches!(self.state, WorkerState::Busy { .. }) {
                return Err("strategy_worker_busy");
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    /// Run one encoded observation to its reply.
    #[cfg(test)]
    pub(crate) fn call_sync(&mut self, frame: Vec<u8>, now_ms: i64) -> WorkerReply {
        let submitted = self
            .wait_ready(now_ms)
            .and_then(|()| self.submit(frame, now_ms));
        if let Err(reason) = submitted {
            return WorkerReply {
                seq: 0,
                received_at_ms: None,
                outcome: Err(reason),
            };
        }
        loop {
            if let Some(reply) = self.poll(now_ms) {
                return reply;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    pub(crate) fn stop(&mut self) {
        self.pending_start = None;
        // RunningProcess reaps the child when dropped.
        self.process = None;
    }
}
