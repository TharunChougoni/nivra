//! The book's own decision journal, read back for the agent lanes.
//!
//! The book already records every choice the runtime made: the planner's event
//! and attempt logs for F&O plans, the executor's `strategy_actions` lines for
//! strategy runs, and the library control log for each `strategy_select`.
//! This module folds them into bounded typed records for one session, with the
//! book's own after-cost attribution per decision id. It writes nothing, opens
//! no source and never invents a fill, a mark or a session.
use super::*;
use crate::runtime::strategy_library::{LaneSelection, Library};
use nivra_core::execution::Portfolio;
use nivra_core::finance::Amount;
use nivra_core::sleeve::session_decision_pnl;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Decisions one read keeps, newest first.
const MAX_DECISIONS: usize = 32;
/// Strategy results one read keeps.
const MAX_STRATEGIES: usize = 20;
/// Executor journal lines one read folds: a full session of scans, bounded.
const MAX_RUN_ROWS: usize = 1_000;
/// The after-cost rule every figure follows.
const ACCOUNTING: &str = "net P&L after fees and slippage, marked for open lots, FIFO attributed to the decision that opened each entry since this session opened";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DecisionKind {
    /// The desk lane chose which strategy runs, or stood it down.
    StrategySelect,
    /// A paper plan a model submitted.
    Plan,
}

/// One choice a lane recorded, with what the book did with it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct RecordedDecision {
    pub kind: DecisionKind,
    /// The sleeve a strategy choice was for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sleeve: Option<nivra_core::book::SleeveId>,
    pub at_ms: i64,
    /// The plan's decision id, a strategy id, a fallback run id, or `none` for
    /// a stand-down.
    pub decision_id: String,
    /// The outcome of the record: `planned` or `failed` for a plan, the run
    /// basis (`accepted`, `fallback`) or `stood_down` for a choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    /// What triggered it, or the lane's own words for a choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Executor action outcomes for the strategy this decision chose or ran.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub outcomes: BTreeMap<String, u64>,
    /// Fills the book attributed to this decision.
    pub fills: u64,
    /// Session net after costs for the entries this decision opened.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_pnl_after_costs: Option<String>,
}

/// What one strategy did in this session, after costs. Kept in the book so a
/// switch of strategy, a restart or a disabled library entry does not reset
/// the desk lane's rotation evidence mid-session.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct StrategySessionResult {
    pub strategy_id: String,
    /// When the desk lane last chose it this session, and why.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_reason: Option<String>,
    /// Executor action outcomes this session, by code.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub outcomes: BTreeMap<String, u64>,
    /// Executor evaluations the book journaled this session.
    pub evaluations: u64,
    pub applied_actions: u64,
    pub refused_actions: u64,
    /// Fills the book attributed to this strategy this session.
    pub fills: u64,
    /// Session net after costs. Absent until it opened a lot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_pnl_after_costs: Option<String>,
    /// It was chosen, evaluated or filled this session.
    pub ran: bool,
    /// It opened inventory and its session net after costs is negative.
    pub lost_this_session: bool,
}

/// One session's decision journal.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Journal {
    pub session: String,
    pub session_open_ms: i64,
    pub decisions: Vec<RecordedDecision>,
    pub strategies: Vec<StrategySessionResult>,
    /// A source that could not be read, as a failure code. The rest of the
    /// journal still answers.
    pub unavailable_reason: Option<String>,
}

impl StrategySessionResult {
    fn new(strategy_id: &str) -> Self {
        Self {
            strategy_id: strategy_id.to_owned(),
            selected_at_ms: None,
            selected_reason: None,
            outcomes: BTreeMap::new(),
            evaluations: 0,
            applied_actions: 0,
            refused_actions: 0,
            fills: 0,
            net_pnl_after_costs: None,
            ran: false,
            lost_this_session: false,
        }
    }
}

impl Journal {
    pub(crate) fn to_json(&self, now: i64) -> Value {
        json!({
            "session": self.session,
            "session_open_ms": self.session_open_ms,
            "now_ms": now,
            "accounting": ACCOUNTING,
            "unavailable_reason": self.unavailable_reason,
            "decisions": self.decisions,
            "strategies": self.strategies,
        })
    }
}

