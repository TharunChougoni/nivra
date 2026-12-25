//! Trusted historical bar simulation. A Luau strategy receives the batches in a
//! process of its own.
use crate::worker::{AnalysisResult, Launch};
use nivra_core::{
    execution::Portfolio,
    finance::{Amount, CostClass, CostOrder, CostStack, Money, Price, Side},
    spread::{SpreadModel, SpreadScale},
};
use nivra_luau::SandboxConfig;
use nivra_store::{
    market_archive::{
        self, ArchiveClient, Bar, BarSnapshot, BarSnapshotBuilder, BarUnit, BarWindow, ReleaseRef,
    },
    research_jobs::{BacktestWindows, SpecCapability},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod book;
mod cache;
mod evidence;
pub use cache::{PreparedBarTape, prepare_tape};
pub use evidence::report_evidence;
use nivra_core::research::{InstrumentSplit, Tier};
mod diagnostics;
pub mod plan;
mod simulation;
#[cfg(test)]
mod tests;
mod translation;
mod worker;
pub use book::Trace;
pub use diagnostics::{Diagnostics, Drawdown, Year, diagnostics, report_diagnostics};
use simulation::{Outcome, Simulation, adverse};
pub use translation::{Probe, translation_probes};
pub use worker::{BarWorkerProcess, MAX_BAR_WORKERS, StrategyFailure, WorkerUsage};

pub const ABI: &str = "archive_bars_luau_v1";
pub const EVIDENCE: &str = "bar_level";
/// Default same-day CNC delivery sale credit in basis points (80% per NSE T+1).
pub const DEFAULT_CNC_SALE_CREDIT_BPS: u32 = 8_000;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_split: Option<(InstrumentSplit, Tier)>,
    pub window: BarWindow,
    pub splits: BacktestWindows,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification: Option<Qualification>,
    pub capital: Amount,
    pub costs: CostStack,
    pub params: Value,
    pub sandbox: SandboxConfig,
    /// The research history release the bars come from, pinned by its
    /// manifest. Absent reads the live archive's `daily_bars` or
    /// `minute_bars`; a run never mixes the two.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseRef>,
    /// Optional versioned recorded spread model. When present, fills pay the
    /// model's bucketed half-spread at 1x (normal) and 2x (adverse) instead of
    /// `costs.slippage_bps`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_model: Option<SpreadModel>,
    /// Share of delivery CNC sell proceeds spendable on the same session, in
    /// basis points. Defaults to 8000 (80%) for daily bars and 10000 for
    /// minute bars; the remainder settles on the next session date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sale_credit_bps: Option<u32>,
    pub archive_url: String,
    pub archive_password_file: PathBuf,
}

/// The first two fold boundaries in epoch milliseconds. A holdout uses no
/// boundaries and starts one independent cash book after causal warm-up.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Qualification {
    pub snapshot: BarSnapshot,
    pub fold_boundaries_ms: Option<[i64; 2]>,
    pub embargo_sessions: u32,
}

impl Qualification {
    fn embargoed_dates(
        &self,
        splits: &BacktestWindows,
    ) -> std::collections::BTreeSet<chrono::NaiveDate> {
        let first = std::iter::once(splits.selection_from_ms);
        first
            .chain(self.fold_boundaries_ms.into_iter().flatten())
            .flat_map(|boundary| {
                let date = nivra_core::time::ist_date(boundary);
                let end = self.snapshot.dates.partition_point(|day| *day < date);
                self.snapshot.dates[end.saturating_sub(self.embargo_sessions as usize)..end]
                    .iter()
                    .copied()
            })
            .collect()
    }
}

/// The version of the bar simulation's scoring semantics: fills, costs,
/// sizing, splits and the report a run returns. Raise it with any change that
/// can move a bar experiment's score; a release that leaves it alone keeps
/// every campaign's earlier scores comparable.
pub const SIMULATION_VERSION: u32 = 2;

/// The identity of the bar evaluator a campaign's scores were produced by:
/// the strategy ABI, the simulation semantics and the Luau runtime. Unlike a
/// hash of the binary, it moves only when a score could.
pub fn evaluator_sha256() -> String {
    sha256(
        format!(
            "nivra-bar-evaluator\nabi={ABI}\nsimulation={SIMULATION_VERSION}\nprotocol={}\nluau={}\n",
            // The experiment protocol the first bar scores were keyed under.
            2u32,
            nivra_luau::luau::luau_runtime_fingerprint(),
        )
        .as_bytes(),
    )
}

