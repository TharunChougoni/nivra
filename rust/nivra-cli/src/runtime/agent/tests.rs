use super::brief::{self, Brief, Facts, SessionFacts};
use super::check::FixtureBackend;
use super::lanes::{LaneRunner, TurnContext};
use super::protocol::TurnStatus;
use super::tools::{TOOLS, lane_definitions};
use super::*;
use crate::runtime::lane_queue::{self, MessageKind, MessageState};
use crate::runtime::web_tools::{HttpResponse, Transport};
use crate::runtime::workspace::WorkspaceScope;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::Instant;

/// The agent's side of the pipe, scripted per test. No process, no socket.
pub(crate) struct Peer {
    reader: BufReader<std::io::PipeReader>,
    writer: std::io::PipeWriter,
    calls: usize,
    /// The model the last turn request named; a real agent reports it back.
    model: Value,
}

impl Peer {
    fn send(&mut self, mut message: Value) {
        message["v"] = json!(1);
        writeln!(self.writer, "{message}").unwrap();
    }
    fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
    pub(crate) fn turn(&mut self) -> (String, Value) {
        let turn = self.recv();
        assert_eq!(turn["type"], "turn");
        self.model = turn["model"].clone();
        (turn["id"].as_str().unwrap().to_owned(), turn)
    }
    pub(crate) fn call(&mut self, turn: &str, name: &str, args: Value) -> Value {
        self.calls += 1;
        let call_id = format!("call-{}", self.calls);
        self.send(
            json!({"type":"tool_call","turn_id":turn,"call_id":call_id,"name":name,"args":args}),
        );
        let result = self.recv();
        assert_eq!(result["call_id"], call_id.as_str());
        result
    }
    fn message(&mut self, turn: &str, cost_usd: f64) {
        self.send(json!({"type":"event","turn_id":turn,"event":{"kind":"message","stop_reason":"toolUse","usage":{"input":100,"output":10,"cost_usd":cost_usd}}}));
    }
    pub(crate) fn finish(
        &mut self,
        turn: &str,
        status: &str,
        text: &str,
        calls: u64,
        cost_usd: f64,
    ) {
        self.send(json!({"type":"turn_result","id":turn,"status":status,"output":{"text":text},
            "usage":{"input":100*calls,"output":10*calls,"cache_read":50,"cache_write":0,"cost_usd":cost_usd,"calls":calls},
            "model":self.model["id"],"provider":self.model["provider"],"session_file":null,"prompt_sha256":"0".repeat(64)}));
    }
}

pub(crate) fn connect<T: Send + 'static>(
    script: impl FnOnce(&mut Peer) -> T + Send + 'static,
) -> (AgentClient, JoinHandle<T>) {
    let (from_rust, to_agent) = std::io::pipe().unwrap();
    let (from_agent, to_rust) = std::io::pipe().unwrap();
    let handle = std::thread::spawn(move || {
        let mut peer = Peer {
            reader: BufReader::new(from_rust),
            writer: to_rust,
            calls: 0,
            model: Value::Null,
        };
        peer.send(json!({"type":"ready","pi_version":"test","node":"test","pid":1}));
        script(&mut peer)
    });
    let client = AgentClient::connect(from_agent, to_agent, None, Instant::now()).unwrap();
    (client, handle)
}

/// Serves canned public responses so the web tools run without a socket.
struct FakeWeb;
impl Transport for FakeWeb {
    fn get(
        &mut self,
        url: &str,
        _headers: &[(&str, String)],
        _timeout_ms: u64,
        _max_bytes: u64,
    ) -> std::result::Result<HttpResponse, String> {
        let (content_type, body) = if url.starts_with("https://search.example.test/") {
            ("application/json", r#"{"results":[]}"#)
        } else if url.starts_with("https://news.example.test/feed") {
            (
                "application/rss+xml",
                "<rss><channel><item><title>Results</title><link>https://news.example.test/a</link></item></channel></rss>",
            )
        } else {
            ("text/html", "<html><body>Quarterly results</body></html>")
        };
        Ok(HttpResponse {
            status: 200,
            content_type: Some(content_type.into()),
            location: None,
            bytes: body.as_bytes().to_vec(),
        })
    }
}

fn lane_settings(daily_calls: u64, daily_cost_usd: f64) -> LaneSettings {
    LaneSettings {
        model: ModelSpec {
            provider: "openai-codex".into(),
            id: "gpt-6.1-sol".into(),
            thinking: None,
        },
        fallback: None,
        daily_calls,
        daily_cost_usd,
        turn_timeout_ms: 10_000,
        max_tool_calls: 40,
        compact_at_tokens: None,
    }
}

pub(crate) fn settings(daily_calls: u64, daily_cost_usd: f64) -> AgentSettings {
    AgentSettings {
        node: "/usr/bin/node".into(),
        entry: "/opt/nivra/agent/dist/src/main.js".into(),
        agent_dir: "/var/lib/nivra/pi".into(),
        prompts: None,
        mode: AgentMode::Shadow,
        pass_env: Vec::new(),
        triggers: None,
        lanes: Lane::ALL
            .into_iter()
            .map(|lane| (lane, lane_settings(daily_calls, daily_cost_usd)))
            .collect(),
    }
}

/// Every reviewed capability on, so every bridged tool is published.
pub(crate) fn all_tools(dir: &std::path::Path) -> (Config, planner::PlannerConfig) {
    use crate::runtime::harness::research::{
        CandidateComputeSettings, CandidateDataset, CandidateDatasetKind, ResearchSettings,
    };
    let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir);
    let fragment: Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/decision-evidence.fragment.json"
    ))
    .unwrap();
    cfg.decision_evidence =
        Some(serde_json::from_value(fragment["decision_evidence"].clone()).unwrap());
    let install_hash = crate::runtime::digest(b"print(1)");
    cfg.workspace = Some(
        serde_json::from_value(json!({
            "enabled":true,
            "install_allowlist":[{"name":"scan.py","sha256":install_hash}]
        }))
        .unwrap(),
    );
    cfg.web_tools = Some(
        serde_json::from_value(json!({"enabled":true,"provider":"searxng",
            "search_url":"https://search.example.test/search","news_feeds":["https://news.example.test/feed"],
            "min_interval_ms":0}))
        .unwrap(),
    );
    cfg.research_tools = Some(ResearchSettings {
        queue: dir.join("research.sqlite"),
        stage_root: dir.join("research-stage"),
        task_ttl_ms: 3_600_000,
        termination_grace_ms: 5_000,
        library_max_candidates: None,
        admission_limits: Some(nivra_store::research_jobs::AdmissionLimits {
            max_trials_per_input: 40,
            max_session_trials: 100,
        }),
        library_max_bytes: None,
        quote_capture: Some(crate::runtime::harness::research::QuoteCaptureSettings {
            enabled: true,
            max_rows: 64,
        }),
        candidate_compute: Some(CandidateComputeSettings {
            enabled: true,
            sandbox: nivra_sandbox::SandboxConfig {
                wall_ms: 2_000,
                ..Default::default()
            },
            max_source_bytes: 262_144,
            max_params_bytes: 65_536,
            wall_millis: 120_000,
            unit_tasks: 16,
            unit_memory_bytes: 512 * 1024 * 1024,
            unit_cpu_millis: 0,
            unit_wall_millis: 0,
            datasets: vec![CandidateDataset {
                dataset_id: "current_session_features_v1".into(),
                kind: CandidateDatasetKind::CurrentSessionFeatures,
            }],
            strategy: Some(
                crate::runtime::harness::research::CandidateStrategySettings {
                    enabled: true,
                    abi: "strategy_actions_luau_v1".into(),
                    max_quote_events: 100,
                    max_observations: 1_000,
                    max_tape_bytes: 1_048_576,
                    max_wall_ms: 20_000,
                    max_archive_window_days:
                        crate::runtime::harness::research::default_archive_window_days(),
                    recent_archive_sessions: 3,
                    decision_latency_ms: None,
                    replay_universe_size:
                        crate::runtime::harness::research::default_replay_universe_size(),
                },
            ),
        }),
        registrations: Vec::new(),
    });
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        ..Default::default()
    });
    cfg.autoresearch = Some(crate::runtime::autoresearch::AutoresearchSettings {
        enabled: true,
        ..Default::default()
    });
    // The turn guard refuses a policy that differs from the reviewed file.
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    (c, cfg)
}

fn instrument(key: &str) -> Value {
    json!({"key":key,"symbol":key.rsplit('|').next().unwrap(),"series":"EQ","tick":"0.05"})
}

pub(crate) fn context(cash: &str) -> TurnContext {
    let bundle = json!({
        "session":"2026-10-16",
        "allowlist":[instrument("NSE_EQ|A"),instrument("NSE_EQ|B")],
        "discovery":{"prospects":[{"instrument_key":"NSE_EQ|A","symbol":"A","sample_change_bps":12.5,"bid":"100","ask":"100.05","bid_units":10,"ask_units":12,"quote_age_ms":100,"screening_age_ms":200,"observed_ms":123,"screening_reason":"move"}],"market_median_bps":5.0},
        "historical_features":[{"instrument":instrument("NSE_EQ|A"),"history_as_of":"2026-10-15","history_current":true,"return_20d":0.1,"liquidity":"100000"}],
        "cash":cash,"positions":{},
        "book_state":{"halted":false,"stopped":false,"closed":false},
        "decision_history":{"session":"2026-10-16","session_open_ms":0,"now_ms":123,
            "accounting":"fixture","unavailable_reason":null,"decisions":[
                {"kind":"strategy_select","at_ms":100,"decision_id":"fallback:momentum","basis":"fallback",
                 "reason":"fixture choice","fills":0}],
            "strategies":[{"strategy_id":"fallback:momentum","outcomes":{"filled":1},
                "evaluations":1,"applied_actions":1,"refused_actions":0,"fills":0,
                "ran":true,"lost_this_session":false}]},
        "trigger":{"kind":"schedule","reason":"test","observed_ms":123}
    });
    let mut portfolio = crate::runtime::tests::test_portfolio();
    portfolio.cash = nivra_core::finance::Amount::parse(cash).unwrap();
    TurnContext {
        bundle,
        backend: Box::new(FixtureBackend {
            snapshot: Some(json!({"quotes":[],"execution_authorized":false})),
            intraday: Some(json!({"instruments":[]})),
        }),
        portfolio,
        web: Box::new(FakeWeb),
    }
}

