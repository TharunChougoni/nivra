use super::*;

fn kinds(triggers: &[Trigger]) -> Vec<TriggerKind> {
    triggers.iter().map(|trigger| trigger.kind).collect()
}

#[test]
fn quiet_equity_follows_trade_activity() {
    let mut engine = TriggerEngine::new(TriggerSettings::default());
    let mut observation = Observation {
        now: 1_000,
        minute: 555,
        open_minute: 555,
        phase: Phase::Open,
        fills: 0,
        equity_budget_left: true,
        research_budget_left: true,
        requests_queued: 0,
        rankers: &[],
        after_close_due: false,
        review_running: false,
        strategy_supervision: true,
        strategy_accepted: true,
        strategy_health: None,
        regime: None,
    };
    let fired = engine.observe(&observation);
    assert_eq!(kinds(&fired), [TriggerKind::Schedule]);
    assert_eq!(fired[0].kind.lane(), Lane::Equity);
    // Fills start no turn of their own.
    observation.now += 2_000;
    observation.fills = 2;
    assert!(engine.observe(&observation).is_empty());

    // Quiet counts from the last fill, not from the open.
    let quiet = engine.settings().equity.quiet_ms;
    observation.now += quiet - 1;
    assert!(engine.observe(&observation).is_empty());
    observation.now += 1;
    let fired = engine.observe(&observation);
    assert_eq!(kinds(&fired), [TriggerKind::Quiet]);
    assert_eq!(fired[0].reason, "no_trade_activity");
    // Another fill restarts the quiet clock.
    observation.now += quiet - 1;
    observation.fills = 3;
    assert!(engine.observe(&observation).is_empty());
    observation.now += quiet - 1;
    assert!(engine.observe(&observation).is_empty());
    observation.now += 1;
    assert_eq!(kinds(&engine.observe(&observation)), [TriggerKind::Quiet]);
}

#[test]
fn drift_seal_and_after_close_research_fire_once_after_the_review() {
    let mut engine = TriggerEngine::new(TriggerSettings::default());
    let rankers = [RankerStats {
        name: "test-ranker".into(),
        live_hit_rate: 0.3,
        backtest_hit_rate: 0.6,
        samples: 20,
    }];
    let mut observation = Observation {
        now: 20_000,
        minute: 930,
        open_minute: 555,
        phase: Phase::Sealed,
        fills: 0,
        equity_budget_left: true,
        research_budget_left: true,
        requests_queued: 0,
        rankers: &rankers,
        after_close_due: true,
        review_running: false,
        strategy_supervision: false,
        strategy_accepted: false,
        strategy_health: None,
        regime: None,
    };
    // The after-close research turn waits while the review is queued or runs.
    let fired = engine.observe(&observation);
    assert_eq!(kinds(&fired), [TriggerKind::Drift, TriggerKind::Seal]);
    assert_eq!(
        fired[0].instrument_key.as_deref(),
        Some("ranker:test-ranker")
    );
    assert!(engine.observe(&observation).is_empty());
    assert_eq!(engine.next().unwrap().0, Lane::Research);
    assert_eq!(engine.next().unwrap().0, Lane::Review);
    observation.review_running = true;
    assert!(engine.observe(&observation).is_empty());

    // The review leaves an agenda: one research turn takes both, on the
    // schedule and not on quiet, and never fires again.
    engine.push(Trigger::new(
        TriggerKind::Agenda,
        "review_agenda",
        observation.now,
    ));
    observation.review_running = false;
    let fired = engine.observe(&observation);
    assert_eq!(kinds(&fired), [TriggerKind::AfterClose]);
    assert_eq!(fired[0].reason, "post_close");
    let (lane, batch) = engine.next().unwrap();
    assert_eq!(lane, Lane::Research);
    assert_eq!(
        kinds(&batch),
        [TriggerKind::AfterClose, TriggerKind::Agenda]
    );
    observation.now += 4 * engine.settings().equity.quiet_ms;
    assert!(engine.observe(&observation).is_empty());
    assert!(engine.next().is_none());

    // A failed review leaves no agenda; research still runs after the close.
    let mut engine = TriggerEngine::new(TriggerSettings::default());
    observation.rankers = &[];
    assert_eq!(kinds(&engine.observe(&observation)), [TriggerKind::Seal]);
    assert_eq!(engine.next().unwrap().0, Lane::Review);
    assert_eq!(
        kinds(&engine.observe(&observation)),
        [TriggerKind::AfterClose]
    );
}

