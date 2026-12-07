//! The generic tool bridge: pi-facing names, their Rust executors and lanes.
use super::Lane;
use super::client::ToolHost;
use super::protocol::Usage;
use crate::runtime::Result;
use crate::runtime::autoresearch::TurnKind;
use crate::runtime::autoresearch::coordinator::SkillVerdict;
use crate::runtime::harness::{Bridge, bridge_definitions, failure_reason};
use crate::runtime::planner::PlannerConfig;
use nivra_core::sleeve::Sleeve;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// pi's coding tools on the research lane, as `agent/src/protocol.ts` names them.
#[cfg(test)]
pub(crate) const NATIVE_TOOLS: [&str; 7] = ["read", "bash", "edit", "write", "grep", "find", "ls"];

const E: Lane = Lane::Desk;
const R: Lane = Lane::Research;
const V: Lane = Lane::Review;

pub(crate) struct BridgeTool {
    /// The name pi and the model see.
    pub name: &'static str,
    /// The existing Rust tool that executes it; `None` for `strategy_select`,
    /// which the lane host answers itself.
    pub rust: Option<&'static str>,
    pub lanes: &'static [Lane],
}

const fn tool(name: &'static str, rust: &'static str, lanes: &'static [Lane]) -> BridgeTool {
    BridgeTool {
        name,
        rust: Some(rust),
        lanes,
    }
}

/// One table maps every pi name to its Rust executor and the lanes that may
/// call it, so renaming the Rust internals later is mechanical. `research`
/// stays out of the research lane: a research turn may not queue research for
/// itself. Research works on files, the shell and the network with pi's own
/// coding tools, so the workspace tools here serve only the other lanes; a
/// bridged name may never repeat a native one. Desk may replay strategies
/// with `backtest` before it switches.
pub(crate) const TOOLS: &[BridgeTool] = &[
    tool("evidence", "read_evidence", &[E, R, V]),
    tool("snapshot", "get_market_snapshot", &[E, R, V]),
    tool("prospects", "get_scanner_prospects", &[E, R, V]),
    tool("rank", "rank_universe", &[E, R, V]),
    tool("features", "get_instrument_features", &[E, R, V]),
    tool("intraday", "get_intraday_context", &[E, R, V]),
    tool("portfolio", "get_portfolio", &[E, R, V]),
    tool("decisions", "get_recent_decisions", &[E, R, V]),
    tool("session", "get_session_status", &[E, R, V]),
    tool("analysis", "research_task_enqueue", &[E, R, V]),
    BridgeTool {
        name: "strategy_select",
        rust: None,
        lanes: &[E],
    },
    tool("research", "request_research", &[E]),
    tool("research_status", "research_task_status", &[E, R, V]),
    tool("research_result", "research_task_result", &[E, R, V]),
    tool("research_cancel", "research_task_cancel", &[R]),
    tool("quotes", "research_quote_capture", &[R]),
    tool("backtest", "candidate_submit", &[E, R]),
    tool("strategy_compare", "comparison_submit", &[E]),
    tool("strategy_comparison", "comparison_result", &[E]),
    tool("backtest_status", "candidate_status", &[E, R]),
    tool("backtest_result", "candidate_result", &[E, R]),
    tool("backtest_cancel", "candidate_cancel", &[R]),
    tool("list", "workspace_list", &[E, V]),
    tool("read", "workspace_read", &[E, V]),
    tool("search", "web_search", &[E, R]),
    tool("fetch", "web_fetch", &[E, R]),
    tool("news", "news_lookup", &[E, R]),
    tool("research_history", "research_history", &[E, R]),
    tool("shadow_status", "shadow_status", &[E, R]),
    tool("idea_record", "idea_record", &[R]),
    tool("option_compare", "option_compare", &[R]),
    tool("option_backtest", "option_backtest", &[R]),
    tool("minute_backtest", "minute_backtest", &[R]),
    tool("finding_record", "finding_record", &[R]),
];