pub(crate) fn fixture_agent(client: AgentClient) -> Agent {
    let mut client = Some(client);
    Agent::new(Box::new(move || {
        client.take().ok_or_else(|| "fixture_agent_exited".into())
    }))
}

fn fixture_brief(context: &TurnContext, now_ms: i64) -> Brief {
    Brief::build(
        &Facts {
            session: SessionFacts {
                date: "2026-10-16".into(),
                phase: triggers::Phase::Open,
                minute: 600,
                now_ms,
            },
            portfolio: &context.portfolio,
            ranking: &[],
            memory: None,
            execution: "shadow_never_executed",
            regime: None,
        },
        brief::budget(Lane::Desk, &Default::default(), 100, 10.0),
        Value::Null,
        &[],
    )
    .unwrap()
}

fn read_brief(turn: &Value) -> Value {
    serde_json::from_str(turn["brief"].as_str().unwrap()).unwrap()
}

fn args(name: &str) -> Value {
    let task = json!({"task_id":"a".repeat(64),"revision":1});
    match name {
        "evidence" => json!({"evidence_id":"portfolio"}),
        "snapshot" | "features" | "intraday" => json!({"instrument_keys":["NSE_EQ|A"]}),
        "prospects" => json!({"limit":1,"sort":null}),
        "rank" => json!({"sort_by":null,"order":null,"limit":1,"min_liquidity":null}),
        "portfolio" | "session" => json!({}),
        "decisions" => json!({"limit":1}),
        "analysis" => {
            json!({"task_key":"gap-fade","goal":"Does the gap fade?","analysis_id":"none","dataset_id":"none"})
        }
        "strategy_select" => json!({"strategy_id":null,"reason":"stand down in fixture"}),
        "research" => {
            json!({"question":"Does the gap fade survive costs?","refs":["2026-11-20","NSE_EQ|INE0ECP01024"]})
        }
        "research_status" | "research_result" | "research_cancel" | "backtest_status"
        | "backtest_result" | "backtest_cancel" => task,
        "quotes" => json!({"instrument_keys":["NSE_EQ|A"],"from_ms":0,"to_ms":1}),
        "backtest" => {
            json!({"task_key":"cand-1","hypothesis":"momentum","source":"def score(f):\n    return 0\n",
            "params":"{}","dataset_id":"current_session_features_v1","training_from_ms":0,"training_to_ms":1,
            "selection_from_ms":2,"selection_to_ms":3})
        }
        "strategy_compare" => json!({"from_ms":null,"to_ms":null}),
        "strategy_comparison" => json!({"task_id":"compare-0123456789abcdef"}),
        "list" => json!({"path":null}),
        "read" => json!({"path":"notes/brief.md"}),
        "search" => json!({"query":"RELIANCE results"}),
        "fetch" => json!({"url":"https://news.example.test/a"}),
        "news" => json!({"query":null}),
        "research_history" => {
            json!({"family":null,"mechanism":null,"parent_experiment_id":null,"before_id":null,"limit":null})
        }
        "shadow_status" => json!({"candidate":null}),
        "idea_record" => json!({"family":"breakout","regime":"trend","mechanism":"volume breakout",
            "hypothesis":"Breakouts on volume continue","falsifier":"No gain over cash","comparator":"cash",
            "parent_experiment_id":null}),
        "option_compare" => {
            json!({"ranking":"gate","hypothesis":"The frozen gate reproduces the control."})
        }
        "option_backtest" => {
            json!({"source_path":"strategies/cand-1/draft.luau","params":"{}","release":"nifty_options_minute","from":null,"to":null,"spread_bps":10})
        }
        "minute_backtest" => {
            json!({"source_path":"strategies/cand-1/draft.luau","params":"{}","from":"2026-06-01","to":"2026-06-30","top_liquid":50})
        }
        "finding_record" => {
            json!({"experiment_id":1,"kind":"negative","observation":"lost to cash",
            "scope":"daily bars","limitation":"one window","next_test":"tighter exit"})
        }
        _ => panic!("no fixture args for {name}"),
    }
}

