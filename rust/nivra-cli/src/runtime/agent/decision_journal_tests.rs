//! The book's decision journal as a lane turn receives it (#82).
//!
//! The fixtures write only through the journal paths the runtime already
//! stores: the planner attempt log for an F&O plan, the executor's
//! `strategy_actions` lines for cash strategy runs, the library control log
//! for a `strategy_select`, and the book's own fills for outcomes.
use super::brief::{self, Brief, Facts, SessionFacts};
use super::check::FixtureBackend;
use super::lanes::{LaneRunner, TurnContext};
use super::protocol::TurnStatus;
use super::tests::{all_tools, connect, settings};
use super::triggers::Phase;
use super::{Agent, AgentClient, Lane};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::{self, Control, ControlRecord, Library};
use crate::runtime::tests::test_portfolio;
use crate::runtime::{Config, Connection, open_book};
use nivra_core::execution::{ExitIntent, Instrument, Portfolio, Quote};
use nivra_core::finance::Price;
use serde_json::json;
use std::collections::BTreeMap;

/// The lane turns here never reach the network.
struct NoWeb;

impl crate::runtime::web_tools::Transport for NoWeb {
    fn get(
        &mut self,
        _url: &str,
        _headers: &[(&str, String)],
        _timeout_ms: u64,
        _max_bytes: u64,
    ) -> std::result::Result<crate::runtime::web_tools::HttpResponse, String> {
        Err("fixture_no_network".into())
    }
}

/// 2026-10-16 09:15 IST, the session's first minute.
const OPEN: i64 = 1_792_122_300_000;
/// An accepted strategy id: 64 hex characters, as the library mints them.
const ACCEPTED: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const FALLBACK: &str = "fallback:momentum";
const PLAN: &str = "owner-decision-fixture-attempt";

/// Minutes after the session opened.
fn at(minutes: i64) -> i64 {
    OPEN + minutes * 60_000
}

fn instrument(key: &str) -> Instrument {
    Instrument {
        etf: false,
        key: key.into(),
        symbol: key.rsplit('|').next().unwrap_or(key).into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    }
}

fn quote(at: i64, price: Price) -> Quote {
    Quote {
        bid: price,
        ask: price,
        bid_units: 10_000,
        deeper_bids: Vec::new(),
        ask_units: 10_000,
        source: at,
        receipt: at,
    }
}

/// A plan attempt exactly as `redecision::reserve_pi` and `settle_pi` leave it.
fn record_plan(db: &Connection, at_ms: i64, decision_id: &str) {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS planner_event_log(id TEXT PRIMARY KEY,at INTEGER NOT NULL,body TEXT NOT NULL,state TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS planner_attempt_log(id TEXT PRIMARY KEY,event_id TEXT NOT NULL UNIQUE,body TEXT NOT NULL,state TEXT NOT NULL,result TEXT);",
    )
    .unwrap();
    let event = format!("event-{decision_id}");
    let attempt = format!("attempt-{decision_id}");
    db.execute(
        "INSERT INTO planner_event_log VALUES(?,?,?,'planned')",
        rusqlite::params![
            event,
            at_ms,
            json!({"kind":"pi_decision","observed_ms":at_ms,
                "triggered_by":{"kind":"fill","reason":"filled","sha256":"0".repeat(64)}})
            .to_string()
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO planner_attempt_log VALUES(?,?,?,'planned',?)",
        rusqlite::params![
            attempt,
            event,
            "{}",
            json!({"decision_id":decision_id,"model_id":"fixture",
                "parsed_plan":{"stance":"long","notes":"option momentum"},
                "plan_sha256":"0".repeat(64)})
            .to_string()
        ],
    )
    .unwrap();
}

/// One executor evaluation line, as the strategy runner journals it.
fn record_run(db: &Connection, at_ms: i64, id: &str, basis: &str, outcomes: &[&str]) {
    db.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,'strategy_actions')",
        rusqlite::params![
            at_ms,
            json!({"strategy_id":id,"observed_at_ms":at_ms,"basis":basis,"outcomes":outcomes})
                .to_string()
        ],
    )
    .unwrap();
}

fn record_selection(c: &Config, at_ms: i64, id: &str, reason: &str) {
    Library::at(strategy_library::root(c).unwrap())
        .append(ControlRecord {
            at_ms,
            control: Control::LaneSelect {
                strategy_id: Some(id.into()),
                reason: reason.into(),
                turn_id: Some("decision-fixture".into()),
                policy_sha256: Some("0".repeat(64)),
            },
        })
        .unwrap();
}

