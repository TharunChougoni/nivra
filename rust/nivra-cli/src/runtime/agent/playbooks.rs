//! Per-trigger playbooks: for each trigger kind, the lane that answers it,
//! what the turn is for, which tools to use and the call that ends it. The
//! text lives in `agent/prompts/tasks/<name>.md`; the brief carries the
//! playbooks of the turn's triggers so the lane prompt stays identity and
//! rules.
use super::Lane;
use super::triggers::{Trigger, TriggerKind};
use serde::Serialize;

/// The call that ends a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Terminal {
    Plan,
    StrategySelect,
    Verdict,
    /// A short plain-text report; no tool call.
    Report,
    /// Plain-text memory for the next session; no tool call.
    Memory,
}

impl Terminal {
    /// The tool that ends the turn, when one does.
    #[cfg(test)]
    pub(crate) const fn tool(self) -> Option<&'static str> {
        match self {
            Self::Plan => Some("plan"),
            Self::StrategySelect => Some("strategy_select"),
            Self::Verdict => Some("verdict"),
            Self::Report | Self::Memory => None,
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Playbook {
    pub name: &'static str,
    #[serde(skip)]
    pub lane: Lane,
    pub terminal: Terminal,
    /// What the terminal call may contain.
    pub allowed: &'static str,
    /// The tools the playbook works with; each is in the lane's tool table.
    pub tools: &'static [&'static str],
    pub text: &'static str,
}

const PLAN: &str =
    "actions:[] to hold, or Nifty option buy, sell and revise_exit actions; a cash buy is refused";
const SELECT: &str = "an eligible strategy_id from strategies.eligible or fallback:<name> from strategies.fallback; null is refused while fallbacks are configured";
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
    POSITION_RISK,
    "position_risk",
    Fno,
    Plan,
    PLAN,
    ["portfolio", "snapshot", "evidence", "intraday", "plan"]
);
playbook!(
    FILL,
    "fill",
    Fno,
    Plan,
    PLAN,
    ["portfolio", "snapshot", "plan"]
);
playbook!(
    FO_SIGNAL,
    "fo_signal",
    Fno,
    Plan,
    PLAN,
    ["snapshot", "evidence", "intraday", "portfolio", "plan"]
);
playbook!(
    SCHEDULE,
    "schedule",
    Equity,
    StrategySelect,
    SELECT,
    [
        "session",
        "prospects",
        "decisions",
        "strategy_compare",
        "strategy_comparison",
        "strategy_select"
    ]
);
playbook!(
    PRE_OPEN,
    "pre_open",
    Equity,
    StrategySelect,
    SELECT,
    ["session", "shadow_status", "read", "strategy_select"]
);
playbook!(
    STRATEGY_HEALTH,
    "strategy_health",
    Equity,
    StrategySelect,
    SELECT,
    [
        "decisions",
        "prospects",
        "strategy_compare",
        "strategy_comparison",
        "strategy_select"
    ]
);
playbook!(
    QUIET,
    "quiet",
    Equity,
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
        "read",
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
        "read",
        "write",
        "idea_record",
        "finding_record"
    ]
);
playbook!(
    DRIFT,
    "drift",
    Research,
    Report,
    REPORT,
    [
        "research_history",
        "backtest",
        "backtest_result",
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
        "list",
        "read",
        "backtest",
        "backtest_status",
        "backtest_result",
        "write",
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
playbook!(
    GATE,
    "gate",
    Gate,
    Verdict,
    "escalate true with one to five prospects from fo.rows, or false with []",
    ["evidence", "snapshot", "intraday", "session", "verdict"]
);

/// The playbook a trigger kind runs under on its own lane. Its lane is the
/// trigger's queue: an F&O signal queues for fno, and the gate screens it
/// first under [`GATE`].
pub(crate) const fn playbook(kind: TriggerKind) -> &'static Playbook {
    match kind {
        TriggerKind::PositionRisk => &POSITION_RISK,
        TriggerKind::Fill => &FILL,
        TriggerKind::FoSignal => &FO_SIGNAL,
        TriggerKind::Schedule => &SCHEDULE,
        TriggerKind::PreOpen => &PRE_OPEN,
        TriggerKind::StrategyHealth => &STRATEGY_HEALTH,
        TriggerKind::Request => &REQUEST,
        TriggerKind::AfterClose => &AFTER_CLOSE,
        TriggerKind::Quiet => &QUIET,
        TriggerKind::Agenda => &AGENDA,
        TriggerKind::Drift => &DRIFT,
        TriggerKind::StrategySearch => &STRATEGY_SEARCH,
        TriggerKind::Seal => &SEAL,
    }
}

/// The playbooks a lane turn on these triggers follows, in trigger order,
/// each once. A gate turn screens under its own playbook.
pub(crate) fn for_turn(lane: Lane, triggers: &[Trigger]) -> Vec<&'static Playbook> {
    if lane == Lane::Gate {
        return vec![&GATE];
    }
    let mut out: Vec<&'static Playbook> = Vec::new();
    for trigger in triggers {
        let book = playbook(trigger.kind);
        if book.lane == lane && !out.iter().any(|seen| seen.name == book.name) {
            out.push(book);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::agent::tools::TOOLS;

    fn lane_has(lane: Lane, name: &str) -> bool {
        TOOLS
            .iter()
            .any(|tool| tool.name == name && tool.lanes.contains(&lane))
    }

    #[test]
    fn every_trigger_kind_has_a_playbook_its_lane_can_follow() {
        let mut books: Vec<&Playbook> = TriggerKind::ALL.iter().map(|k| playbook(*k)).collect();
        books.push(&GATE);
        for book in books {
            let text = book.text.trim();
            assert!(text.len() > 80, "{} has no text", book.name);
            for section in ["Goal:", "Check:", "Finish:"] {
                assert!(text.contains(section), "{} lacks {section}", book.name);
            }
            for tool in book.tools {
                assert!(lane_has(book.lane, tool), "{} names {tool}", book.name);
            }
            if let Some(tool) = book.terminal.tool() {
                assert!(book.tools.contains(&tool), "{} omits {tool}", book.name);
                assert!(text.contains(tool), "{} never says {tool}", book.name);
            }
        }
    }

    #[test]
    fn each_lane_ends_its_turns_with_its_own_call() {
        let expect = |lane| match lane {
            Lane::Fno => Terminal::Plan,
            Lane::Equity => Terminal::StrategySelect,
            Lane::Gate => Terminal::Verdict,
            Lane::Research => Terminal::Report,
            Lane::Review => Terminal::Memory,
        };
        for kind in TriggerKind::ALL {
            let book = playbook(kind);
            assert_eq!(book.terminal, expect(book.lane), "{kind:?}");
        }
        assert_eq!(GATE.terminal, expect(Lane::Gate));
    }

    #[test]
    fn a_turn_carries_each_playbook_of_its_lane_once() {
        let t = |kind| Trigger::new(kind, "r", 1);
        let batch = [
            t(TriggerKind::PositionRisk),
            t(TriggerKind::Fill),
            t(TriggerKind::PositionRisk),
        ];
        let names: Vec<_> = for_turn(Lane::Fno, &batch).iter().map(|b| b.name).collect();
        assert_eq!(names, ["position_risk", "fill"]);
        let names: Vec<_> = for_turn(Lane::Gate, &[t(TriggerKind::FoSignal)])
            .iter()
            .map(|b| b.name)
            .collect();
        assert_eq!(names, ["gate"]);
        assert!(for_turn(Lane::Research, &[t(TriggerKind::Schedule)]).is_empty());
    }
}