/// Whether a published string property takes `value`: its length bounds and a
/// pattern of `|` alternatives, each a literal prefix and `[a-f0-9]{n}`.
fn schema_accepts(tool: &Value, property: &str, value: &str) -> bool {
    let schema = &tool["parameters"]["properties"][property];
    let length = value.len() as u64;
    let pattern = schema["pattern"].as_str().unwrap();
    let pattern = pattern
        .strip_prefix('^')
        .unwrap()
        .strip_suffix('$')
        .unwrap();
    let pattern = pattern
        .strip_prefix('(')
        .and_then(|inner| inner.strip_suffix(')'))
        .unwrap_or(pattern);
    schema["minLength"].as_u64().is_none_or(|min| length >= min)
        && schema["maxLength"].as_u64().is_none_or(|max| length <= max)
        && pattern.split('|').any(|part| {
            let (prefix, count) = part.split_once("[a-f0-9]{").unwrap();
            let count: usize = count.strip_suffix('}').unwrap().parse().unwrap();
            value.strip_prefix(prefix).is_some_and(|id| {
                id.len() == count && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
        })
}

/// Failure modes: a lane allowlisted tool missing from what pi registers, a
/// pi name that no Rust executor serves, a tool leaking into another lane,
/// and a bridge that answers without reaching the existing executor (or
/// bypasses its validation).
#[test]
fn every_lane_tool_round_trips_through_the_bridge() {
    // `nivra agent-check` loads this fixture at run time only, so a config
    // shape change would otherwise break it without failing any test.
    let fixture: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/agent-check.json"
        ))
        .unwrap(),
    )
    .unwrap();
    serde_json::from_value::<planner::PlannerConfig>(fixture["planner"].clone())
        .expect("agent-check fixture planner matches the current planner shape");
    serde_json::from_value::<Config>(fixture["paper"].clone())
        .expect("agent-check fixture paper config matches the current config shape");
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    let settings = settings(100, 10.0);
    let clock = || 1_760_600_000_000_i64;
    // Without registered jobs or captured quotes the executors return their
    // resource-specific errors. Lane authority and schema validation run first.
    let expected = |name: &str| -> std::result::Result<(), &'static str> {
        match name {
            "analysis" => Err("research_unregistered_alias"),
            "research_status" | "research_result" | "research_cancel" | "bar_job" => {
                Err("research_queue_unavailable")
            }
            // A comparison needs a running strategy to be the incumbent, and
            // reads only a comparison task this book queued.
            "strategy_compare" => Err("comparison_incumbent_required"),
            "strategy_comparison" => Err("candidate_task_unavailable"),
            "quotes" => Err("scorer_snapshots_unavailable"),
            "finding_record" => Err("research_experiment_unknown"),
            // The fixture never writes the script, so the screen stops at the read.
            "minute_backtest" => Err("workspace_missing"),
            _ => Ok(()),
        }
    };
    let workspace = cfg.workspace.as_ref().unwrap();
    // The book's workspace and the persistent research workspace both hold the note.
    for scope in [WorkspaceScope::Decision, WorkspaceScope::ResearchSandbox] {
        crate::runtime::workspace::execute_scoped(
            &c.directory,
            workspace,
            scope,
            crate::runtime::workspace::WorkspaceOp::Write {
                path: "notes/brief.md".into(),
                text: "gap fade notes".into(),
            },
        )
        .unwrap();
    }
    let mut mismatches = Vec::new();
    for lane in Lane::ALL {
        let published: Vec<String> = lane_definitions(&cfg, lane, true)
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        let allowlist: Vec<String> = TOOLS
            .iter()
            .filter(|tool| tool.lanes.contains(&lane))
            .map(|tool| tool.name.to_owned())
            .collect();
        assert_eq!(
            published, allowlist,
            "{lane:?} registers its whole allowlist"
        );
        let (client, peer) = connect(|peer| {
            let (id, turn) = peer.turn();
            let mut replies = Vec::new();
            let mut replay = Value::Null;
            for tool in turn["tools"].as_array().unwrap() {
                let name = tool["name"].as_str().unwrap();
                let mut input = args(name);
                // The job tools read the task `backtest` just answered with, and
                // pi checks that ID against the published schema first.
                if name.starts_with("backtest_") {
                    let bars = input["task_id"].as_str().unwrap();
                    assert!(schema_accepts(tool, "task_id", bars), "{name} {bars}");
                    if name == "backtest_status" {
                        replies.push(("bar_job".into(), peer.call(&id, name, input.clone())));
                    }
                    input = json!({"task_id":replay["task_id"],"revision":replay["revision"]});
                    let task = input["task_id"].as_str().unwrap();
                    assert!(schema_accepts(tool, "task_id", task), "{name} {task}");
                }
                let reply = peer.call(&id, name, input);
                if name == "backtest" {
                    replay = reply["output"].clone();
                }
                replies.push((name.to_owned(), reply));
            }
            // The strategy folder of an accepted backtest opens at once, with or
            // without a report.
            if turn["lane"] == "research" {
                let cwd = std::path::Path::new(turn["native_tools"]["cwd"].as_str().unwrap());
                for path in ["strategies/cand-1/versions", "strategies/cand-1/replays"] {
                    assert!(cwd.join(path).is_dir(), "{path}");
                }
            }
            // A tool from outside the lane is refused before any executor.
            let foreign = match turn["lane"].as_str().unwrap() {
                "desk" => "finding_record",
                "review" => "backtest",
                _ => "strategy_select",
            };
            replies.push(("foreign".into(), peer.call(&id, foreign, json!({}))));
            peer.finish(&id, "ok", "done", 1, 0.0);
            replies
        });
        let mut context = context("5000");
        let mut agent = fixture_agent(client);
        let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
        let turn = runner
            .turn(lane, json!({"kind":"test"}), json!({}), &mut context)
            .unwrap();
        assert_eq!(turn.outcome.status, TurnStatus::Ok);
        for (name, reply) in peer.join().unwrap() {
            if name == "foreign" {
                assert_eq!(reply["error"], "agent_tool_not_in_lane");
                continue;
            }
            let observed = match reply["ok"].as_bool() {
                Some(true) => Ok(()),
                _ => Err(reply["error"].as_str().unwrap_or_default().to_owned()),
            };
            if observed != expected(&name).map_err(str::to_owned) {
                mismatches.push(format!("{lane:?} {name}: {observed:?}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{mismatches:#?}");
    // Without the decision-evidence policy every intraday call would fail, and
    // without `strategy_execution` no `strategy_select` tool is offered.
    let mut bare = cfg.clone();
    bare.decision_evidence = None;
    bare.strategy_execution = None;
    for lane in Lane::ALL {
        assert!(
            lane_definitions(&bare, lane, true)
                .unwrap()
                .iter()
                .all(|tool| tool["name"] != "intraday" && tool["name"] != "strategy_select")
        );
    }
}

/// Failure modes: a desk or review turn that gets a shell, a bridged tool
/// that shadows a native one, a native call missing from the turn journal, and
/// native calls that use up the bridged tool allowance.
#[test]
fn only_the_research_lane_gets_pi_coding_tools_and_they_are_journaled() {
    use super::tools::NATIVE_TOOLS;
    use std::os::unix::fs::PermissionsExt;

    assert!(
        include_str!("../../../../../agent/src/protocol.ts").contains(&format!("{NATIVE_TOOLS:?}")),
        "the agent enables the same native tools"
    );
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    let mut settings = settings(100, 10.0);
    settings
        .lanes
        .get_mut(&Lane::Research)
        .unwrap()
        .max_tool_calls = 1;
    let clock = || 1_760_600_000_000_i64;
    let (client, peer) = connect(|peer| {
        let mut turns = Vec::new();
        for _ in Lane::ALL {
            let (id, turn) = peer.turn();
            let research = turn["lane"] == "research";
            let refused = peer.call(&id, "bash", json!({}));
            assert_eq!(refused["error"], "agent_tool_not_in_lane");
            if research {
                for (call, error) in [("write", false), ("bash", true)] {
                    peer.send(
                        json!({"type":"event","turn_id":id,"event":{"kind":"tool_end",
                        "pi_call_id":format!("pi-{call}"),"name":call,"is_error":error,
                        "duration_ms":7,"native":true}}),
                    );
                }
                let spent = peer.call(&id, "session", json!({}));
                assert_eq!(spent["error"], "agent_tool_budget_exhausted");
            }
            peer.finish(&id, "ok", "done", 1, 0.0);
            turns.push(turn);
        }
        turns
    });
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let mut research_calls = Vec::new();
    for lane in Lane::ALL {
        let turn = runner
            .turn(
                lane,
                json!({"kind":"test"}),
                json!({}),
                &mut context("5000"),
            )
            .unwrap();
        assert_eq!(turn.outcome.status, TurnStatus::Ok);
        if lane == Lane::Research {
            research_calls = turn.outcome.tool_calls;
        }
    }
    for turn in peer.join().unwrap() {
        let names: Vec<_> = turn["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        if turn["lane"] == "research" {
            let cwd = std::path::Path::new(turn["native_tools"]["cwd"].as_str().unwrap());
            assert!(cwd.ends_with("research/workspace"));
            let mode = std::fs::metadata(cwd).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            assert!(
                names.iter().all(|name| !NATIVE_TOOLS.contains(name)),
                "{names:?}"
            );
            for gone in ["list", "run", "install"] {
                assert!(!names.contains(&gone), "{gone} duplicates a native tool");
            }
            for kept in ["backtest", "research_history", "quotes", "shadow_status"] {
                assert!(names.contains(&kept), "{kept}");
            }
        } else {
            assert!(turn.get("native_tools").is_none(), "{}", turn["lane"]);
            assert!(names.contains(&"list") && names.contains(&"read"));
        }
    }
    let calls: Vec<_> = research_calls
        .iter()
        .map(|call| (call.name.as_str(), call.native, call.ok))
        .collect();
    assert_eq!(
        calls,
        [
            ("bash", false, false),
            ("write", true, true),
            ("bash", true, false),
            ("session", false, false)
        ]
    );
    let journal = std::fs::read_to_string(lanes::root(&c).join("turns.ndjson")).unwrap();
    assert!(journal.contains(r#""call_id":"pi-write""#), "{journal}");
    // Without a workspace there is nowhere to work, so no native tools either.
    let mut bare = cfg.clone();
    bare.workspace = None;
    let (client, peer) = connect(|peer| {
        let (id, turn) = peer.turn();
        peer.finish(&id, "ok", "done", 1, 0.0);
        turn
    });
    let mut agent = fixture_agent(client);
    LaneRunner::new(&mut agent, &settings, &c, &bare, &clock)
        .turn(
            Lane::Research,
            json!({"kind":"test"}),
            json!({}),
            &mut context("5000"),
        )
        .unwrap();
    assert!(peer.join().unwrap().get("native_tools").is_none());
}

/// Failure modes: a research request that never reaches a research turn, an
/// answer that never reaches the next desk brief, and an answer delivered
/// twice.
#[test]
fn request_research_reaches_a_research_turn_and_the_next_desk_brief() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    let settings = settings(100, 10.0);
    let clock = || 1_760_600_000_000_i64;
    let question = "Does the gap fade survive costs?";
    let (client, peer) = connect(move |peer| {
        let (decision, brief) = peer.turn();
        assert_eq!(read_brief(&brief)["research_updates"], json!([]));
        let queued = peer.call(&decision, "research", args("research"));
        peer.finish(&decision, "ok", "asked research", 4, 0.03);
        let (research, brief) = peer.turn();
        assert_eq!(brief["lane"], "research");
        assert_eq!(read_brief(&brief)["task"]["question"], question);
        assert!(
            brief["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["name"] != "research")
        );
        peer.finish(&research, "ok", "Gap fades only before costs.", 2, 0.02);
        let (next, brief) = peer.turn();
        let updates = read_brief(&brief)["research_updates"].clone();
        peer.finish(&next, "ok", "holding", 1, 0.01);
        (queued, updates)
    });
    let mut context = context("5000");
    let costs = crate::runtime::tests::test_costs();
    context.portfolio.fee_schedule = Some(
        nivra_core::finance::FeeSchedule::new(costs.clone())
            .with_segment(nivra_core::market::Segment::NseFo, costs.clone()),
    );
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let brief = fixture_brief(&context, clock());
    let book = serde_json::to_value(&brief).unwrap()["book"].clone();
    assert_eq!(book["paper_costs"], serde_json::to_value(&costs).unwrap());
    assert_eq!(
        book["paper_costs_by_segment"]["NSE_FO"],
        serde_json::to_value(&costs).unwrap()
    );
    runner
        .desk(json!({"kind":"schedule"}), brief.clone(), &mut context)
        .unwrap();
    let research = runner
        .research_requests(&json!({"kind":"request"}), &brief, &mut context)
        .unwrap();
    let next = runner
        .desk(json!({"kind":"quiet"}), brief.clone(), &mut context)
        .unwrap();
    let (queued, updates) = peer.join().unwrap();

    assert_eq!(queued["output"]["state"], "queued");
    assert_eq!(research.len(), 1);
    assert_eq!(updates.as_array().unwrap().len(), 1);
    assert_eq!(updates[0]["kind"], "research_result");
    assert_eq!(updates[0]["request_id"], queued["output"]["request_id"]);
    assert_eq!(updates[0]["summary"], "Gap fades only before costs.");
    assert_eq!(next.outcome.status, TurnStatus::Ok);
    let db = lane_queue::open_file(&c.directory.join("model/agent/requests.sqlite")).unwrap();
    let request = lane_queue::load(&db, queued["output"]["request_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(request.state, MessageState::Done);
    assert!(runner.requests.updates(clock()).unwrap().is_empty());
    let artifact = c
        .directory
        .join("model")
        .join(match &updates[0]["artifact_ref"] {
            Value::String(path) => path,
            other => panic!("artifact_ref {other}"),
        });
    assert!(
        std::fs::read_to_string(artifact)
            .unwrap()
            .contains("Gap fades")
    );
    let spent: Value =
        serde_json::from_slice(&std::fs::read(c.directory.join("model/agent/usage.json")).unwrap())
            .unwrap();
    assert_eq!(spent["lanes"]["desk"]["calls"], 5);
    assert_eq!(spent["lanes"]["research"]["calls"], 2);
}

#[test]
fn research_claim_checks_expiry_at_the_claim_clock() {
    use crate::runtime::harness::LaneRequests;

    for (claim_at, accepted) in [(199, true), (200, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (c, _) = all_tools(dir.path());
        let requests = requests::Requests::new(
            &c,
            &triggers::ResearchTriggers {
                request_ttl_ms: 100,
                ..Default::default()
            },
        );
        let posted = requests
            .post("decision-1", "Check evidence", Vec::new(), 100)
            .unwrap();
        let id = posted["request_id"].as_str().unwrap();
        assert_eq!(requests.queued(199, 4).unwrap()[0].id, id);
        assert_eq!(
            requests.claim(id, "research-1-1-1", claim_at).unwrap(),
            accepted
        );
        let status = requests.status(id).unwrap().unwrap();
        if accepted {
            assert_eq!(status["state"], "running");
            assert_eq!(status["turn_id"], "research-1-1-1");
        } else {
            assert_eq!(status["state"], "cancelled");
            assert_eq!(status["reason"], "expired");
            assert!(status["turn_id"].is_null());
        }
        assert!(requests.result(id).unwrap().unwrap()["answer"].is_null());
        assert!(requests.updates(claim_at).unwrap().is_empty());
    }
}

#[test]
fn research_publication_failure_rolls_back_and_preserves_the_answer() {
    use crate::runtime::harness::LaneRequests;

    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    let settings = settings(100, 10.0);
    let clock = || 1_760_600_000_000_i64;
    let (client, peer) = connect(|peer| {
        let (research, _) = peer.turn();
        peer.finish(&research, "ok", "Verified fixture answer", 1, 0.01);
    });
    let mut context = context("5000");
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let posted = runner
        .requests
        .post("decision-1", "Check evidence", Vec::new(), clock())
        .unwrap();
    let id = posted["request_id"].as_str().unwrap();
    let mut db = lane_queue::open_file(&c.directory.join("model/agent/requests.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_completion BEFORE UPDATE OF state ON lane_messages
         WHEN NEW.state='done'
         BEGIN SELECT RAISE(ABORT,'injected private database detail'); END;",
    )
    .unwrap();
    let turns = runner
        .research_requests(
            &json!({"kind":"request"}),
            &fixture_brief(&context, clock()),
            &mut context,
        )
        .unwrap();
    peer.join().unwrap();

    assert_eq!(turns.len(), 1);
    assert_ne!(turns[0].outcome.status, TurnStatus::Ok);
    assert_eq!(
        turns[0].outcome.error.as_deref(),
        Some("agent_research_answer_failed")
    );
    let result = runner.requests.result(id).unwrap().unwrap();
    assert_eq!(result["request"]["state"], "failed");
    assert_eq!(result["request"]["reason"], "turn_failed");
    assert!(result["answer"].is_null());
    assert!(runner.requests.updates(clock()).unwrap().is_empty());
    let published: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM lane_messages WHERE kind='research_result'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(published, 0);
    let artifact = c
        .directory
        .join("model/agent/research")
        .join(format!("{id}.json"));
    let answer: Value = serde_json::from_slice(&std::fs::read(artifact).unwrap()).unwrap();
    assert_eq!(answer["request_id"], id);
    assert_eq!(answer["text"], "Verified fixture answer");
    assert_eq!(answer["turn_id"], turns[0].outcome.id);
    let journal = std::fs::read_to_string(c.directory.join("model/agent/turns.ndjson")).unwrap();
    let receipt: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!(receipt["status"], "error");
    assert_eq!(receipt["error"], "agent_research_answer_failed");

    // A pre-fix journal can already contain the result of a failed request.
    let body = lane_queue::MessageBody::ResearchResult {
        request_id: Some(id.to_owned()),
        research_id: turns[0].outcome.id.clone(),
        summary: "Legacy answer".into(),
        artifact_ref: format!("agent/research/{id}.json"),
        output_sha256: crate::runtime::digest(b"Legacy answer"),
    };
    lane_queue::post(&mut db, &c.session.to_string(), id, &body, clock(), 100, 4).unwrap();
    assert!(runner.requests.updates(clock()).unwrap().is_empty());
}

/// Failure modes: a turn that keeps spending after pi reports the lane's
/// daily allowance is gone, a next turn that still calls the model, a
/// research turn that blocks a waiting decision, and an agent crash that
/// hangs the controller.
#[test]
fn budgets_preemption_and_agent_exit_stop_turns() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    let settings = settings(10, 1.0);
    assert!(settings.validate().is_ok());
    let mut unbounded = settings.clone();
    unbounded
        .lanes
        .get_mut(&Lane::Research)
        .unwrap()
        .daily_calls = 0;
    assert!(
        unbounded.validate().is_err(),
        "a lane needs a positive call budget"
    );
    let clock = || 1_760_600_000_000_i64;
    let (client, peer) = connect(|peer| {
        let (id, _) = peer.turn();
        peer.message(&id, 0.6);
        peer.message(&id, 0.6);
        let abort = peer.recv();
        peer.finish(&id, "ok", "", 2, 1.2);
        let (research, _) = peer.turn();
        peer.message(&research, 0.1);
        let preempted = peer.recv();
        peer.finish(&research, "aborted", "", 1, 0.1);
        (abort, preempted)
    });
    let mut context = context("5000");
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let spent = runner
        .turn(Lane::Desk, json!({}), json!({}), &mut context)
        .unwrap();
    assert_eq!(spent.outcome.status, TurnStatus::Aborted);
    let refused = runner
        .turn(Lane::Desk, json!({}), json!({}), &mut context)
        .err()
        .unwrap();
    assert_eq!(refused.to_string(), "agent_budget_exhausted");
    use crate::runtime::harness::LaneRequests;
    // A credential-shaped request is refused; diagnostics keep where the
    // guard matched and never the matched text.
    let blocked = runner
        .requests
        .post(
            "decision-1",
            "Use Bearer abc9 now",
            vec!["ok".into()],
            clock(),
        )
        .unwrap_err();
    assert_eq!(blocked.to_string(), "research_request_secret_refused");
    // Turn ids and words that end in `sk-` pass; a key passes nowhere, not even
    // glued to a word or an escaped newline.
    let redact = |text: &str| crate::runtime::transcript::redact(&json!(text));
    for plain in [
        "desk-1760600000000-1354527-1",
        "a risk-off day",
        "task-id 7",
    ] {
        assert_eq!(redact(plain), plain);
    }
    for secret in [
        "sk-a1",
        "use \"sk-a1\"",
        "line\\nsk-proj-a1b2c3d4e5f6g7h8i9",
        "keysk-a1b2c3d4e5f6g7h8i9j0",
    ] {
        assert_eq!(redact(secret), "[redacted]", "{secret}");
    }
    let guard = std::fs::read_to_string(c.directory.join("diagnostics.ndjson")).unwrap();
    assert!(!guard.contains("abc9"));
    assert_eq!(
        serde_json::from_str::<Value>(guard.trim_end()).unwrap(),
        json!({"at_ms":clock(),"event":"secret_guard","site":"research_request",
            "action":"blocked","turn_id":"decision-1","count":1,
            "matches":[{"class":"bearer_prefix","field":"$.question","length":19,"offset":4}]})
    );
    runner
        .requests
        .post("decision-1", "Is the gap real?", Vec::new(), clock())
        .unwrap();
    let brief = fixture_brief(&context, clock());
    // A decision trigger arrives while the research turn runs.
    let preempt = runner.preempt.clone();
    let waiting = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        preempt.store(true, Ordering::Release);
    });
    let research = runner
        .research_requests(&json!({"kind":"request"}), &brief, &mut context)
        .unwrap();
    waiting.join().unwrap();
    let (abort, preempted) = peer.join().unwrap();
    assert_eq!(abort["type"], "abort");
    assert_eq!(abort["reason"], "agent_budget_exhausted");
    assert_eq!(preempted["reason"], "agent_preempted");
    assert_eq!(research[0].outcome.status, TurnStatus::Aborted);
    let db = lane_queue::open_file(&c.directory.join("model/agent/requests.sqlite")).unwrap();
    let failed = lane_queue::list(
        &db,
        &c.session.to_string(),
        &[MessageKind::ResearchRequest],
        MessageState::Failed,
        clock(),
        4,
    )
    .unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(
        failed[0].reason,
        Some(lane_queue::TransitionReason::Interrupted)
    );
    // The session's diagnostics tie the preempted turn to the request's
    // durable queue outcome.
    let research_id = &research[0].outcome.id;
    assert_eq!(failed[0].turn_id.as_ref(), Some(research_id));
    let diagnostics = std::fs::read_to_string(c.directory.join("diagnostics.ndjson")).unwrap();
    let preemption: Value = serde_json::from_str(
        diagnostics
            .lines()
            .find(|line| line.contains("research_request_failed"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        preemption,
        json!({"at_ms":clock(),"event":"research_request_failed","turn_id":research_id,
            "request_id":failed[0].id,"turn_error":"agent_preempted",
            "queue_state":"failed","queue_reason":"interrupted"})
    );
    drop(runner);
    // A slow tool call must not block turn_timeout_ms or emit a stale tool_result after abort.
    struct SlowHost;
    impl super::client::ToolHost for SlowHost {
        fn call(
            &mut self,
            _call_id: &str,
            _name: &str,
            _args: &Value,
        ) -> std::result::Result<Value, String> {
            std::thread::sleep(std::time::Duration::from_millis(250));
            Ok(json!({"ok":true}))
        }
    }
    let (mut slow_client, slow_peer) = connect(|peer| {
        let (id, _) = peer.turn();
        peer.send(
            json!({"type":"tool_call","turn_id":id,"call_id":"slow-1","name":"quotes","args":{}}),
        );
        let abort = peer.recv();
        assert_eq!(abort["type"], "abort");
        assert_eq!(abort["reason"], "agent_turn_timeout");
        peer.finish(&id, "aborted", "", 0, 0.0);
        abort
    });
    let mut slow_req = super::client::TurnRequest {
        id: "research-slow-timeout".into(),
        lane: Lane::Research,
        session: super::protocol::SessionRef {
            date: c.session.to_string(),
            dir: c.directory.display().to_string(),
            skills_dir: None,
        },
        model: settings.lane(Lane::Research).unwrap().model.clone(),
        fallback: None,
        trigger: json!({"kind":"agenda"}),
        brief: json!({}),
        tools: Vec::new(),
        native_tools: None,
        compact_at_tokens: None,
    };
    slow_req.tools.clear();
    let slow_outcome = slow_client
        .run_turn(
            &slow_req,
            &mut SlowHost,
            &super::protocol::Usage::default(),
            super::client::Allowance {
                calls: 10,
                cost_usd: 1.0,
                max_tool_calls: 10,
                timeout: std::time::Duration::from_millis(40),
            },
            &|| false,
        )
        .unwrap();
    slow_peer.join().unwrap();
    assert_eq!(slow_outcome.status, TurnStatus::Aborted);
    assert_eq!(slow_outcome.error.as_deref(), Some("agent_turn_timeout"));
    assert_eq!(slow_outcome.tool_calls.len(), 1);
    let _ = slow_client.shutdown();
    // An agent that dies mid-turn ends the turn with an error, not a hang,
    // and what pi already reported stays charged.
    let (client, peer) = connect(|peer| {
        let (id, _) = peer.turn();
        peer.message(&id, 0.25);
    });
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let exited = runner
        .turn(Lane::Review, json!({}), json!({}), &mut context)
        .unwrap();
    peer.join().unwrap();
    assert_eq!(exited.outcome.status, TurnStatus::Error);
    assert_eq!(exited.outcome.error.as_deref(), Some("agent_exited"));
    let spent: Value =
        serde_json::from_slice(&std::fs::read(c.directory.join("model/agent/usage.json")).unwrap())
            .unwrap();
    assert_eq!(spent["lanes"]["review"]["cost_usd"], 0.25);
}

#[test]
fn a_fallback_switch_is_journalled_and_charged_but_refused_after_a_served_tool() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    let mut settings = settings(10, 1.0);
    let fallback = ModelSpec {
        provider: "mistral".into(),
        id: "deepseek-v4-1-flash-1017".into(),
        thinking: Some("high".into()),
    };
    let decision = settings.lanes.get_mut(&Lane::Desk).unwrap();
    decision.fallback = Some(decision.model.clone());
    assert!(
        settings.validate().is_err(),
        "a fallback must differ from the primary"
    );
    let mut unknown_level = fallback.clone();
    unknown_level.thinking = Some("max".into());
    settings.lanes.get_mut(&Lane::Desk).unwrap().fallback = Some(unknown_level);
    assert!(
        settings.validate().is_err(),
        "pi's agent accepts no other level"
    );
    settings.lanes.get_mut(&Lane::Desk).unwrap().fallback = Some(fallback.clone());
    settings.validate().unwrap();
    let switch = json!({"kind":"fallback","from":{"provider":"openai-codex","id":"gpt-6.1-sol"},
        "to":{"provider":"mistral","id":"deepseek-v4-1-flash-1017"},"reason":"quota","error":"usage limit"});
    let clock = || 1_760_600_000_000_i64;
    let (client, peer) = connect(move |peer| {
        let (id, turn) = peer.turn();
        peer.send(json!({"type":"event","turn_id":id,"event":switch}));
        peer.model = turn["fallback"].clone();
        peer.message(&id, 0.3);
        peer.send(json!({"type":"turn_result","id":id,"status":"ok","output":{"text":"held"},
            "usage":{"input":100,"output":10,"cache_read":0,"cache_write":0,"cost_usd":0.3,"calls":1},
            "model":"deepseek-v4-1-flash-1017","provider":"mistral","session_file":null,
            "prompt_sha256":"0".repeat(64),"fallback":switch}));
        let (id, _) = peer.turn();
        peer.call(&id, "portfolio", json!({}));
        peer.send(json!({"type":"event","turn_id":id,"event":switch}));
        let refused = peer.recv();
        peer.finish(&id, "aborted", "", 1, 0.0);
        let (id, _) = peer.turn();
        peer.model = json!({"provider":"mistral","id":"deepseek-v4-1-flash-1017"});
        peer.finish(&id, "ok", "unannounced", 1, 0.0);
        (turn, refused)
    });
    let mut context = context("5000");
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let switched = runner
        .turn(Lane::Desk, json!({}), json!({}), &mut context)
        .unwrap();
    let after_tool = runner
        .turn(Lane::Desk, json!({}), json!({}), &mut context)
        .unwrap();
    let unannounced = runner
        .turn(Lane::Desk, json!({}), json!({}), &mut context)
        .unwrap();
    let (request, refused) = peer.join().unwrap();
    assert_eq!(request["fallback"], json!(fallback));
    assert_eq!(switched.outcome.status, TurnStatus::Ok);
    assert_eq!(switched.outcome.model, "deepseek-v4-1-flash-1017");
    let journal = std::fs::read_to_string(c.directory.join("model/agent/turns.ndjson")).unwrap();
    let first: Value = serde_json::from_str(journal.lines().next().unwrap()).unwrap();
    assert_eq!(first["fallback"]["reason"], "quota");
    assert_eq!(first["fallback"]["to"]["provider"], "mistral");
    let spent: Value =
        serde_json::from_slice(&std::fs::read(c.directory.join("model/agent/usage.json")).unwrap())
            .unwrap();
    assert_eq!(spent["lanes"]["desk"]["cost_usd"], 0.3);
    assert_eq!(refused["type"], "abort");
    assert_eq!(refused["reason"], "agent_fallback_refused");
    assert_eq!(after_tool.outcome.status, TurnStatus::Aborted);
    assert!(after_tool.outcome.fallback.is_none());
    assert_eq!(unannounced.outcome.status, TurnStatus::Error);
    assert_eq!(
        unannounced.outcome.error.as_deref(),
        Some("agent_fallback_unreported")
    );
}

#[test]
fn next_decision_receives_only_the_sealed_predecessor_review() {
    let dir = tempfile::tempdir().unwrap();
    let (mut prior, cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
    let original = dir.path().join("sessions").join(prior.session.to_string());
    std::fs::create_dir_all(&original).unwrap();
    prior.directory = original.clone();
    let mut successor = prior.clone();
    successor.session = "2026-10-19".parse().unwrap();
    successor.previous_session = prior.session;
    successor.directory = successor.sessions_root.as_ref().unwrap().join("2026-10-19");

    for marker in [lanes::REVIEW_MARKER, lanes::AFTER_CLOSE_MARKER] {
        assert!(lanes::claim(&prior, marker).unwrap());
        assert!(!lanes::claim(&prior, marker).unwrap());
    }

    let settings = settings(10, 1.0);
    let clock = || 1_760_600_000_000_i64;
    let memory_text = "Wait for confirmed depth after the open.";
    let (client, peer) = connect(move |peer| {
        let (id, request) = peer.turn();
        assert_eq!(request["lane"], "review");
        peer.finish(&id, "ok", memory_text, 1, 0.01);
    });
    let mut agent = fixture_agent(client);
    let mut context = context("5000");
    let brief = fixture_brief(&context, clock());
    let review = LaneRunner::new(&mut agent, &settings, &prior, &cfg, &clock)
        .review(json!({"kind":"seal"}), &brief, &mut context)
        .unwrap();
    peer.join().unwrap();

    assert!(lanes::memory(&successor, Lane::Desk).is_none());
    let mut report = json!({"session":prior.session,"account":prior.account,"broker":"upstox",
        "paper_only":true,"live_enabled":false,"portfolio":{"closed":true}});
    let path = original.join("report.json");
    std::fs::write(&path, report.to_string()).unwrap();

    let turn_id = review.outcome.id;
    let expected = json!({"session":prior.session,"turn_id":turn_id,"text":memory_text});
    let (client, peer) = connect(move |peer| {
        let (id, request) = peer.turn();
        assert_eq!(request["lane"], "desk");
        assert_eq!(read_brief(&request)["memory"], expected);
        peer.finish(&id, "ok", "Using the prior review", 1, 0.01);
    });
    let mut agent = fixture_agent(client);
    let mut first_brief = brief;
    first_brief.session.date = successor.session.to_string();
    first_brief.memory = lanes::memory(&successor, Lane::Desk);
    LaneRunner::new(&mut agent, &settings, &successor, &cfg, &clock)
        .desk(json!({"kind":"schedule"}), first_brief, &mut context)
        .unwrap();
    peer.join().unwrap();

    report["account"] = json!("different-paper-book");
    std::fs::write(&path, report.to_string()).unwrap();
    assert!(lanes::memory(&successor, Lane::Desk).is_none());

    report["account"] = json!(prior.account);
    std::fs::write(&path, report.to_string()).unwrap();
    successor.previous_session = "2026-10-15".parse().unwrap();
    assert!(lanes::memory(&successor, Lane::Desk).is_none());
}

#[test]
fn pi_paper_config_refuses_retired_model_keys() {
    let mut agent = settings(10, 1.0);
    agent.mode = AgentMode::Paper;
    let mut cfg = json!({"enabled":true,"agent":agent});
    let parse = |cfg: &Value| planner::PlannerConfig::parse(cfg.to_string().as_bytes());
    assert!(parse(&cfg).unwrap().uses_pi_paper());

    cfg["digest"] = json!({"enabled":true,"model_id":"retired","daily_call_budget":1});
    assert_eq!(
        parse(&cfg).err().unwrap().to_string(),
        "planner_config_invalid"
    );
    cfg.as_object_mut().unwrap().remove("digest");
    for lane in ["fno", "gate"] {
        let mut old = cfg.clone();
        old["agent"]["lanes"][lane] = old["agent"]["lanes"]["desk"].clone();
        assert_eq!(
            parse(&old).err().unwrap().to_string(),
            "planner_config_invalid",
            "{lane}"
        );
    }
    // Retired LLM strategy review config is refused; review is deterministic
    // Luau static checking.
    let mut old_review = cfg.clone();
    old_review["strategy_review"] = json!({"model":{"provider":"fake","id":"gate"}});
    assert_eq!(
        parse(&old_review).err().unwrap().to_string(),
        "planner_config_invalid"
    );
    cfg["agent"]["lanes"]
        .as_object_mut()
        .unwrap()
        .remove("desk");
    assert_eq!(
        parse(&cfg).err().unwrap().to_string(),
        "pi_paper_desk_lane_required"
    );
}

#[test]
fn only_the_desk_lane_chooses_the_strategy_and_its_brief_names_what_runs() {
    use crate::runtime::strategy_library::{Author, Library, acceptance};
    use nivra_cli::canonical_json::bytes as artifact_bytes;

    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = all_tools(dir.path());
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        ..Default::default()
    });
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    let library = Library::at(crate::runtime::strategy_library::root(&c).unwrap());
    let register = |n: u64, at: i64| {
        let source = b"function on_observation(obs) return {} end";
        let params = json!({"n": n});
        let report_value = json!({
            "abi": "strategy_actions_luau_v1",
            "paper_only": true,
            "manifest_sha256": "ab".repeat(32),
            "events_sha256": "cd".repeat(32),
            "fills": [],
            "costs": {"brokerage_per_order": "0.01"},
            "engine_sha256": nivra_core::replay::engine_fingerprint(),
            "adapter_sha256": crate::runtime::strategy::replay::adapter_sha256(),
            "parameters": {"version": 1, "top_n": 20, "params": params},
        });
        let metadata = acceptance::metadata_of(&report_value).unwrap();
        let report = artifact_bytes(&report_value).unwrap();
        let source_sha256 = crate::runtime::digest(source);
        let accepted = acceptance::Accepted {
            report: &report,
            report_sha256: crate::runtime::digest(&report),
            source,
            source_sha256: source_sha256.clone(),
            params,
            summary: json!({"trades": 14, "net_pnl": "62.50", "worst_drawdown": "35.00"}),
            tape_dates: vec!["2026-10-15".into()],
            thresholds: acceptance::Thresholds::default(),
            metadata,
        };
        let review = crate::runtime::strategy_library::review::EntryReview {
            verdict: "safe".into(),
            model: "fixture".into(),
            source_sha256,
            runner_sha256: crate::runtime::strategy::runner_sha256(),
            policy_sha256: crate::runtime::strategy_library::review::review_policy_sha256(),
            reasons: Vec::new(),
            reviewed_at_ms: at,
        };
        let author = Author {
            lane: "research".into(),
            model: Some("deepseek-v4-pro".into()),
            model_revision: None,
            turn_id: Some("research-1".into()),
            session: Some(c.session),
        };
        library
            .register(&accepted, &review, author, at)
            .unwrap()
            .entry
            .strategy_id
    };
    register(1, 1_000);
    let s2 = register(2, 2_000);

    let db = crate::runtime::open_book(&c).unwrap();
    db.execute_batch(
        "CREATE TABLE strategy_action(id INTEGER PRIMARY KEY,at INTEGER NOT NULL,observed_at INTEGER NOT NULL,strategy_id TEXT NOT NULL,idx INTEGER NOT NULL,instrument_key TEXT,side TEXT,units INTEGER NOT NULL,outcome TEXT NOT NULL);",
    )
    .unwrap();
    db.execute(
        "INSERT INTO strategy_action(at,observed_at,strategy_id,idx,instrument_key,side,units,outcome) VALUES(100,100,?,0,'NSE_EQ|A','buy',1,'filled'),(200,200,?,1,'NSE_EQ|B','buy',1,'price_above_max')",
        rusqlite::params![&s2, &s2],
    )
    .unwrap();

    let context = context("10000");
    let strategies =
        brief::strategy_facts(&db, &c, &cfg, &context.portfolio, 1_760_600_000_000).unwrap();
    let facts = strategies.as_ref().unwrap();
    assert_eq!(facts.active_strategy_id.as_deref(), Some(s2.as_str()));
    assert_eq!(facts.eligible.len(), 2);
    assert_eq!(facts.active_live_outcomes.get("filled"), Some(&1));
    assert_eq!(facts.active_live_outcomes.get("price_above_max"), Some(&1));

    let names = |lane| {
        tools::lane_definitions(&cfg, lane, false)
            .unwrap()
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert!(names(Lane::Desk).contains(&"strategy_select".to_owned()));
    for lane in [Lane::Research, Lane::Review] {
        assert!(
            !names(lane).contains(&"strategy_select".to_owned()),
            "{lane:?}"
        );
    }
}

/// A book and policy whose two configured fallbacks are the ones these tests
/// switch between.
fn fallback_policy(dir: &std::path::Path) -> (Config, planner::PlannerConfig) {
    let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir);
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        fallback: vec!["vwap_trend".into(), "vwap_reversion".into()],
        ..Default::default()
    });
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    (c, cfg)
}

/// The run id the executor is on right now: an accepted strategy or a
/// `fallback:<name>` reference.
fn running_strategy(c: &Config, cfg: &planner::PlannerConfig) -> Option<String> {
    let library = crate::runtime::strategy_library::Library::at(
        crate::runtime::strategy_library::root(c).unwrap(),
    );
    crate::runtime::strategy_library::choice::choose(&library, &cfg.strategy_policy().unwrap())
        .unwrap()
        .running
        .map(|running| running.run_id())
}

fn record_fallback_comparison(c: &Config, cfg: &planner::PlannerConfig, cutoff_ms: i64) {
    let policy = cfg.strategy_policy().unwrap();
    let frozen =
        crate::runtime::harness::research::comparison::policy_sha256(c, &policy.policy_sha256)
            .unwrap();
    let dir = crate::runtime::rollover::root(c)
        .unwrap()
        .join("strategy-comparison-jobs");
    std::fs::create_dir_all(&dir).unwrap();
    let id = "1111111111111111";
    let incumbent = "fallback:vwap_trend";
    let challenger = "fallback:vwap_reversion";
    let plan = "a".repeat(64);
    let prev = c.previous_session;
    let dates = [prev, c.session];
    let legs = [
        json!({"run_id":incumbent,"status":"reported",
            "summary":{"net_pnl":"-120","worst_drawdown":"40","fees":"1.50","turnover":"15000"},
            "tape":{"dates":dates,"strategy_calls":10}}),
        json!({"run_id":challenger,"status":"reported",
            "summary":{"net_pnl":"600","worst_drawdown":"15","fees":"1.10","turnover":"20000"},
            "tape":{"dates":dates,"strategy_calls":10}}),
    ];
    let record = json!({
        "task_id":format!("compare-{id}"),"status":"finished",
        "submitted_ms":cutoff_ms,"incumbent":incumbent,"policy_sha256":frozen,
        "requested_by":{"session":c.session,"lane":"desk"},
        "plan_sha256":plan,"result":{"status":"completed","plan_sha256":plan,
            "data":{"session":c.session,"previous_session":prev,
                "cutoff_ms":cutoff_ms,"max_tick_id":1},
            "window":{"from_day":prev,"to_day":c.session},
            "legs":legs,
            "retention":{"keep":incumbent,"challenger":challenger,"reason":"challenger_ahead"}}
    });
    std::fs::write(dir.join(format!("{id}.json")), record.to_string()).unwrap();
}

#[test]
fn a_failed_desk_turn_does_not_switch_the_running_strategy() {
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = fallback_policy(dir.path());
    let settings = settings(100, 10.0);
    let clock = || 1_760_600_000_000_i64;
    let mut context = context("100000");
    let brief = fixture_brief(&context, 1_760_600_000_000);
    record_fallback_comparison(&c, &cfg, clock() - 100);
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend")
    );

    // The turn chose another fallback and then errored: the running strategy stays.
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let select = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id":"fallback:vwap_reversion","reason":"vwap_trend lost 120 bps today"}),
        );
        peer.finish(&id, "error", "", 1, 0.0);
        select
    });
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let failed = runner
        .turn(
            Lane::Desk,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    let select = peer.join().unwrap();
    assert_eq!(select["ok"], true, "{select}");
    assert_eq!(select["output"]["status"], "recorded");
    assert_eq!(failed.outcome.status, TurnStatus::Error);
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend"),
        "a failed turn must not switch the running strategy"
    );

    // An abandoned turn leaves the running strategy alone too.
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let select = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id":"fallback:vwap_reversion","reason":"vwap_trend lost 120 bps today"}),
        );
        peer.finish(&id, "aborted", "", 1, 0.0);
        select
    });
    let abandoned_at = || 1_760_600_000_500_i64;
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &abandoned_at);
    let abandoned = runner
        .turn(
            Lane::Desk,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    let select = peer.join().unwrap();
    assert_eq!(select["ok"], true, "{select}");
    assert_eq!(abandoned.outcome.status, TurnStatus::Aborted);
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend"),
        "an abandoned turn must not switch the running strategy"
    );

    let mut choose = |at| {
        let (client, peer) = connect(move |peer| {
            let (id, _) = peer.turn();
            let select = peer.call(
                &id,
                "strategy_select",
                json!({"strategy_id":"fallback:vwap_reversion","reason":"the challenger led after costs"}),
            );
            peer.finish(&id, "ok", "selected the challenger", 1, 0.0);
            select
        });
        let mut agent = fixture_agent(client);
        let clock = || at;
        let turn = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock)
            .turn(
                Lane::Desk,
                json!({"kind":"strategy_health","reason":"losing"}),
                json!(brief.render().unwrap()),
                &mut context,
            )
            .unwrap();
        let select = peer.join().unwrap();
        assert_eq!(select["ok"], true, "{select}");
        turn
    };
    let cutoff = chrono::DateTime::parse_from_rfc3339(&format!("{}T09:05:00+05:30", c.session))
        .unwrap()
        .timestamp_millis();
    record_fallback_comparison(&c, &cfg, cutoff);
    let before_evidence = choose(cutoff - 10);
    assert_eq!(before_evidence.outcome.status, TurnStatus::Error);
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend")
    );
    let refused = crate::runtime::strategy_rotation::selection::SelectionRecord::read(
        &c,
        nivra_core::sleeve::Sleeve::Cash,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        refused.decision,
        crate::runtime::strategy_rotation::selection::Decision::Keep {
            reason: "selection_evidence_after_cutoff".into(),
            awaiting: Vec::new(),
        }
    );

    let finished = choose(cutoff + 100);
    assert_eq!(finished.outcome.status, TurnStatus::Ok);
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_reversion")
    );
    let selection = crate::runtime::strategy_rotation::selection::SelectionRecord::read(
        &c,
        nivra_core::sleeve::Sleeve::Cash,
    )
    .unwrap()
    .unwrap();
    assert_eq!(selection.evidence.unwrap()["status"], "completed");
}