#[test]
fn an_active_strategy_triggers_only_for_supervision() {
    let mut engine = TriggerEngine::new(TriggerSettings::default());
    let mut o = Observation {
        now: 1_000,
        minute: 555,
        open_minute: 555,
        phase: Phase::Open,
        fills: 0,
        equity_budget_left: true,
        research_budget_left: false,
        requests_queued: 0,
        rankers: &[],
        after_close_due: false,
        review_running: false,
        strategy_supervision: true,
        strategy_accepted: true,
        strategy_health: None,
        regime: Some("unknown"),
    };
    // Open fires once; fills trigger nothing.
    assert_eq!(
        engine
            .observe(&o)
            .iter()
            .map(|t| (t.kind, t.reason.as_str()))
            .collect::<Vec<_>>(),
        [(TriggerKind::Schedule, "open")]
    );
    for step in 1..=3 {
        o.now += 5_000;
        o.fills = step;
        assert!(engine.observe(&o).is_empty(), "step {step} stays quiet");
    }
    // First known regime after an unknown open fires `regime_changed`.
    o.now += 5_000;
    o.regime = Some("up_trend/normal_vol/strong/no_gap");
    assert_eq!(
        engine
            .observe(&o)
            .iter()
            .map(|t| (t.kind, t.reason.as_str()))
            .collect::<Vec<_>>(),
        [(TriggerKind::Schedule, "regime_changed")]
    );
    // Transient unknown does not re-fire when the same regime returns.
    o.now += 400_000;
    o.regime = Some("unknown");
    assert!(engine.observe(&o).is_empty());
    o.now += 5_000;
    o.regime = Some("up_trend/normal_vol/strong/no_gap");
    assert!(engine.observe(&o).is_empty());

    // A real regime shift after cooldown fires `regime_changed`.
    o.now += 400_000;
    o.regime = Some("down_trend/high_vol/weak/gap");
    assert_eq!(
        engine
            .observe(&o)
            .iter()
            .map(|t| (t.kind, t.reason.as_str()))
            .collect::<Vec<_>>(),
        [(TriggerKind::Schedule, "regime_changed")]
    );

    o.phase = Phase::PreClose;
    o.now += 5_000;
    assert_eq!(kinds(&engine.observe(&o)), [TriggerKind::Schedule]);
}