pub fn sha256(bytes: &[u8]) -> String {
    nivra_core::hash::sha256_hex(bytes)
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Split {
    Training,
    Test,
}

impl Request {
    // Leave the pinned source snapshot and stable archive ids intact. Only
    // admitted rows can reach a book or either Luau projection.
    fn admitted<'a>(&self, keys: &[String], bars: &'a [Bar]) -> std::borrow::Cow<'a, [Bar]> {
        match &self.instrument_split {
            None => bars.into(),
            Some((split, tier)) => bars
                .iter()
                .copied()
                .filter(|b| split.admits(*tier, &keys[b.instrument]))
                .collect::<Vec<_>>()
                .into(),
        }
    }
    pub fn valid(&self) -> bool {
        self.window.validate()
            && self
                .instrument_split
                .as_ref()
                .is_none_or(|(s, _)| (1..10).contains(&s.explore_mod))
            && self.splits.training_from_ms >= 0
            && self.splits.training_from_ms <= self.splits.training_to_ms
            && self.splits.training_to_ms < self.splits.selection_from_ms
            && self.splits.selection_from_ms <= self.splits.selection_to_ms
            && self.qualification.as_ref().is_none_or(|q| {
                q.embargo_sessions <= 20
                    && q.fold_boundaries_ms.is_none_or(|[second, third]| {
                        self.splits.selection_from_ms < second
                            && second < third
                            && third <= self.splits.selection_to_ms
                    })
            })
            && self.capital > Amount::ZERO
            && self.costs.validate().is_ok()
            && self.params.is_object()
            && self.sandbox.validate().is_ok()
            && !self.sandbox.network
            && self.release.as_ref().is_none_or(|release| {
                release.validate()
                    && release.manifest_sha256.is_some()
                    && self.window.unit == BarUnit::Day
            })
            && self
                .spread_model
                .as_ref()
                .is_none_or(|model| model.validate().is_ok())
            && self
                .sale_credit_bps
                .is_none_or(|bps| (1..=10_000).contains(&bps))
    }

    pub fn effective_sale_credit_bps(&self) -> u32 {
        self.sale_credit_bps.unwrap_or(match self.window.unit {
            BarUnit::Day => DEFAULT_CNC_SALE_CREDIT_BPS,
            BarUnit::Minute => 10_000,
        })
    }

    fn split(&self, at: i64) -> Option<Split> {
        if (self.splits.training_from_ms..=self.splits.training_to_ms).contains(&at) {
            Some(Split::Training)
        } else if (self.splits.selection_from_ms..=self.splits.selection_to_ms).contains(&at) {
            Some(Split::Test)
        } else {
            None
        }
    }

    fn connect(&self) -> Result<ArchiveClient> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.archive_password_file)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.mode() & 0o777 != 0o600
            || meta.nlink() != 1
            || meta.len() > 32768
            || meta.uid() != std::fs::metadata("/proc/self")?.uid()
        {
            return Err("archive_password_file_invalid".into());
        }
        let mut secret = String::new();
        file.read_to_string(&mut secret)?;
        let password = secret.trim_end_matches(['\r', '\n']);
        if password.contains(['\r', '\n', '\0']) {
            return Err("archive_password_invalid".into());
        }
        market_archive::connect(&self.archive_url, password)
    }
}

#[derive(Serialize)]
struct Report<'a> {
    abi: &'static str,
    evidence: &'static str,
    paper_only: bool,
    fill_rule: &'static str,
    unit: market_archive::BarUnit,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
    #[serde(skip_serializing_if = "Option::is_none")]
    instrument_split: Option<&'a (InstrumentSplit, Tier)>,
    requested_instruments: Option<usize>,
    instrument_filter_sha256: String,
    splits: &'a BacktestWindows,
    #[serde(skip_serializing_if = "Option::is_none")]
    release: Option<&'a ReleaseRef>,
    source_sha256: String,
    params_sha256: String,
    input_bars_sha256: String,
    bar_snapshot: BarSnapshot,
    /// What the read used, what it rejected and which days it could not use.
    coverage: market_archive::BarCoverage,
    book_policy: &'static str,
    terminal_policy: &'static str,
    adverse_slippage_bps: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spread_model_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spread_model_sessions: Option<&'a [chrono::NaiveDate]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    spread_model_caveat: Option<&'a str>,
    capital: Amount,
    sale_credit_bps: u32,
    costs: &'a CostStack,
    #[serde(flatten)]
    outcome: &'a Outcome,
}