#[test]
fn a_switch_waits_for_the_lanes_comparison_replays() {
    use crate::runtime::harness::research::{BacktestArgs, pending};

    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = all_tools(dir.path());
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        fallback: vec!["vwap_trend".into(), "vwap_reversion".into()],
        ..Default::default()
    });
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    let now = 1_760_600_000_000_i64;
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend")
    );

    // A comparison replay the desk lane started is still waiting for the
    // shared compute slot: its switch must wait too.
    let held = crate::runtime::harness::research::compute_slot(&c)
        .unwrap()
        .expect("the compute slot is free");
    let started = crate::runtime::harness::research::backtest_submit(
        &c,
        &cfg,
        Lane::Desk,
        "fixture-model",
        "desk-health",
        BacktestArgs {
            task_key: "compare-vwap".into(),
            strategy: Some("fallback:vwap_trend".into()),
            hypothesis: "vwap_trend should beat the alternatives after costs".into(),
            source: "function on_observation(obs) return {} end".into(),
            params: json!({}),
            dataset_id: "current_session_features_v1".into(),
            training_from_ms: now - 3,
            training_to_ms: now - 2,
            selection_from_ms: now - 1,
            selection_to_ms: now - 1,
            archive_daily_window: None,
            as_of_receipt_id: None,
            archive_bars: None,
        },
        now,
    )
    .unwrap();
    assert_eq!(started["status"], "pending", "{started}");
    let task = started["task_id"].as_str().unwrap().to_owned();
    assert_eq!(
        pending(&c, c.session, "desk").unwrap(),
        std::slice::from_ref(&task)
    );

    let mut context = context("100000");
    let brief = fixture_brief(&context, now);
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let switch = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id":"fallback:vwap_reversion","reason":"the comparison is not in yet"}),
        );
        // Keeping the running strategy needs no comparison.
        let keep = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id":"fallback:vwap_trend","reason":"waiting for its replay"}),
        );
        peer.finish(&id, "ok", "kept while the replay runs", 2, 0.0);
        (switch, keep)
    });
    let settings = settings(100, 10.0);
    let clock = || now;
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let waited = runner
        .turn(
            Lane::Desk,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    let (switch, keep) = peer.join().unwrap();
    assert_eq!(switch["ok"], false, "{switch}");
    let refusal = switch["error"].as_str().unwrap_or_default();
    assert!(
        refusal.starts_with("agent_strategy_select_comparison_pending"),
        "{refusal}"
    );
    assert!(
        refusal.contains(&task),
        "{refusal} names the task it awaits"
    );
    assert_eq!(keep["ok"], true, "{keep}");
    assert_eq!(waited.outcome.status, TurnStatus::Ok);
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend")
    );

    // Once the queue empties with no completed diagnostic, a configured
    // fallback no longer waits on one: the switch goes ahead, labelled.
    drop(held);
    let deadline = Instant::now() + std::time::Duration::from_secs(120);
    while !pending(&c, c.session, "desk").unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the replay did not finish");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let switch = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id":"fallback:vwap_reversion","reason":"its replay finished worse"}),
        );
        peer.finish(&id, "ok", "considered the replay", 1, 0.0);
        switch
    });
    let later = || now + 1_000;
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &later);
    runner
        .turn(
            Lane::Desk,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    let switch = peer.join().unwrap();
    assert_eq!(switch["ok"], true, "{switch}");
    assert_eq!(
        switch["output"]["comparison_override"],
        "comparison_unavailable_fallback"
    );
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_reversion")
    );
}