#[test]
fn the_strategy_is_chosen_before_the_open_and_research_searches_when_none_is_accepted() {
    let observe = |engine: &mut TriggerEngine, phase, minute, accepted, now| {
        engine
            .observe(&Observation {
                now,
                minute,
                open_minute: 555,
                phase,
                fills: 0,
                equity_budget_left: true,
                research_budget_left: true,
                requests_queued: 0,
                rankers: &[],
                after_close_due: false,
                review_running: false,
                strategy_supervision: true,
                strategy_accepted: accepted,
                strategy_health: None,
                regime: None,
            })
            .iter()
            .map(|t| (t.kind, t.reason.clone()))
            .collect::<Vec<_>>()
    };
    let mut engine = TriggerEngine::new(TriggerSettings::default());
    // Before 09:00 nothing fires; at 09:00 the choice and the search fire once.
    assert!(observe(&mut engine, Phase::PreOpen, 539, false, 1).is_empty());
    assert_eq!(
        observe(&mut engine, Phase::PreOpen, 540, false, 2),
        [
            (TriggerKind::PreOpen, "choose_strategy".to_owned()),
            (
                TriggerKind::StrategySearch,
                "no_accepted_strategy".to_owned()
            ),
        ]
    );
    assert!(observe(&mut engine, Phase::PreOpen, 541, false, 3).is_empty());
    // Equity makes the choice first; research searches on its own lane.
    let (lane, batch) = engine.next().unwrap();
    assert_eq!(
        (lane, kinds(&batch)),
        (Lane::Equity, vec![TriggerKind::PreOpen])
    );
    let (lane, batch) = engine.next().unwrap();
    assert_eq!(
        (lane, kinds(&batch)),
        (Lane::Research, vec![TriggerKind::StrategySearch])
    );
    // The open still re-evaluates; the search does not repeat.
    assert_eq!(
        observe(&mut engine, Phase::Open, 555, false, 4),
        [(TriggerKind::Schedule, "open".to_owned())]
    );
    // An accepted strategy needs no search; a closed or unprepared book
    // gets no pre-open turn; a late configured minute waits for it.
    let mut accepted = TriggerEngine::new(TriggerSettings::default());
    assert_eq!(
        observe(&mut accepted, Phase::PreOpen, 545, true, 1),
        [(TriggerKind::PreOpen, "choose_strategy".to_owned())]
    );
    let mut closed = TriggerEngine::new(TriggerSettings::default());
    assert!(observe(&mut closed, Phase::Closed, 545, false, 1).is_empty());
    let mut late = TriggerSettings::default();
    late.equity.pre_open_minute = 550;
    let mut late = TriggerEngine::new(late);
    assert!(observe(&mut late, Phase::PreOpen, 545, false, 1).is_empty());
    // A controller that starts after the open searches from the open turn.
    let mut restarted = TriggerEngine::new(TriggerSettings::default());
    assert_eq!(
        observe(&mut restarted, Phase::Open, 560, false, 1),
        [
            (TriggerKind::Schedule, "open".to_owned()),
            (
                TriggerKind::StrategySearch,
                "no_accepted_strategy".to_owned()
            ),
        ]
    );
}

#[test]
fn strategy_health_has_an_equity_trigger_and_an_optional_policy_block() {
    let kind: TriggerKind = serde_json::from_str(r#""strategy_health""#).unwrap();
    assert_eq!(kind.lane(), Lane::Equity);
    let example: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../../packaging/rust/strategy-health.fragment.json"
    ))
    .unwrap();
    let example: TriggerSettings =
        serde_json::from_value(example["agent"]["triggers"].clone()).unwrap();
    assert_eq!(example, TriggerSettings::default());
    let defaults = serde_json::to_value(example).unwrap();
    assert!(defaults["equity"].get("strategy_health").is_none());
    let settings: TriggerSettings = serde_json::from_value(serde_json::json!({
        "equity": {"strategy_health": {"idle_minutes": 9}}
    }))
    .unwrap();
    assert!(settings.validate());
    assert_eq!(
        serde_json::to_value(settings).unwrap()["equity"]["strategy_health"]["idle_minutes"],
        9
    );
}