/// The pi specs of an autonomous loop turn: exactly the step's tools, with
/// `backtest` bound to the frozen experiment submit.
pub(crate) fn autonomous_definitions(cfg: &PlannerConfig, kind: TurnKind) -> Result<Vec<Value>> {
    let published = lane_definitions(cfg, Lane::Research, false)?;
    let rust = bridge_definitions(cfg, false)?;
    Ok(kind
        .tools()
        .iter()
        .filter_map(|&(name, executor)| match executor {
            None => Some(crate::runtime::autoresearch::skill_verdict_definition()),
            Some("experiment_submit") => rust
                .iter()
                .find(|definition| definition["name"] == "experiment_submit")
                .map(|definition| {
                    json!({"name":name,"description":definition["description"],"parameters":definition["parameters"]})
                }),
            Some(_) => published
                .iter()
                .find(|definition| definition["name"] == name)
                .cloned(),
        })
        .collect())
}

/// The longest reason the host records; a longer one is clipped, not refused.
const REASON_CHARS: usize = 400;
/// What the tool schemas accept, so pi's validator never refuses a long
/// reason before the host can clip it.
pub(crate) const REASON_SCHEMA_CHARS: usize = 2000;
const CLIPPED: &str = "…[clipped]";

/// The reason as recorded: at most [`REASON_CHARS`] characters, with a
/// visible marker when it was cut. Cuts on character boundaries.
fn clip_reason(reason: &str) -> String {
    if reason.chars().count() <= REASON_CHARS {
        return reason.to_owned();
    }
    let keep = REASON_CHARS - CLIPPED.chars().count();
    let mut clipped: String = reason.chars().take(keep).collect();
    clipped.truncate(clipped.trim_end().len());
    clipped.push_str(CLIPPED);
    clipped
}

fn strategy_select_definition() -> Value {
    json!({
        "name":"strategy_select",
        "description":"Select the action strategy one sleeve's executor runs. Cash, the default sleeve: an accepted id from strategies.eligible or a configured fallback as fallback:<name> from strategies.fallback; strategy_id: null runs no strategy and is refused while fallbacks are configured. Options: an accepted options strategy ID (or unique 8+ char prefix) from strategies.options.eligible, fallback:<name> from strategies.options.fallback, or null to stand the sleeve down; held options keep their exits. Each sleeve keeps its last choice of the turn, and it takes effect only when this turn completes ok. The rest applies to cash. An unfinished replay or comparison in this session holds a switch. When a diagnostic is finished, a switch to an accepted strategy requires the challenger named by its comparable evidence; refusals name the reason. A fallback or stand-down never waits on a missing, refused or stale comparison and reports comparison_override. Appends a lane selection with your reason to the library control log. An owner pin or disable always overrides it, and a runnable accepted version always wins over a fallback. Choosing a strategy never places an order.",
        "parameters":{
            "type":"object",
            "properties":{
                "sleeve":{
                    "type":"string",
                    "enum":["cash","options"],
                    "description":"The sleeve this choice is for. Omitted means cash."
                },
                "strategy_id":{
                    "type":["string","null"],
                    "maxLength":64,
                    "description":"Cash: strategy ID (or unique 8+ char prefix) from strategies.eligible, or fallback:<name> from strategies.fallback; null stands down only when no fallback is configured. Options: strategy ID (or unique 8+ char prefix) from strategies.options.eligible, fallback:<name> from strategies.options.fallback, or null to stand down."
                },
                "reason":{
                    "type":"string",
                    "minLength":1,
                    "maxLength":REASON_SCHEMA_CHARS,
                    "description":"Why this strategy (or none) fits the current session and regime."
                }
            },
            "required":["strategy_id","reason"],
            "additionalProperties":false
        }
    })
}

/// The lane's tools as pi custom-tool specs: the existing Rust schema and
/// description under the pi name, for every tool this config enables and the
/// lane can serve. `requests` is true when a research lane answers requests.
pub(crate) fn lane_definitions(
    cfg: &PlannerConfig,
    lane: Lane,
    requests: bool,
) -> Result<Vec<Value>> {
    let rust = bridge_definitions(cfg, requests)?;
    Ok(TOOLS
        .iter()
        .filter(|tool| tool.lanes.contains(&lane))
        .filter_map(|tool| match tool.rust {
            None => cfg.runs_strategies().then(strategy_select_definition),
            Some(name) => rust.iter().find(|definition| definition["name"] == name).map(
                |definition| json!({"name":tool.name,"description":definition["description"],"parameters":definition["parameters"]}),
            ),
        })
        .collect())
}

