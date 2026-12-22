//! The five-arena autonomous research loop. Rust keeps the arena record and
//! the clock: partitions, quotas, Explore and Validate evaluations, looks,
//! promotions and forward tests. Pi advises once (`Plan`) and tests
//! candidates (`Goal`), calling `evaluate` and `request_validation`
//! inside the turn. The record lives in `<sessions_root>/research/research.sqlite`,
//! the drafts in `<sessions_root>/research/workspace/`, both outside every book.
use super::planner::PlannerConfig;
use super::workspace::{self, WorkspaceOp, WorkspaceRoot, WorkspaceScope};
use super::{Config, Result, rollover};
use nivra_core::research::ArenaId;
use nivra_store::research_memory::{FindingQuery, NewFinding, Store};
use nivra_store::research_v3::ArenaStore;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Component, PathBuf};

pub(crate) mod arena;
pub mod cli;
pub(crate) mod coordinator;
pub(crate) mod plan;
pub(crate) mod promotion;
pub(crate) mod runner;
mod settings;
pub(crate) mod skills;
pub(crate) mod stall;

pub(crate) use coordinator::{StatusReader, Step, StepReport, step};
pub(crate) use runner::option_policy;
#[cfg(test)]
pub(crate) use settings::ArenaSettings;
pub(crate) use settings::AutoresearchSettings;

/// The one lease both entry points share.
pub(crate) const LEASE: &str = "coordinator";

/// `<sessions_root>/research`.
pub(crate) fn research_root(c: &Config) -> Result<PathBuf> {
    Ok(rollover::root(c)?.join("research"))
}

pub(crate) fn open(c: &Config) -> Result<Store> {
    Ok(Store::open(&research_root(c)?)?)
}

/// The arena protocol on its own connection to the same record.
pub(crate) fn open_arena(c: &Config) -> Result<ArenaStore> {
    Ok(ArenaStore::new(open(c)?.into_connection())?)
}