#[test]
fn strategy_health_reasons_have_independent_cooldowns_and_ignore_the_model_budget() {
    use crate::runtime::wide::strategy_run::HealthBasis;

    let defaults = TriggerSettings::default();
    let cooldown = defaults.equity.strategy_health.cooldown_ms;
    let mut engine = TriggerEngine::new(defaults);
    let mut health = StrategyHealth {
        active_strategy_id: Some("strategy".into()),
        active_basis: HealthBasis::Accepted,
        fresh_prospects: true,
        idle_minutes: 15,
        session_net_pnl_bps: Some(-100.0),
        replay_expected_bps: Some(10.0),
        completed_calls: 5,
        failed_calls: 3,
        recent_actions: 6,
        refusals_by_code: BTreeMap::from([("price_above_max".into(), 3)]),
        ..StrategyHealth::default()
    };
    let start = 1_000_000;
    let mut observe = |health: &StrategyHealth, now, phase, equity_spent: f64| {
        let fired = engine.observe(&Observation {
            now,
            minute: 600,
            open_minute: 555,
            phase,
            fills: 0,
            equity_budget_left: equity_spent < 1.0,
            research_budget_left: false,
            requests_queued: 0,
            rankers: &[],
            after_close_due: false,
            review_running: false,
            strategy_supervision: true,
            strategy_accepted: true,
            strategy_health: Some(health),
            regime: None,
        });
        while engine.next().is_some() {}
        fired
            .into_iter()
            .filter(|trigger| trigger.kind == TriggerKind::StrategyHealth)
            .map(|trigger| trigger.reason)
            .collect::<Vec<_>>()
    };
    const RUNNING_REASONS: [&str; 5] =
        ["idle", "losing", "below_expectation", "failing", "refusals"];
    for phase in [Phase::PreOpen, Phase::Closed, Phase::Sealed] {
        assert!(observe(&health, start, phase, 0.0).is_empty());
    }
    // The rule is deterministic code and spends no model budget, so a spent
    // equity budget never suppresses a health reason.
    assert_eq!(observe(&health, start, Phase::Open, 1.0), RUNNING_REASONS);
    // Each reason then waits its own cooldown.
    assert!(observe(&health, start + cooldown - 1, Phase::Open, 0.0).is_empty());
    assert_eq!(
        observe(&health, start + cooldown, Phase::Open, 0.0),
        RUNNING_REASONS
    );

    let mut fallback = StrategyHealth {
        active_basis: HealthBasis::Fallback,
        eligible_strategy_id: Some("eligible".into()),
        ..StrategyHealth::default()
    };
    assert!(observe(&fallback, start + cooldown + 1, Phase::Closed, 0.0).is_empty());
    assert_eq!(
        observe(&fallback, start + cooldown + 1, Phase::Open, 1.0),
        ["fallback_while_eligible"]
    );
    assert!(observe(&fallback, start + cooldown + 2, Phase::Open, 0.0).is_empty());
    fallback.active_basis = HealthBasis::Blocked;
    assert_eq!(
        observe(&fallback, start + 2 * cooldown + 1, Phase::Open, 0.0),
        ["fallback_while_eligible"]
    );
    fallback.active_basis = HealthBasis::StoodDown;
    assert!(observe(&fallback, start + 3 * cooldown + 1, Phase::Open, 0.0).is_empty());

    health.session_net_pnl_bps = Some(0.0);
    health.replay_expected_bps = None;
    health.fresh_prospects = false;
    health.completed_calls = 4;
    health.failed_calls = 4;
    health.recent_actions = 4;
    health.cash_drawdown_bps = Some(150.0);
    assert_eq!(
        observe(&health, start + 3 * cooldown + 1, Phase::PreClose, 0.0),
        ["losing"]
    );
}

#[test]
fn each_trigger_kind_runs_on_the_lane_that_owns_its_work() {
    use TriggerKind::*;
    let lanes: Vec<(TriggerKind, Lane)> = TriggerKind::ALL.iter().map(|k| (*k, k.lane())).collect();
    assert_eq!(
        lanes,
        [
            (Schedule, Lane::Equity),
            (PreOpen, Lane::Equity),
            (StrategyHealth, Lane::Equity),
            (Request, Lane::Research),
            (AfterClose, Lane::Research),
            (Quiet, Lane::Equity),
            (Agenda, Lane::Research),
            (Drift, Lane::Research),
            (StrategySearch, Lane::Research),
            (Seal, Lane::Review),
        ]
    );
}

#[test]
fn equity_turns_wait_for_strategy_execution() {
    let mut engine = TriggerEngine::new(TriggerSettings::default());
    let mut o = Observation {
        now: 1_000,
        minute: 555,
        open_minute: 555,
        phase: Phase::Open,
        fills: 0,
        equity_budget_left: true,
        research_budget_left: true,
        requests_queued: 0,
        rankers: &[],
        after_close_due: false,
        review_running: false,
        strategy_supervision: false,
        strategy_accepted: false,
        strategy_health: None,
        regime: None,
    };
    // Without strategy execution there is nothing for equity to choose.
    assert!(engine.observe(&o).is_empty());
    o.now += 4 * engine.settings().equity.quiet_ms;
    o.phase = Phase::PreClose;
    assert!(engine.observe(&o).is_empty());
    assert!(engine.next().is_none());
}
