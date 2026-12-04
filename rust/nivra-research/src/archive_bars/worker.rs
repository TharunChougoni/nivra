//! Runs a bar strategy in a process of its own. The strategy never shares
//! memory, files or environment with the process that can read the archive.
use super::*;
use nivra_sandbox::{
    Failure,
    luau::{
        BAR_MEMORY_LIMIT,
        bar::{
            BarWorkerBatch, BarWorkerFailure, BarWorkerInit, MAX_TARGET_UNITS, decode_reply,
            max_reply_bytes,
        },
    },
    stream::Stream,
};
use std::{
    os::unix::process::CommandExt,
    process::{Command, Stdio},
};

/// Workers that may run at once on the paper host, which has 1.9 GB. A job and
/// a confirmation start one and a translation probe starts two, and all of them
/// hold the host's single research compute slot. `nivra-tools bar-bench` has no
/// slot, so it caps its own jobs.
pub const MAX_BAR_WORKERS: usize = 2;

/// Time for the pipe and the scheduler on top of the script's own deadline, so
/// that a slow script reports its line before the launcher kills it.
const GRACE: Duration = Duration::from_millis(500);

/// A strategy that could not start, broke its contract or ran out of budget.
/// It prints as a snake_case code; `0.message` is the script's own error.
#[derive(Debug)]
pub struct StrategyFailure(pub BarWorkerFailure);

impl StrategyFailure {
    fn worker(code: &str) -> Self {
        Self(BarWorkerFailure {
            code: code.into(),
            message: String::new(),
        })
    }

    fn process(failure: Failure) -> Self {
        Self::worker(match failure {
            Failure::WallTimeout => "worker_timeout",
            Failure::OutputLimit | Failure::OutputInvalid => "worker_reply_invalid",
            _ => "worker_exit",
        })
    }
}

impl std::fmt::Display for StrategyFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "archive_bars_strategy_{}", self.0.code)
    }
}

impl std::error::Error for StrategyFailure {}

/// What a finished worker cost.
#[derive(Clone, Copy, Debug)]
pub struct WorkerUsage {
    /// Time the engine waited for the strategy, transport included.
    pub strategy_time: Duration,
    pub peak_rss_kib: Option<u64>,
}

pub struct BarWorkerProcess {
    stream: Stream,
    wall: Duration,
    waited: Duration,
    frame: Vec<u8>,
    reply: Vec<u8>,
}

impl BarWorkerProcess {
    /// Start `<program> bar-worker` and load the script. Every binary that runs
    /// bar strategies serves that command, so `program` is normally itself.
    pub fn start(
        program: &Path,
        source: &str,
        params: &Value,
        sandbox: &SandboxConfig,
        remaining: Duration,
    ) -> std::result::Result<Self, StrategyFailure> {
        let wall = Duration::from_millis(sandbox.wall_ms);
        let child = Command::new(program)
            .arg("bar-worker")
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|_| StrategyFailure::worker("worker_unavailable"))?;
        let mut worker = Self {
            stream: Stream::from_pipes(child, wall, 0).map_err(StrategyFailure::process)?,
            wall,
            waited: Duration::ZERO,
            frame: Vec::new(),
            reply: Vec::new(),
        };
        let init = BarWorkerInit {
            source: source.to_owned(),
            params_json: params.to_string(),
            memory_limit: (sandbox.memory_mb * 1024 * 1024).min(BAR_MEMORY_LIMIT as u64),
            wall_ms: sandbox.wall_ms,
        };
        init.encode(&mut worker.frame);
        worker.exchange(0, remaining)?;
        Ok(worker)
    }

    /// The strategy's target units by row of `batch`, in row order.
    pub fn on_bars(
        &mut self,
        batch: &BarWorkerBatch,
        remaining: Duration,
    ) -> std::result::Result<Vec<(usize, u64)>, StrategyFailure> {
        self.frame.clear();
        batch.encode(&mut self.frame);
        self.exchange(batch.ids.len(), remaining)
    }

    fn exchange(
        &mut self,
        rows: usize,
        remaining: Duration,
    ) -> std::result::Result<Vec<(usize, u64)>, StrategyFailure> {
        let started = Instant::now();
        let outcome = self.stream.exchange_frame(
            &self.frame,
            &mut self.reply,
            max_reply_bytes(rows),
            remaining.min(self.wall + GRACE),
        );
        self.waited += started.elapsed();
        outcome.map_err(StrategyFailure::process)?;
        let targets = decode_reply(&self.reply)
            .map_err(|_| StrategyFailure::worker("worker_reply_invalid"))?
            .map_err(StrategyFailure)?;
        if targets.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || targets
                .iter()
                .any(|&(row, units)| row >= rows || units > MAX_TARGET_UNITS)
        {
            return Err(StrategyFailure::worker("worker_reply_invalid"));
        }
        Ok(targets)
    }

    /// Let the worker exit and check that it said nothing unasked.
    pub fn finish(self) -> std::result::Result<WorkerUsage, StrategyFailure> {
        let usage = WorkerUsage {
            strategy_time: self.waited,
            peak_rss_kib: self.stream.peak_rss_kib(),
        };
        self.stream.finish().map_err(StrategyFailure::process)?;
        Ok(usage)
    }
}
