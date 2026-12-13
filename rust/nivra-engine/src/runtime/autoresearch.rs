//! The autonomous research loop. Rust keeps the experiment log and the
//! clock; pi works toward one goal per turn, recording ideas and running
//! frozen backtests inside the turn. The record lives in `<sessions_root>/research/research.sqlite`, the
//! drafts in `<sessions_root>/research/workspace/`, both outside every book.
use super::planner::PlannerConfig;
use super::{Config, Result, rollover};
use nivra_core::autoresearch::{Regime, Stage, slug_ok};
use nivra_store::research_memory::{HistoryQuery, NewFinding, NewIdea, Store};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

pub mod cli;
pub(crate) mod coordinator;
pub(crate) mod funnel;
pub(crate) mod jobs;
mod minute;
mod options;
pub(super) use options::policy as option_policy;
mod qualification;
mod settings;
pub(crate) mod skills;
pub(crate) mod stall;

pub(crate) use coordinator::{StatusReader, Step, StepReport, step};
pub(crate) use settings::AutoresearchSettings;

/// The research segment every Phase 2 campaign belongs to.
pub(crate) const SEGMENT: &str = "nse_eq";
/// The one lease both entry points share.
pub(crate) const LEASE: &str = "coordinator";

/// `<sessions_root>/research`.
pub(crate) fn research_root(c: &Config) -> Result<PathBuf> {
    Ok(rollover::root(c)?.join("research"))
}