fn build_report(
    request: &Request,
    source: &str,
    snapshot: BarSnapshot,
    coverage: market_archive::BarCoverage,
    stress_costs: &CostStack,
    outcome: &Outcome,
) -> Result<Vec<u8>> {
    let folds = request
        .qualification
        .as_ref()
        .and_then(|q| q.fold_boundaries_ms);
    let fill_rule = if request.spread_model.is_some() {
        "next observed open in the same split, recorded spread model half-spread (1x normal, 2x adverse) with at least one paise adverse, plus paper fees"
    } else {
        "next observed open in the same split, paper slippage with at least one paise adverse, plus paper fees"
    };
    Ok(serde_json::to_vec(&Report {
        abi: ABI,
        evidence: EVIDENCE,
        paper_only: true,
        fill_rule,
        unit: request.window.unit,
        from: request.window.from,
        to: request.window.to,
        instrument_split: request.instrument_split.as_ref(),
        requested_instruments: request.window.instruments.as_ref().map(Vec::len),
        instrument_filter_sha256: sha256(&serde_json::to_vec(&request.window.instruments)?),
        splits: &request.splits,
        release: request.release.as_ref(),
        source_sha256: sha256(source.as_bytes()),
        params_sha256: sha256(&serde_json::to_vec(&request.params)?),
        input_bars_sha256: snapshot.ordered_sha256.clone(),
        bar_snapshot: snapshot,
        coverage,
        book_policy: "fresh_book_per_split; folds_share_one_test_book; strategy_book_replaced_by_trusted_fills_each_batch",
        terminal_policy: "mark_open_positions_at_final_close_discard_terminal_orders",
        adverse_slippage_bps: if request.spread_model.is_some() {
            None
        } else {
            folds.map(|_| stress_costs.slippage_bps.amount())
        },
        spread_model_version: request.spread_model.as_ref().map(|m| m.version),
        spread_model_sessions: request.spread_model.as_ref().map(|m| m.sessions.as_slice()),
        spread_model_caveat: request.spread_model.as_ref().map(|m| m.caveat.as_str()),
        capital: request.capital,
        sale_credit_bps: request.effective_sale_credit_bps(),
        costs: &request.costs,
        outcome,
    })?)
}

/// Run one strategy. `worker` is a binary that serves `bar-worker`.
pub fn run(
    request: &Request,
    source: &str,
    worker: &Path,
    db: &mut ArchiveClient,
    budget: Duration,
) -> Result<Vec<u8>> {
    run_stoppable(request, source, worker, db, budget, &|| false)
}

