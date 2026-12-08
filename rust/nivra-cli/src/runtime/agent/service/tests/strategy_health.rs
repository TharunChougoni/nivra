use super::*;

#[test]
fn strategy_health_dispatches_without_a_ranking_and_reaches_the_rendered_brief() {
    use crate::runtime::wide::strategy_run::{HealthBasis, StrategyHealth};
    use nivra_core::finance::Amount;

    let dir = tempfile::tempdir().unwrap();
    let (mut c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
    c.nifty_options.enabled = true;
    cfg.agent.as_mut().unwrap().mode = AgentMode::Shadow;
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        options_fallback: vec!["nifty_option_orb_vwap".into()],
        ..Default::default()
    });
    let mut service = LaneService::start(&c, &cfg).unwrap();
    let (jobs, inbox) = sync_channel(1);
    service.jobs = Some(jobs);
    let portfolio = crate::runtime::tests::test_portfolio();
    let scanner = Scanner::default();
    let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
    let mut db = crate::runtime::open_book(&c).unwrap();
    let now = chrono::DateTime::parse_from_rfc3339(&format!("{}T10:00:00+05:30", c.session))
        .unwrap()
        .timestamp_millis();
    let health = StrategyHealth {
        active_strategy_id: Some("fallback:vwap_trend".into()),
        active_basis: HealthBasis::Fallback,
        blocked_reason: Some("strategy_engine_changed"),
        eligible_strategy_id: Some("eligible".into()),
        fresh_prospects: true,
        idle_minutes: 15,
        applied_actions: 2,
        session_net_pnl: Some(Amount::from_integer(-150)),
        session_net_pnl_bps: Some(-100.0),
        cash_drawdown_bps: Some(160.0),
        completed_calls: 5,
        failed_calls: 3,
        recent_actions: 5,
        refusals_by_code: BTreeMap::from([("price_above_max".into(), 3)]),
        ..StrategyHealth::default()
    };
    let mut cycle = Cycle {
        c: &c,
        cfg: &cfg,
        now,
        minute: 600,
        sealed: false,
        portfolio: &portfolio,
        instruments: &[],
        ranking: &[],
        decision_ready: true,
        prepared: true,
        scanner: &scanner,
        store: &store,
        index: None,
        regime: None,
        strategy_health: Some(&health),
        options_status: json!({"state":"ready","coverage":{"state":"waiting"}}),
        spot: None,
        option_archive: None,
    };
    service.tick(&cycle, &mut db).unwrap();
    let work = inbox.try_recv().unwrap().work;
    assert_eq!(work.lane, Lane::Desk);
    let render =
        |work: &Work| serde_json::from_str::<Value>(&work.brief.render().unwrap()).unwrap();
    let brief = render(&work);
    // The desk brief carries compact playbook refs (text lives in the cached system prompt).
    assert_eq!(brief["playbooks"][0]["name"], "strategy_health_idle");
    assert_eq!(brief["playbooks"][0]["terminal"], "strategy_select");
    assert!(brief["playbooks"][0].get("text").is_none());
    assert!(brief["playbooks"][0].get("tools").is_none());
    let options = &brief["strategies"]["options"];
    assert_eq!(
        options["active_strategy_id"],
        "fallback:nifty_option_orb_vwap"
    );
    assert_eq!(options["status"]["coverage"]["state"], "waiting");
    assert!(brief.get("research").is_none());
    let reasons = |work: &Work| {
        work.triggers
            .iter()
            .filter(|t| t.kind == TriggerKind::StrategyHealth)
            .map(|t| t.reason.to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        reasons(&work),
        [
            "idle",
            "losing",
            "failing",
            "refusals",
            "fallback_while_eligible"
        ]
    );
    assert_eq!(brief["strategy_health"]["active_basis"], "fallback");
    assert_eq!(brief["strategy_health"]["eligible_strategy_id"], "eligible");
    assert_eq!(
        brief["strategy_health"]["blocked_reason"],
        "strategy_engine_changed"
    );
    assert_eq!(brief["strategy_health"]["idle_minutes"], 15);
    assert_eq!(brief["strategy_health"]["applied_actions"], 2);
    assert_eq!(brief["strategy_health"]["session_net_pnl"], "-150");
    assert_eq!(brief["strategy_health"]["cash_drawdown_bps"], 160.0);
    assert_eq!(
        brief["strategy_health"]["refusals_by_code"]["price_above_max"],
        3
    );

    let accepted = StrategyHealth {
        active_basis: HealthBasis::Accepted,
        session_net_pnl_bps: Some(5.0),
        replay_expected_bps: Some(80.0),
        ..StrategyHealth::default()
    };
    cycle.strategy_health = Some(&accepted);
    cycle.now += 1;
    service.busy = None;
    service.tick(&cycle, &mut db).unwrap();
    let work = inbox.try_recv().unwrap().work;
    assert_eq!(reasons(&work), ["below_expectation"]);
    assert_eq!(
        render(&work)["strategy_health"]["replay_expected_bps"],
        80.0
    );
    let journal = std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap();
    assert!(journal.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line).is_ok_and(|row| {
            row["trigger"]["kind"] == "strategy_health"
                && row["trigger"]["reason"] == "below_expectation"
        })
    }));
    service.stop();
}