/// A read-only view of the arena record, or `None` before one exists.
pub(crate) fn read_arena(c: &Config) -> Result<Option<ArenaStore>> {
    let root = research_root(c)?;
    match std::fs::symlink_metadata(root.join("research.sqlite")) {
        Ok(_) => Ok(Some(ArenaStore::read_only(
            Store::open_read_only(&root)?.into_connection(),
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("research_store_unreadable".into()),
    }
}

/// Reset the workspace `skills/` to the approved revisions before a lane loads
/// it. Without a research record nothing was ever approved or staged, and the
/// directory is left alone.
pub(crate) fn restore_skills(c: &Config, workspace: &std::path::Path) -> Result<()> {
    let root = research_root(c)?;
    match std::fs::symlink_metadata(root.join("research.sqlite")) {
        Ok(_) => skills::materialize(workspace, &Store::open_read_only(&root)?).map(drop),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("research_skills_unreadable".into()),
    }
}

/// Every active partition's validate block: dates no ad-hoc backtest may read.
/// The read happens whether or not the loop is on, so switching it off does
/// not unseal a block. A missing record seals nothing; a record this cannot
/// read is an error, so a corrupted store closes the comparison.
pub(crate) fn sealed_windows(c: &Config) -> Result<Vec<(chrono::NaiveDate, chrono::NaiveDate)>> {
    Ok(match read_arena(c)? {
        Some(arenas) => arenas
            .sealed_ranges()?
            .into_iter()
            .map(|(_, r)| (r.from, r.to))
            .collect(),
        None => Vec::new(),
    })
}

/// Whether `from..=to` reads a sealed validate block.
pub(crate) fn sealed(c: &Config, from: chrono::NaiveDate, to: chrono::NaiveDate) -> Result<bool> {
    Ok(sealed_windows(c)?
        .into_iter()
        .any(|(a, b)| a <= to && from <= b))
}

/// Each promoted version's forward test, for briefs and the dashboard.
pub(crate) fn forward_status(c: &Config, strategy_id: Option<&str>) -> Result<Value> {
    match read_arena(c)? {
        Some(arenas) => promotion::status(&arenas, strategy_id),
        None => Ok(json!({"forward_tests":[]})),
    }
}

/// A workspace script the research lane may evaluate: a draft, a scratch
/// file or a shipped baseline.
pub(crate) fn read_script(c: &Config, cfg: &PlannerConfig, path: &str) -> Result<String> {
    let rel = workspace::normalize_rel(path)?;
    let parts: Vec<_> = rel
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    let script = match parts.as_slice() {
        ["strategies", name, "draft.luau"] => workspace::research::strategy_name_ok(name),
        ["scratch", file] => file.ends_with(".luau"),
        ["reference", "strategies", file] => file.ends_with(".luau"),
        _ => false,
    };
    if !script {
        return Err("research_source_path_invalid".into());
    }
    let settings = cfg.workspace.as_ref().ok_or("harness_workspace_disabled")?;
    let read = workspace::execute_in_root(
        &WorkspaceRoot::research(c, cfg)?,
        settings,
        WorkspaceScope::ResearchSandbox,
        WorkspaceOp::Read(path.to_owned()),
    )?;
    let text = read["text"]
        .as_str()
        .ok_or("research_source_unreadable")?
        .to_owned();
    if text.len() > 262_144
        || super::transcript::redact(&json!(text)).as_str() != Some(text.as_str())
    {
        return Err("research_source_invalid".into());
    }
    Ok(text)
}

/// The loop's settings when the owner switched it on.
pub(crate) fn enabled(cfg: &PlannerConfig) -> Option<&AutoresearchSettings> {
    cfg.autoresearch
        .as_ref()
        .filter(|settings| settings.enabled)
}

/// The IST minute the exchange closes on `day`, from the reviewed calendar. A
/// day without a session, a weekend or a holiday has no close, so nothing that
/// waits for one can wait forever on it.
pub(crate) fn close_minute(c: &Config, day: chrono::NaiveDate) -> Result<Option<u32>> {
    Ok(c.calendar_at(day)?
        .hours(nivra_core::time::ExchangeDate::parse(&day.to_string())?)?
        .map(|(_, close)| close.minute_of_day()))
}

/// When the loop's night opens, if it has not opened yet: the session's own
/// close from the calendar plus the configured delay. `trading_today` is the
/// caller's calendar fact, so a day without a session never waits.
pub(crate) fn close_delay_wait(
    c: &Config,
    cfg: &PlannerConfig,
    trading_today: bool,
    now: i64,
) -> Result<Option<i64>> {
    let Some(settings) = enabled(cfg).filter(|_| trading_today) else {
        return Ok(None);
    };
    let close = close_minute(c, nivra_core::time::ist_date(now))?;
    Ok(nivra_core::autoresearch::close_delay_until(
        close,
        settings.delay_after_close_minutes,
        now,
    ))
}

/// Which step of the loop an autonomous turn serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnKind {
    /// Approve or reject learned skill drafts. Runs on the review lane.
    SkillReview,
    /// Iterate on candidate strategies, `evaluate` on the
    /// Explore tier and spend scarce validation looks.
    Goal,
    /// Offer one Markdown guidance document for the night.
    Plan,
}

impl TurnKind {
    /// The bridged tools the turn may call: pi name, then the Rust executor.
    /// `None` is answered by the lane host itself. Steps on the research lane
    /// also have pi's own coding tools in the workspace.
    pub(crate) fn tools(self) -> &'static [(&'static str, Option<&'static str>)] {
        match self {
            Self::SkillReview => &[
                ("research_history", Some("research_history")),
                ("skill_verdict", None),
            ],
            Self::Goal => &[
                ("research_history", Some("research_history")),
                ("shadow_status", Some("shadow_status")),
                ("goal_status", Some("goal_status")),
                ("finding_record", Some("finding_record")),
                ("evaluate", Some("evaluate")),
                ("request_validation", Some("request_validation")),
                ("search", Some("web_search")),
                ("fetch", Some("web_fetch")),
            ],
            Self::Plan => &[
                ("research_history", Some("research_history")),
                ("shadow_status", Some("shadow_status")),
                ("search", Some("web_search")),
                ("fetch", Some("web_fetch")),
            ],
        }
    }
}

/// What an autonomous turn holds while it runs.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AutoGrant {
    pub generation: i64,
    pub kind: TurnKind,
    /// The research night the turn's work counts toward.
    pub night: chrono::NaiveDate,
}