pub fn run_stoppable(
    request: &Request,
    source: &str,
    worker: &Path,
    db: &mut ArchiveClient,
    budget: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>> {
    Ok(run_traced(request, source, worker, db, budget, stop)?.report)
}

/// Replay a strategy against a [`PreparedBarTape`] prepared once from
/// PostgreSQL or the SHA-256-verified on-disk bar cache. If the cached tape
/// fails integrity verification, removes the corrupt file and transparently
/// falls back to PostgreSQL (`run_stoppable`).
pub fn run_prepared(
    request: &Request,
    source: &str,
    worker: &Path,
    tape: &PreparedBarTape,
    db: &mut ArchiveClient,
    budget: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<u8>> {
    if !request.valid() || budget.is_zero() || budget > Duration::from_secs(600) {
        return Err("archive_bars_request_invalid".into());
    }
    if stop() {
        return Err("decision_preempted".into());
    }
    let started = Instant::now();
    let remaining = || budget.saturating_sub(started.elapsed());
    let mut strategy = BarWorkerProcess::start(
        worker,
        source,
        &request.params,
        &request.sandbox,
        remaining(),
    )?;
    let stress_costs = adverse(&request.costs)?;
    let mut simulation = Simulation::new(request, &stress_costs);
    let mut snapshot = BarSnapshotBuilder::default();
    let replay_res = tape.replay_batches(|at, keys, bars| {
        if stop() {
            return Err("decision_preempted".into());
        }
        if remaining().is_zero() {
            return Err("archive_bars_wall_budget".into());
        }
        snapshot.push(at, keys, bars);
        simulation.on_batch(at, keys, bars, &mut |batch| {
            Ok(strategy.on_bars(batch, remaining())?)
        })
    });
    let coverage = match replay_res {
        Ok(coverage) => coverage,
        Err(cache::TapeReadError::Callback(err)) => {
            drop(strategy);
            return Err(err);
        }
        Err(cache::TapeReadError::Corrupt) => {
            drop(strategy);
            tape.invalidate_if_persistent();
            return run_stoppable(
                request,
                source,
                worker,
                db,
                remaining().max(Duration::from_secs(1)),
                stop,
            );
        }
    };
    let _usage = strategy.finish()?;
    let snapshot = snapshot.finish();
    if request
        .qualification
        .as_ref()
        .is_some_and(|q| q.snapshot != snapshot)
    {
        return Ok(serde_json::to_vec(&json!({"status":"unreproducible",
            "reason":"archive_bars_snapshot_changed","bar_snapshot":snapshot}))?);
    }
    if remaining().is_zero() {
        return Err("archive_bars_wall_budget".into());
    }
    let outcome = simulation.finish()?;
    build_report(request, source, snapshot, coverage, &stress_costs, &outcome)
}

pub struct TracedRun {
    pub report: Vec<u8>,
    /// The training and test splits. Empty when the archive no longer matches
    /// the frozen snapshot.
    pub traces: [Trace; 2],
    pub usage: WorkerUsage,
}

/// [`run_stoppable`] plus what `nivra-tools bar-bench` measures.
pub fn run_traced(
    request: &Request,
    source: &str,
    worker: &Path,
    db: &mut ArchiveClient,
    budget: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<TracedRun> {
    if !request.valid() || budget.is_zero() || budget > Duration::from_secs(600) {
        return Err("archive_bars_request_invalid".into());
    }
    if stop() {
        return Err("decision_preempted".into());
    }
    let started = Instant::now();
    let remaining = || budget.saturating_sub(started.elapsed());
    let mut strategy = BarWorkerProcess::start(
        worker,
        source,
        &request.params,
        &request.sandbox,
        remaining(),
    )?;
    let stress_costs = adverse(&request.costs)?;
    let mut simulation = Simulation::new(request, &stress_costs);
    let mut snapshot = BarSnapshotBuilder::default();
    let coverage = market_archive::read_source_batches(
        db,
        request.release.as_ref(),
        &request.window,
        budget,
        |at, keys, bars| {
            if stop() {
                return Err("decision_preempted".into());
            }
            if remaining().is_zero() {
                return Err("archive_bars_wall_budget".into());
            }
            snapshot.push(at, keys, bars);
            simulation.on_batch(at, keys, bars, &mut |batch| {
                Ok(strategy.on_bars(batch, remaining())?)
            })
        },
    )?;
    let usage = strategy.finish()?;
    let snapshot = snapshot.finish();
    if request
        .qualification
        .as_ref()
        .is_some_and(|q| q.snapshot != snapshot)
    {
        return Ok(TracedRun {
            report: serde_json::to_vec(&json!({"status":"unreproducible",
            "reason":"archive_bars_snapshot_changed","bar_snapshot":snapshot}))?,
            traces: Default::default(),
            usage,
        });
    }
    if remaining().is_zero() {
        return Err("archive_bars_wall_budget".into());
    }
    let outcome = simulation.finish()?;
    let report = build_report(request, source, snapshot, coverage, &stress_costs, &outcome)?;
    Ok(TracedRun {
        report,
        traces: outcome.traces,
        usage,
    })
}

/// Stage-local worker entry. Only this trusted process sees the archive settings.
pub fn worker_entry(stage: &Path) -> Result<()> {
    let launch: Launch = serde_json::from_slice(&std::fs::read(stage.join("launch.json"))?)?;
    let code = std::fs::read_to_string(stage.join("code"))?;
    let raw = std::fs::read(stage.join("input"))?;
    if launch.spec.capability != SpecCapability::ArchiveBars
        || sha256(code.as_bytes()) != launch.spec.script_hash
        || sha256(&raw) != launch.spec.input_hash
    {
        return Err("archive_bars_input_changed".into());
    }
    let request: Request = serde_json::from_slice(&raw)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as i64;
    let remaining = launch.deadline_ms.saturating_sub(now).max(0) as u64;
    let deadline = Instant::now() + Duration::from_millis(remaining);
    let mut db = request.connect()?;
    let report = run(
        &request,
        &code,
        &std::env::current_exe()?,
        &mut db,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let mut observations = vec![sha256(&report)];
    let mut text = std::str::from_utf8(&report)?;
    while !text.is_empty() {
        let end = text.floor_char_boundary(text.len().min(1000));
        observations.push(text[..end].to_owned());
        text = &text[end..];
    }
    if observations.len() > crate::worker::MAX_OBSERVATIONS {
        return Err("archive_bars_report_limit".into());
    }
    let result = serde_json::to_vec(&AnalysisResult {
        identity: launch.identity,
        script_hash: launch.spec.script_hash,
        runtime_hash: launch.spec.runtime_hash,
        input_hash: launch.spec.input_hash,
        metrics: Vec::new(),
        observations,
    })?;
    if result.len() as u64 > launch.spec.output_bytes {
        return Err("archive_bars_report_limit".into());
    }
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(stage.join("outputs/result.json"))?
        .write_all(&result)?;
    Ok(())
}