/// Two strategies and one plan decision, each with its own after-cost result.
fn recorded_book() -> (tempfile::TempDir, Config, Portfolio, Vec<Instrument>) {
    let dir = tempfile::tempdir().unwrap();
    let (c, _) = all_tools(dir.path());
    let db = open_book(&c).unwrap();
    record_plan(&db, at(5), PLAN);
    record_selection(&c, at(6), ACCEPTED, "trend fits the accepted replay");
    record_selection(&c, at(7), FALLBACK, "the accepted version stopped filling");
    record_run(
        &db,
        at(8),
        ACCEPTED,
        "accepted",
        &["filled", "size_below_lot"],
    );
    record_run(&db, at(9), FALLBACK, "fallback", &["filled"]);

    let mut p = test_portfolio();
    let mut trade = |i: &Instrument, at_ms: i64, buy: bool, price: &str, decision: &str| {
        let price = Price::parse(price).unwrap();
        // A buy carries a maximum, a sell its minimum; both figures leave the
        // fixture's own quotes executable under today's cost checks.
        let limit = Price::parse(if buy { "200" } else { "90" }).unwrap();
        p.execute_plan(
            at_ms,
            i,
            &quote(at_ms, price),
            buy,
            10,
            limit,
            ExitIntent::default(),
            decision,
        )
        .unwrap()
        .unwrap();
    };
    let won = instrument("NSE_EQ|WON");
    let lost = instrument("NSE_EQ|LOST");
    let planned = instrument("NSE_EQ|PLANNED");
    // The accepted strategy wins, the fallback loses on its mark, and the plan
    // opened a lot that is still marked up. Every trade shares one scan's
    // quotes so each held mark stays fresh as enforce_plan requires.
    trade(&won, at(10), true, "100", ACCEPTED);
    trade(&won, at(10), false, "110", "protection");
    trade(&lost, at(10), true, "100", FALLBACK);
    trade(&planned, at(10), true, "100", PLAN);
    let marks = BTreeMap::from([
        (lost.key.clone(), quote(at(11), Price::parse("90").unwrap())),
        (
            planned.key.clone(),
            quote(at(11), Price::parse("120").unwrap()),
        ),
    ]);
    p.protect(at(11), &marks).unwrap();
    let instruments = vec![won, lost, planned];
    (dir, c, p, instruments)
}

fn planner(c: &Config) -> PlannerConfig {
    PlannerConfig::load_for_session(c.planner_config.as_deref().unwrap(), c.session).unwrap()
}

/// The equity brief the controller builds for a strategy health turn.
fn health_brief(
    db: &Connection,
    c: &Config,
    cfg: &PlannerConfig,
    p: &Portfolio,
    now: i64,
) -> Brief {
    let mut brief = Brief::build(
        &Facts {
            session: SessionFacts {
                date: "2026-10-16".into(),
                phase: Phase::Open,
                minute: 600,
                now_ms: now,
            },
            portfolio: p,
            ranking: &[],
            memory: None,
            execution: "shadow_never_executed",
            regime: None,
        },
        brief::budget(Lane::Equity, &Default::default(), 100, 10.0),
        json!({"kind":"strategy_health","reason":"losing"}),
        &[],
    )
    .unwrap();
    brief.strategies = brief::strategy_facts(db, c, cfg, p, now).unwrap();
    brief
}

fn agent_for(client: AgentClient) -> Agent {
    let mut client = Some(client);
    Agent::new(Box::new(move || {
        client.take().ok_or_else(|| "fixture_agent_exited".into())
    }))
}

