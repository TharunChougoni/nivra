//! A scripted pi agent on an in-process socket, and a lane service driven
//! with a controllable clock. Each turn the agent receives takes the next
//! act of its script.
use super::*;
use crate::runtime::agent::AgentClient;
use crate::runtime::agent::service::{Clock, LaneService, LaneSnapshot, SpawnAgent};
use crate::runtime::planner::{PlannerConfig, StrategyExecution};
use nivra_core::feature_store::FeatureStore;
use nivra_store::research_memory::{LaneJob, Store};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub(super) enum Act {
    /// Answer the turn ok.
    Answer,
    /// Exit mid-turn, as a crashed process does.
    Exit,
    /// The primary provider refused the turn because it ran out of quota.
    Quota,
    /// Never answer until the turn is aborted.
    Hang,
    /// Panic in the worker thread while starting the agent.
    PanicOnSpawn,
    /// Call `strategy_select` with these arguments, once per element of an
    /// array, then answer ok.
    Select(Value),
    /// Report this many model calls, each but the last asking for a tool,
    /// then answer ok with the last call's text.
    Calls(u64),
}

#[derive(Clone)]
pub(super) struct Script {
    acts: Arc<Mutex<VecDeque<Act>>>,
    shutdowns: Arc<AtomicUsize>,
}

impl Script {
    pub(super) fn new(acts: impl IntoIterator<Item = Act>) -> Self {
        Self {
            acts: Arc::new(Mutex::new(acts.into_iter().collect())),
            shutdowns: Arc::default(),
        }
    }

    fn next(&self) -> Act {
        self.acts.lock().unwrap().pop_front().unwrap_or(Act::Answer)
    }

    pub(super) fn remaining(&self) -> usize {
        self.acts.lock().unwrap().len()
    }

    pub(super) fn shutdowns(&self) -> usize {
        self.shutdowns.load(Ordering::Acquire)
    }

    pub(super) fn spawner(&self) -> SpawnAgent {
        let script = self.clone();
        Arc::new(move |_| {
            if matches!(script.acts.lock().unwrap().front(), Some(Act::PanicOnSpawn)) {
                script.next();
                panic!("fake_pi_spawn_panicked");
            }
            let (ours, theirs) = UnixStream::pair()?;
            let reader = ours.try_clone()?;
            let script = script.clone();
            std::thread::spawn(move || serve(theirs, &script));
            AgentClient::connect(reader, ours, None, Instant::now())
        })
    }
}

fn result(id: &str, model: &Value, status: &str, error: Option<&str>) -> Value {
    json!({"type":"turn_result","v":1,"id":id,"status":status,"error":error,
        "output":{"text":"fake answer"},
        "usage":{"input":1,"output":1,"cache_read":0,"cache_write":0,"cost_usd":0.0,"calls":1},
        "model":model["id"],"provider":model["provider"],"session_file":null,"prompt_sha256":"fake"})
}

fn serve(stream: UnixStream, script: &Script) {
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    let mut send = |line: Value| writeln!(out, "{line}").is_ok();
    if !send(json!({"type":"ready","v":1,"pi_version":"fake","node":"fake","pid":1})) {
        return;
    }
    let mut waiting: Option<(String, Value)> = None;
    let mut calls = std::collections::VecDeque::new();
    let call = |id: &str, args: Value| json!({"type":"tool_call","v":1,"turn_id":id,"call_id":"select","name":"strategy_select","args":args});
    for line in BufReader::new(stream).lines() {
        let Ok(message) = line.map(|line| serde_json::from_str::<Value>(&line).unwrap()) else {
            return;
        };
        let sent = match message["type"].as_str() {
            Some("turn") => {
                let id = message["id"].as_str().unwrap().to_owned();
                let model = message["model"].clone();
                match script.next() {
                    Act::Answer | Act::PanicOnSpawn => send(result(&id, &model, "ok", None)),
                    Act::Exit => return,
                    Act::Quota => send(result(&id, &model, "error", Some("quota_exhausted"))),
                    Act::Hang => {
                        waiting = Some((id, model));
                        true
                    }
                    Act::Calls(n) => {
                        let message = |k: u64| {
                            json!({"type":"event","v":1,"turn_id":id,"event":{"kind":"message",
                                "stop_reason":if k == n {"stop"} else {"toolUse"},
                                "text":"","tool_calls":[],"provider":model["provider"],"model":model["id"],
                                "usage":{"input":1,"output":1,"cache_read":0,"cache_write":0,"cost_usd":0.0},
                                "error":null}})
                        };
                        let mut answer = result(&id, &model, "ok", None);
                        answer["usage"]["calls"] = json!(n);
                        (1..=n).all(|k| send(message(k))) && send(answer)
                    }
                    Act::Select(args) => {
                        calls = match args {
                            Value::Array(each) => each.into(),
                            one => [one].into(),
                        };
                        let first = call(&id, calls.pop_front().unwrap());
                        waiting = Some((id, model));
                        send(first)
                    }
                }
            }
            Some("tool_result") => match waiting.take() {
                Some((id, model)) if !calls.is_empty() => {
                    let next = call(&id, calls.pop_front().unwrap());
                    waiting = Some((id, model));
                    send(next)
                }
                Some((id, model)) => send(result(&id, &model, "ok", None)),
                None => true,
            },
            Some("abort") => match waiting.take() {
                Some((id, model)) => send(result(&id, &model, "aborted", Some("aborted"))),
                None => true,
            },
            Some("shutdown") => {
                script.shutdowns.fetch_add(1, Ordering::Release);
                return;
            }
            None => return,
            Some(_) => true,
        };
        if !sent {
            return;
        }
    }
}