/// The bundle key every lane's `decisions` tool reads.
///
/// This is evidence for a model, never an execution guard: an unreadable
/// journal answers with its failure code instead of blocking the turn.
pub(crate) fn history(db: &Connection, c: &Config, p: &Portfolio, now: i64) -> Result<Value> {
    Ok(match read(db, c, p, None, now) {
        Ok(journal) => journal.to_json(now),
        Err(error) => json!({
            "session": c.session.to_string(),
            "session_open_ms": Value::Null,
            "now_ms": now,
            "accounting": ACCOUNTING,
            "unavailable_reason": failure_code(error.as_ref()),
            "decisions": [],
            "strategies": [],
        }),
    })
}

/// Per-strategy session results for the desk brief. `active` is what the
/// executor runs now, so a strategy that has not acted yet still appears.
pub(crate) fn strategy_results(
    db: &Connection,
    c: &Config,
    p: &Portfolio,
    active: Option<&str>,
    now: i64,
) -> Result<Vec<StrategySessionResult>> {
    Ok(read(db, c, p, active, now)?.strategies)
}

/// The session's first minute in epoch milliseconds. A book whose session
/// cannot be placed is a refusal, never an invented window.
pub(crate) fn session_open_ms(c: &Config) -> Option<i64> {
    chrono::NaiveTime::from_num_seconds_from_midnight_opt(
        c.execution.session_start_minute.checked_mul(60)?,
        0,
    )
    .and_then(|time| {
        c.session
            .and_time(time)
            .and_local_timezone(nivra_core::time::ist_offset())
            .single()
    })
    .map(|stamp| stamp.timestamp_millis())
}

pub(crate) fn read(
    db: &Connection,
    c: &Config,
    p: &Portfolio,
    active: Option<&str>,
    now: i64,
) -> Result<Journal> {
    let open = session_open_ms(c).ok_or("decision_journal_session_unavailable")?;
    let day_start = nivra_core::time::ist_midnight_ms(c.session);
    let (selections, unavailable_reason) = match selections(c, day_start) {
        Ok(selections) => (selections, None),
        Err(error) => (Vec::new(), Some(failure_code(error.as_ref()))),
    };
    let runs = run_activity(db, day_start, now)?;
    let fills = fill_counts(p, open, now);
    let mut decisions = plan_decisions(db, open, now, p, &fills)?;
    for selection in &selections {
        decisions.push(selection_record(selection, p, open, &fills)?);
    }
    // Newest first, and stable when two records share a millisecond.
    decisions.sort_by(|a, b| {
        b.at_ms
            .cmp(&a.at_ms)
            .then_with(|| b.decision_id.cmp(&a.decision_id))
    });
    decisions.truncate(MAX_DECISIONS);
    let strategies = strategy_activity(p, open, &selections, &runs, &fills, active)?;
    Ok(Journal {
        session: c.session.to_string(),
        session_open_ms: open,
        decisions,
        strategies,
        unavailable_reason,
    })
}

fn table(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |row| row.get(0),
    )?)
}

/// The desk lane's recorded choices since the session opened, oldest first.
fn selections(c: &Config, open: i64) -> Result<Vec<LaneSelection>> {
    let root = crate::runtime::strategy_library::root(c)?;
    Library::at(root).lane_selections_since(open, MAX_DECISIONS)
}

/// Fills the book attributed to each decision id inside the session window.
fn fill_counts(p: &Portfolio, open: i64, now: i64) -> BTreeMap<String, u64> {
    let mut counts = BTreeMap::new();
    for fill in p
        .fills
        .iter()
        .filter(|fill| (open..=now).contains(&fill.at))
    {
        if let Some(id) = fill.decision_id.as_deref() {
            *counts.entry(id.to_owned()).or_default() += 1;
        }
    }
    counts
}

fn net_pnl(p: &Portfolio, open: i64, decision_id: &str) -> Result<Option<String>> {
    Ok(session_decision_pnl(p, open, decision_id)?.map(|pnl| pnl.to_string()))
}