#[test]
fn a_refused_diagnostic_lets_a_fallback_through_after_the_queue_empties() {
    use crate::runtime::{autoresearch, strategy_rotation::Hold};

    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = all_tools(dir.path());
    cfg.autoresearch = None;
    cfg.strategy_execution.as_mut().unwrap().fallback =
        vec!["vwap_trend".into(), "vwap_reversion".into()];
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();

    drop(autoresearch::open(&c).unwrap());
    let db = rusqlite::Connection::open(
        autoresearch::research_root(&c)
            .unwrap()
            .join("research.sqlite"),
    )
    .unwrap();
    db.execute(
        "INSERT INTO campaign(name, segment, protocol_version, manifest_digest, development_from,
            development_to, selection_from, holdout_from, holdout_to, holdout_state,
            trial_cap, status, created_at_ms)
         VALUES('fixture','cash',1,'fixture','2026-07-01','2026-07-31','2026-08-01',
            ?1,?1,'reserved',1,'active',0)",
        [c.session.to_string()],
    )
    .unwrap();
    let protected_day = nivra_core::time::ist_midnight_ms(c.session);
    let now = protected_day + 43_200_000;
    let settings = settings(100, 10.0);
    let clock = || now;
    let mut context = context("100000");
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let first = peer.call(
            &id,
            "strategy_compare",
            json!({"from_ms":null,"to_ms":null}),
        );
        let second = peer.call(
            &id,
            "strategy_compare",
            json!({"from_ms":protected_day-86_400_000,"to_ms":protected_day+86_400_000}),
        );
        peer.finish(&id, "ok", "waiting for comparison", 2, 0.0);
        [first, second]
    });
    let mut agent = fixture_agent(client);
    LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock)
        .turn(
            Lane::Desk,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!({}),
            &mut context,
        )
        .unwrap();
    let tasks = peer.join().unwrap().map(|reply| {
        assert_eq!(reply["ok"], true, "{reply}");
        reply["output"]["task_id"].as_str().unwrap().to_owned()
    });
    assert_ne!(tasks[0], tasks[1]);
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    while !crate::runtime::harness::research::pending(&c, c.session, "desk")
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "comparison did not finish");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let batches =
            tasks.map(|task_id| peer.call(&id, "strategy_comparison", json!({"task_id":task_id})));
        let switch = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id":"fallback:vwap_reversion","reason":"switch anyway"}),
        );
        peer.finish(&id, "ok", "kept the incumbent", 3, 0.0);
        (batches, switch)
    });
    let mut agent = fixture_agent(client);
    let later = || now + 1_000;
    LaneRunner::new(&mut agent, &settings, &c, &cfg, &later)
        .turn(
            Lane::Desk,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!({}),
            &mut context,
        )
        .unwrap();
    let (batches, switch) = peer.join().unwrap();
    for batch in batches {
        assert_eq!(batch["ok"], true, "{batch}");
        let batch = &batch["output"];
        assert_eq!(batch["status"], "not_dispatched");
        assert_eq!(batch["reason"], "comparison_window_protected");
        assert!(batch["legs"].is_null(), "{batch}");
    }
    // A refused comparison cannot pin the sleeve: the fallback switch goes
    // ahead under its visible override and leaves no hold behind.
    assert_eq!(
        switch["output"]["comparison_override"], "comparison_unavailable_fallback",
        "{switch}"
    );
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_reversion")
    );
    assert!(Hold::read(&c, c.session).unwrap().is_none());
    assert_eq!(
        db.query_row("SELECT holdout_state FROM campaign", [], |row| row
            .get::<_, String>(0))
            .unwrap(),
        "reserved"
    );
}