/// 2026-10-16 09:15 IST, the fixture session's first minute.
const OPEN: i64 = 1_792_122_300_000;

/// A cash lot the running fallback opened today and lost: 100 to 90 on ten
/// units. The book's own journal is the only source of "ran and lost".
fn losing_fallback_book(open: i64) -> Portfolio {
    use nivra_core::execution::{ExitIntent, Quote};
    use nivra_core::finance::Price;

    let mut p = crate::runtime::tests::test_portfolio();
    let key = "NSE_EQ|A";
    let instrument = Instrument {
        key: key.into(),
        symbol: "A".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
        etf: false,
    };
    let quote = |at: i64, price: &str| Quote {
        bid: Price::parse(price).unwrap(),
        ask: Price::parse(price).unwrap(),
        bid_units: 10_000,
        deeper_bids: Vec::new(),
        ask_units: 10_000,
        source: at,
        receipt: at,
    };
    p.execute_plan(
        open,
        &instrument,
        &quote(open, "100"),
        true,
        10,
        Price::parse("200").unwrap(),
        ExitIntent::default(),
        "fallback:vwap_trend",
    )
    .unwrap()
    .unwrap();
    p.protect(
        open + 60_000,
        &BTreeMap::from([(key.to_owned(), quote(open + 60_000, "90"))]),
    )
    .unwrap();
    p
}

#[test]
fn host_keeps_the_incumbent_when_comparison_is_missing_or_refused() {
    for refused in [false, true] {
        assert_host_rotation(refused);
    }
}

