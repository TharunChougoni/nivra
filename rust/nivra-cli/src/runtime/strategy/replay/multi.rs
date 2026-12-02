//! One pass over a decoded tape for several strategies at once. The pass reads,
//! checks and digests the events once and advances every candidate over them in
//! tape order, so comparing N strategies costs one read instead of N and all of
//! them finish together. Each candidate keeps its own book, selection, depth
//! ledger, worker and counters; a candidate that refuses or fails leaves its
//! siblings untouched.
use super::leg::{Leg, Shared, Step, preflight, scan_ahead};
use super::scan::{Scan, Scanned};
use super::{EventSource, Parameters, Prefetch, Stopped, TranslationParity};
use crate::runtime::Result;
use crate::runtime::strategy::{WorkerConfig, selection::Screen};
use nivra_core::{
    execution::{ExecutionSettings, Instrument, Scanner},
    finance::{Amount, CostStack},
};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};

/// One strategy the pass replays over the shared events.
pub(crate) struct Candidate<'a> {
    pub source: &'a [u8],
    pub parameters: Parameters,
    /// Observed on this candidate's calls; `None` for a candidate whose
    /// translation is not being checked.
    pub parity: Option<&'a mut TranslationParity>,
}

/// What one candidate produced in the pass.
pub(crate) enum CandidateOutcome {
    /// The candidate's canonical report.
    Report(Value),
    /// No report: the failure code that stopped this candidate alone.
    Failed(String),
}

/// The result of one pass: every candidate's outcome in the order given, or the
/// reason the caller stopped the whole pass before any of them finished.
pub(crate) struct Compared {
    pub stopped: Option<Stopped>,
    pub outcomes: Vec<CandidateOutcome>,
}

/// Replay every candidate over `events` in one pass. `stop` is asked before each
/// event and before each strategy call; a reason ends the pass with no report,
/// so a comparison never decides on partial evidence.
pub(crate) fn run_candidates<'a>(
    worker_config: &WorkerConfig,
    candidates: &'a mut [Candidate<'a>],
    manifest: &[u8],
    events: EventSource<'_>,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<Compared> {
    if candidates.is_empty() || manifest.len() > 512 * 1024 {
        return Err("strategy_replay_input_limit".into());
    }
    let identity = nivra_cli::strategy_archive::manifest_identity(manifest)?;
    let universe: BTreeMap<String, Instrument> = identity
        .universe
        .into_iter()
        .map(|instrument| (instrument.key.clone(), instrument))
        .collect();
    if identity.events_sha256.is_some() && identity.events_sha256 != events.journal_sha256 {
        return Err("strategy_archive_binding_mismatch".into());
    }
    let check = nivra_cli::strategy_actions::EventCheck::new(
        identity.first_day,
        identity.last_day,
        &universe,
    );
    // The candidate's own bounds and safety first, so a refused candidate is
    // reported as such whatever the tape holds.
    let mut screens = Vec::with_capacity(candidates.len());
    let mut refused: BTreeMap<usize, String> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        match preflight(candidate.source, &candidate.parameters, worker_config) {
            Ok(screen) => screens.push(screen),
            Err(reason) => {
                screens.push(None);
                refused.insert(index, reason);
            }
        }
    }
    // Every candidate refused: nothing is left to read the tape for.
    if refused.len() == candidates.len() {
        return Ok(Compared {
            stopped: None,
            outcomes: settle_outcomes(candidates.len(), refused, Vec::new()),
        });
    }
    std::thread::scope(|scope| {
        pass(
            Prefetch::spawn(scope, events.events, check),
            candidates,
            screens,
            refused,
            worker_config,
            manifest,
            &universe,
            stop,
        )
    })
}