fn selection_record(
    selection: &LaneSelection,
    p: &Portfolio,
    open: i64,
    fills: &BTreeMap<String, u64>,
) -> Result<RecordedDecision> {
    let id = selection.strategy_id.clone();
    let (decision_id, basis) = match id.as_deref() {
        Some(id) => (
            id.to_owned(),
            Some(
                if crate::runtime::strategy_library::choice::is_fallback(id) {
                    "fallback"
                } else {
                    "accepted"
                },
            ),
        ),
        None => ("none".to_owned(), Some("stood_down")),
    };
    Ok(RecordedDecision {
        kind: DecisionKind::StrategySelect,
        sleeve: Some(selection.sleeve),
        at_ms: selection.at_ms,
        fills: id
            .as_deref()
            .and_then(|id| fills.get(id).copied())
            .unwrap_or(0),
        net_pnl_after_costs: match id.as_deref() {
            Some(id) => net_pnl(p, open, id)?,
            None => None,
        },
        decision_id,
        basis: basis.map(str::to_owned),
        reason: Some(selection.reason.clone()),
        outcomes: BTreeMap::new(),
    })
}

/// Plan attempts settled this session, newest first.
fn plan_decisions(
    db: &Connection,
    open: i64,
    now: i64,
    p: &Portfolio,
    fills: &BTreeMap<String, u64>,
) -> Result<Vec<RecordedDecision>> {
    if !table(db, "planner_attempt_log")? || !table(db, "planner_event_log")? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT event.at,event.body,attempt.id,attempt.state,attempt.result
         FROM planner_attempt_log attempt JOIN planner_event_log event ON event.id=attempt.event_id
         WHERE event.at>=?1 AND event.at<=?2
         ORDER BY event.at DESC,attempt.rowid DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(rusqlite::params![open, now, MAX_DECISIONS as i64], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (at, trigger, attempt, state, result) = row?;
        let trigger: Value = serde_json::from_str(&trigger)?;
        let result: Value = result
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or(Value::Null);
        let id = result["decision_id"]
            .as_str()
            .unwrap_or(attempt.as_str())
            .to_owned();
        out.push(RecordedDecision {
            kind: DecisionKind::Plan,
            sleeve: None,
            at_ms: at,
            fills: fills.get(&id).copied().unwrap_or(0),
            net_pnl_after_costs: net_pnl(p, open, &id)?,
            decision_id: id,
            basis: Some(state),
            reason: trigger["triggered_by"]["reason"]
                .as_str()
                .map(str::to_owned),
            outcomes: BTreeMap::new(),
        });
    }
    Ok(out)
}

struct RunActivity {
    evaluations: u64,
    applied: u64,
    refused: u64,
    outcomes: BTreeMap<String, u64>,
    first_at: i64,
}