fn assert_host_rotation(refused: bool) {
    use crate::runtime::wide::strategy_run::{HealthBasis, StrategyHealth};

    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
    cfg.agent.as_mut().unwrap().mode = AgentMode::Shadow;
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
    // The desk lane spent its daily calls: no model turn can run today.
    let usage = lanes::root(&c).join("usage.json");
    std::fs::create_dir_all(usage.parent().unwrap()).unwrap();
    std::fs::write(
        &usage,
        serde_json::to_vec(&json!({"date":c.session.to_string(),"lanes":{"desk":{
            "input":0,"output":0,"cache_read":0,"cache_write":0,"cost_usd":0.0,
            "calls":cfg.agent.as_ref().unwrap().lanes[&Lane::Desk].daily_calls
        }}}))
        .unwrap(),
    )
    .unwrap();

    let portfolio = losing_fallback_book(OPEN);
    let scanner = Scanner::default();
    let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
    let mut db = crate::runtime::open_book(&c).unwrap();
    let mut service = LaneService::start(&c, &cfg).unwrap();
    let (jobs, inbox) = sync_channel(1);
    service.jobs = Some(jobs);
    let health = StrategyHealth {
        active_strategy_id: Some("fallback:vwap_trend".into()),
        active_basis: HealthBasis::Fallback,
        session_net_pnl_bps: Some(-120.0),
        cash_drawdown_bps: Some(180.0),
        ..StrategyHealth::default()
    };
    let now = OPEN + 10 * 60_000;
    if refused {
        let jobs = crate::runtime::rollover::root(&c)
            .unwrap()
            .join("strategy-comparison-jobs");
        std::fs::create_dir_all(&jobs).unwrap();
        std::fs::write(
            jobs.join("0123456789abcdef.json"),
            json!({
                "task_id":"compare-0123456789abcdef",
                "status":"finished","submitted_ms":now-1,
                "requested_by":{"lane":"host","session":c.session},
                "result":{"status":"not_dispatched","reason":"comparison_window_protected"},
            })
            .to_string(),
        )
        .unwrap();
    }
    let cycle = Cycle {
        c: &c,
        cfg: &cfg,
        now,
        minute: 565,
        sealed: false,
        portfolio: &portfolio,
        instruments: &[],
        ranking: &[],
        decision_ready: true,
        prepared: true,
        scanner: &scanner,
        store: &store,
        index: None,
        regime: None,
        strategy_health: Some(&health),
        options_status: Value::Null,
        spot: None,
        option_archive: None,
    };
    service.tick(&cycle, &mut db).unwrap();

    let library = crate::runtime::strategy_library::Library::at(
        crate::runtime::strategy_library::root(&c).unwrap(),
    );
    let running =
        crate::runtime::strategy_library::choice::choose(&library, &cfg.strategy_policy().unwrap())
            .unwrap()
            .running
            .map(|running| running.run_id());
    let journal = std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap();
    let reason = if refused {
        "comparison_window_protected"
    } else {
        "comparison_required"
    };
    assert_eq!(running.as_deref(), Some("fallback:vwap_trend"));
    assert!(!journal.contains(r#""event":"rotation""#), "{journal}");
    assert!(journal.contains(r#""event":"rotation_held""#), "{journal}");
    // Without a comparison the host asks for one itself; this book has no
    // replay compute, so the request is refused and the hold stands.
    assert_eq!(
        journal.contains(r#""event":"comparison_queued""#),
        !refused,
        "{journal}"
    );
    // The per-sleeve selection record outlives the scan: whatever was chosen, the
    // incumbent, the comparable result and the durable reason are on disk for
    // the next scan, a restart and the dashboard.
    assert!(journal.contains(r#""event":"selection""#), "{journal}");
    let record =
        strategy_rotation::selection::SelectionRecord::read(&c, nivra_core::sleeve::Sleeve::Cash)
            .unwrap()
            .unwrap();
    assert_eq!(record.sleeve, nivra_core::sleeve::Sleeve::Cash);
    assert_eq!(record.authority, "host");
    assert_eq!(record.incumbent.as_deref(), Some("fallback:vwap_trend"));
    assert!(record.incumbent_eligible);
    assert!(!record.owner_pinned);
    assert_eq!(record.next_review, c.session);
    assert_eq!(record.challenger, None);
    assert_eq!(
        record.decision,
        strategy_rotation::selection::Decision::Keep {
            reason: reason.into(),
            awaiting: Vec::new()
        }
    );
    assert_eq!(
        record.evidence,
        refused.then(|| json!({"status":"refused","reason":reason}))
    );
    // The skipped turn is journalled too, so the record shows why no model ran.
    assert!(
        journal.contains(r#""event":"skipped""#) && journal.contains("agent_budget_exhausted"),
        "{journal}"
    );
    assert!(
        inbox.try_recv().is_err(),
        "no turn may run on a spent budget"
    );
    service.stop();
}

#[test]
fn host_rotates_a_losing_fallback_intraday_on_a_one_day_comparison_and_keeps_cooldown_across_restart()
 {
    use crate::runtime::wide::strategy_run::{HealthBasis, StrategyHealth};

    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
    cfg.agent.as_mut().unwrap().mode = AgentMode::Shadow;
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
    let policy = cfg.strategy_policy().unwrap();
    let frozen_cmp =
        crate::runtime::harness::research::comparison::policy_sha256(&c, &policy.policy_sha256)
            .unwrap();
    let jobs_dir = crate::runtime::rollover::root(&c)
        .unwrap()
        .join("strategy-comparison-jobs");
    std::fs::create_dir_all(&jobs_dir).unwrap();
    let plan = "b".repeat(64);
    // A market-archive host compares on the live session's tape alone: one
    // common date, legs valued with their open positions marked.
    let one_day = |name: &str,
                   (session, previous_session): (chrono::NaiveDate, chrono::NaiveDate),
                   cutoff_ms: i64,
                   incumbent: &str,
                   challenger: &str| {
        std::fs::write(
            jobs_dir.join(format!("{name}.json")),
            json!({
                "task_id":format!("compare-{name}"),"status":"finished",
                "submitted_ms":cutoff_ms,"incumbent":incumbent,
                "policy_sha256":frozen_cmp,
                "requested_by":{"session":session,"lane":"host"},
                "plan_sha256":plan,
                "result":{
                    "status":"completed","plan_sha256":plan,
                    "data":{"session":session,"previous_session":previous_session,
                        "cutoff_ms":cutoff_ms,"max_tick_id":1},
                    "window":{"from_day":session,"to_day":session},
                    "legs":[
                        {"run_id":incumbent,"status":"reported",
                            "net_with_open_marks":"-120","strategy_failures":{},
                            "summary":{"net_pnl":"-80","worst_drawdown":"40","fees":"1.50","turnover":"15000"},
                            "tape":{"dates":[session],"strategy_calls":10}},
                        {"run_id":challenger,"status":"reported",
                            "net_with_open_marks":"600","strategy_failures":{},
                            "summary":{"net_pnl":"0","worst_drawdown":"15","fees":"1.10","turnover":"20000"},
                            "tape":{"dates":[session],"strategy_calls":10}}
                    ],
                    "retention":{"keep":incumbent,"challenger":challenger,"reason":"challenger_ahead"}
                }
            })
            .to_string(),
        )
        .unwrap();
    };
    let now = OPEN + 10 * 60_000;
    one_day(
        "2222222222222222",
        (c.session, c.previous_session),
        now - 100,
        "fallback:vwap_trend",
        "fallback:vwap_reversion",
    );

    let portfolio = losing_fallback_book(OPEN);
    let scanner = Scanner::default();
    let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
    let mut db = crate::runtime::open_book(&c).unwrap();
    let mut service = LaneService::start(&c, &cfg).unwrap();
    let (jobs, _inbox) = sync_channel(4);
    service.jobs = Some(jobs);
    let health = StrategyHealth {
        active_strategy_id: Some("fallback:vwap_trend".into()),
        active_basis: HealthBasis::Fallback,
        session_net_pnl_bps: Some(-120.0),
        cash_drawdown_bps: Some(180.0),
        ..StrategyHealth::default()
    };

    // 1. Intraday, the running fallback lost and the session's comparison
    //    proves a better eligible challenger: the host rotates now.
    let intraday = Cycle {
        c: &c,
        cfg: &cfg,
        now,
        minute: 565,
        sealed: false,
        portfolio: &portfolio,
        instruments: &[],
        ranking: &[],
        decision_ready: true,
        prepared: true,
        scanner: &scanner,
        store: &store,
        index: None,
        regime: None,
        strategy_health: Some(&health),
        options_status: Value::Null,
        spot: None,
        option_archive: None,
    };
    service.tick(&intraday, &mut db).unwrap();
    let rec =
        strategy_rotation::selection::SelectionRecord::read(&c, nivra_core::sleeve::Sleeve::Cash)
            .unwrap()
            .unwrap();
    assert_eq!(
        rec.decision,
        strategy_rotation::selection::Decision::Switch {
            to: "fallback:vwap_reversion".into(),
            reason: "selection_challenger_ahead".into(),
        }
    );
    assert_eq!(rec.last_switch_session, Some(c.session));
    // The intraday switch leaves the session's boundary review in place.
    assert_eq!(rec.next_review, c.session);
    assert_eq!(
        rec.policy_sha256.as_deref(),
        Some(
            nivra_core::selection::SelectionPolicy::frozen()
                .sha256()
                .as_str()
        )
    );
    let library = crate::runtime::strategy_library::Library::at(
        crate::runtime::strategy_library::root(&c).unwrap(),
    );
    let running = |library: &crate::runtime::strategy_library::Library| {
        crate::runtime::strategy_library::choice::choose(library, &policy)
            .unwrap()
            .running
            .map(|running| running.run_id())
    };
    assert_eq!(
        running(&library).as_deref(),
        Some("fallback:vwap_reversion")
    );
    let journal = std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson")).unwrap();
    assert!(journal.contains(r#""event":"rotation""#), "{journal}");
    service.stop();

    // 2. At the next session boundary after a restart, a comparison that now
    //    favours the strategy it left is held by the persisted cooldown.
    let mut c_next = c.clone();
    c_next.session = c.session.succ_opt().unwrap();
    c_next.previous_session = c.session;
    let next_preopen =
        chrono::DateTime::parse_from_rfc3339(&format!("{}T09:00:00+05:30", c_next.session))
            .unwrap()
            .timestamp_millis();
    one_day(
        "3333333333333333",
        (c_next.session, c_next.previous_session),
        next_preopen - 100,
        "fallback:vwap_reversion",
        "fallback:vwap_trend",
    );
    let mut restarted = LaneService::start(&c, &cfg).unwrap();
    let (jobs2, _inbox2) = sync_channel(4);
    restarted.jobs = Some(jobs2);
    let boundary = Cycle {
        c: &c_next,
        cfg: &cfg,
        now: next_preopen,
        minute: 540,
        sealed: false,
        portfolio: &portfolio,
        instruments: &[],
        ranking: &[],
        decision_ready: true,
        prepared: true,
        scanner: &scanner,
        store: &store,
        index: None,
        regime: None,
        strategy_health: None,
        options_status: Value::Null,
        spot: None,
        option_archive: None,
    };
    restarted.tick(&boundary, &mut db).unwrap();
    let held = strategy_rotation::selection::SelectionRecord::read(
        &c_next,
        nivra_core::sleeve::Sleeve::Cash,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        held.decision,
        strategy_rotation::selection::Decision::Keep {
            reason: "selection_cooldown_active".into(),
            awaiting: Vec::new(),
        }
    );
    assert_eq!(held.last_switch_session, Some(c.session));
    assert_eq!(
        running(&library).as_deref(),
        Some("fallback:vwap_reversion")
    );
    restarted.stop();
}

#[test]
fn a_restart_keeps_fired_triggers_spent_and_requeues_the_untaken() {
    use crate::runtime::wide::strategy_run::{HealthBasis, StrategyHealth};

    let dir = tempfile::tempdir().unwrap();
    let (c, mut cfg) = crate::runtime::decision::decision_fixture_config(dir.path());
    cfg.agent.as_mut().unwrap().mode = AgentMode::Shadow;
    cfg.strategy_execution = Some(planner::StrategyExecution {
        enabled: true,
        fallback: vec!["vwap_trend".into()],
        ..Default::default()
    });
    let portfolio = crate::runtime::tests::test_portfolio();
    let scanner = Scanner::default();
    let store = std::sync::Mutex::new(FeatureStore::new(Default::default()).unwrap());
    let mut db = crate::runtime::open_book(&c).unwrap();
    let idle = StrategyHealth {
        active_strategy_id: Some("fallback:vwap_trend".into()),
        active_basis: HealthBasis::Accepted,
        fresh_prospects: true,
        idle_minutes: 15,
        ..StrategyHealth::default()
    };
    let behind = StrategyHealth {
        session_net_pnl_bps: Some(5.0),
        replay_expected_bps: Some(80.0),
        ..idle.clone()
    };
    let cycle = |now: i64, health| Cycle {
        c: &c,
        cfg: &cfg,
        now,
        minute: 600,
        sealed: false,
        portfolio: &portfolio,
        instruments: &[],
        ranking: &[],
        decision_ready: true,
        prepared: true,
        scanner: &scanner,
        store: &store,
        index: None,
        regime: None,
        strategy_health: Some(health),
        options_status: Value::Null,
        spot: None,
        option_archive: None,
    };
    let start = |service: &mut Option<LaneService>| {
        if let Some(old) = service.take() {
            old.stop();
        }
        let mut next = LaneService::start(&c, &cfg).unwrap();
        // One slot: a second turn waits while the first is not taken.
        let (jobs, inbox) = sync_channel(1);
        next.jobs = Some(jobs);
        *service = Some(next);
        inbox
    };
    let reasons = |work: &Work| {
        work.triggers
            .iter()
            .map(|t| t.reason.to_owned())
            .collect::<Vec<_>>()
    };
    let fired = || {
        std::fs::read_to_string(lanes::root(&c).join("triggers.ndjson"))
            .unwrap()
            .lines()
            .filter(|line| line.contains(r#""event":"fired""#))
            .count()
    };
    let at = OPEN + 45 * 60_000;
    let mut service = None;

    let inbox = start(&mut service);
    let running = service.as_mut().unwrap();
    running.tick(&cycle(at, &idle), &mut db).unwrap();
    // The first turn holds the worker, so the next trigger fires and waits.
    running.tick(&cycle(at + 1_000, &behind), &mut db).unwrap();
    assert_eq!(reasons(&inbox.try_recv().unwrap().work), ["idle"]);
    assert!(inbox.try_recv().is_err());
    assert_eq!(fired(), 2);

    // Two minutes later the controller restarts mid-session.
    let inbox = start(&mut service);
    let restarted = service.as_mut().unwrap();
    restarted
        .tick(&cycle(at + 120_000, &behind), &mut db)
        .unwrap();
    let work = inbox.try_recv().unwrap().work;
    assert_eq!(reasons(&work), ["below_expectation"]);
    assert_eq!(work.triggers[0].observed_ms, at + 1_000);
    assert_eq!(fired(), 2, "nothing fires again inside its cooldown");

    // Once the cooldown has run from the original firing, it fires again.
    let cooldown = cfg
        .agent
        .as_ref()
        .unwrap()
        .triggers()
        .desk
        .strategy_health
        .cooldown_ms;
    restarted
        .tick(&cycle(at + cooldown, &idle), &mut db)
        .unwrap();
    assert_eq!(reasons(&inbox.try_recv().unwrap().work), ["idle"]);
    service.unwrap().stop();
}