/// The streaming half of [`run_candidates`]; split out so the scoped reader
/// thread is already up while the candidates start.
#[allow(clippy::too_many_arguments)]
fn pass<'scope, 'a>(
    mut prefetch: Prefetch<'scope>,
    candidates: &'a mut [Candidate<'a>],
    mut screens: Vec<Option<Screen>>,
    refused: BTreeMap<usize, String>,
    worker_config: &WorkerConfig,
    manifest: &[u8],
    universe: &BTreeMap<String, Instrument>,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<Compared> {
    let mut tape = prefetch.by_ref().peekable();
    let first_at_ms = match tape.peek() {
        Some(Ok(event)) => event.at,
        Some(Err(_)) => return Err(tape.next().expect("peeked").expect_err("peeked error")),
        None => return Err("action_replay_empty_tape".into()),
    };
    if let Some(reason) = stop() {
        return Ok(Compared {
            stopped: Some(Stopped {
                reason,
                strategy_calls: 0,
                last_at_ms: None,
            }),
            outcomes: failed(candidates.len()),
        });
    }
    let manifest_value: Value =
        serde_json::from_slice(manifest).map_err(|_| "strategy_replay_manifest_invalid")?;
    // A tape that carries no capital or costs leaves them to each candidate's
    // parameters, as a book journal does.
    let capital: Option<Amount> = serde_json::from_value(manifest_value["capital"].clone()).ok();
    let costs: Option<CostStack> =
        serde_json::from_value::<CostStack>(manifest_value["paper_costs"].clone())
            .ok()
            .filter(|costs| costs.validate().is_ok());
    // The phase boundaries the recording controller traded under. A tape
    // written before the field existed keeps the compiled defaults.
    let execution: ExecutionSettings = match manifest_value.get("execution") {
        Some(value) => serde_json::from_value(value.clone())
            .map_err(|_| "strategy_replay_execution_invalid")?,
        None => ExecutionSettings::default(),
    };
    execution
        .validate()
        .map_err(|_| "strategy_replay_execution_invalid")?;
    let env_sha256 = worker_config
        .env_sha256()
        .map_err(|_| "strategy_replay_env_invalid")?;
    let shared = Shared {
        worker_config,
        manifest,
        capital,
        costs,
        execution,
        env_sha256,
        first_at_ms,
    };
    let mut legs: Vec<(usize, Leg<'_>)> = Vec::with_capacity(candidates.len());
    let mut refused = refused;
    for (index, candidate) in candidates.iter_mut().enumerate() {
        if refused.contains_key(&index) {
            continue;
        }
        let screen = screens.get_mut(index).and_then(Option::take);
        let parity = candidate.parity.take();
        match Leg::start(
            candidate.source,
            candidate.parameters.clone(),
            screen,
            parity,
            &shared,
        ) {
            Ok(leg) => legs.push((index, leg)),
            Err(error) => {
                refused.insert(index, crate::runtime::failure_code(error.as_ref()));
            }
        }
    }
    if legs.is_empty() {
        return Ok(Compared {
            stopped: None,
            outcomes: settle_outcomes(candidates.len(), refused, Vec::new()),
        });
    }
    let mut scanner = Scanner::default();
    nivra_cli::strategy_archive::load_daily_volume_baselines(&mut scanner, manifest)?;
    let mut scan = Scan::new(scanner, universe);
    // Events the scan has already taken from the tape while a strategy worked.
    let mut ahead = VecDeque::<Result<Scanned>>::new();
    let mut stopped = None;
    while let Some(scanned) = ahead.pop_front().or_else(|| scan.next(&mut tape)) {
        let scanned = scanned?;
        if let Some(reason) = stop() {
            stopped = Some(reason);
            break;
        }
        for (_, leg) in legs.iter_mut() {
            if leg.is_dead() {
                continue;
            }
            match leg.advance(&scanned, &scan.scanner, universe, stop) {
                Ok(Step::Advanced) => {}
                Ok(Step::Stop(reason)) => {
                    stopped = Some(reason);
                    break;
                }
                Err(error) => leg.kill(crate::runtime::failure_code(error.as_ref())),
            }
        }
        if stopped.is_some() {
            break;
        }
        // The tape's receipts between an observation and its gate arrive while
        // the strategies work. One scan covers the furthest gate any of them
        // asked for, and the events stay in tape order for everyone.
        if let Some(gate_at) = legs.iter().filter_map(|(_, leg)| leg.gate()).max() {
            scan_ahead(&mut ahead, gate_at, &mut scan, &mut tape);
        }
        for (_, leg) in legs.iter_mut() {
            if leg.is_dead() {
                continue;
            }
            if let Err(error) = leg.settle(&ahead) {
                leg.kill(crate::runtime::failure_code(error.as_ref()));
            }
        }
    }
    if let Some(reason) = stop() {
        stopped = stopped.or(Some(reason));
    }
    if let Some(reason) = stopped {
        let stopped = Stopped {
            reason,
            strategy_calls: legs.iter().map(|(_, leg)| leg.calls()).sum(),
            last_at_ms: legs.iter().filter_map(|(_, leg)| leg.last_call_at()).max(),
        };
        return Ok(Compared {
            stopped: Some(stopped),
            outcomes: failed(candidates.len()),
        });
    }
    drop(tape);
    let events_sha256 = prefetch.digest();
    let mut reports = Vec::with_capacity(legs.len());
    for (index, leg) in legs {
        let outcome = match leg.death() {
            Some(reason) => CandidateOutcome::Failed(reason.to_owned()),
            None => match leg.report(&shared, events_sha256.clone()) {
                Ok(report) => CandidateOutcome::Report(report),
                Err(error) => {
                    CandidateOutcome::Failed(crate::runtime::failure_code(error.as_ref()))
                }
            },
        };
        reports.push((index, outcome));
    }
    Ok(Compared {
        stopped: None,
        outcomes: settle_outcomes(candidates.len(), refused, reports),
    })
}

/// One outcome per candidate, in the order the caller gave them.
fn settle_outcomes(
    count: usize,
    refused: BTreeMap<usize, String>,
    reports: Vec<(usize, CandidateOutcome)>,
) -> Vec<CandidateOutcome> {
    let mut slots: Vec<Option<CandidateOutcome>> = (0..count).map(|_| None).collect();
    for (index, outcome) in reports {
        slots[index] = Some(outcome);
    }
    for (index, reason) in refused {
        slots[index] = Some(CandidateOutcome::Failed(reason));
    }
    slots
        .into_iter()
        .map(|outcome| {
            outcome.unwrap_or_else(|| {
                CandidateOutcome::Failed("strategy_replay_candidate_missing".into())
            })
        })
        .collect()
}

/// A pass that produced no report says so for every candidate.
fn failed(count: usize) -> Vec<CandidateOutcome> {
    (0..count)
        .map(|_| CandidateOutcome::Failed("strategy_replay_stopped".into()))
        .collect()
}