type UsageCheckpoint<'a> = Box<dyn FnMut(&Usage) + Send + 'a>;

/// The desk lane's strategy choice for one sleeve, validated by `strategy_select` and
/// recorded by the host once the turn that made it completes ok. A failed or
/// abandoned turn never switches the running strategy.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Selection {
    /// The full accepted id, `fallback:<name>`, or `None` to stand down.
    pub strategy_id: Option<String>,
    pub reason: String,
    /// What the executor runs now, before this choice.
    pub previous: Option<String>,
}

/// Serves one lane turn: the lane allowlist first, then the existing Rust
/// validation and executor, or the strategy choice for `strategy_select`.
pub(crate) struct LaneHost<'a> {
    pub lane: Lane,
    pub clock: &'a (dyn Fn() -> i64 + Send + Sync),
    pub bridge: Bridge<'a>,
    /// The desk lane's last `strategy_select` this turn for each sleeve,
    /// applied when the turn completes ok.
    pub selections: BTreeMap<Sleeve, Selection>,
    /// The research-loop step an autonomous turn serves; it replaces the
    /// lane's tool table with the step's own.
    pub autonomous: Option<TurnKind>,
    /// A skill review turn's answers.
    pub skill_verdicts: Vec<SkillVerdict>,
    /// Called with the turn's usage so far, so a crash still charges it.
    pub on_usage: Option<UsageCheckpoint<'a>>,
}

impl LaneHost<'_> {
    fn strategy_select(&mut self, args: &Value) -> std::result::Result<Value, String> {
        if !self.bridge.cfg.runs_strategies() {
            return Err("strategy_execution_disabled".into());
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            sleeve: Option<Sleeve>,
            strategy_id: Option<String>,
            reason: String,
        }
        let parsed: Args =
            serde_json::from_value(args.clone()).map_err(|_| "agent_strategy_select_invalid")?;
        let reason = parsed.reason.trim();
        if reason.is_empty() {
            return Err("agent_strategy_select_invalid".into());
        }
        let (redacted, findings) = crate::runtime::transcript::redact_with_findings(&json!(reason));
        if !findings.matches.is_empty() || redacted.as_str() != Some(reason) {
            crate::runtime::diagnostics::secret_guard(
                &self.bridge.c.directory,
                (self.clock)(),
                "strategy_select",
                "blocked",
                Some(self.bridge.run_id),
                &findings,
            );
            return Err("agent_strategy_select_secret_refused".into());
        }
        let target = match parsed.strategy_id.as_deref().map(str::trim) {
            Some("") => return Err("agent_strategy_select_invalid".into()),
            Some(s) if s.eq_ignore_ascii_case("none") => None,
            other => other,
        };
        let sleeve = parsed.sleeve.unwrap_or(Sleeve::Cash);
        let policy = self
            .bridge
            .cfg
            .sleeve_policy(sleeve)
            .map_err(|e| failure_reason(e.as_ref()))?;
        match sleeve {
            // Some cash strategy always runs while fallbacks are configured.
            Sleeve::Cash if target.is_none() && !policy.fallback.is_empty() => {
                return Err("agent_strategy_select_fallback_required".into());
            }
            // Without an executor a recorded choice would change nothing.
            Sleeve::Options if !self.bridge.cfg.runs_options(self.bridge.c) => {
                return Err("agent_strategy_select_options_disabled".into());
            }
            Sleeve::Cash | Sleeve::Options => {}
        }
        let root = crate::runtime::strategy_library::root(self.bridge.c)
            .map_err(|_| "strategy_library_unavailable".to_owned())?;
        let library = crate::runtime::strategy_library::Library::at(root);
        // Validate now so the model can fix a bad id in this turn; the record
        // is written only when the turn ends ok.
        let checked = library
            .check_lane_choice(target, &policy)
            .map_err(|e| failure_reason(e.as_ref()))?;
        let previous = crate::runtime::strategy_library::choice::choose(&library, &policy)
            .map_err(|e| failure_reason(e.as_ref()))?
            .running
            .map(|running| running.run_id());
        // Comparisons replay cash strategies, so only a cash switch has one to
        // wait for.
        let comparison_override = if sleeve == Sleeve::Cash {
            crate::runtime::strategy_rotation::check_lane_switch(
                self.bridge.c,
                previous.as_deref(),
                checked.strategy_id.as_deref(),
                &policy.policy_sha256,
                (self.clock)(),
            )
            .map_err(|error| error.to_string())?
        } else {
            None
        };
        let pinned = checked.resolved.pinned.clone();
        let overridden = pinned.is_some() && pinned != checked.strategy_id;
        let intent = Selection {
            strategy_id: checked.strategy_id.clone(),
            reason: clip_reason(reason),
            previous: previous.clone(),
        };
        self.selections.insert(sleeve, intent);
        Ok(json!({
            "status": "recorded",
            "applies": "when_this_turn_completes_ok",
            "sleeve": sleeve,
            "selected": checked.strategy_id,
            "active_now": previous,
            "owner_pinned": pinned,
            "overridden_by_owner_pin": overridden,
            "comparison_override": comparison_override,
        }))
    }

    /// Record one skill review answer. Rust applies it after the turn.
    fn skill_verdict(&mut self, args: &Value) -> std::result::Result<Value, String> {
        let mut verdict: SkillVerdict =
            serde_json::from_value(args.clone()).map_err(|_| "agent_skill_verdict_invalid")?;
        let reason = verdict.reason.trim();
        if reason.is_empty()
            || !nivra_core::hash::is_sha256_hex(&verdict.digest)
            || crate::runtime::transcript::redact(&json!(reason)).as_str() != Some(reason)
        {
            return Err("agent_skill_verdict_invalid".into());
        }
        verdict.reason = clip_reason(reason);
        self.skill_verdicts.retain(|v| v.digest != verdict.digest);
        self.skill_verdicts.push(verdict.clone());
        Ok(json!({"status":"recorded","name":verdict.name,"approve":verdict.approve}))
    }
}

