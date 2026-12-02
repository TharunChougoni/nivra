//! After-cost replay of `strategy_actions_v1` strategies over a recorded quote
//! tape. Selected depth receipts drive calls after held protection. The same
//! selection and executable freshness rules apply to paper calls. Only
//! original receipts fill; nothing is interpolated or carried forward.
//!
//! One pass reads and decodes the tape once and advances every candidate over
//! the same events, so comparing N strategies costs one read instead of N and
//! all of them finish together. Each candidate keeps its own [`leg::Leg`].
use super::MAX_PROSPECTS;
use crate::runtime::Result;
use nivra_core::{
    finance::{Amount, CostStack},
    historical::Event,
    replay::digest,
    sleeve::SizingPolicy,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Replay options. `capital` and `costs` default to the tape manifest's.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Parameters {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capital: Option<Amount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub costs: Option<CostStack>,
    /// The cash sleeve's sizing policy; absent uses the shipped cash policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<SizingPolicy>,
    /// The planner config's `exit_policy`; absent executes every held stop,
    /// target and time exit, as a model-led paper book does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_policy: Option<nivra_core::execution::ExitPolicy>,
    /// The strategy's own parameter object, passed as `params`.
    #[serde(default = "empty_object")]
    pub params: Value,
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    /// How long after it froze an observation a strategy's actions execute.
    /// The paper controller applies them only while each key's executable
    /// quote is still the one it observed, so a receipt that replaces a quote
    /// inside this window makes that action `quote_unavailable`. Absent keeps
    /// the historical model: the actions apply on the observed receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_latency_ms: Option<i64>,
    /// Inclusive window for strategy calls. Held exits run on every receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ms: Option<i64>,
}
fn empty_object() -> Value {
    json!({})
}
fn default_top_n() -> usize {
    20
}
/// The longest modelled decision latency. One minute covers a sandboxed call
/// and keeps the tape lookahead bounded.
const MAX_DECISION_LATENCY_MS: i64 = 60_000;
/// Tape events the pass scans while strategies work. That is the lookahead the
/// modelled latency needs, bounded so a dense tape cannot stall a call.
const DECISION_AHEAD: usize = 4_096;
impl Parameters {
    pub(crate) fn validate(&self) -> std::result::Result<(), &'static str> {
        if self.version != 1
            || !self.params.is_object()
            || !(1..=MAX_PROSPECTS).contains(&self.top_n)
            || self
                .decision_latency_ms
                .is_some_and(|latency| !(0..=MAX_DECISION_LATENCY_MS).contains(&latency))
            || self.capital.is_some_and(|c| c <= Amount::ZERO)
            || self.costs.as_ref().is_some_and(|c| c.validate().is_err())
            || self.sizing.as_ref().is_some_and(|s| s.validate().is_err())
            || self
                .exit_policy
                .as_ref()
                .is_some_and(|p| p.validate().is_err())
            || self.from_ms.zip(self.to_ms).is_some_and(|(f, t)| f > t)
        {
            return Err("strategy_replay_parameters_invalid");
        }
        Ok(())
    }
}

fn local(at: i64) -> std::result::Result<chrono::DateTime<chrono::FixedOffset>, &'static str> {
    Ok(chrono::DateTime::from_timestamp_millis(at)
        .ok_or("strategy_replay_clock_invalid")?
        .with_timezone(
            &chrono::FixedOffset::east_opt(19_800).ok_or("strategy_replay_clock_invalid")?,
        ))
}

fn arithmetic<T, E>(value: std::result::Result<T, E>) -> std::result::Result<T, &'static str> {
    value.map_err(|_| "strategy_replay_arithmetic_failed")
}

fn median(mut values: Vec<Amount>) -> std::result::Result<Option<Amount>, &'static str> {
    if values.is_empty() {
        return Ok(None);
    }
    values.sort();
    let mid = values.len() / 2;
    Ok(Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        arithmetic(
            arithmetic(values[mid - 1].checked_add(values[mid]))?
                .checked_div(Amount::from_integer(2)),
        )?
    }))
}

