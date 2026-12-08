//! Per-trigger playbooks: for each trigger kind (and strategy-health reason),
//! the lane that answers it, what the turn is for, which tools to use and the
//! call that ends it. The markdown text lives in `agent/prompts/tasks/<name>.md`
//! and is loaded once into the lane's cached system prompt; the per-turn brief
//! carries only the playbook `name` and `terminal` so repeated turns stay small.
use super::Lane;
use super::triggers::{Trigger, TriggerKind};
use serde::Serialize;

/// The call that ends a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Terminal {
    StrategySelect,
    /// A short plain-text report; no tool call.
    Report,
    /// Plain-text memory for the next session; no tool call.
    Memory,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Playbook {
    pub name: &'static str,
    #[serde(skip)]
    pub lane: Lane,
    pub terminal: Terminal,
    /// What the terminal call may contain.
    #[serde(skip)]
    pub allowed: &'static str,
    /// The tools the playbook works with; each is in the lane's tool table, or
    /// one of pi's coding tools on the research lane.
    #[serde(skip)]
    pub tools: &'static [&'static str],
    #[serde(skip)]
    pub text: &'static str,
}

const SELECT: &str = "an eligible strategy_id from strategies.eligible or fallback:<name> from strategies.fallback; null is refused while fallbacks are configured. With sleeve options, fallback:<name> from strategies.options.fallback or null";
const REPORT: &str = "plain text under 600 characters: the answer, the evidence ids and paths, what remains uncertain";

macro_rules! playbook {
    ($const:ident, $name:literal, $lane:ident, $terminal:ident, $allowed:expr, [$($tool:literal),* $(,)?]) => {
        const $const: Playbook = Playbook {
            name: $name,
            lane: Lane::$lane,
            terminal: Terminal::$terminal,
            allowed: $allowed,
            tools: &[$($tool),*],
            text: include_str!(concat!("../../../../../agent/prompts/tasks/", $name, ".md")),
        };
    };
}

playbook!(
    SCHEDULE,
    "schedule",
    Desk,
    StrategySelect,
    SELECT,
    ["session", "prospects", "decisions", "strategy_select"]
);
playbook!(
    PRE_OPEN,
    "pre_open",
    Desk,
    StrategySelect,
    SELECT,
    ["session", "shadow_status", "read", "strategy_select"]
);
playbook!(
    STRATEGY_HEALTH,
    "strategy_health",
    Desk,
    StrategySelect,
    SELECT,
    ["decisions", "prospects", "strategy_select"]
);
playbook!(
    STRATEGY_HEALTH_LOSING,
    "strategy_health_losing",
    Desk,
    StrategySelect,
    SELECT,
    ["decisions", "research", "strategy_select"]
);
playbook!(
    STRATEGY_HEALTH_REFUSALS,
    "strategy_health_refusals",
    Desk,
    StrategySelect,
    SELECT,
    ["decisions", "prospects", "research", "strategy_select"]
);
playbook!(
    STRATEGY_HEALTH_IDLE,
    "strategy_health_idle",
    Desk,
    StrategySelect,
    SELECT,
    ["prospects", "strategy_select"]
);
playbook!(
    STRATEGY_HEALTH_FAILING,
    "strategy_health_failing",
    Desk,
    StrategySelect,
    SELECT,
    ["decisions", "research", "strategy_select"]
);
playbook!(
    QUIET,
    "quiet",
    Desk,
    StrategySelect,
    SELECT,
    ["prospects", "decisions", "session", "strategy_select"]
);
playbook!(
    REQUEST,
    "request",
    Research,
    Report,
    REPORT,
    [
        "research_history",
        "backtest",
        "backtest_status",
        "backtest_result",
        "bash",
        "read",
        "edit",
        "write",
        "finding_record"
    ]
);
playbook!(
    AFTER_CLOSE,
    "after_close",
    Research,
    Report,
    REPORT,
    [
        "research_history",
        "backtest",
        "backtest_status",
        "backtest_result",
        "bash",
        "read",
        "edit",
        "write",
        "finding_record"
    ]
);
playbook!(
    AGENDA,
    "agenda",
    Research,
    Report,
    REPORT,
    [
        "research_history",
        "backtest",
        "bash",
        "read",
        "edit",
        "write",
        "idea_record",
        "finding_record"
    ]
);
playbook!(
    STRATEGY_SEARCH,
    "strategy_search",
    Research,
    Report,
    REPORT,
    [
        "bash",
        "read",
        "edit",
        "write",
        "grep",
        "find",
        "ls",
        "backtest",
        "backtest_status",
        "backtest_result",
        "finding_record"
    ]
);
playbook!(
    SEAL,
    "seal",
    Review,
    Memory,
    "plain text: what worked, what failed, open questions for research",
    ["decisions", "portfolio", "read"]
);
/// The playbook a trigger kind runs under. Its lane is the trigger's queue.
pub(crate) const fn playbook(kind: TriggerKind) -> &'static Playbook {
    match kind {
        TriggerKind::Schedule => &SCHEDULE,
        TriggerKind::PreOpen => &PRE_OPEN,
        TriggerKind::StrategyHealth => &STRATEGY_HEALTH,
        TriggerKind::Request => &REQUEST,
        TriggerKind::AfterClose => &AFTER_CLOSE,
        TriggerKind::Quiet => &QUIET,
        TriggerKind::Agenda => &AGENDA,
        TriggerKind::StrategySearch => &STRATEGY_SEARCH,
        TriggerKind::Seal => &SEAL,
    }
}

/// The playbook a specific trigger runs under, specializing `StrategyHealth`
/// by its trigger reason so each failure/loss/refusal/idle case gets focused
/// instructions.
pub(crate) fn for_trigger(trigger: &Trigger) -> &'static Playbook {
    if trigger.kind == TriggerKind::StrategyHealth {
        return match trigger.reason.as_str() {
            "losing" => &STRATEGY_HEALTH_LOSING,
            "refusals" => &STRATEGY_HEALTH_REFUSALS,
            "idle" => &STRATEGY_HEALTH_IDLE,
            "failing" => &STRATEGY_HEALTH_FAILING,
            _ => &STRATEGY_HEALTH,
        };
    }
    playbook(trigger.kind)
}

/// The playbooks a lane turn on these triggers follows, in trigger order,
/// each once.
pub(crate) fn for_turn(lane: Lane, triggers: &[Trigger]) -> Vec<&'static Playbook> {
    let mut out: Vec<&'static Playbook> = Vec::new();
    for trigger in triggers {
        let book = for_trigger(trigger);
        if book.lane == lane && !out.iter().any(|seen| seen.name == book.name) {
            out.push(book);
        }
    }
    out
}
