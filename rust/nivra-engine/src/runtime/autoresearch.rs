//! The five-arena autonomous research loop. Rust keeps the arena record and
//! the clock: partitions, quotas, Explore and Validate evaluations, looks,
//! promotions and forward tests. Pi plans the night (`Plan`) and works
//! through its ideas (`Goal`), calling `evaluate` and `request_validation`
//! inside the turn. The record lives in `<sessions_root>/research/research.sqlite`,
//! the drafts in `<sessions_root>/research/workspace/`, both outside every book.
use super::planner::PlannerConfig;
use super::workspace::{self, WorkspaceOp, WorkspaceRoot, WorkspaceScope};
use super::{Config, Result, rollover};
use nivra_core::research::{ArenaId, ResearchMove};
use nivra_store::research_memory::{FindingQuery, NewFinding, Store};
use nivra_store::research_v3::{ArenaIdea, ArenaStore, IdeaStatus};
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
    /// Work through the night's arena ideas: implement, `evaluate` on the
    /// Explore tier and spend scarce validation looks.
    Goal,
    /// Read every arena's status card and answer with a structured JSON plan
    /// within tonight's quotas. Runs once per night and on a re-plan.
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
                ("idea_record", Some("idea_record")),
                ("idea_update", Some("idea_update")),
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