/// A normal equity lane turn answers `decisions` from the book, not from a
/// bundle key nothing writes.
#[test]
fn recorded_decisions_reach_a_normal_equity_turn() {
    let (_dir, c, p, instruments) = recorded_book();
    let db = open_book(&c).unwrap();
    let cfg = planner(&c);
    let now = at(16);
    let (bundle, _) =
        crate::runtime::planner::call_time_input(&c, &cfg, &p, &instruments, &db, &|| now).unwrap();
    let mut context = TurnContext {
        bundle,
        backend: Box::new(FixtureBackend::default()),
        portfolio: p.clone(),
        instruments: instruments.clone(),
        web: Box::new(NoWeb),
    };
    let brief = health_brief(&db, &c, &cfg, &p, now);
    let (client, peer) = connect(|peer| {
        let (id, turn) = peer.turn();
        assert_eq!(turn["lane"], "equity");
        let answer = peer.call(&id, "decisions", json!({"limit":5}));
        peer.finish(&id, "ok", "read the book", 1, 0.0);
        answer
    });
    let settings = settings(100, 10.0);
    let clock = || now;
    let mut agent = agent_for(client);
    let turn = LaneRunner::new(&mut agent, &settings, &c, &cfg, &clock)
        .turn(
            Lane::Equity,
            json!({"kind":"strategy_health","reason":"losing"}),
            json!(brief.render().unwrap()),
            &mut context,
        )
        .unwrap();
    assert_eq!(turn.outcome.status, TurnStatus::Ok);
    let answer = peer.join().unwrap();
    assert_eq!(answer["ok"], true, "{answer}");
    let out = &answer["output"];
    assert_eq!(out["status"], "available", "{out}");
    let ids: Vec<&str> = out["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|decision| decision["decision_id"].as_str())
        .collect();
    for expected in [PLAN, ACCEPTED, FALLBACK] {
        assert!(ids.contains(&expected), "{expected} missing from {ids:?}");
    }
    let plan = out["decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|decision| decision["decision_id"] == PLAN)
        .unwrap();
    assert_eq!(plan["kind"], "plan");
    assert_eq!(plan["basis"], "planned");
    assert_eq!(plan["reason"], "filled");
    assert_eq!(plan["fills"], 1);
    assert!(
        plan["net_pnl_after_costs"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
            > 0.0,
        "{plan}"
    );
    let strategies = out["strategies"].as_array().unwrap();
    assert_eq!(strategies.len(), 2, "{strategies:?}");
    assert_eq!(out["execution_authorized"], false);
}

/// The equity brief states what each strategy did this session after costs,
/// including one that already ran and lost, from the book alone: a later
/// choice, a disabled library entry or a restart cannot erase it.
#[test]
fn equity_brief_states_each_strategys_session_result() {
    let (_dir, c, p, _instruments) = recorded_book();
    let cfg = planner(&c);
    let now = at(16);
    assert_eq!(
        crate::runtime::decision_journal::session_open_ms(&c),
        Some(OPEN),
        "the journal window starts at the session's first minute"
    );
    let db = open_book(&c).unwrap();
    let facts = brief::strategy_facts(&db, &c, &cfg, &p, now)
        .unwrap()
        .unwrap();
    let results = &facts.session_results;
    assert_eq!(results.len(), 2, "{results:?}");
    let won = results
        .iter()
        .find(|result| result.strategy_id == ACCEPTED)
        .unwrap();
    let lost = results
        .iter()
        .find(|result| result.strategy_id == FALLBACK)
        .unwrap();
    // Both ran: the accepted one filled and was refused on size, the fallback
    // filled once.
    assert!(won.ran && lost.ran);
    assert_eq!(won.evaluations, 1);
    assert_eq!(won.applied_actions, 1);
    assert_eq!(won.refused_actions, 1);
    assert_eq!(won.outcomes.get("size_below_lot"), Some(&1));
    assert_eq!(lost.evaluations, 1);
    assert_eq!(lost.applied_actions, 1);
    // The reason each was chosen this session survives a later choice.
    assert_eq!(
        won.selected_reason.as_deref(),
        Some("trend fits the accepted replay")
    );
    assert_eq!(
        lost.selected_reason.as_deref(),
        Some("the accepted version stopped filling")
    );
    // After-cost results, each attributed to its own entries.
    let net = |result: &crate::runtime::decision_journal::StrategySessionResult| {
        result
            .net_pnl_after_costs
            .as_deref()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    // A fill counts for the decision that placed it: the exit names its own.
    assert_eq!(won.fills, 1);
    assert_eq!(lost.fills, 1);
    assert!(net(won) > 0.0, "{won:?}");
    assert!(net(lost) < 0.0, "{lost:?}");
    assert!(!won.lost_this_session);
    assert!(lost.lost_this_session);

    // A second connection reads the same journal: nothing lived in memory.
    let reopened =
        crate::runtime::open_book_current_read_only(&c.directory.join("paper.sqlite")).unwrap();
    let again = brief::strategy_facts(&reopened, &c, &cfg, &p, now)
        .unwrap()
        .unwrap();
    assert_eq!(again.session_results, *results);

    // A strategy the executor runs that has not acted yet still appears, so
    // the lane can see it is the one running now.
    let idle_id = "2222222222222222222222222222222222222222222222222222222222222222";
    let idle = crate::runtime::decision_journal::strategy_results(&db, &c, &p, Some(idle_id), now)
        .unwrap();
    assert_eq!(idle.len(), 3, "{idle:?}");
    let appeared = idle
        .iter()
        .find(|result| result.strategy_id == idle_id)
        .unwrap();
    assert!(!appeared.ran);
    assert!(appeared.net_pnl_after_costs.is_none());
    assert!(!appeared.lost_this_session);
}
