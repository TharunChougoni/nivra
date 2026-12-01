//! The generic tool bridge: pi-facing names, their Rust executors and lanes.
use super::Lane;
use super::client::ToolHost;
use super::protocol::Usage;
use crate::runtime::Result;
use crate::runtime::autoresearch::TurnKind;
use crate::runtime::autoresearch::coordinator::SkillVerdict;
use crate::runtime::harness::{Bridge, bridge_definitions, failure_reason};
use crate::runtime::planner::{self, PlannerConfig};
use nivra_core::execution::{Instrument, Portfolio};
use nivra_core::market::{InstrumentKind, OptionCatalog};
use serde::Serialize;
use serde_json::{Value, json};

const F: Lane = Lane::Fno;
const E: Lane = Lane::Equity;
const R: Lane = Lane::Research;
const V: Lane = Lane::Review;
const G: Lane = Lane::Gate;

pub(crate) struct BridgeTool {
    /// The name pi and the model see.
    pub name: &'static str,
    /// The existing Rust tool that executes it; `None` for `plan` and
    /// `verdict`, which the lane host answers itself.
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
/// itself. Writes, runs and installs belong to the research lane; equity may
/// replay strategies with `backtest` before it switches.
pub(crate) const TOOLS: &[BridgeTool] = &[
    tool("evidence", "read_evidence", &[F, E, R, V, G]),
    tool("snapshot", "get_market_snapshot", &[F, E, R, V, G]),
    tool("prospects", "get_scanner_prospects", &[F, E, R, V, G]),
    tool("rank", "rank_universe", &[F, E, R, V, G]),
    tool("features", "get_instrument_features", &[F, E, R, V, G]),
    tool("intraday", "get_intraday_context", &[F, E, R, V, G]),
    tool("portfolio", "get_portfolio", &[F, E, R, V, G]),
    tool("decisions", "get_recent_decisions", &[F, E, R, V]),
    tool("session", "get_session_status", &[F, E, R, V, G]),
    tool("analysis", "research_task_enqueue", &[F, E, R, V]),
    BridgeTool {
        name: "plan",
        rust: None,
        lanes: &[F],
    },
    BridgeTool {
        name: "strategy_select",
        rust: None,
        lanes: &[E],
    },
    BridgeTool {
        name: "verdict",
        rust: None,
        lanes: &[G],
    },
    tool("research", "request_research", &[F]),
    tool("research_status", "research_task_status", &[F, E, R, V]),
    tool("research_result", "research_task_result", &[F, E, R, V]),
    tool("research_cancel", "research_task_cancel", &[R]),
    tool("quotes", "research_quote_capture", &[R]),
    tool("run", "workspace_run", &[R]),
    tool("backtest", "candidate_submit", &[E, R]),
    tool("backtest_status", "candidate_status", &[E, R]),
    tool("backtest_result", "candidate_result", &[E, R]),
    tool("backtest_cancel", "candidate_cancel", &[R]),
    tool("list", "workspace_list", &[F, E, R, V]),
    tool("read", "workspace_read", &[F, E, R, V]),
    tool("write", "workspace_write", &[R]),
    tool("install", "workspace_install", &[R]),
    tool("search", "web_search", &[F, E, R]),
    tool("fetch", "web_fetch", &[F, E, R]),
    tool("news", "news_lookup", &[F, E, R]),
    tool("research_history", "research_history", &[E, R]),
    tool("shadow_status", "shadow_status", &[F, E, R]),
    tool("idea_record", "idea_record", &[R]),
    tool("option_compare", "option_compare", &[R]),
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

fn strategy_select_definition() -> Value {
    json!({
        "name":"strategy_select",
        "description":"Select the action strategy the executor runs: an accepted id from strategies.eligible or a configured fallback as fallback:<name> from strategies.fallback. strategy_id: null runs no strategy and is refused while fallbacks are configured. The choice takes effect only when this turn completes ok. A switch is refused with agent_strategy_select_comparison_pending while a replay this lane started for the session is still running; the error names the task ids. Appends a lane selection with your reason to the library control log. An owner pin or disable always overrides it, and a runnable accepted version always wins over a fallback. Choosing a strategy never places an order.",
        "parameters":{
            "type":"object",
            "properties":{
                "strategy_id":{
                    "type":["string","null"],
                    "maxLength":64,
                    "description":"Strategy ID (or unique 8+ char prefix) from strategies.eligible, or fallback:<name> from strategies.fallback. null stands down only when no fallback is configured."
                },
                "reason":{
                    "type":"string",
                    "minLength":1,
                    "maxLength":400,
                    "description":"Why this strategy (or none) fits the current session and regime."
                }
            },
            "required":["strategy_id","reason"],
            "additionalProperties":false
        }
    })
}

fn verdict_definition() -> Value {
    json!({
        "name":"verdict",
        "description":"Finish the screen. escalate=true runs the fno lane now with your prospects, best first; escalate=false lets the triggers pass without an fno turn. The host keeps only prospects whose key is in the current option universe and whose idea matches the contract. It never sizes, plans or trades.",
        "parameters":{
            "type":"object",
            "properties":{
                "escalate":{"type":"boolean"},
                "reason":{"type":"string","minLength":1,"maxLength":400},
                "prospects":{"type":"array","maxItems":MAX_PROSPECTS,"description":"Ranked F&O prospects for the fno lane, best first. Use [] when you do not escalate.","items":{
                    "type":"object",
                    "properties":{
                        "instrument_key":{"type":"string","maxLength":256,"description":"An NSE_FO key from the brief's fo.rows."},
                        "idea":{"type":"string","enum":["buy_call","buy_put"]},
                        "evidence":{"type":"string","minLength":1,"maxLength":MAX_PROSPECT_TEXT,"description":"The numbers: spot or premium move, OI shift, spread in ticks, depth in lots, days to expiry, lot cash against book cash."},
                        "why":{"type":"string","minLength":1,"maxLength":MAX_PROSPECT_TEXT,"description":"Why it deserves an fno turn now."}
                    },
                    "required":["instrument_key","idea","evidence","why"],
                    "additionalProperties":false
                }}
            },
            "required":["escalate","reason","prospects"],
            "additionalProperties":false
        }
    })
}

fn plan_definition() -> Value {
    let decimal = json!({"type":["string","null"],"maxLength":32});
    json!({
        "name":"plan",
        "description":"Submit this turn's paper TradePlan. The host validates identity, allowlist, cash, fees and exits, sizes each buy from its sleeve, and returns per-action verdicts; it never places an order. A cash-equity buy spends the cash sleeve and a Nifty option buy the options sleeve. Every buy needs a stop below max_price. Leave units null on a buy and the host sizes it to whole lots from the sleeve's risk budget, position cap and cash; units you name must fit the same policy. Use actions:[] to hold or abstain. If the plan is refused, fix the reported problem and submit again.",
        "parameters":{
            "type":"object",
            "properties":{
                "actions":{"type":"array","maxItems":200,"items":{
                    "type":"object",
                    "properties":{
                        "instrument_key":{"type":"string","maxLength":256},
                        "side":{"type":"string","enum":["buy","sell","revise_exit"]},
                        "units":{"type":["integer","null"],"minimum":0,"description":"Required for a sell. For a buy, null lets the host size it; a number must fit the sleeve policy."},
                        "conviction":{"type":["string","null"],"maxLength":32,"description":"Buy only: a decimal in (0, 1] that scales the risk budget. null means 1."},
                        "max_price":decimal,
                        "rationale":{"type":"string","maxLength":2048},
                        "exit_intent":{
                            "type":"object",
                            "properties":{"target":decimal,"stop":decimal,"time":{"type":["integer","null"],"description":"Absolute Unix epoch milliseconds. For a buy, the time must be in the future. Use null to omit a time exit."}},
                            "required":["target","stop","time"],
                            "additionalProperties":false
                        }
                    },
                    "required":["instrument_key","side","units","conviction","max_price","rationale","exit_intent"],
                    "additionalProperties":false
                }},
                "stance":{"type":"string","maxLength":256},
                "notes":{"type":"string","maxLength":8192},
                "candidate_reasons":{"type":"array","maxItems":200,"items":{
                    "type":"object",
                    "properties":{"instrument_key":{"type":"string"},"reason":{"type":"string"}},
                    "required":["instrument_key","reason"],
                    "additionalProperties":false
                }}
            },
            "required":["actions","stance","notes"],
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
            None if tool.name == "verdict" => Some(verdict_definition()),
            None if tool.name == "strategy_select" => {
                cfg.runs_strategies().then(strategy_select_definition)
            }
            None => Some(plan_definition()),
            Some(name) => rust.iter().find(|definition| definition["name"] == name).map(
                |definition| {
                    let description = match tool.name {
                        "write" => json!("Write UTF-8 notes or skills, strategy drafts at strategies/<name>/draft.py, or a Python ranker at scratch/<name>.py."),
                        "run" => json!("Run a Python ranker at scratch/<name>.py in the no-network sandbox. Supply input as a JSON object encoded as a string, with one feature object per instrument key, and set input_path to null. Read the JSON from sys.argv[1] and print one JSON object mapping input instrument keys to finite scores. Reviewed allowlisted scripts also run offline and may use a workspace input_path or sibling params. All scores are advisory evidence."),
                        _ => definition["description"].clone(),
                    };
                    json!({"name":tool.name,"description":description,"parameters":definition["parameters"]})
                },
            ),
        })
        .collect())
}

/// The last `plan` submitted in a turn. A refused plan supersedes an earlier
/// validated one: the turn's answer is its last attempt.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PlanAttempt {
    Validated { plan: Value, verdicts: Value },
    Refused { plan: Value, error: String },
}

type UsageCheckpoint<'a> = Box<dyn FnMut(&Usage) + Send + 'a>;

/// The equity lane's strategy choice, validated by `strategy_select` and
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
/// validation and executor, or the existing plan validation for `plan`.
pub(crate) struct LaneHost<'a> {
    pub lane: Lane,
    pub clock: &'a (dyn Fn() -> i64 + Send + Sync),
    pub bridge: Bridge<'a>,
    pub plan_inputs: Option<(&'a Portfolio, &'a [Instrument])>,
    pub plan: Option<PlanAttempt>,
    /// The gate lane's last `verdict` this turn.
    pub verdict: Option<Verdict>,
    /// The equity lane's last `strategy_select` this turn, applied when the
    /// turn completes ok.
    pub selection: Option<Selection>,
    /// The research-loop step an autonomous turn serves; it replaces the
    /// lane's tool table with the step's own.
    pub autonomous: Option<TurnKind>,
    /// A skill review turn's answers.
    pub skill_verdicts: Vec<SkillVerdict>,
    /// The option universe a gate prospect must name. Gate turns only.
    pub options: Option<&'a OptionCatalog>,
    /// Called with the turn's usage so far, so a crash still charges it.
    pub on_usage: Option<UsageCheckpoint<'a>>,
}