impl ToolHost for LaneHost<'_> {
    fn call(
        &mut self,
        call_id: &str,
        name: &str,
        args: &Value,
    ) -> std::result::Result<Value, String> {
        if let Some(kind) = self.autonomous {
            return match kind.tools().iter().find(|(tool, _)| *tool == name) {
                Some((_, Some(rust))) => self.bridge.call(call_id, rust, args),
                Some((_, None)) => self.skill_verdict(args),
                None => Err("agent_tool_not_in_step".into()),
            };
        }
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == name && tool.lanes.contains(&self.lane))
            .ok_or("agent_tool_not_in_lane")?;
        match tool.rust {
            Some(rust) => self.bridge.call(call_id, rust, args),
            None => self.strategy_select(args),
        }
    }
    fn usage(&mut self, usage: &Usage) {
        if let Some(record) = self.on_usage.as_mut() {
            record(usage);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_reason_is_clipped_on_a_character_boundary_and_marked() {
        assert_eq!(clip_reason("short and kept"), "short and kept");
        let exact = "é".repeat(REASON_CHARS);
        assert_eq!(clip_reason(&exact), exact);
        let long = format!("{} {}", "₹".repeat(REASON_CHARS), "tail");
        let clipped = clip_reason(&long);
        assert_eq!(clipped.chars().count(), REASON_CHARS);
        assert!(clipped.ends_with("…[clipped]"), "{clipped}");
        assert!(clipped.starts_with("₹₹₹"));
        // The published schema admits the long reason so pi forwards it.
        let schema = strategy_select_definition();
        assert_eq!(
            schema["parameters"]["properties"]["reason"]["maxLength"],
            REASON_SCHEMA_CHARS
        );
        assert_eq!(
            crate::runtime::autoresearch::skill_verdict_definition()["parameters"]["properties"]["reason"]
                ["maxLength"],
            REASON_SCHEMA_CHARS
        );
    }
}