/// The hash of the code that turns strategy actions into fills: these files, the
/// contract beside them, and the Python worker runner. The paper controller runs
/// an entry only when its report names this build's hash.
pub(crate) fn adapter_sha256() -> String {
    digest(
        [
            include_str!("mod.rs"),
            include_str!("replay.rs"),
            include_str!("replay/leg.rs"),
            include_str!("replay/multi.rs"),
            include_str!("replay/prefetch.rs"),
            include_str!("replay/scan.rs"),
            include_str!("../../../../nivra-core/src/historical/event_encoding.rs"),
            include_str!("../paper_replay/archive_window.rs"),
            include_str!("selection.rs"),
            include_str!("../../../../nivra-core/src/strategy.rs"),
            include_str!("../../../../nivra-core/src/sleeve.rs"),
            include_str!("../planner/plan.rs"),
            include_str!("runner.py"),
        ]
        .concat()
        .as_bytes(),
    )
}

/// A replay that `stop` ended before the tape did. It has no report.
#[derive(Debug)]
pub(crate) struct Stopped {
    pub reason: &'static str,
    pub strategy_calls: usize,
    pub last_at_ms: Option<i64>,
}

mod leg;
mod multi;
mod prefetch;
mod scan;
mod translation;
pub(crate) use multi::{Candidate, CandidateOutcome, run_candidates};
use prefetch::Prefetch;
pub(crate) use translation::TranslationParity;

/// Journal bytes are verified and decoded at the input boundary. The archive
/// supplies the same event type directly.
pub(crate) struct EventSource<'a> {
    events: Box<dyn Iterator<Item = Result<Event>> + Send + 'a>,
    journal_sha256: Option<String>,
}

impl<'a> EventSource<'a> {
    pub(crate) fn journal(bytes: &'a [u8]) -> Self {
        let events = bytes
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| nivra_cli::strategy_actions::parse_event_line(line).map_err(Into::into));
        Self {
            events: Box::new(events),
            journal_sha256: Some(digest(bytes)),
        }
    }

    pub(crate) fn archive(events: impl Iterator<Item = Result<Event>> + Send + 'a) -> Self {
        Self {
            events: Box::new(events),
            journal_sha256: None,
        }
    }
}

/// One candidate's replay. `Err` is the reason this strategy produced no report;
/// it is returned as the failure code it names.
pub(crate) fn run(
    worker_config: &super::WorkerConfig,
    source: &[u8],
    parameters: &Parameters,
    manifest: &[u8],
    events: EventSource<'_>,
    stop: &dyn Fn() -> Option<&'static str>,
) -> Result<std::result::Result<Value, Stopped>> {
    run_with_parity(
        worker_config,
        source,
        parameters,
        manifest,
        events,
        stop,
        None,
    )
}

/// Replay `source` over the tape on a persistent strategy worker. The report is
/// deterministic for the same source, parameters, tape, engine and worker limits,
/// holds no floats, and is hashed with the canonical artifact encoding. `stop`
/// is asked before each strategy call; a reason ends the replay with no report.
pub(crate) fn run_with_parity(
    worker_config: &super::WorkerConfig,
    source: &[u8],
    parameters: &Parameters,
    manifest: &[u8],
    events: EventSource<'_>,
    stop: &dyn Fn() -> Option<&'static str>,
    parity: Option<&mut TranslationParity>,
) -> Result<std::result::Result<Value, Stopped>> {
    let mut candidates = [Candidate {
        source,
        parameters: parameters.clone(),
        parity,
    }];
    let compared = run_candidates(worker_config, &mut candidates, manifest, events, stop)?;
    if let Some(stopped) = compared.stopped {
        return Ok(Err(stopped));
    }
    match compared.outcomes.into_iter().next() {
        Some(CandidateOutcome::Report(report)) => Ok(Ok(report)),
        Some(CandidateOutcome::Failed(reason)) => Err(reason.into()),
        None => Err("strategy_replay_candidate_missing".into()),
    }
}