/// The gate's answer for one batch of F&O triggers.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
pub(crate) struct Verdict {
    pub escalate: bool,
    pub reason: String,
    /// Validated prospects, best first; empty unless `escalate`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prospects: Vec<Prospect>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<Value>,
}

/// Prospects one escalation may carry.
pub(crate) const MAX_PROSPECTS: usize = 5;
const MAX_PROSPECT_TEXT: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Idea {
    BuyCall,
    BuyPut,
}

/// One F&O prospect the gate hands the fno lane. The contract terms come
/// from the option universe, never from the model.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
pub(crate) struct Prospect {
    pub rank: usize,
    pub instrument_key: String,
    pub idea: Idea,
    pub strike: String,
    pub expiry: String,
    pub lot_size: u64,
    pub evidence: String,
    pub why: String,
}

/// Keep the prospects that name a contract in the option universe with a
/// matching idea, in the gate's order, at most `MAX_PROSPECTS`. Every other
/// entry is dropped with its reason.
pub(crate) fn validate_prospects(
    raw: &[Value],
    catalog: Option<&OptionCatalog>,
) -> (Vec<Prospect>, Vec<Value>) {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        instrument_key: String,
        idea: Idea,
        evidence: String,
        why: String,
    }
    let text = |value: &str| {
        let value = value.trim();
        (!value.is_empty() && value.chars().count() <= MAX_PROSPECT_TEXT).then(|| {
            crate::runtime::transcript::redact(&json!(value))
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
    };
    let mut kept: Vec<Prospect> = Vec::new();
    let mut dropped = Vec::new();
    for entry in raw {
        let key = entry["instrument_key"].as_str().unwrap_or_default();
        let reason = match serde_json::from_value::<Raw>(entry.clone()) {
            Err(_) => "prospect_invalid",
            Ok(_) if kept.len() >= MAX_PROSPECTS => "prospect_limit",
            Ok(raw) => match (
                catalog.and_then(|c| c.contracts.get(&raw.instrument_key)),
                text(&raw.evidence).zip(text(&raw.why)),
            ) {
                (None, _) => "prospect_not_in_option_universe",
                (_, None) => "prospect_invalid",
                (Some(_), _) if kept.iter().any(|p| p.instrument_key == raw.instrument_key) => {
                    "prospect_duplicate"
                }
                (Some(contract), Some((evidence, why))) => {
                    let idea = match contract.option {
                        InstrumentKind::Call => Idea::BuyCall,
                        _ => Idea::BuyPut,
                    };
                    if idea != raw.idea {
                        "prospect_idea_mismatch"
                    } else {
                        kept.push(Prospect {
                            rank: kept.len() + 1,
                            instrument_key: contract.key.clone(),
                            idea,
                            strike: contract.strike.amount().to_string(),
                            expiry: contract.expiry.to_string(),
                            lot_size: contract.lot_size,
                            evidence,
                            why,
                        });
                        continue;
                    }
                }
            },
        };
        dropped.push(dropped_prospect(key, reason));
    }
    (kept, dropped)
}

fn dropped_prospect(key: &str, reason: &str) -> Value {
    let key = key
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>();
    json!({"instrument_key":crate::runtime::transcript::redact(&json!(key)), "reason":reason})
}

impl LaneHost<'_> {
    fn verdict(&mut self, args: &Value) -> std::result::Result<Value, String> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            escalate: bool,
            reason: String,
            #[serde(default)]
            prospects: Vec<Value>,
        }
        let args: Args =
            serde_json::from_value(args.clone()).map_err(|_| "agent_verdict_invalid")?;
        let reason = args.reason.trim();
        if reason.is_empty() || reason.chars().count() > 400 {
            return Err("agent_verdict_invalid".into());
        }
        let (prospects, dropped) = if args.escalate {
            validate_prospects(&args.prospects, self.options)
        } else {
            let dropped = args
                .prospects
                .iter()
                .map(|entry| {
                    dropped_prospect(
                        entry["instrument_key"].as_str().unwrap_or_default(),
                        "gate_declined",
                    )
                })
                .collect();
            (Vec::new(), dropped)
        };
        let verdict = Verdict {
            escalate: args.escalate,
            reason: crate::runtime::transcript::redact(&json!(reason))
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            prospects,
            dropped: dropped.clone(),
        };
        self.verdict = Some(verdict.clone());
        let kept: Vec<&str> = verdict
            .prospects
            .iter()
            .map(|p| p.instrument_key.as_str())
            .collect();
        Ok(
            json!({"status":"recorded","escalate":verdict.escalate,"prospects":kept,"dropped":dropped}),
        )
    }

    fn strategy_select(&mut self, args: &Value) -> std::result::Result<Value, String> {
        if !self.bridge.cfg.runs_strategies() {
            return Err("strategy_execution_disabled".into());
        }
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            strategy_id: Option<String>,
            reason: String,
        }
        let parsed: Args =
            serde_json::from_value(args.clone()).map_err(|_| "agent_strategy_select_invalid")?;
        let reason = parsed.reason.trim();
        if reason.is_empty() || reason.chars().count() > 400 {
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
        let policy = self
            .bridge
            .cfg
            .strategy_policy()
            .map_err(|e| failure_reason(e.as_ref()))?;
        // Some strategy always runs while fallbacks are configured.
        if target.is_none() && !policy.fallback.is_empty() {
            return Err("agent_strategy_select_fallback_required".into());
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
        // A switch waits for the comparisons it needs. While a replay this
        // lane started for the session is still running, the refusal names the
        // tasks it awaits so the model can read them and choose next turn.
        if checked.strategy_id != previous {
            let awaiting = crate::runtime::harness::research::pending(
                self.bridge.c,
                self.bridge.c.session,
                Lane::Equity.as_str(),
            )
            .map_err(|_| "strategy_replay_jobs_unreadable".to_owned())?;
            if !awaiting.is_empty() {
                return Err(format!(
                    "agent_strategy_select_comparison_pending: {}",
                    awaiting.join(",")
                ));
            }
        }
        let pinned = checked.resolved.pinned.clone();
        let overridden = pinned.is_some() && pinned != checked.strategy_id;
        let intent = Selection {
            strategy_id: checked.strategy_id.clone(),
            reason: reason.to_owned(),
            previous: previous.clone(),
        };
        self.selection = Some(intent);
        Ok(json!({
            "status": "recorded",
            "applies": "when_this_turn_completes_ok",
            "selected": checked.strategy_id,
            "active_now": previous,
            "owner_pinned": pinned,
            "overridden_by_owner_pin": overridden,
        }))
    }

    fn plan(&mut self, args: &Value) -> std::result::Result<Value, String> {
        let (portfolio, instruments) = self.plan_inputs.ok_or("agent_plan_unavailable")?;
        match planner::validate_for_decision(
            &args.to_string(),
            portfolio,
            instruments,
            (self.clock)(),
        ) {
            Ok(verdicts) => {
                if planner::buys_cash(&verdicts) {
                    let error = "agent_fno_options_only".to_owned();
                    self.plan = Some(PlanAttempt::Refused {
                        plan: args.clone(),
                        error: error.clone(),
                    });
                    return Err(error);
                }
                let verdicts = json!(verdicts);
                self.plan = Some(PlanAttempt::Validated {
                    plan: args.clone(),
                    verdicts: verdicts.clone(),
                });
                Ok(json!({
                    "status":"validated",
                    "verdicts":verdicts,
                    "execution_authorized":false,
                    "note":"A validated plan is a proposal. The host decides execution against a fresh quote."
                }))
            }
            Err(error) => {
                let error = failure_reason(error.as_ref());
                self.plan = Some(PlanAttempt::Refused {
                    plan: args.clone(),
                    error: error.clone(),
                });
                Err(error)
            }
        }
    }
}

impl LaneHost<'_> {
    /// Record one skill review answer. Rust applies it after the turn.
    fn skill_verdict(&mut self, args: &Value) -> std::result::Result<Value, String> {
        let verdict: SkillVerdict =
            serde_json::from_value(args.clone()).map_err(|_| "agent_skill_verdict_invalid")?;
        let reason = verdict.reason.trim();
        if reason.is_empty()
            || reason.chars().count() > 400
            || !nivra_core::autoresearch::sha256_ok(&verdict.digest)
            || crate::runtime::transcript::redact(&json!(reason)).as_str() != Some(reason)
        {
            return Err("agent_skill_verdict_invalid".into());
        }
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
            None if tool.name == "verdict" => self.verdict(args),
            None if tool.name == "strategy_select" => self.strategy_select(args),
            None => self.plan(args),
        }
    }
    fn usage(&mut self, usage: &Usage) {
        if let Some(record) = self.on_usage.as_mut() {
            record(usage);
        }
    }
}
