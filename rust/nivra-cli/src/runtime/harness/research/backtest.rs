//! The research lane's `backtest` tool. A strategy either replays a recorded
//! quote tape after costs as a background job (the current session or an
//! `archive_window` dataset), or runs over archived bars as a queued research
//! job (`archive_bars`). Both answer with a task ID that `backtest_status` and
//! `backtest_result` read. Nothing here writes the paper book.
use super::*;
use crate::runtime::strategy_library::Author;
use nivra_core::finance::Amount;
use serde::Deserialize;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
mod action_bench;
mod archive_bars;
pub(crate) mod comparison;
mod recent_archive;
mod replay_jobs;
mod strategy_replay;
pub(crate) use archive_bars::{
    ARCHIVE_BARS_DATASET_ID, Admit, Admitted, admit, bar_request, bar_worker_run, runtime_sha256,
    worker_program,
};
pub(crate) use comparison::Plan;
pub(crate) use recent_archive::{RECENT_ARCHIVE_DATASET_ID, RecentArchiveWindow};
#[cfg(test)]
pub(crate) use replay_jobs::pending;
pub(crate) use replay_jobs::{compare, comparison_evidence, comparison_result, is_replay_job};
#[cfg(test)]
pub(crate) use strategy_replay::split_report;
pub(crate) use strategy_replay::{ReplayGate, strategy_backtest};

fn deserialize_params<'de, D>(deserializer: D) -> std::result::Result<Value, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // The strict tool schema carries params as a JSON-object string.
    let text = String::deserialize(deserializer)?;
    let value: Value = serde_json::from_str(&text).map_err(serde::de::Error::custom)?;
    if value.is_object() {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            "backtest params must be a JSON object string",
        ))
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BacktestArgs {
    pub task_key: String,
    /// The `strategies/<name>/` folder this backtest belongs to; null uses
    /// the task key.
    #[serde(default)]
    pub strategy: Option<String>,
    pub hypothesis: String,
    pub source: String,
    #[serde(deserialize_with = "deserialize_params")]
    pub params: Value,
    pub dataset_id: String,
    pub training_from_ms: i64,
    pub training_to_ms: i64,
    pub selection_from_ms: i64,
    pub selection_to_ms: i64,
    #[serde(default)]
    pub archive_daily_window: Option<crate::runtime::paper_replay::DailyWindow>,
    #[serde(default)]
    pub as_of_receipt_id: Option<i64>,
    #[serde(default)]
    pub archive_bars: Option<Box<nivra_store::market_archive::BarWindow>>,
}

fn not_dispatched(reason: &str) -> Value {
    json!({"status":"not_dispatched","reason":reason})
}

/// `strategy_compare`: the arguments a diagnostic comparison accepts. The
/// caller may narrow the window; it cannot choose the roster, the incumbent,
/// the capital, the costs or the policy, and it cannot reach a date
/// qualification sealed.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ComparisonArgs {
    #[serde(default)]
    pub from_ms: Option<i64>,
    #[serde(default)]
    pub to_ms: Option<i64>,
}

/// Start a diagnostic comparison of the running cash strategy against the
/// alternatives the book could run, over the session's own tape. The freezes
/// happen here, before the job queues: roster, incumbent, capital, costs,
/// sizing, exit policy and worker come from the host, never from the caller.
/// The answer is a task ID; `strategy_comparison` reads the batch.
pub(crate) fn comparison_submit(
    c: &Config,
    cfg: &PlannerConfig,
    lane: crate::runtime::agent::Lane,
    parent_turn_id: &str,
    args: ComparisonArgs,
    now: i64,
) -> Result<Value> {
    let settings = cfg
        .research_tools
        .as_ref()
        .ok_or("harness_analysis_disabled")?;
    settings.validate()?;
    let compute = settings
        .candidate_compute
        .as_ref()
        .filter(|compute| compute.enabled)
        .ok_or("candidate_compute_disabled")?;
    let strategy = compute
        .strategy
        .as_ref()
        .filter(|strategy| strategy.enabled)
        .ok_or("candidate_strategy_disabled")?;
    strategy.validate()?;
    if now < 0 || parent_turn_id.trim().is_empty() || parent_turn_id.len() > 256 {
        return Err("candidate_task_args_invalid".into());
    }
    if [args.from_ms, args.to_ms]
        .into_iter()
        .flatten()
        .any(|at| at < 0 || nivra_core::time::ist_date_opt(at).is_none())
        || args
            .from_ms
            .zip(args.to_ms)
            .is_some_and(|(from, to)| from > to)
    {
        return Err("comparison_window_invalid".into());
    }
    // The book's rows and clock are frozen before the job queues, so a receipt
    // or a backfill written while it waits cannot change what it compares.
    let data = comparison::Data::freeze(c, now);
    let mut plan = comparison::roster(c, cfg, data)?;
    plan.from_ms = args.from_ms;
    plan.to_ms = args.to_ms;
    let author = Author {
        lane: lane.as_str().to_owned(),
        model: None,
        model_revision: None,
        turn_id: Some(parent_turn_id.to_owned()),
        session: Some(c.session),
    };
    compare(c, cfg, strategy, plan, author, now)
}

/// The archive manifest's `previous_session`. A missing calendar gives
/// `None`; the replay only uses the session window.
fn previous_trading_session(c: &Config) -> Option<chrono::NaiveDate> {
    let mut day = c.session.pred_opt()?;
    for _ in 0..10 {
        match c.is_trading_day(day) {
            Ok(true) => return Some(day),
            Ok(false) => day = day.pred_opt()?,
            Err(_) => return None,
        }
    }
    None
}