/// What each strategy's executor lines recorded this session.
fn run_activity(db: &Connection, open: i64, now: i64) -> Result<BTreeMap<String, RunActivity>> {
    if !table(db, "ticks")? {
        return Ok(BTreeMap::new());
    }
    let mut statement = db.prepare(
        "SELECT at,body FROM ticks WHERE event='strategy_actions' AND at>=?1 AND at<=?2
         ORDER BY id DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(rusqlite::params![open, now, MAX_RUN_ROWS as i64], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out: BTreeMap<String, RunActivity> = BTreeMap::new();
    for row in rows {
        let (at, body) = row?;
        let body: Value = serde_json::from_str(&body)?;
        let Some(id) = body["strategy_id"].as_str() else {
            continue;
        };
        let entry = out.entry(id.to_owned()).or_insert_with(|| RunActivity {
            evaluations: 0,
            applied: 0,
            refused: 0,
            outcomes: BTreeMap::new(),
            first_at: at,
        });
        entry.evaluations += 1;
        entry.first_at = entry.first_at.min(at);
        for outcome in body["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            *entry.outcomes.entry(outcome.to_owned()).or_default() += 1;
            if matches!(outcome, "filled" | "exit_revised") {
                entry.applied += 1;
            } else {
                entry.refused += 1;
            }
        }
    }
    // Fold per-strategy evaluation counts (including `no_actions` calls) so
    // quiet active strategies report real evaluations instead of `0`.
    if table(db, "strategy_call_counts")? {
        let mut stmt = db.prepare(
            "SELECT strategy_id, calls, first_at FROM strategy_call_counts WHERE last_at >= ?1 AND first_at <= ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![open, now], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (id, calls, first_at) = row?;
            let calls = u64::try_from(calls).unwrap_or(0);
            if calls == 0 {
                continue;
            }
            let entry = out.entry(id).or_insert_with(|| RunActivity {
                evaluations: 0,
                applied: 0,
                refused: 0,
                outcomes: BTreeMap::new(),
                first_at,
            });
            entry.evaluations = entry.evaluations.max(calls);
            entry.first_at = entry.first_at.min(first_at);
        }
    } else {
        for tbl in ["strategy_call_timing", "option_strategy_call_timing"] {
            if !table(db, tbl)? {
                continue;
            }
            let sql = format!("SELECT body FROM {tbl}");
            let mut stmt = db.prepare(&sql)?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            let mut counts: BTreeMap<String, (u64, i64)> = BTreeMap::new();
            for row in rows {
                let body: Value = match serde_json::from_str(&row?) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                let (Some(id), Some(at)) = (
                    body["strategy_id"].as_str(),
                    body["observed_at_ms"].as_i64(),
                ) else {
                    continue;
                };
                if at < open || at > now {
                    continue;
                }
                let e = counts.entry(id.to_owned()).or_insert((0, at));
                e.0 += 1;
                e.1 = e.1.min(at);
            }
            for (id, (calls, first_at)) in counts {
                let entry = out.entry(id).or_insert_with(|| RunActivity {
                    evaluations: 0,
                    applied: 0,
                    refused: 0,
                    outcomes: BTreeMap::new(),
                    first_at,
                });
                entry.evaluations = entry.evaluations.max(calls);
                entry.first_at = entry.first_at.min(first_at);
            }
        }
    }
    Ok(out)
}

fn strategy_activity(
    p: &Portfolio,
    open: i64,
    selections: &[LaneSelection],
    runs: &BTreeMap<String, RunActivity>,
    fills: &BTreeMap<String, u64>,
    active: Option<&str>,
) -> Result<Vec<StrategySessionResult>> {
    use crate::runtime::strategy_library::choice::is_strategy_run;
    let mut order: Vec<(i64, String)> = Vec::new();
    let mut rows: BTreeMap<String, StrategySessionResult> = BTreeMap::new();
    fn include(
        order: &mut Vec<(i64, String)>,
        rows: &mut BTreeMap<String, StrategySessionResult>,
        id: &str,
        first_at: i64,
    ) {
        if !rows.contains_key(id) {
            order.push((first_at, id.to_owned()));
            rows.insert(id.to_owned(), StrategySessionResult::new(id));
        }
    }
    // Oldest first, so the latest choice of a strategy keeps its reason.
    for selection in selections {
        let Some(id) = selection
            .strategy_id
            .as_deref()
            .filter(|id| is_strategy_run(id))
        else {
            continue;
        };
        include(&mut order, &mut rows, id, selection.at_ms);
        let entry = rows
            .get_mut(id)
            .ok_or("decision_journal_strategy_missing")?;
        entry.selected_at_ms = Some(selection.at_ms);
        entry.selected_reason = Some(selection.reason.clone());
    }
    for (id, activity) in runs.iter().filter(|(id, _)| is_strategy_run(id)) {
        include(&mut order, &mut rows, id, activity.first_at);
        let entry = rows
            .get_mut(id)
            .ok_or("decision_journal_strategy_missing")?;
        entry.evaluations = activity.evaluations;
        entry.applied_actions = activity.applied;
        entry.refused_actions = activity.refused;
        entry.outcomes = activity.outcomes.clone();
    }
    for (id, count) in fills.iter().filter(|(id, _)| is_strategy_run(id)) {
        include(&mut order, &mut rows, id, open);
        let entry = rows
            .get_mut(id)
            .ok_or("decision_journal_strategy_missing")?;
        entry.fills = *count;
    }
    if let Some(id) = active.filter(|id| is_strategy_run(id)) {
        include(&mut order, &mut rows, id, open);
    }
    for (_, id) in &order {
        let entry = rows
            .get_mut(id)
            .ok_or("decision_journal_strategy_missing")?;
        let pnl = session_decision_pnl(p, open, id)?;
        entry.net_pnl_after_costs = pnl.map(|pnl| pnl.to_string());
        entry.ran = entry.selected_at_ms.is_some() || entry.evaluations > 0 || entry.fills > 0;
        entry.lost_this_session = pnl.is_some_and(|pnl| pnl < Amount::ZERO);
    }
    // Chronological, then by id, keeping the newest bound.
    order.sort();
    let skip = order.len().saturating_sub(MAX_STRATEGIES);
    order
        .into_iter()
        .skip(skip)
        .map(|(_, id)| {
            rows.remove(&id)
                .ok_or_else(|| Fail::from("decision_journal_strategy_missing").into())
        })
        .collect()
}