#[test]
fn a_reviewer_session_cannot_read_a_reserved_holdout() {
    use crate::runtime::autoresearch;

    const RESERVED_CAMPAIGN: &str = "holdout-body-9f2c";
    let dir = tempfile::tempdir().unwrap();
    let (c, cfg) = all_tools(dir.path());
    drop(autoresearch::open(&c).unwrap());
    let db = rusqlite::Connection::open(
        autoresearch::research_root(&c)
            .unwrap()
            .join("research.sqlite"),
    )
    .unwrap();
    db.execute(
        "INSERT INTO campaign(name, segment, protocol_version, manifest_digest, development_from,
            development_to, selection_from, holdout_from, holdout_to, holdout_state,
            trial_cap, status, created_at_ms)
         VALUES(?1,'cash',1,'fixture','2026-07-01','2026-07-31','2026-08-01',
            ?2,?2,'reserved',1,'active',0)",
        rusqlite::params![RESERVED_CAMPAIGN, c.session.to_string()],
    )
    .unwrap();
    assert!(
        autoresearch::open(&c)
            .unwrap()
            .holdout_overlaps(c.session, c.session)
            .unwrap(),
        "the fixture must seal this session"
    );

    let settings = settings(100, 10.0);
    let clock = || 1_760_600_000_000_i64;
    let (client, peer) = connect(move |peer| {
        let (id, request) = peer.turn();
        assert_eq!(request["lane"], "review");
        assert!(!request.to_string().contains(RESERVED_CAMPAIGN));
        for tool in [
            "quotes",
            "backtest",
            "backtest_result",
            "research_history",
            "shadow_status",
            "strategy_compare",
            "strategy_comparison",
        ] {
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|entry| { entry["name"].as_str() != Some(tool) }),
                "{tool} was offered to the reviewer"
            );
            let reply = peer.call(&id, tool, args(tool));
            assert_eq!(reply["error"], "agent_tool_not_in_lane", "{tool}: {reply}");
        }

        let reply = peer.call(
            &id,
            "read",
            json!({"path":"../sessions/research/research.sqlite"}),
        );
        assert_eq!(reply["error"], "workspace_path_escape", "{reply}");

        for (tool, input) in [
            ("evidence", json!({"evidence_id":"bundle"})),
            ("evidence", json!({"evidence_id":"session_evidence"})),
            ("session", args("session")),
            ("research_result", args("research_result")),
        ] {
            let reply = peer.call(&id, tool, input);
            assert!(
                !reply.to_string().contains(RESERVED_CAMPAIGN),
                "{tool}: {reply}"
            );
            if tool != "research_result" {
                assert_eq!(reply["ok"], true, "{tool}: {reply}");
            }
        }
        peer.finish(&id, "ok", "reviewed the sealed paper book", 12, 0.5);
    });

    let mut context = context("5000");
    let brief = Brief::build(
        &Facts {
            session: SessionFacts {
                date: c.session.to_string(),
                phase: triggers::Phase::Sealed,
                minute: 600,
                now_ms: clock(),
            },
            portfolio: &context.portfolio,
            ranking: &[],
            memory: None,
            execution: "paper_strategies_execute",
            regime: None,
        },
        brief::budget(Lane::Review, &Default::default(), 100, 10.0),
        json!({"kind":"review","session":c.session.to_string()}),
        &[],
    )
    .unwrap();
    let mut agent = fixture_agent(client);
    let turn = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock)
        .review(
            json!({"kind":"review","session":c.session.to_string()}),
            &brief,
            &mut context,
        )
        .unwrap();
    peer.join().unwrap();
    assert_eq!(turn.outcome.status, TurnStatus::Ok);
    let (state, verdict): (String, Option<String>) = db
        .query_row(
            "SELECT c.holdout_state,h.verdict FROM campaign c
             LEFT JOIN holdout_report h ON h.campaign_id=c.id WHERE c.name=?1",
            [RESERVED_CAMPAIGN],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "reserved");
    assert!(verdict.is_none());
}