fn function(name: &str, description: &str, properties: Value, required: Value) -> Value {
    json!({"type":"function","name":name,"description":description,"strict":true,"parameters":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}

fn arena_schema() -> Value {
    json!({"type":"string","enum":ArenaId::ALL.map(ArenaId::as_str)})
}

const FINDING_OBSERVATION_MAX: usize = 1200;
const FINDING_FIELD_MAX: usize = 600;

/// The arena research tools the autonomous research turns see.
pub(crate) fn tool_definitions() -> Vec<Value> {
    let id = || json!({"type":["integer","null"],"minimum":1});
    let text = |max: usize| json!({"type":"string","minLength":1,"maxLength":max});
    let source = json!({"type":"string","minLength":1,"maxLength":256,"description":"strategies/<name>/draft.luau, scratch/<name>.luau or a shipped baseline reference/strategies/<name>.luau in the research workspace."});
    vec![
        function(
            "research_history",
            "Read the arena record that persists across nights: findings and recent protocol events. Filter by arena, family or candidate. A candidate ID also returns frozen params, source identity and latest Explore score. Page findings with before_id. Read only.",
            json!({"arena":{"type":["string","null"],"enum":ArenaId::ALL.map(|a| Some(a.as_str())).into_iter().chain([None]).collect::<Vec<_>>()},
                "family":id(),"candidate_id":id(),"before_id":id(),
                "limit":{"type":["integer","null"],"minimum":1,"maximum":20}}),
            json!(["arena", "family", "candidate_id", "before_id", "limit"]),
        ),
        function(
            "goal_status",
            "Read where tonight stands: each arena's quota left, recent Explore results and peaks, the versions in forward test, closed families and tonight's budget. Read only.",
            json!({}),
            json!([]),
        ),
        function(
            "shadow_status",
            "Read the forward tests of promoted versions: sessions, forward mean, worst drawdown and state. Pass a strategy id prefix or null for all.",
            json!({"strategy_id":{"type":["string","null"],"minLength":8,"maxLength":64}}),
            json!(["strategy_id"]),
        ),
        function(
            "finding_record",
            "Record one immutable finding about a candidate or an observation: what you saw, where it holds, its limitation and the next test. Negative and inconclusive findings are as useful as positive ones. It never sets a score.",
            json!({"candidate_id":id(),
                "kind":{"type":"string","enum":["positive","negative","inconclusive","procedure"]},
                "observation":text(FINDING_OBSERVATION_MAX),
                "scope":text(FINDING_FIELD_MAX),
                "limitation":text(FINDING_FIELD_MAX),
                "next_test":text(FINDING_FIELD_MAX)}),
            json!([
                "candidate_id",
                "kind",
                "observation",
                "scope",
                "limitation",
                "next_test"
            ]),
        ),
        function(
            "evaluate",
            "Score one strategy on its arena's Explore tier and answer with the full diagnostics: the daily curve, yearly net, worst drawdown, the deflated Sharpe gate, its correlation family, the trial counts and whether a validation look may be requested. The host freezes the data, costs and spreads (normal and double); nothing is caller-chosen. Each new candidate spends one of the arena's quota tonight; an identical source and params returns the earlier result for free. cash_swing runs archive_bars daily CNC; cash_intraday runs the minute_replay proxy with MIS costs on both legs and the 15:15 square-off; options:* run the slot's option backtest.",
            json!({"arena":arena_schema(),"source_path":source,
                "params":{"type":"object","description":"The strategy's parameters as a JSON object. Pass {} when the script needs none."},
                "parent_candidate":id()}),
            json!(["arena", "source_path", "params", "parent_candidate"]),
        ),
        function(
            "request_validation",
            "Spend one scarce validation look on a candidate that passed Explore on the arena's active partition. The host runs it on held-out data you never see and answers only {passed, reason}: no P&L and no curve. A refusal (not passed Explore, look already used, family over its share, partition looks spent) costs nothing. A pass starts the version's forward test.",
            json!({"candidate_id":{"type":"integer","minimum":1}}),
            json!(["candidate_id"]),
        ),
    ]
}

/// The review lane's typed answer for one learned skill draft.
pub(crate) fn skill_verdict_definition() -> Value {
    json!({
        "name":"skill_verdict",
        "description":"Approve or reject one learned skill draft by name and digest. Approve a reproducible procedure that worked on two distinct experiments and stays inside the research tools. Reject a trading-performance claim dressed as a procedure, a draft that conflicts with recorded evidence or one that asks for tools research does not have.",
        "parameters":{"type":"object","properties":{
            "name":{"type":"string","minLength":1,"maxLength":64},
            "digest":{"type":"string","minLength":64,"maxLength":64},
            "approve":{"type":"boolean"},
            "reason":{"type":"string","minLength":1,"maxLength":crate::runtime::agent::REASON_SCHEMA_CHARS},
            "finding_ids":{"type":"array","maxItems":16,"items":{"type":"integer","minimum":1}}
        },"required":["name","digest","approve","reason","finding_ids"],"additionalProperties":false}
    })
}

/// A parsed arena research tool call.
#[derive(Clone, Debug)]
pub(crate) enum MemoryOp {
    History(HistoryArgs),
    GoalStatus,
    ShadowStatus(ShadowStatusArgs),
    Finding(FindingArgs),
    Evaluate(arena::EvaluateArgs),
    Validate(ValidateArgs),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryArgs {
    arena: Option<ArenaId>,
    family: Option<i64>,
    candidate_id: Option<i64>,
    before_id: Option<i64>,
    limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShadowStatusArgs {
    strategy_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindingArgs {
    candidate_id: Option<i64>,
    kind: String,
    observation: String,
    scope: String,
    limitation: String,
    next_test: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ValidateArgs {
    pub candidate_id: i64,
}

/// Bounded single-line or multi-line text free of credential shapes.
fn text_ok(text: &str, max: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= max
        && !text.chars().any(|ch| ch.is_control() && ch != '\n')
        && super::transcript::redact(&json!(text)).as_str() == Some(text)
}

pub(crate) fn parse_tool(name: &str, args: Value) -> Result<MemoryOp> {
    let invalid = || -> Box<dyn std::error::Error> { "research_memory_args_invalid".into() };
    let id_ok = |id: Option<i64>| id.is_none_or(|id| id >= 1);
    Ok(match name {
        "research_history" => {
            let a: HistoryArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !id_ok(a.family)
                || !id_ok(a.candidate_id)
                || !id_ok(a.before_id)
                || a.limit.is_some_and(|limit| !(1..=20).contains(&limit))
            {
                return Err(invalid());
            }
            MemoryOp::History(a)
        }
        "goal_status" => {
            if !args.as_object().is_some_and(serde_json::Map::is_empty) {
                return Err(invalid());
            }
            MemoryOp::GoalStatus
        }
        "shadow_status" => {
            let a: ShadowStatusArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.strategy_id.as_deref().is_some_and(|id| {
                id.len() < 8 || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit())
            }) {
                return Err(invalid());
            }
            MemoryOp::ShadowStatus(a)
        }
        "finding_record" => {
            let a: FindingArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !id_ok(a.candidate_id)
                || !matches!(
                    a.kind.as_str(),
                    "positive" | "negative" | "inconclusive" | "procedure"
                )
                || ![
                    (&a.observation, FINDING_OBSERVATION_MAX),
                    (&a.scope, FINDING_FIELD_MAX),
                    (&a.limitation, FINDING_FIELD_MAX),
                    (&a.next_test, FINDING_FIELD_MAX),
                ]
                .iter()
                .all(|(text, max)| text_ok(text, *max))
            {
                return Err(invalid());
            }
            MemoryOp::Finding(a)
        }
        "evaluate" => {
            let a: arena::EvaluateArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.source_path.trim().is_empty()
                || a.source_path.len() > 256
                || !serde_json::to_vec(&a.params).is_ok_and(|bytes| bytes.len() <= 65_536)
                || !id_ok(a.parent_candidate)
            {
                return Err(invalid());
            }
            MemoryOp::Evaluate(a)
        }
        "request_validation" => {
            let a: ValidateArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.candidate_id < 1 {
                return Err(invalid());
            }
            MemoryOp::Validate(a)
        }
        _ => return Err("harness_tool_not_allowed".into()),
    })
}

/// Run one arena research tool for a research turn on the production engines.
pub(crate) fn execute(
    c: &Config,
    cfg: &PlannerConfig,
    grant: Option<AutoGrant>,
    op: MemoryOp,
    now: i64,
    preempted: &dyn Fn() -> bool,
) -> Result<Value> {
    execute_with(&runner::Archive, c, cfg, grant, op, now, preempted)
}

/// [`execute`] with the engines behind `runner`, so the protocol is
/// exercised without a market archive.
pub(crate) fn execute_with(
    runner: &dyn runner::ArenaRunner,
    c: &Config,
    cfg: &PlannerConfig,
    grant: Option<AutoGrant>,
    op: MemoryOp,
    now: i64,
    preempted: &dyn Fn() -> bool,
) -> Result<Value> {
    let settings = enabled(cfg).ok_or("autoresearch_disabled")?;
    let mut store = open(c)?;
    let mut arenas = ArenaStore::new(open(c)?.into_connection())?;
    let goal = || {
        grant
            .filter(|g| g.kind == TurnKind::Goal)
            .ok_or("research_autonomous_turn_required")
    };
    let x = arena::Ctx {
        c,
        cfg,
        settings,
        runner,
        now,
        stop: preempted,
    };
    match op {
        MemoryOp::ShadowStatus(a) => promotion::status(&arenas, a.strategy_id.as_deref()),
        MemoryOp::GoalStatus => {
            let night = grant.ok_or("research_goal_unavailable")?.night;
            let mut quotas = serde_json::Map::new();
            for arena in ArenaId::ALL {
                quotas.insert(
                    arena.as_str().into(),
                    json!(arena::quota_left(&arenas, night, arena)?),
                );
            }
            let spent = store.day_spend(night)?;
            let limits = settings.day_limits();
            let peaks = coordinator::goal_peaks(runner, &arenas, night)?;
            Ok(json!({
                "night":night,
                "quota_left":quotas,
                "peaks":peaks,
                "recent_explore":plan::recent_explore(&arenas,runner)?,
                "closed_families":arena::closed_families(&arenas)?,
                "forward":promotion::status(&arenas, None)?["forward_tests"],
                "budget":{"variants_left":limits.variants.saturating_sub(spent.variants),
                    "turns_left":limits.turns.saturating_sub(spent.turns)},
                "evidence_only":true,"execution_authorized":false,
            }))
        }
        MemoryOp::History(a) => {
            let findings = store.findings(&FindingQuery {
                kind: None,
                arena: a.arena.map(ArenaId::as_str),
                family: a.family,
                candidate_id: a.candidate_id,
                before_id: a.before_id,
                limit: a.limit.unwrap_or(10),
            })?;
            let candidate = if let Some(id) = a.candidate_id {
                let c = arenas
                    .candidate(id)?
                    .filter(|c| a.arena.is_none_or(|arena| arena == c.arena))
                    .ok_or("research_candidate_unknown")?;
                let params: Value = serde_json::from_slice(&store.object(&c.params_sha256)?)?;
                let explore = arenas.latest_scored(id, nivra_core::research::Tier::Explore)?;
                Some(
                    json!({"candidate_id": id, "arena":c.arena, "parent_candidate":c.parent_id,
                    "source_path":c.source_path, "source_sha256":c.source_sha256,
                    "params":super::transcript::redact(&params),"explore":explore}),
                )
            } else {
                None
            };
            Ok(json!({
                "candidate":candidate,
                "findings":findings,
                "events":arenas.events(a.arena, 20)?,
                "next_before_id":findings.last().map(|f| f.id),
                "evidence_only":true,"execution_authorized":false,
            }))
        }
        MemoryOp::Finding(a) => {
            let candidate = match a.candidate_id {
                Some(id) => Some(arenas.candidate(id)?.ok_or("research_candidate_unknown")?),
                None => None,
            };
            let arena = candidate.as_ref().map(|c| c.arena);
            let finding = store.record_finding(&NewFinding {
                arena: arena.map(ArenaId::as_str),
                candidate_id: a.candidate_id,
                idea_id: None,
                family: candidate.as_ref().and_then(|c| c.family),
                kind: &a.kind,
                claim: &a.observation,
                scope: &a.scope,
                counterevidence: &a.limitation,
                next_test: &a.next_test,
                evidence_digest: None,
                now,
            })?;
            Ok(json!({"finding_id":finding.id}))
        }
        MemoryOp::Evaluate(a) => {
            let grant = goal()?;
            if preempted() {
                return Err("decision_preempted".into());
            }
            arena::evaluate(
                &x,
                &mut store,
                &mut arenas,
                grant.generation,
                grant.night,
                &a,
            )
        }
        MemoryOp::Validate(a) => {
            let grant = goal()?;
            arena::request_validation(
                &x,
                &mut store,
                &mut arenas,
                grant.generation,
                grant.night,
                a.candidate_id,
            )
        }
    }
}