pub(crate) fn open(c: &Config) -> Result<Store> {
    Ok(Store::open(&research_root(c)?)?)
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

/// Every confirmation window a campaign reserved, whichever segment holds it.
/// A diagnostic seals these dates, so the read happens whether or not the loop
/// is on: switching the loop off does not unseal a window. A missing record
/// reserves nothing, and a record this cannot read is an error rather than an
/// empty answer, so a corrupted store closes the comparison.
pub(crate) fn sealed_windows(c: &Config) -> Result<Vec<(chrono::NaiveDate, chrono::NaiveDate)>> {
    let root = research_root(c)?;
    match std::fs::symlink_metadata(root.join("research.sqlite")) {
        Ok(_) => Ok(Store::open_read_only(&root)?.holdout_windows()?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err("research_holdout_windows_unreadable".into()),
    }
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
    /// Goal-driven hill-climb: record ideas and findings and run frozen
    /// backtests inside the turn.
    Goal,
    /// Once per night, before the first goal turn: read the funnel, the
    /// campaign and the library, and answer with the night's experiments.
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
                ("idea_record", Some("idea_record")),
                ("finding_record", Some("finding_record")),
                ("backtest", Some("experiment_submit")),
                ("option_backtest", Some("option_backtest")),
                ("minute_backtest", Some("minute_backtest")),
                ("search", Some("web_search")),
                ("fetch", Some("web_fetch")),
                ("goal_status", Some("goal_status")),
                ("idea_update", Some("idea_update")),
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

/// The memory tools every research turn sees, and the experiment submit the
/// autonomous turns publish as `backtest`.
pub(crate) fn tool_definitions() -> Vec<Value> {
    let id = || json!({"type":["integer","null"],"minimum":1});
    let text = |max: u32| json!({"type":"string","minLength":1,"maxLength":max});
    vec![
        function(
            "research_history",
            "Read the research record that persists across sessions: prior ideas with their status, experiments including losers, verdicts and reasons, findings, cell incumbents, approved procedures and the trial allowance. Filter by family, mechanism or parent; page with before_id. Read only.",
            json!({"family":{"type":["string","null"],"maxLength":32},"mechanism":{"type":["string","null"],"maxLength":300},
                "parent_experiment_id":id(),"before_id":id(),"limit":{"type":["integer","null"],"minimum":1,"maximum":20}}),
            json!([
                "family",
                "mechanism",
                "parent_experiment_id",
                "before_id",
                "limit"
            ]),
        ),
        function(
            "goal_status",
            "Read where tonight's research goal stands: the night plan and each idea file with its status, tonight's backtests by kind, the campaign's kept incumbents (best so far), the families closed by repeated rejects (idea_record refuses them), the allowance left, and the stop rule. The night ends when the configured number of goal turns in a row run no backtest. Read only.",
            json!({}),
            json!([]),
        ),
        function(
            "idea_update",
            "Report where you stand with one of tonight's idea files: promising (worth more climbing), exhausted (tested and plateaued or falsified), blocked (cannot be tested with these tools or data) or open. Name the experiments that support it and a short note. goal_status shows the result.",
            json!({"path":{"type":"string","minLength":1,"maxLength":256,"description":"The idea file as listed by goal_status, for example ideas/2026-12-11/01-gap-fade.md."},
                "status":{"type":"string","enum":["open","promising","exhausted","blocked"]},
                "note":text(600),
                "experiment_ids":{"type":"array","maxItems":32,"items":{"type":"integer","minimum":1}}}),
            json!(["path", "status", "note", "experiment_ids"]),
        ),
        function(
            "shadow_status",
            "Read a forward paper shadow's coverage, failures, scheduled end and completed outcomes. Pass null for the current or latest candidate.",
            json!({"candidate":{"type":["string","null"],"minLength":64,"maxLength":64}}),
            json!(["candidate"]),
        ),
        function(
            "idea_record",
            "Record one falsifiable idea in the persistent research record (attached to the active campaign when one exists, or unassigned until the next campaign starts) before you write code: the mechanism, what would falsify it, the family, the regime it expects and an optional parent experiment to mutate. Returns the idea id, similar earlier attempts and the remaining trial allowance. A repeat of an open idea returns the earlier one.",
            json!({"family":{"type":"string","minLength":1,"maxLength":32,"description":"Lowercase slug, for example trend, reversal or breakout."},
                "regime":{"type":"string","enum":["trend","range","unknown"]},
                "mechanism":text(300),"hypothesis":text(1000),"falsifier":text(500),
                "comparator":{"type":"string","enum":["cash","parent"]},
                "parent_experiment_id":id()}),
            json!([
                "family",
                "regime",
                "mechanism",
                "hypothesis",
                "falsifier",
                "comparator",
                "parent_experiment_id"
            ]),
        ),
        function(
            "finding_record",
            "Record one immutable finding about a scored or invalid experiment, an idea, or a day-session observation: what you observed, where it holds, its limitation and the next test. Pass experiment_id and/or idea_id when known, or null when unattached. Negative and inconclusive findings are as useful as positive ones. It never sets a score or approves a skill.",
            json!({"experiment_id":id(),
                "idea_id":id(),
                "kind":{"type":"string","enum":["positive","negative","inconclusive","procedure"]},
                "observation":text(600),"scope":text(300),"limitation":text(300),"next_test":text(300)}),
            json!([
                "experiment_id",
                "idea_id",
                "kind",
                "observation",
                "scope",
                "limitation",
                "next_test"
            ]),
        ),
        function(
            "option_backtest",
            "Run a self-contained Luau options strategy (strategy_actions_luau_v1) over a frozen research_history Nifty options minute release (nifty_options_minute: 2021-05-24..2026-07-02, or nifty_options_minute_2017: 2017-01-16..2020-12-31) for one options session slot (open: 09:20-10:30 flatten 10:45, midday: 10:45-13:00 flatten 13:15, afternoon: 13:15-14:55 flatten 15:15). Evaluates both normal_spread and double_spread in parallel with modeled NSE_FO costs and options-sleeve capital, returning metrics (net_pnl, return_bps, max_drawdown_bps, trades, wins, losses, fees, rejections, sessions). Passing strategies auto-register for that slot. Research only; never places orders.",
            json!({
                "source_path":{"type":"string","minLength":1,"maxLength":256,"description":"strategies/<name>/draft.luau, scratch/<name>.luau or a shipped baseline reference/strategies/<name>.luau in the research workspace."},
                "params":{"type":"string","minLength":2,"maxLength":65536,"description":"A JSON object encoded as a string."},
                "release":{"type":"string","enum":["nifty_options_minute","nifty_options_minute_2017"]},
                "slot":{"type":"string","enum":["open","midday","afternoon"],"description":"Options session slot window to enforce and bind acceptance to."},
                "from":{"type":["string","null"],"description":"Optional start session YYYY-MM-DD (inclusive), or null for release start."},
                "to":{"type":["string","null"],"description":"Optional end session YYYY-MM-DD (inclusive), or null for release end."},
                "spread_bps":{"type":["integer","null"],"minimum":1,"maximum":100,"description":"Half-spread in bps for normal_spread (double_spread uses 2x). Default 10."}
            }),
            json!([
                "source_path",
                "params",
                "release",
                "slot",
                "from",
                "to",
                "spread_bps"
            ]),
        ),
        function(
            "minute_backtest",
            "Screen a self-contained archive_bars_luau_v1 script over one-minute NSE equity bars from the market archive. The top_liquid most traded cash instruments (default 50, at most 200) over from..to (at most 90 calendar days) run as two fresh books, the first and second half of the sessions, with paper NSE_EQ costs and cash-sleeve capital; fills at the next minute's open. Returns net_pnl, max_drawdown_bps, trades, sessions, instruments, worst_drawdown, per-half detail and runtime_ms. Spends no trial and sets no verdict. Research only; never places orders.",
            json!({
                "source_path":{"type":"string","minLength":1,"maxLength":256,"description":"strategies/<name>/draft.luau, scratch/<name>.luau or a shipped baseline reference/strategies/<name>.luau in the research workspace."},
                "params":{"type":"string","minLength":2,"maxLength":65536,"description":"A JSON object encoded as a string."},
                "from":{"type":"string","minLength":10,"maxLength":10,"description":"First calendar day YYYY-MM-DD (inclusive)."},
                "to":{"type":"string","minLength":10,"maxLength":10,"description":"Last calendar day YYYY-MM-DD (inclusive), at most 89 days after from."},
                "top_liquid":{"type":["integer","null"],"minimum":1,"maximum":200,"description":"How many of the most traded instruments to load. Default 50."}
            }),
            json!(["source_path", "params", "from", "to", "top_liquid"]),
        ),
        function(
            "experiment_submit",
            "Submit one recorded idea for evaluation. Give the idea id, the workspace script path, its params and the stage. The host freezes the campaign's dates, universe, cash-sleeve capital, costs and comparator, reserves one trial and returns the experiment id. Both stages run inside this call and return the verdict: stage=bars scores the frozen archive bar folds, stage=quote_replay replays recorded quotes. An identical submission returns its earlier record and spends nothing.",
            json!({"idea_id":{"type":"integer","minimum":1},
                "source_path":{"type":"string","minLength":1,"maxLength":256,"description":"strategies/<name>/draft.luau, scratch/<name>.luau or a shipped baseline reference/strategies/<name>.luau in the research workspace."},
                "params":{"type":"string","minLength":2,"maxLength":65536,"description":"A JSON object encoded as a string."},
                "stage":{"type":"string","enum":["bars","quote_replay"]}}),
            json!(["idea_id", "source_path", "params", "stage"]),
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

/// A parsed memory or experiment tool call.
#[derive(Clone, Debug)]
pub(crate) enum MemoryOp {
    History(HistoryArgs),
    GoalStatus,
    IdeaUpdate(IdeaUpdateArgs),
    ShadowStatus(ShadowStatusArgs),
    Idea(IdeaArgs),
    Finding(FindingArgs),
    Submit(SubmitArgs),
    OptionBacktest(options::BacktestArgs),
    MinuteBacktest(minute::Args),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryArgs {
    family: Option<String>,
    mechanism: Option<String>,
    parent_experiment_id: Option<i64>,
    before_id: Option<i64>,
    limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdeaUpdateArgs {
    path: String,
    status: String,
    note: String,
    experiment_ids: Vec<i64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ShadowStatusArgs {
    candidate: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdeaArgs {
    family: String,
    regime: String,
    mechanism: String,
    hypothesis: String,
    falsifier: String,
    comparator: String,
    parent_experiment_id: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindingArgs {
    experiment_id: Option<i64>,
    #[serde(default)]
    idea_id: Option<i64>,
    kind: String,
    observation: String,
    scope: String,
    limitation: String,
    next_test: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubmitArgs {
    pub idea_id: i64,
    pub source_path: String,
    pub params: String,
    pub stage: String,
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
    Ok(match name {
        "research_history" => {
            let a: HistoryArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.family.as_deref().is_some_and(|f| !slug_ok(f, 32))
                || a.mechanism.as_deref().is_some_and(|m| !text_ok(m, 300))
            {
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
            if nivra_store::research_memory::PlanIdeaStatus::parse(&a.status).is_none()
                || !text_ok(&a.note, 600)
                || a.experiment_ids.len() > 32
                || a.experiment_ids.iter().any(|id| *id < 1)
            {
                return Err(invalid());
            }
            MemoryOp::IdeaUpdate(a)
        }
        "shadow_status" => {
            let a: ShadowStatusArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.candidate
                .as_deref()
                .is_some_and(|id| !nivra_core::hash::is_sha256_hex(id))
            {
                return Err(invalid());
            }
            MemoryOp::ShadowStatus(a)
        }
        "idea_record" => {
            let a: IdeaArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !slug_ok(&a.family, 32)
                || Regime::parse(&a.regime).is_none()
                || !text_ok(&a.mechanism, 300)
                || !text_ok(&a.hypothesis, 1000)
                || !text_ok(&a.falsifier, 500)
                || !matches!(a.comparator.as_str(), "cash" | "parent")
                || (a.comparator == "parent") != a.parent_experiment_id.is_some()
            {
                return Err(invalid());
            }
            MemoryOp::Idea(a)
        }
        "finding_record" => {
            let a: FindingArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if a.experiment_id.is_some_and(|id| id < 1)
                || a.idea_id.is_some_and(|id| id < 1)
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
        "option_backtest" => {
            let args: options::BacktestArgs =
                serde_json::from_value(args).map_err(|_| invalid())?;
            if !matches!(
                args.release.as_str(),
                "nifty_options_minute" | "nifty_options_minute_2017"
            ) || args.source_path.trim().is_empty()
                || args.source_path.len() > 256
                || args.params.len() > 65_536
                || args.spread_bps.is_some_and(|bps| !(1..=100).contains(&bps))
            {
                return Err(invalid());
            }
            MemoryOp::OptionBacktest(args)
        }
        "minute_backtest" => {
            let args: minute::Args = serde_json::from_value(args).map_err(|_| invalid())?;
            if !args.valid() {
                return Err(invalid());
            }
            MemoryOp::MinuteBacktest(args)
        }
        "experiment_submit" => {
            let a: SubmitArgs = serde_json::from_value(args).map_err(|_| invalid())?;
            if !matches!(
                Stage::parse(&a.stage),
                Some(Stage::Bars | Stage::QuoteReplay)
            ) {
                return Err(invalid());
            }
            MemoryOp::Submit(a)
        }
        _ => return Err("harness_tool_not_allowed".into()),
    })
}

/// The bounded allowance a turn sees beside every memory read.
fn allowance(cfg: &PlannerConfig, store: &Store, now: i64) -> Result<Value> {
    let Some(settings) = enabled(cfg) else {
        return Ok(Value::Null);
    };
    let campaign = store.campaign(&settings.campaign.name)?;
    let spent = store.day_spend(nivra_core::time::ist_date(now))?;
    let limits = settings.day_limits();
    Ok(json!({
        "campaign":campaign.as_ref().map(|c| &c.name),
        "trials_used":campaign.as_ref().map(|c| store.trials(c.id)).transpose()?,
        "trial_cap":campaign.as_ref().map(|c| c.trial_cap),
        "day_variants_left":limits.variants.saturating_sub(spent.variants),
        "day_turns_left":limits.turns.saturating_sub(spent.turns),
    }))
}

/// Run one memory or experiment tool for a research turn.
pub(crate) fn execute(
    c: &Config,
    cfg: &PlannerConfig,
    grant: Option<AutoGrant>,
    op: MemoryOp,
    now: i64,
    preempted: &dyn Fn() -> bool,
) -> Result<Value> {
    let settings = enabled(cfg).ok_or("autoresearch_disabled")?;
    if let MemoryOp::ShadowStatus(a) = op {
        return super::wide::strategy_run::shadow::status(c, a.candidate.as_deref());
    }
    let mut store = open(c)?;
    let campaign = store.campaign(&settings.campaign.name)?;
    match op {
        MemoryOp::ShadowStatus(_) => unreachable!("handled before opening the campaign"),
        MemoryOp::GoalStatus => {
            let night = grant.ok_or("research_goal_unavailable")?.night;
            let root = super::workspace::WorkspaceRoot::research(c, cfg)?;
            let reported = store.night_ideas(night)?;
            let ideas: Vec<Value> = coordinator::idea_files(root.path(), night)?
                .into_iter()
                .map(
                    |path| match reported.iter().find(|idea| idea.path == path) {
                        Some(idea) => json!({"path":path,"status":idea.status,"note":idea.note,
                        "experiments":idea.experiments}),
                        None => json!({"path":path,"status":"open"}),
                    },
                )
                .collect();
            let funnel = store.funnel(night)?;
            let incumbents = store
                .history(&HistoryQuery {
                    campaign_id: campaign.as_ref().map(|c| c.id),
                    family: None,
                    mechanism: None,
                    parent_experiment_id: None,
                    before_id: None,
                    limit: 1,
                })?
                .incumbents;
            let idle = funnel.as_ref().map_or(0, |n| n.idle_goal_turns);
            Ok(json!({
                "night":night,
                "plan":format!("plans/{night}.md"),
                "ideas":ideas,
                "tonight":funnel.as_ref().map(|n| json!({
                    "goal_turns":n.goal_turns,"bar_backtests":n.bar_backtests,
                    "quote_replay_backtests":n.quote_replay_backtests,
                    "minute_backtests":n.minute_backtests,"option_backtests":n.option_backtests,
                    "verdicts":n.verdicts,"registrations":n.registrations})),
                "best_so_far":incumbents,
                "closed_families":campaign
                    .as_ref()
                    .map(|c| store.closed_families(c.id, settings.family_stall))
                    .transpose()?
                    .unwrap_or_default(),
                "allowance":allowance(cfg, &store, now)?,
                "stop_rule":{"goal_turns_without_backtest":idle,
                    "night_ends_at":settings.goal.max_idle_turns},
                "evidence_only":true,"execution_authorized":false,
            }))
        }
        MemoryOp::IdeaUpdate(a) => {
            let night = grant.ok_or("research_goal_unavailable")?.night;
            let root = super::workspace::WorkspaceRoot::research(c, cfg)?;
            if !coordinator::idea_files(root.path(), night)?.contains(&a.path) {
                return Err("research_idea_file_unknown".into());
            }
            let status = nivra_store::research_memory::PlanIdeaStatus::parse(&a.status)
                .ok_or("research_memory_args_invalid")?;
            store.set_night_idea(&nivra_store::research_memory::NightIdea {
                night,
                path: a.path.clone(),
                status,
                note: a.note,
                experiments: a.experiment_ids,
                updated_at_ms: now,
            })?;
            Ok(json!({"path":a.path,"status":status,"recorded":true}))
        }
        MemoryOp::History(a) => {
            let history = store.history(&HistoryQuery {
                campaign_id: campaign.as_ref().map(|c| c.id),
                family: a.family.as_deref(),
                mechanism: a.mechanism.as_deref(),
                parent_experiment_id: a.parent_experiment_id,
                before_id: a.before_id,
                limit: a.limit.unwrap_or(10).min(20),
            })?;
            Ok(
                json!({"history":history,"allowance":allowance(cfg, &store, now)?,
                "evidence_only":true,"execution_authorized":false}),
            )
        }
        MemoryOp::Idea(a) => {
            let active = campaign.as_ref().filter(|c| c.status == "active");
            if let Some(campaign) = active
                && store.family_stall(campaign.id, &a.family)? >= settings.family_stall
            {
                return Err("research_family_closed".into());
            }
            if let Some(parent) = a.parent_experiment_id {
                let Some(campaign) = active else {
                    return Err("research_parent_unavailable".into());
                };
                if store
                    .experiment(parent)?
                    .is_none_or(|e| e.campaign_id != campaign.id || e.status != "scored")
                {
                    return Err("research_parent_unavailable".into());
                }
            }
            let campaign_id = active.map(|c| c.id);
            let (idea, existing) = store.record_idea(&NewIdea {
                campaign_id,
                origin_request_key: None,
                family: &a.family,
                regime: Regime::parse(&a.regime).ok_or("research_memory_args_invalid")?,
                mechanism: &a.mechanism,
                hypothesis: &a.hypothesis,
                falsifier: &a.falsifier,
                comparator: &a.comparator,
                parent_experiment_id: a.parent_experiment_id,
                now,
            })?;
            let similar = store.history(&HistoryQuery {
                campaign_id,
                family: Some(&a.family),
                mechanism: None,
                parent_experiment_id: None,
                before_id: Some(idea.id),
                limit: 5,
            })?;
            Ok(
                json!({"idea_id":idea.id,"campaign_id":idea.campaign_id,"existing":existing,
                "status":idea.status,"similar":{"ideas":similar.ideas,"experiments":similar.experiments},
                "allowance":allowance(cfg, &store, now)?}),
            )
        }
        MemoryOp::Finding(a) => {
            if let Some(experiment_id) = a.experiment_id {
                let experiment = store
                    .experiment(experiment_id)?
                    .ok_or("research_experiment_unknown")?;
                if !matches!(experiment.status.as_str(), "scored" | "invalid" | "failed") {
                    return Err("research_experiment_not_finished".into());
                }
                if a.idea_id.is_some_and(|id| id != experiment.idea_id) {
                    return Err("research_memory_args_invalid".into());
                }
            } else if let Some(idea_id) = a.idea_id
                && store.idea(idea_id)?.is_none()
            {
                return Err("research_idea_unknown".into());
            }
            let finding = store.record_finding(&NewFinding {
                idea_id: a.idea_id,
                experiment_id: a.experiment_id,
                kind: &a.kind,
                claim: &a.observation,
                scope: &a.scope,
                counterevidence: &a.limitation,
                next_test: &a.next_test,
                now,
            })?;
            Ok(json!({"finding_id":finding.id,"evidence_digest":finding.evidence_digest}))
        }
        MemoryOp::OptionBacktest(args) => {
            if preempted() {
                return Err("decision_preempted".into());
            }
            let answer = options::backtest(c, cfg, &args, now);
            counted(&store, grant, funnel::Tool::Option, answer, now)
        }
        MemoryOp::MinuteBacktest(args) => {
            if preempted() {
                return Err("decision_preempted".into());
            }
            let answer = minute::backtest(c, cfg, &args, preempted);
            counted(&store, grant, funnel::Tool::Minute, answer, now)
        }
        MemoryOp::Submit(a) => {
            let grant = grant
                .filter(|g| g.kind == TurnKind::Goal)
                .ok_or("research_autonomous_turn_required")?;
            let answer = jobs::submit(c, cfg, settings, &mut store, grant, &a, now, preempted);
            counted(&store, Some(grant), funnel::Tool::Experiment, answer, now)
        }
    }
}

/// Count a loop turn's backtest answer toward its night. A refusal or an
/// error is the night's blocker when it is the first one. A lane turn outside
/// the loop counts toward no night.
fn counted(
    store: &Store,
    grant: Option<AutoGrant>,
    tool: funnel::Tool,
    answer: Result<Value>,
    now: i64,
) -> Result<Value> {
    let Some(night) = grant.map(|g| g.night) else {
        return answer;
    };
    match &answer {
        Ok(value) => funnel::record_answer(store, night, tool, value, now)?,
        Err(error) => funnel::block(
            store,
            night,
            &super::harness::failure_reason(error.as_ref()),
            now,
        )?,
    }
    answer
}