/// A desk lane on a fresh paper book, with the session's clock at `base`.
pub(super) struct Lanes {
    /// Holds the book's directory for the test's life.
    _dir: tempfile::TempDir,
    pub c: Config,
    pub cfg: PlannerConfig,
    pub clock: Clock,
}

impl Lanes {
    /// `base` is the session minute and offset the clock starts at.
    pub(super) fn new(session: &str, minute: u32, offset_ms: i64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut c = config(dir.path());
        c.session = session.parse().unwrap();
        c.previous_session = c.session.pred_opt().unwrap();
        open_book(&c).unwrap();
        let settings: crate::runtime::agent::AgentSettings = serde_json::from_value(json!({
            "mode":"paper","node":"/nonexistent/node","entry":"/nonexistent/agent/dist/src/main.js",
            "agent_dir":"/nonexistent/pi",
            "lanes":{"desk":{"model":{"provider":"fake","id":"scripted"},"daily_calls":100,
                "daily_cost_usd":1.0,"turn_timeout_ms":60000}}
        }))
        .unwrap();
        settings.validate().unwrap();
        let cfg = PlannerConfig {
            agent: Some(settings),
            strategy_execution: Some(StrategyExecution {
                enabled: true,
                fallback: vec!["vwap_trend".into()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let base =
            nivra_core::time::ist_midnight_ms(c.session) + i64::from(minute) * 60_000 + offset_ms;
        let started = Instant::now();
        let clock: Clock = Arc::new(move || base + started.elapsed().as_millis() as i64);
        Self {
            _dir: dir,
            c,
            cfg,
            clock,
        }
    }

    /// Add a lane beside the desk, with the desk's model and budget.
    pub(super) fn with_lane(mut self, lane: crate::runtime::agent::Lane) -> Self {
        let agent = self.cfg.agent.as_mut().unwrap();
        let desk = agent.lanes[&crate::runtime::agent::Lane::Desk].clone();
        agent.lanes.insert(lane, desk);
        self
    }

    pub(super) fn start(&self, script: &Script) -> LaneService {
        LaneService::start_with(
            &self.c,
            &self.cfg,
            script.spawner(),
            Arc::clone(&self.clock),
        )
        .unwrap()
    }

    pub(super) fn snapshot(&self) -> LaneSnapshot {
        let now = (self.clock)();
        LaneSnapshot {
            now,
            minute: minute(now),
            sealed: false,
            decision_ready: false,
            prepared: true,
            portfolio: Arc::new(test_portfolio()),
            instruments: Arc::default(),
            ranking: Arc::default(),
            scanner: None,
            features: Arc::new(Mutex::new(FeatureStore::new(Default::default()).unwrap())),
            index: None,
            regime: None,
            strategy_health: None,
            options_health: None,
            options_status: json!({}),
        }
    }

    pub(super) fn store(&self) -> Store {
        crate::runtime::autoresearch::open(&self.c).unwrap()
    }

    pub(super) fn jobs(&self) -> Vec<LaneJob> {
        self.store().session_jobs(self.c.session).unwrap()
    }

    /// Offer a snapshot every 50 ms until `done` holds; `false` on timeout.
    pub(super) fn drive(
        &self,
        lanes: &mut LaneService,
        mut done: impl FnMut(&Self) -> bool,
        timeout: Duration,
    ) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            lanes.offer(self.snapshot());
            if done(self) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    pub(super) fn diagnostics(&self) -> String {
        std::fs::read_to_string(self.c.directory.join(crate::runtime::diagnostics::FILE))
            .unwrap_or_default()
    }

    pub(super) fn turns(&self) -> Vec<Value> {
        std::fs::read_to_string(self.c.directory.join("model/agent/turns.ndjson"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}