fn text_ok(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.len() <= max
        && !text.chars().any(char::is_control)
        && super::super::super::transcript::redact(&json!(text)).as_str() == Some(text)
}

pub(crate) fn backtest_submit(
    c: &Config,
    cfg: &PlannerConfig,
    lane: crate::runtime::agent::Lane,
    model_id: &str,
    parent_turn_id: &str,
    args: BacktestArgs,
    now: i64,
) -> Result<Value> {
    let settings = cfg
        .research_tools
        .as_ref()
        .ok_or("harness_analysis_disabled")?;
    settings.validate()?;
    let backtest = settings
        .candidate_compute
        .as_ref()
        .filter(|backtest| backtest.enabled)
        .ok_or("candidate_compute_disabled")?;
    if settings.admission_limits.is_none() {
        return Ok(not_dispatched("research_compute_policy_required"));
    }
    if now < 0
        || model_id.trim().is_empty()
        || model_id.len() > 128
        || parent_turn_id.trim().is_empty()
        || parent_turn_id.len() > 256
    {
        return Err("candidate_task_args_invalid".into());
    }
    if args.task_key.is_empty()
        || args.task_key.len() > 48
        || !args
            .task_key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Ok(not_dispatched("candidate_task_key_invalid"));
    }
    if !text_ok(&args.hypothesis, 1024) {
        return Ok(not_dispatched("candidate_hypothesis_invalid"));
    }
    if args.source.is_empty()
        || args.source.len() > backtest.max_source_bytes as usize
        || args
            .source
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t' | '\r'))
        || super::super::super::transcript::redact(&json!(args.source)).as_str()
            != Some(args.source.as_str())
    {
        return Ok(not_dispatched("candidate_source_invalid"));
    }
    if super::super::super::transcript::redact(&args.params) != args.params
        || serde_json::to_vec(&args.params)?.len() > backtest.max_params_bytes as usize
    {
        return Ok(not_dispatched("candidate_params_invalid"));
    }
    let windows = jobs::BacktestWindows {
        training_from_ms: args.training_from_ms,
        training_to_ms: args.training_to_ms,
        selection_from_ms: args.selection_from_ms,
        selection_to_ms: args.selection_to_ms,
    };
    if !windows.validate() {
        return Ok(not_dispatched("candidate_windows_invalid"));
    }
    if !backtest.strategy.as_ref().is_some_and(|s| s.enabled) {
        return Ok(not_dispatched("candidate_strategy_disabled"));
    }
    let dataset = backtest
        .datasets
        .iter()
        .find(|dataset| dataset.dataset_id == args.dataset_id);
    let bar_window = match (args.archive_bars.as_deref(), dataset.map(|d| &d.kind)) {
        (Some(window), _) if args.dataset_id == ARCHIVE_BARS_DATASET_ID => Some(window),
        (Some(_), _) => return Ok(not_dispatched("candidate_archive_bars_dataset_conflict")),
        (None, Some(CandidateDatasetKind::ArchiveBars(window))) => Some(window),
        _ => None,
    };
    if let Some(window) = &bar_window
        && crate::runtime::autoresearch::enabled(cfg).is_some()
        && crate::runtime::autoresearch::open(c)?.holdout_overlaps(window.from, window.to)?
    {
        return Ok(not_dispatched("research_holdout_sealed"));
    }
    match bar_window {
        Some(window) => archive_bars::enqueue(
            c,
            cfg,
            settings,
            backtest,
            model_id,
            parent_turn_id,
            &args,
            windows,
            window.clone(),
            now,
        ),
        None => replay_jobs::start(
            c,
            cfg,
            backtest,
            crate::runtime::strategy_library::Author {
                lane: lane.as_str().to_owned(),
                model: Some(model_id.to_owned()),
                model_revision: Some(0),
                turn_id: Some(parent_turn_id.to_owned()),
                session: Some(c.session),
            },
            &args,
            args.strategy
                .clone()
                .unwrap_or_else(|| args.task_key.clone()),
            now,
        ),
    }
}

/// A bar job's queue row.
fn bar_job(
    c: &Config,
    cfg: &PlannerConfig,
    task_id: &str,
    revision: u32,
) -> Result<(Connection, jobs::TaskRecord)> {
    archive_bars::load(c, cfg, task_id, revision)?
        .ok_or_else(|| "candidate_task_unavailable".into())
}

pub(crate) fn backtest_status(
    c: &Config,
    cfg: &PlannerConfig,
    task_id: &str,
    revision: u32,
) -> Result<Value> {
    if is_replay_job(task_id) {
        return replay_jobs::status(c, task_id);
    }
    Ok(archive_bars::status(&bar_job(c, cfg, task_id, revision)?.1))
}

pub(crate) fn backtest_result(
    c: &Config,
    cfg: &PlannerConfig,
    task_id: &str,
    revision: u32,
) -> Result<Value> {
    if is_replay_job(task_id) {
        return replay_jobs::result(c, task_id);
    }
    let (mut db, record) = bar_job(c, cfg, task_id, revision)?;
    archive_bars::result(&mut db, &record)
}

pub(crate) fn backtest_cancel(
    c: &Config,
    cfg: &PlannerConfig,
    task_id: &str,
    revision: u32,
    now: i64,
) -> Result<Value> {
    if is_replay_job(task_id) {
        return Ok(not_dispatched("strategy_replay_cancel_unsupported"));
    }
    let (mut db, _) = bar_job(c, cfg, task_id, revision)?;
    let record = jobs::cancel_scoped(&mut db, task_id, revision, revision, now)
        .map_err(|_| "research_task_cancel_refused")?;
    Ok(archive_bars::status(&record))
}