/// One desk turn that makes `selects` and ends with `status`; the replies.
fn select_turn(
    c: &Config,
    cfg: &planner::PlannerConfig,
    at: i64,
    selects: Vec<Value>,
    status: &'static str,
) -> Vec<Value> {
    let (client, peer) = connect(move |peer| {
        let (id, _) = peer.turn();
        let replies: Vec<Value> = selects
            .into_iter()
            .map(|args| peer.call(&id, "strategy_select", args))
            .collect();
        peer.finish(&id, status, "chose", 1, 0.0);
        replies
    });
    let mut context = context("100000");
    let brief = fixture_brief(&context, at);
    let (settings, clock) = (settings(100, 10.0), || at);
    LaneRunner::new(&mut fixture_agent(client), &settings, c, cfg, &clock)
        .turn(
            Lane::Desk,
            json!({"kind":"schedule","reason":"open"}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    peer.join().unwrap()
}

#[test]
fn desk_switches_and_stands_down_the_options_sleeve_beside_cash() {
    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut cfg) = fallback_policy(dir.path());
    cfg.strategy_execution.as_mut().unwrap().options_fallback = vec![
        "nifty_option_orb_vwap".into(),
        "nifty_option_momentum_pullback".into(),
    ];
    let (orb, pullback) = (
        "fallback:nifty_option_orb_vwap",
        "fallback:nifty_option_momentum_pullback",
    );
    let now = 1_760_600_000_000_i64;
    let options = |id: Option<&str>| json!({"sleeve":"options","strategy_id":id,"reason":"regime"});
    let refused = select_turn(&c, &cfg, now, vec![options(Some(pullback))], "ok");
    assert_eq!(
        refused[0]["error"],
        "agent_strategy_select_options_disabled"
    );

    c.nifty_options.enabled = true;
    let db = crate::runtime::open_book(&c).unwrap();
    let facts = || {
        brief::strategy_facts(&db, &c, &cfg, &context("100000").portfolio, now)
            .unwrap()
            .unwrap()
    };
    let running = || facts().options.unwrap().active_strategy_id;
    assert_eq!(running().as_deref(), Some(orb));
    assert_eq!(
        facts().options.unwrap().fallback,
        ["nifty_option_orb_vwap", "nifty_option_momentum_pullback"]
    );

    // One turn chooses for both sleeves. The options choice needs no cash
    // comparison, and only a configured reference or accepted options
    // version is accepted.
    let replies = select_turn(
        &c,
        &cfg,
        now + 1_000,
        vec![
            options(Some("fallback:vwap_trend")),
            options(Some("0123456789abcdef")),
            options(Some(pullback)),
            json!({"strategy_id":"fallback:vwap_trend","reason":"keep"}),
        ],
        "ok",
    );
    assert_eq!(replies[0]["error"], "strategy_fallback_not_configured");
    assert_eq!(replies[1]["error"], "strategy_not_found");
    assert_eq!(replies[2]["output"]["active_now"], orb, "{}", replies[2]);
    assert_eq!(replies[3]["output"]["sleeve"], "cash", "{}", replies[3]);
    assert_eq!(running().as_deref(), Some(pullback));
    assert_eq!(
        running_strategy(&c, &cfg).as_deref(),
        Some("fallback:vwap_trend")
    );
    let journal = std::fs::read_to_string(lanes::root(&c).join("turns.ndjson")).unwrap();
    let row: Value = serde_json::from_str(journal.lines().last().unwrap()).unwrap();
    assert_eq!(row["selection"]["strategy_id"], "fallback:vwap_trend");
    assert_eq!(row["options_selection"]["status"], "applied");
    assert_eq!(row["options_selection"]["previous"], orb);
    assert_eq!(row["options_selection"]["active"], pullback);

    // A failed turn changes nothing; a completed one stands only options down.
    select_turn(&c, &cfg, now + 2_000, vec![options(None)], "error");
    assert_eq!(running().as_deref(), Some(pullback));
    select_turn(&c, &cfg, now + 3_000, vec![options(None)], "ok");
    let stood_down = facts();
    assert_eq!(
        stood_down.active_strategy_id.as_deref(),
        Some("fallback:vwap_trend")
    );
    assert_eq!(
        stood_down.lane_selection.unwrap().strategy_id.as_deref(),
        Some("fallback:vwap_trend")
    );
    let stood_down = stood_down.options.unwrap();
    assert_eq!(stood_down.active_strategy_id, None);
    assert_eq!(stood_down.blocked_reason, Some("strategy_lane_stood_down"));
}

#[test]
fn desk_always_selects_a_strategy_while_fallbacks_are_configured() {
    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = all_tools(dir.path());
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        fallback: vec!["vwap_trend".into(), "vwap_reversion".into()],
        ..Default::default()
    });
    std::fs::write(
        c.planner_config.as_ref().unwrap(),
        serde_json::to_vec(&cfg).unwrap(),
    )
    .unwrap();
    let mut context = context("100000");
    let boundary = chrono::DateTime::parse_from_rfc3339(&format!("{}T09:05:00+05:30", c.session))
        .unwrap()
        .timestamp_millis();
    record_fallback_comparison(&c, &cfg, boundary - 100);
    let brief = fixture_brief(&context, boundary);
    let (client, peer) = connect(move |peer| {
        let (id, turn) = peer.turn();
        let stand_down = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id": null, "reason": "flat session"}),
        );
        let none = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id": "none", "reason": "flat session"}),
        );
        // A valid choice of the second configured fallback, applied when the
        // turn completes ok.
        let switch = peer.call(
            &id,
            "strategy_select",
            json!({"strategy_id": "fallback:vwap_reversion", "reason": "regime"}),
        );
        peer.finish(&id, "ok", "kept", 1, 0.0);
        (turn, stand_down, none, switch)
    });
    let settings = settings(100, 10.0);
    let clock = || boundary;
    let mut agent = fixture_agent(client);
    let mut runner = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock);
    let turn = runner
        .turn(
            Lane::Desk,
            json!({"kind":"quiet","reason":"no_trade_activity","cutoff_ms":clock() - 10}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    let (request, stand_down, none, switch) = peer.join().unwrap();

    assert_eq!(request["lane"], "desk");
    assert_eq!(
        stand_down["error"],
        "agent_strategy_select_fallback_required"
    );
    assert_eq!(none["error"], "agent_strategy_select_fallback_required");
    assert_eq!(switch["output"]["status"], "recorded", "{switch}");
    assert_eq!(
        switch["output"]["selected"], "fallback:vwap_reversion",
        "{switch}"
    );
    assert_eq!(turn.outcome.status, TurnStatus::Ok);
    let line = std::fs::read_to_string(lanes::root(&c).join("turns.ndjson")).unwrap();
    let row: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(row["scope"], json!({"kind":"book","session":c.session}));
    assert_eq!(row["cutoff_ms"], clock() - 10);
    assert_eq!(
        row["budget_left"]["calls_left"],
        100 - turn.outcome.usage.calls
    );
    // The applied lane choice leaves the per-sleeve selection record: the
    // authority, the incumbent it was made against, and the durable reason.
    let record = crate::runtime::strategy_rotation::selection::SelectionRecord::read(
        &c,
        nivra_core::sleeve::Sleeve::Cash,
    )
    .unwrap()
    .unwrap();
    assert_eq!(record.sleeve, nivra_core::sleeve::Sleeve::Cash);
    assert_eq!(record.authority, "lane");
    assert_eq!(record.turn_id.as_deref(), request["id"].as_str());
    assert_eq!(record.incumbent.as_deref(), Some("fallback:vwap_trend"));
    assert_eq!(
        record.challenger.as_deref(),
        Some("fallback:vwap_reversion")
    );
    assert!(record.incumbent_eligible);
    assert!(!record.owner_pinned);
    assert_eq!(record.next_review, c.session.succ_opt().unwrap());
    assert_eq!(
        record.decision,
        crate::runtime::strategy_rotation::selection::Decision::Switch {
            to: "fallback:vwap_reversion".into(),
            reason: "selection_challenger_ahead".into()
        }
    );
    let journal =
        std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap_or_default();
    let expected = json!({"event":"selection","lane":"desk","at_ms":clock(),"record":record});
    assert!(
        journal
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .any(|line| line == expected),
        "the lane selection is missing from the trigger journal: {journal}"
    );
}

#[test]
fn a_book_whose_sleeve_sums_overflow_fails_the_brief_instead_of_dropping_sleeves() {
    let mut context = context("5000");
    // One sleeve's allocations sum past the shared exact-decimal ceiling: the
    // checked sums cannot report it, so the brief carries a failure code
    // instead of an empty `sleeves` list a lane would read as no sleeve cash.
    let half = nivra_core::finance::Amount::parse("50000000000000000000000000000").unwrap();
    context.portfolio.allocations = [0, 1]
        .into_iter()
        .map(|at_ms| nivra_core::sleeve::Allocation {
            at_ms,
            sleeve: nivra_core::sleeve::Sleeve::Cash,
            amount: half,
            reason: "top_up".into(),
        })
        .collect();
    let facts = Facts {
        session: SessionFacts {
            date: "2026-10-16".into(),
            phase: triggers::Phase::Open,
            minute: 600,
            now_ms: 1_760_600_000_000,
        },
        portfolio: &context.portfolio,
        ranking: &[],
        memory: None,
        execution: "shadow_never_executed",
        regime: None,
    };
    let error = Brief::build(
        &facts,
        brief::budget(Lane::Desk, &Default::default(), 100, 10.0),
        Value::Null,
        &[],
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "exact_decimal_range_exceeded");
}

#[test]
fn the_three_lanes_map_to_the_canonical_roles() {
    use nivra_store::research_memory::{ModelRole, NewHandoff, Store};

    assert_eq!(
        Lane::ALL.map(|lane| (lane.as_str(), lane.model_role())),
        [
            ("desk", ModelRole::Portfolio),
            ("research", ModelRole::Researcher),
            ("review", ModelRole::Reviewer),
        ]
    );

    let dir = tempfile::tempdir().unwrap();
    let c = crate::runtime::tests::config(dir.path());
    let root = crate::runtime::rollover::root(&c).unwrap().join("research");
    let store = Store::open(&root).unwrap();
    store
        .record_handoff(&NewHandoff {
            event_id: "evt-brief-rebuild".into(),
            from_role: ModelRole::Reviewer,
            to_role: ModelRole::Portfolio,
            mandate: "cash_equity".into(),
            campaign_id: None,
            source_digest: Some("c".repeat(64)),
            params_digest: Some("d".repeat(64)),
            evidence_from: Some("2026-11-01".into()),
            evidence_to: Some("2026-11-15".into()),
            decision_cutoff_ms: 1_700_000_000_000,
            verdict: Some("approved".into()),
            run_generation: 2,
            expires_at_ms: Some(1_700_000_090_000),
            reason: "rebuilt after compaction".into(),
            created_at_ms: 1_700_000_000_010,
        })
        .unwrap()
        .unwrap();
    let rebuilt = lanes::rebuild_handoff_brief(&c, Lane::Desk).unwrap();
    assert_eq!(rebuilt["role"], "portfolio");
    assert_eq!(rebuilt["handoff"]["event_id"], "evt-brief-rebuild");
    assert_eq!(rebuilt["handoff"]["run_generation"], 2);
}