/// The arena research tools the autonomous research turns see.
pub(crate) fn tool_definitions() -> Vec<Value> {
    let id = || json!({"type":["integer","null"],"minimum":1});
    let text = |max: u32| json!({"type":"string","minLength":1,"maxLength":max});
    let source = json!({"type":"string","minLength":1,"maxLength":256,"description":"strategies/<name>/draft.luau, scratch/<name>.luau or a shipped baseline reference/strategies/<name>.luau in the research workspace."});
    vec![
        function(
            "research_history",
            "Read the arena record that persists across nights: findings (negative ones included), recent protocol events, and the arena's ideas with their status. Filter by arena, family or candidate; page findings with before_id. Read only.",
            json!({"arena":{"type":["string","null"],"enum":ArenaId::ALL.map(|a| Some(a.as_str())).into_iter().chain([None]).collect::<Vec<_>>()},
                "family":id(),"candidate_id":id(),"before_id":id(),
                "limit":{"type":["integer","null"],"minimum":1,"maximum":20}}),
            json!(["arena", "family", "candidate_id", "before_id", "limit"]),
        ),
        function(
            "goal_status",
            "Read where tonight stands: each arena's quota left, the live idea queue, the versions in forward test, closed families and tonight's budget. Read only.",
            json!({}),
            json!([]),
        ),
        function(
            "idea_update",
            "Report where one arena idea stands: promising (worth more variants), exhausted (tested and plateaued or falsified), blocked (cannot be tested with these tools or data) or open, with a short note.",
            json!({"idea_id":{"type":"integer","minimum":1},
                "status":{"type":"string","enum":["open","promising","exhausted","blocked"]},
                "note":text(600)}),
            json!(["idea_id", "status", "note"]),
        ),
        function(
            "shadow_status",
            "Read the forward tests of promoted versions: sessions, forward mean against the validated expectation, worst drawdown and state. Pass a strategy id prefix or null for all.",
            json!({"strategy_id":{"type":["string","null"],"minLength":8,"maxLength":64}}),
            json!(["strategy_id"]),
        ),
        function(
            "idea_record",
            "Queue one more falsifiable idea for an arena tonight, beside the planner's: the move, the hypothesis, what would falsify it, an optional family hint and parent candidate. Returns the idea id to pass to evaluate.",
            json!({"arena":arena_schema(),
                "move":{"type":"string","enum":["new_family","mutate_parent","repair_failure","revalidate"]},
                "hypothesis":text(1000),"falsifier":text(500),
                "family_hint":{"type":["string","null"],"maxLength":32},
                "parent_candidate":id(),
                "idea_path":{"type":["string","null"],"maxLength":256}}),
            json!([
                "arena",
                "move",
                "hypothesis",
                "falsifier",
                "family_hint",
                "parent_candidate",
                "idea_path"
            ]),
        ),
        function(
            "finding_record",
            "Record one immutable finding about a candidate, an idea or an observation: what you saw, where it holds, its limitation and the next test. Negative and inconclusive findings are as useful as positive ones. It never sets a score.",
            json!({"candidate_id":id(),"idea_id":id(),
                "kind":{"type":"string","enum":["positive","negative","inconclusive","procedure"]},
                "observation":text(600),"scope":text(300),"limitation":text(300),"next_test":text(300)}),
            json!([
                "candidate_id",
                "idea_id",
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
                "params":{"type":"string","minLength":2,"maxLength":65536,"description":"A JSON object encoded as a string."},
                "parent_candidate":id(),"idea_id":id()}),
            json!([
                "arena",
                "source_path",
                "params",
                "parent_candidate",
                "idea_id"
            ]),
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
    IdeaUpdate(IdeaUpdateArgs),
    ShadowStatus(ShadowStatusArgs),
    Idea(IdeaArgs),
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
pub(crate) struct IdeaUpdateArgs {
    idea_id: i64,
    status: IdeaStatus,
    note: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShadowStatusArgs {
    strategy_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdeaArgs {
    arena: ArenaId,
    #[serde(rename = "move")]
    move_kind: ResearchMove,
    hypothesis: String,
    falsifier: String,
    family_hint: Option<String>,
    parent_candidate: Option<i64>,
    idea_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindingArgs {
    candidate_id: Option<i64>,
    idea_id: Option<i64>,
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
            if !id_ok(a.family.map(i64::abs)) || !id_ok(a.candidate_id) || !id_ok(a.before_id) {
                return Err(invalid());
            }
            MemoryOp::History(a)
        }
        "goal_status" => {
            let _: serde_json::Map<String, Value> =
                serde_json::from_value(args).map_err(|_| invalid())?;
            MemoryOp::GoalStatus
        }
        "idea_update" => {
            let a: IdeaUpdateArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.idea_id < 1 || a.status == IdeaStatus::Testing || !text_ok(&a.note, 600) {
                return Err(invalid());
            }
            MemoryOp::IdeaUpdate(a)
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
        "idea_record" => {
            let a: IdeaArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !text_ok(&a.hypothesis, 1000)
                || !text_ok(&a.falsifier, 500)
                || a.family_hint
                    .as_deref()
                    .is_some_and(|f| !nivra_core::autoresearch::slug_ok(f, 32))
                || !id_ok(a.parent_candidate)
                || a.idea_path
                    .as_deref()
                    .is_some_and(|p| !p.starts_with("ideas/") || p.contains("..") || p.len() > 256)
            {
                return Err(invalid());
            }
            MemoryOp::Idea(a)
        }
        "finding_record" => {
            let a: FindingArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !id_ok(a.candidate_id)
                || !id_ok(a.idea_id)
                || !matches!(
                    a.kind.as_str(),
                    "positive" | "negative" | "inconclusive" | "procedure"
                )
                || ![
                    (&a.observation, 600),
                    (&a.scope, 300),
                    (&a.limitation, 300),
                    (&a.next_test, 300),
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
                || a.params.len() > 65_536
                || !id_ok(a.parent_candidate)
                || !id_ok(a.idea_id)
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
            let spent = store.day_spend(nivra_core::time::ist_date(now))?;
            let limits = settings.day_limits();
            let peaks = coordinator::goal_peaks(&arenas, night)?;
            Ok(json!({
                "night":night,
                "quota_left":quotas,
                "peaks":peaks,
                "ideas":plan::queue(&arenas, night)?,
                "closed_families":arena::closed_families(&arenas)?,
                "forward":promotion::status(&arenas, None)?["forward_tests"],
                "budget":{"variants_left":limits.variants.saturating_sub(spent.variants),
                    "turns_left":limits.turns.saturating_sub(spent.turns)},
                "evidence_only":true,"execution_authorized":false,
            }))
        }
        MemoryOp::IdeaUpdate(a) => {
            arenas.idea(a.idea_id)?.ok_or("research_idea_unknown")?;
            arenas.update_idea(a.idea_id, a.status, Some(&a.note), now)?;
            Ok(json!({"idea_id":a.idea_id,"status":a.status,"recorded":true}))
        }
        MemoryOp::History(a) => {
            let findings = store.findings(&FindingQuery {
                arena: a.arena.map(ArenaId::as_str),
                family: a.family,
                candidate_id: a.candidate_id,
                before_id: a.before_id,
                limit: a.limit.unwrap_or(10).min(20),
            })?;
            let ideas: Vec<Value> = arenas
                .ideas(
                    a.arena,
                    &[
                        IdeaStatus::Open,
                        IdeaStatus::Testing,
                        IdeaStatus::Promising,
                        IdeaStatus::Exhausted,
                        IdeaStatus::Blocked,
                    ],
                )?
                .into_iter()
                .rev()
                .take(20)
                .map(|(id, i)| {
                    json!({"idea_id":id,"arena":i.arena,"move":i.move_kind,
                    "hypothesis":i.hypothesis,"status":i.status,"note":i.note,"night":i.night_id})
                })
                .collect();
            Ok(json!({
                "findings":findings,
                "ideas":ideas,
                "events":arenas.events(a.arena, 20)?,
                "next_before_id":findings.last().map(|f| f.id),
                "evidence_only":true,"execution_authorized":false,
            }))
        }
        MemoryOp::Idea(a) => {
            let grant = goal()?;
            if !settings.arena(a.arena).enabled {
                return Err("arena_disabled".into());
            }
            if let Some(parent) = a.parent_candidate
                && arenas.candidate(parent)?.is_none_or(|c| c.arena != a.arena)
            {
                return Err("research_parent_unavailable".into());
            }
            let id = arenas.create_idea(&ArenaIdea {
                night_id: Some(grant.night),
                arena: a.arena,
                path: a.idea_path,
                family_hint: a.family_hint,
                move_kind: a.move_kind,
                hypothesis: a.hypothesis,
                falsifier: a.falsifier,
                parent_candidate: a.parent_candidate,
                grid: None,
                max_variants: None,
                status: IdeaStatus::Open,
                note: None,
                created_ms: now,
                updated_ms: now,
            })?;
            Ok(json!({"idea_id":id,"arena":a.arena,
                "quota_left":arena::quota_left(&arenas, grant.night, a.arena)?}))
        }
        MemoryOp::Finding(a) => {
            let candidate = match a.candidate_id {
                Some(id) => Some(arenas.candidate(id)?.ok_or("research_candidate_unknown")?),
                None => None,
            };
            let idea = match a.idea_id {
                Some(id) => Some(arenas.idea(id)?.ok_or("research_idea_unknown")?),
                None => None,
            };
            let arena = candidate
                .as_ref()
                .map(|c| c.arena)
                .or(idea.as_ref().map(|i| i.arena));
            let finding = store.record_finding(&NewFinding {
                arena: arena.map(ArenaId::as_str),
                candidate_id: a.candidate_id,
                idea_id: a.idea_id,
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
