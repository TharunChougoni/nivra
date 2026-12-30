//! The five-arena research engine end to end on a real research record and
//! workspace, with the market engines replaced by a deterministic runner:
//! Explore, the 1-bit validation look and its budget, promotion into the
//! library, the forward test's graduation and overfit demotion, partition
//! rolls, independent arena blocking, weekend nights and guidance.
use super::*;
use crate::runtime::autoresearch::coordinator::{Step, TurnEnd, TurnPlan, TurnResult, Turns, step};
use crate::runtime::autoresearch::runner::{ArenaRunner, Ran, Run};
use crate::runtime::autoresearch::{
    self, AutoGrant, AutoresearchSettings, TurnKind, arena, execute_with, parse_tool, promotion,
};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::strategy_library::{self, Library, reference};
use chrono::{Datelike, NaiveDate, Weekday};
use nivra_core::book::SleeveId;
use nivra_core::finance::Amount;
use nivra_core::qualification::{Evidence as Source, Rung, ScoreboardRow};
use nivra_core::research::*;
use nivra_store::research_memory::FindingQuery;
use nivra_store::research_v3::{ArenaStore, ResearchDay};
use serde_json::{Value, json};

fn date(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

fn ist(day: &str, h: u32, m: u32) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&format!("{day}T{h:02}:{m:02}:00+05:30"))
        .unwrap()
        .timestamp_millis()
}

/// Weekday P&L series: `base` rupees a day plus a deterministic wobble whose
/// shape `pattern` picks, so two patterns are uncorrelated.
fn evidence(from: NaiveDate, days: usize, base: i64, pattern: i64) -> Evidence {
    let mut daily = Vec::new();
    let mut day = from;
    let mut i = 0i64;
    while daily.len() < days {
        if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
            let wobble = ((i * (7 + 6 * pattern)) % (11 + 2 * pattern)) - (5 + pattern);
            daily.push((day, Amount::from_integer(base + wobble * 4)));
            i += 1;
        }
        day = day.succ_opt().unwrap();
    }
    let third = daily.len() / 3;
    let folds = (0..3)
        .map(|f| {
            let rows =
                daily[f * third..if f == 2 { daily.len() } else { (f + 1) * third }].to_vec();
            Fold {
                qualification_net_pnl: Some(
                    rows.iter()
                        .try_fold(Amount::ZERO, |s, r| s.checked_add(r.1))
                        .unwrap(),
                ),
                max_drawdown_bps: 50,
                closed_trades: rows.len() as u64,
                open_positions: 0,
                daily_net_pnl: rows,
            }
        })
        .collect();
    let net = daily
        .iter()
        .try_fold(Amount::ZERO, |s, r| s.checked_add(r.1))
        .unwrap();
    let score = |net| ScenarioScore {
        net_pnl: net,
        max_drawdown_bps: 50,
        trades: days as u64,
        active_sessions: days as u32,
        failures: 0,
    };
    Evidence {
        trades: days as u64,
        active_sessions: days as u32,
        max_drawdown_bps: 50,
        failures: 0,
        open_positions: 0,
        capital: Amount::from_integer(100_000),
        scenarios: vec![
            (SpreadScenario::Normal, score(net)),
            (
                SpreadScenario::Double,
                score(net.checked_sub(Amount::from_integer(1)).unwrap()),
            ),
        ],
        daily,
        folds,
        param_count: None,
    }
}

/// Scores a candidate from its params: `base` and `pattern` shape the curve,
/// and validate reads the partition's validate block.
struct Fake;

impl ArenaRunner for Fake {
    fn engine_sha256(&self, _: ArenaId) -> String {
        nivra_core::hash::sha256_hex(b"fake-engine")
    }
    fn run(
        &self,
        _: &Config,
        _: &PlannerConfig,
        run: &Run<'_>,
        _: &dyn Fn() -> bool,
    ) -> Result<Ran> {
        let base = run.params["base"].as_i64().unwrap_or(40);
        let pattern = run.params["pattern"].as_i64().unwrap_or(0);
        let (from, days) = match run.tier {
            Tier::Explore => (run.spec.explore.from, 120),
            Tier::Validate => (run.spec.validate[0].from, 60),
        };
        let mut evidence = evidence(from, days, base, pattern);
        if run.tier == Tier::Validate && run.arena.slot().is_some() {
            for (current, historical) in [
                (SpreadScenario::Normal, SpreadScenario::HistoricalNormal),
                (SpreadScenario::Double, SpreadScenario::HistoricalDouble),
            ] {
                evidence
                    .scenarios
                    .push((historical, evidence.scenario(current).unwrap().clone()));
            }
        }
        Ok(Ran {
            diagnostics: json!({"fake":true}),
            report: Some(serde_json::to_vec(&json!({"fake_report":base}))?),
            summary: json!({"normal_spread":{"max_drawdown_bps":50}}),
            evidence,
        })
    }
}

fn settings(extra: Value) -> AutoresearchSettings {
    let mut value = json!({
        "enabled": true,
        "skill_review": false,
        "gates": {"min_dsr": 0.0},
        "forward": {"swing_sessions": 3, "intraday_sessions": 3, "options_sessions": 3,
            "min_check_sessions": 1, "min_trades": 1},
        "arenas": {"options:open": {"look_budget": 5}},
    });
    for (k, v) in extra.as_object().unwrap() {
        value[k] = v.clone();
    }
    value["arenas"]["options:open"]["release_refs"] =
        json!([{"name":"nifty_options_minute_2017","manifest_sha256":"a".repeat(64)}]);
    serde_json::from_value(value).unwrap()
}

fn planner(dir: &std::path::Path, settings: AutoresearchSettings) -> PlannerConfig {
    PlannerConfig {
        autoresearch: Some(settings),
        workspace: Some(serde_json::from_value(json!({"enabled": true})).unwrap()),
        research_tools: Some(
            serde_json::from_value(json!({
                "queue": dir.join("jobs.sqlite"),
                "stage_root": dir.join("stage"),
                "registrations": [],
            }))
            .unwrap(),
        ),
        ..Default::default()
    }
}

fn check_tool_guide(c: &Config, cfg: &PlannerConfig) -> Result<()> {
    use crate::runtime::workspace::{WorkspaceRoot, ensure};
    let root = ensure(
        &WorkspaceRoot::research(c, cfg)?,
        cfg.workspace.as_ref().unwrap(),
    )?;
    let guide = std::fs::read_to_string(root.join("reference/strategies/RESEARCH_TOOLS.md"))?;
    let mut baselines = 0;
    let mut jobs = 0;
    for example in guide.split("```json\n").skip(1) {
        let args: Value = serde_json::from_str(example.split_once("\n```").unwrap().0)?;
        let path = if args.get("source_path").is_some() {
            parse_tool("evaluate", args.clone())?;
            if !args["parent_candidate"].is_null() {
                continue;
            }
            let path = args["source_path"].as_str().unwrap();
            autoresearch::read_script(c, cfg, path)?;
            baselines += 1;
            root.join(path)
        } else if args.get("dataset_id").is_some() {
            let job: crate::runtime::harness::research::BacktestArgs =
                serde_json::from_value(args.clone())?;
            jobs += 1;
            root.join("reference/strategies")
                .join(format!("{}.luau", job.strategy.unwrap()))
        } else {
            continue;
        };
        assert!(path.is_file());
        let params: Value =
            serde_json::from_slice(&std::fs::read(path.with_extension("params.json"))?)?;
        assert_eq!(args["params"], params["params"]);
    }
    assert!(baselines >= 3 && jobs >= 2);
    Ok(())
}

/// A shipped options reference script, written into the research workspace.
fn options_script(c: &Config, cfg: &PlannerConfig) -> &'static str {
    let action = reference::FILES
        .iter()
        .filter_map(|(path, _)| path.strip_suffix(".luau"))
        .find_map(|name| reference::action(name).filter(|a| a.sleeve == SleeveId::Options))
        .expect("a shipped options reference");
    let root = crate::runtime::workspace::ensure(
        &crate::runtime::workspace::WorkspaceRoot::research(c, cfg).unwrap(),
        cfg.workspace.as_ref().unwrap(),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("scratch")).unwrap();
    std::fs::write(root.join("scratch/opt.luau"), action.source).unwrap();
    "scratch/opt.luau"
}

/// Hold the coordinator lease and open tonight's partitions and quotas the
/// way the coordinator does before a goal turn.
fn night(c: &Config, cfg: &PlannerConfig, sealed: NaiveDate, now: i64) -> AutoGrant {
    let settings = autoresearch::enabled(cfg).unwrap();
    let lease = autoresearch::open(c)
        .unwrap()
        .acquire_lease("coordinator", "test", 1, now, 86_400_000, &|_| true)
        .unwrap()
        .unwrap();
    let mut arenas = autoresearch::open_arena(c).unwrap();
    let x = arena::Ctx {
        c,
        cfg,
        settings,
        runner: &Fake,
        now,
        stop: &|| false,
    };
    assert!(
        arena::ensure_partitions(&x, &mut arenas, sealed, sealed)
            .unwrap()
            .is_empty()
    );
    let night = ResearchNight::at(now, 1230, 510, |_| true).unwrap();
    arenas
        .upsert_day(&ResearchDay {
            night,
            quotas: [ArenaQuota {
                explore: 10,
                compute_ms: 1,
            }; 5],
            plan_state: Some("written".into()),
            plan_blob: None,
            replans: 0,
            stop_reason: None,
            counters: json!({}),
            updated_ms: now,
        })
        .unwrap();
    AutoGrant {
        generation: lease.generation,
        kind: TurnKind::Goal,
        night: night.night_id,
    }
}

fn call(
    c: &Config,
    cfg: &PlannerConfig,
    grant: AutoGrant,
    name: &str,
    args: Value,
    now: i64,
) -> Result<Value> {
    execute_with(
        &Fake,
        c,
        cfg,
        Some(grant),
        parse_tool(name, args)?,
        now,
        &|| false,
    )
}

fn evaluate(
    c: &Config,
    cfg: &PlannerConfig,
    g: AutoGrant,
    path: &str,
    params: Value,
    now: i64,
) -> Value {
    call(
        c,
        cfg,
        g,
        "evaluate",
        json!({"arena":"options:open","source_path":path,"params":params,
            "parent_candidate":null}),
        now,
    )
    .unwrap()
}

fn scoreboard_row(version: &str, session: NaiveDate, net: i64) -> ScoreboardRow {
    ScoreboardRow {
        version: version.into(),
        sleeve: SleeveId::Options,
        slot: Some(nivra_core::book::SessionSlot::Open),
        session,
        evidence: Source::OptionEvidence,
        net_pnl: Amount::from_integer(net),
        trades: 2,
        drawdown_bps: 10,
        actions: 2,
        refusals: 0,
        calls: 4,
        failures: 0,
        regime_tags: Vec::new(),
        inconclusive: None,
        report_sha256: None,
        recorded_at_ms: 0,
    }
}

/// Explore → a 1-bit look → promotion → library registration → forward
/// graduation; a second version is demoted as overfit and leaves a negative
/// finding on its family.
#[test]
fn e2e_explore_validate_promote_and_forward_test() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves = test_sleeves("5000", "100000");
    let sealed = date("2026-12-11");
    c.session = sealed;
    let fragment: Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/autoresearch.fragment.json"
    ))?;
    let mut config = fragment["autoresearch"].clone();
    serde_json::from_value::<AutoresearchSettings>(config.clone())?.validate()?;
    config["campaign"] = json!({});
    assert!(serde_json::from_value::<AutoresearchSettings>(config).is_err());
    let cfg = planner(dir.path(), settings(json!({})));
    check_tool_guide(&c, &cfg)?;
    for (tool, args) in [
        ("goal_status", json!({"typo":true})),
        ("research_history", json!({"family":i64::MIN})),
        ("research_history", json!({"limit":0})),
        ("research_history", json!({"limit":21})),
    ] {
        assert!(parse_tool(tool, args).is_err());
    }
    let definitions =
        crate::runtime::agent::tools::autonomous_definitions(&cfg, autoresearch::TurnKind::Goal)?;
    for name in ["evaluate", "request_validation"] {
        assert!(
            definitions.iter().any(|d| d["name"] == name),
            "{name} missing"
        );
    }
    let settings = autoresearch::enabled(&cfg).unwrap().clone();
    let now = ist("2026-12-11", 22, 0);
    let g = night(&c, &cfg, sealed, now);
    let path = options_script(&c, &cfg);

    let explored = evaluate(&c, &cfg, g, path, json!({"base":40,"pattern":0}), now);
    assert_eq!(explored["verdict"], "pass", "{explored}");
    assert_eq!(explored["can_request_validation"], true);
    assert!(explored["curve"]["sharpe"].as_f64().unwrap() > 0.);
    assert!(explored["yearly_net"].is_object());
    let first = explored["candidate_id"].as_i64().unwrap();
    let history = call(
        &c,
        &cfg,
        g,
        "research_history",
        json!({"candidate_id":first}),
        now,
    )?;
    assert_eq!(
        history["candidate"]["params"],
        json!({"base":40,"pattern":0})
    );
    assert_eq!(history["candidate"]["source_path"], path);
    assert_eq!(history["candidate"]["explore"]["verdict"], "pass");
    assert!(history["candidate"].get("validate").is_none());
    // The same source and params is a repeat: no second trial.
    let again = evaluate(&c, &cfg, g, path, json!({"base":40,"pattern":0}), now + 1);
    assert_eq!(
        (again["repeat"].clone(), again["candidate_id"].as_i64()),
        (json!(true), Some(first))
    );
    let arenas = autoresearch::open_arena(&c)?;
    assert_eq!(arenas.arena_ledger(ArenaId::OptionsOpen)?.0, 1);

    // The look answers one bit and nothing else.
    let look = call(
        &c,
        &cfg,
        g,
        "request_validation",
        json!({"candidate_id":first}),
        now + 2,
    )?;
    assert_eq!(look, json!({"passed":true,"reason":"passed"}));
    let again = call(
        &c,
        &cfg,
        g,
        "request_validation",
        json!({"candidate_id":first}),
        now + 3,
    )?;
    assert_eq!(again, json!({"passed":false,"reason":"look_already_used"}));

    // Promotion starts the forward test and the outbox registers the version.
    let arenas = autoresearch::open_arena(&c)?;
    let promoted = arenas.promotions()?;
    assert_eq!(promoted.len(), 1);
    assert_eq!(promoted[0].state, PromotionState::Forward);
    assert!(arenas.pending_library_registrations()?.is_empty());
    let id = promoted[0].strategy_id.clone();
    let library = Library::at(strategy_library::root(&c)?);
    let entries = library.options_entries()?;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].strategy_id, id);
    assert_eq!(entries[0].params, json!({"base":40,"pattern":0}));
    // With no eligible version in the arena, the forward version is offered
    // as probation.
    promotion::publish_rungs(&c, &settings, &arenas)?;
    let slot = Some(nivra_core::book::SessionSlot::Open);
    assert_eq!(
        library.rungs()?.rung(&id, SleeveId::Options, slot),
        Rung::Probation
    );

    // Forward sessions near the validated expectation graduate it.
    let mut store = autoresearch::open(&c)?;
    let mut arenas = autoresearch::open_arena(&c)?;
    let expected = promoted[0].expected_daily_net.to_f64().round() as i64;
    for (i, day) in ["2026-12-14", "2026-12-15", "2026-12-16"]
        .iter()
        .enumerate()
    {
        store.record_score(&scoreboard_row(&id, date(day), expected + i as i64))?;
    }
    let moved = promotion::forward(&settings, &mut store, &mut arenas, now + 10)?;
    assert_eq!(moved.len(), 1);
    assert_eq!(
        (moved[0].to, moved[0].reason.as_str()),
        (PromotionState::Eligible, "forward_graduated")
    );
    promotion::publish_rungs(&c, &settings, &arenas)?;
    assert_eq!(
        library.rungs()?.rung(&id, SleeveId::Options, slot),
        Rung::Eligible
    );

    // A second, uncorrelated version validates, then loses forward: the
    // Pocock boundary rejects it as overfit and a negative finding names it.
    let second = evaluate(&c, &cfg, g, path, json!({"base":45,"pattern":3}), now + 20);
    assert_eq!(second["verdict"], "pass", "{second}");
    assert_ne!(second["family"], explored["family"]);
    let second = second["candidate_id"].as_i64().unwrap();
    let look = call(
        &c,
        &cfg,
        g,
        "request_validation",
        json!({"candidate_id":second}),
        now + 21,
    )?;
    assert_eq!(look["passed"], true);
    let id2 = autoresearch::open_arena(&c)?
        .promotions()?
        .into_iter()
        .find(|p| p.candidate_id == second)
        .unwrap()
        .strategy_id;
    store.record_score(&scoreboard_row(&id2, date("2026-12-14"), -5_000))?;
    let moved = promotion::forward(&settings, &mut store, &mut arenas, now + 30)?;
    assert_eq!(
        (moved[0].to, moved[0].reason.as_str()),
        (PromotionState::Demoted, "overfit_suspected")
    );
    let findings = store.findings(&FindingQuery {
        candidate_id: Some(second),
        limit: 5,
        ..FindingQuery::default()
    })?;
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].kind, "negative");
    // Shadow status reports both forward tests.
    let status = call(
        &c,
        &cfg,
        g,
        "shadow_status",
        json!({"strategy_id":null}),
        now + 31,
    )?;
    assert_eq!(status["forward_tests"].as_array().unwrap().len(), 2);
    Ok(())
}

/// Refusals cost no look; the family cap and the look budget hold; the
/// partition rolls once its looks are spent and the trial ledger only grows.
#[test]
fn e2e_looks_are_scarce_and_partitions_roll_with_a_monotonic_ledger() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves = test_sleeves("5000", "100000");
    let sealed = date("2026-12-11");
    c.session = sealed;
    let cfg = planner(
        dir.path(),
        settings(json!({"arenas":{"options:open":{"look_budget":3,"forward_capacity":1}}})),
    );
    let now = ist("2026-12-11", 22, 0);
    let g = night(&c, &cfg, sealed, now);
    let path = options_script(&c, &cfg);
    // A losing candidate fails Explore, and asking for its look costs nothing.
    let loser = evaluate(&c, &cfg, g, path, json!({"base":-40,"pattern":1}), now);
    assert_eq!(loser["verdict"], "reject");
    let refused = call(
        &c,
        &cfg,
        g,
        "request_validation",
        json!({"candidate_id":loser["candidate_id"]}),
        now + 1,
    )?;
    assert_eq!(
        refused,
        json!({"passed":false,"reason":"explore_not_passed"})
    );
    let partition = |c: &Config| {
        autoresearch::open_arena(c)
            .unwrap()
            .active_partition(ArenaId::OptionsOpen)
            .unwrap()
            .unwrap()
    };
    assert_eq!(partition(&c).looks_used, 0);

    // Two variants of one family: at budget 3 the 40% family share allows
    // one look, so the second refuses without spending.
    let a = evaluate(&c, &cfg, g, path, json!({"base":40,"pattern":0}), now + 2);
    let b = evaluate(&c, &cfg, g, path, json!({"base":41,"pattern":0}), now + 3);
    assert_eq!(a["family"], b["family"], "{a} {b}");
    let look = |id: &Value, at| {
        call(
            &c,
            &cfg,
            g,
            "request_validation",
            json!({"candidate_id":id}),
            at,
        )
        .unwrap()
    };
    assert_eq!(b["can_request_validation"], true);
    assert_eq!(look(&a["candidate_id"], now + 4)["passed"], true);
    let cached = evaluate(&c, &cfg, g, path, json!({"base":41,"pattern":0}), now + 5);
    assert_eq!(cached["repeat"], true);
    assert_eq!(cached["can_request_validation"], false);
    assert_eq!(cached["validation_blocked"], "family_look_limit");
    assert_eq!(partition(&c).looks_used, 1);
    assert_eq!(
        look(&b["candidate_id"], now + 5),
        json!({"passed":false,"reason":"family_look_limit"})
    );
    // A different family spends the second look; its pass finds no forward
    // slot, so it is not promoted.
    let other = evaluate(&c, &cfg, g, path, json!({"base":44,"pattern":3}), now + 6);
    assert_eq!(look(&other["candidate_id"], now + 7)["passed"], true);
    assert_eq!(autoresearch::open_arena(&c)?.promotions()?.len(), 1);
    let third = evaluate(&c, &cfg, g, path, json!({"base":43,"pattern":5}), now + 8);
    assert_eq!(look(&third["candidate_id"], now + 9)["passed"], true);
    assert_eq!(partition(&c).looks_used, 3);
    let spent = evaluate(&c, &cfg, g, path, json!({"base":42,"pattern":6}), now + 10);
    assert_eq!(
        look(&spent["candidate_id"], now + 11),
        json!({"passed":false,"reason":"look_budget_exhausted"})
    );

    // The next step rolls the spent partition; lifetime trials carry over
    // and the earlier families count as prior effective trials.
    let before = autoresearch::open_arena(&c)?.arena_ledger(ArenaId::OptionsOpen)?;
    assert_eq!(before.0, 6);
    let old = partition(&c);
    let settings = autoresearch::enabled(&cfg).unwrap();
    let x = arena::Ctx {
        c: &c,
        cfg: &cfg,
        settings,
        runner: &Fake,
        now: now + 12,
        stop: &|| false,
    };
    let mut arenas = autoresearch::open_arena(&c)?;
    arena::ensure_partitions(&x, &mut arenas, sealed, sealed)?;
    assert_eq!(
        partition(&c).looks_used,
        3,
        "no new evidence to justify a fresh look budget"
    );
    arena::ensure_partitions(&x, &mut arenas, sealed, sealed.succ_opt().unwrap())?;
    let new = partition(&c);
    assert_eq!((new.version, new.looks_used), (old.version + 1, 0));
    let after = arenas.arena_ledger(ArenaId::OptionsOpen)?;
    assert_eq!(after.0, before.0);
    assert!(after.1 > before.1, "{before:?} {after:?}");
    // The other arenas never rolled.
    assert_eq!(
        arenas
            .active_partition(ArenaId::CashIntraday)?
            .unwrap()
            .version,
        1
    );

    // Raising `look_budget` rolls a `looks_spent` partition even without newer
    // sealed data (`terms_changed` precedes `looks_spent`), and
    // `max_looks_per_night` caps looks within the rolling night window.
    let mut paced = settings.clone();
    paced
        .arenas
        .get_mut(&ArenaId::OptionsOpen)
        .unwrap()
        .look_budget = 6;
    paced
        .arenas
        .get_mut(&ArenaId::OptionsOpen)
        .unwrap()
        .max_looks_per_night = Some(1);
    let x_paced = arena::Ctx {
        c: &c,
        cfg: &cfg,
        settings: &paced,
        runner: &Fake,
        now: now + 13,
        stop: &|| false,
    };
    arena::ensure_partitions(&x_paced, &mut arenas, sealed, sealed.succ_opt().unwrap())?;
    let rolled = partition(&c);
    assert_eq!(
        (rolled.version, rolled.look_budget, rolled.looks_used),
        (new.version + 1, 6, 0)
    );
    let mut cfg_paced = cfg.clone();
    cfg_paced.autoresearch = Some(paced);
    let p1 = evaluate(
        &c,
        &cfg_paced,
        g,
        path,
        json!({"base":47,"pattern":7}),
        now + 14,
    );
    let p2 = evaluate(
        &c,
        &cfg_paced,
        g,
        path,
        json!({"base":48,"pattern":8}),
        now + 15,
    );
    assert_eq!(
        call(
            &c,
            &cfg_paced,
            g,
            "request_validation",
            json!({"candidate_id": p1["candidate_id"]}),
            now + 16,
        )?["passed"],
        true
    );
    assert_eq!(
        call(
            &c,
            &cfg_paced,
            g,
            "request_validation",
            json!({"candidate_id": p2["candidate_id"]}),
            now + 17,
        )?,
        json!({"passed":false,"reason":"night_look_limit_reached"})
    );
    Ok(())
}

/// One adviser, one new Explore score and two repeated evaluations.
struct Scripted<'a> {
    c: &'a Config,
    cfg: &'a PlannerConfig,
    kinds: Vec<(TurnKind, NaiveDate)>,
}

impl Turns for Scripted<'_> {
    fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd> {
        self.kinds.push((plan.kind, plan.grant.night));
        let text = match plan.kind {
            TurnKind::Plan => {
                assert_eq!(plan.brief["arenas"].as_array().unwrap().len(), 5);
                "Compare opening drift after costs.".into()
            }
            TurnKind::Goal => {
                assert_eq!(plan.brief["guidance"], "Compare opening drift after costs.");
                let path = options_script(self.c, self.cfg);
                let result = execute_with(
                    &Fake,
                    self.c,
                    self.cfg,
                    Some(plan.grant),
                    parse_tool(
                        "evaluate",
                        json!({"arena":"options:open","source_path":path,
                        "params":{"base":40},"parent_candidate":null}),
                    )?,
                    plan.cutoff_ms,
                    &|| false,
                )?;
                if plan.brief["continuing"] == true {
                    assert_eq!(result["repeat"], true);
                    assert_eq!(
                        plan.brief["recent_explore"][0]["candidate_id"],
                        result["candidate_id"]
                    );
                }
                execute_with(
                    &Fake,
                    self.c,
                    self.cfg,
                    Some(plan.grant),
                    parse_tool(
                        "finding_record",
                        json!({"candidate_id":result["candidate_id"],
                    "kind":"inconclusive","observation":format!("turn {}",self.kinds.len()),
                    "scope":"open","limitation":"small sample","next_test":"different mechanism"}),
                    )?,
                    plan.cutoff_ms,
                    &|| false,
                )?;
                String::new()
            }
            TurnKind::SkillReview => String::new(),
        };
        let (calls, cost_usd) = if plan.kind == TurnKind::Plan {
            (25, 2.50)
        } else {
            (1, 0.01)
        };
        Ok(TurnEnd {
            result: TurnResult::Ok,
            calls,
            cost_usd,
            skill_verdicts: Vec::new(),
            text,
        })
    }
}

/// A blocked cash swing arena never holds the others; Saturday and Sunday
/// are their own nights; repeats and new notes do not reset idle.
#[test]
fn e2e_arenas_block_independently_and_weekend_nights_get_one_brief() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves = test_sleeves("5000", "100000");
    let sealed = date("2026-12-11");
    c.session = sealed;
    c.previous_session = date("2026-12-10");
    let cfg = planner(
        dir.path(),
        settings(json!({
            "plan": {"model": {"provider": "openai-codex", "id": "gpt-6.3-astra", "thinking": "high"}},
            "arenas": {"cash_swing": {"history_from": "2026-11-01"}, "options:open": {"look_budget": 5}},
        })),
    );
    let mut turns = Scripted {
        c: &c,
        cfg: &cfg,
        kinds: Vec::new(),
    };
    let run = |at: i64, turns: &mut Scripted<'_>| {
        let clock = move || at;
        step(&mut Step {
            c: &c,
            cfg: &cfg,
            owner: "test:1",
            clock: &clock,
            turns,
            stop: &|| false,
            runner: &Fake,
            sealed_today: false,
            last_sealed: sealed,
        })
        .unwrap()
    };
    let saturday = ist("2026-12-12", 22, 0);
    assert_eq!(run(saturday, &mut turns).state, "night_planned");
    // Planner (Astra) cost and calls are isolated from the research day budget.
    let plan_spend = autoresearch::open(&c)?.day_spend(date("2026-12-12"))?;
    assert_eq!(plan_spend.turns, 0);
    assert_eq!(plan_spend.calls, 0);
    assert_eq!(plan_spend.usd_micros, 0);
    let arenas = autoresearch::open_arena(&c)?;
    let day = arenas.day(date("2026-12-12"))?.unwrap();
    assert_eq!(day.night.kind, NightKind::NonSession);
    assert_eq!(
        day.counters["blocked"]["cash_swing"],
        "partition_history_too_short"
    );
    assert_eq!(day.quotas[arena::index(ArenaId::CashSwing)].explore, 0);
    assert!(day.quotas[arena::index(ArenaId::OptionsOpen)].explore > 0);
    assert!(arenas.active_partition(ArenaId::CashSwing)?.is_none());
    assert!(arenas.active_partition(ArenaId::CashIntraday)?.is_some());
    assert_eq!(
        day.plan_blob.as_deref(),
        Some("Compare opening drift after costs.")
    );
    assert_eq!(
        run(saturday + 60_000, &mut turns).state,
        "goal_step_finished"
    );
    let spent = autoresearch::open_arena(&c)?
        .day(date("2026-12-12"))?
        .unwrap();
    assert_eq!(spent.counters["explore"]["options:open"], 1);
    assert_eq!(
        run(saturday + 120_000, &mut turns).state,
        "goal_step_finished"
    );
    assert_eq!(
        run(saturday + 180_000, &mut turns).state,
        "goal_step_finished"
    );
    assert_eq!(
        run(saturday + 240_000, &mut turns).reason.as_deref(),
        Some("goal_turns_idle")
    );
    assert_eq!(
        turns
            .kinds
            .iter()
            .filter(|(k, _)| *k == TurnKind::Plan)
            .count(),
        1
    );
    // Sunday evening is a new night with its own plan and quotas.
    let sunday = ist("2026-12-13", 21, 0);
    assert_eq!(run(sunday, &mut turns).state, "night_planned");
    let nights: Vec<NaiveDate> = turns.kinds.iter().map(|(_, n)| *n).collect();
    assert!(nights.contains(&date("2026-12-12")) && nights.contains(&date("2026-12-13")));
    assert_eq!(autoresearch::open_arena(&c)?.recent_nights(5)?.len(), 2);
    Ok(())
}

#[test]
fn e2e_autoresearch_stall_notice_survives_refusal_and_settles_on_retry() {
    use crate::runtime::autoresearch::stall;
    let waiting = |nights: u32, night: &str| stall::NightWait {
        night: date(night),
        since: date("2026-11-25"),
        nights,
        reason: "partition_missing".into(),
        detail: None,
    };
    let due = stall::due(Vec::new(), Some(&waiting(2, "2026-11-26")));
    assert_eq!(due.len(), 1);
    assert_eq!(due[0]["nights_waited"], 2);
    let (held, failures) = stall::settle(due.clone(), |_| {
        Err("research_loop_alert_unavailable".into())
    });
    assert_eq!(held, due);
    assert_eq!(failures, vec!["research_loop_alert_unavailable".to_owned()]);
    let refreshed = stall::due(held, Some(&waiting(3, "2026-11-27")));
    assert_eq!(refreshed[0]["nights_waited"], 3);
    let mut delivered = Vec::new();
    let (remaining, failures) = stall::settle(refreshed, |notice| {
        delivered.push(notice);
        Ok(crate::alert::Queued::New)
    });
    assert!(remaining.is_empty() && failures.is_empty());
    assert_eq!(delivered.len(), 1);
}

/// One research.sqlite hosts the lanes and the arena protocol; the read-only
/// arena view never writes.
#[test]
fn e2e_research_sqlite_hosts_lane_messages_and_the_arena_protocol() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let c = config(dir.path());
    // A missing swing tape survives restart without holding the options queue.
    let first = date("2026-12-10");
    let next = date("2026-12-11");
    {
        let mut store = autoresearch::open(&c)?;
        store.queue_seal(first)?;
        store.finish_scores(ArenaId::OptionsOpen, first)?;
    }
    let mut store = autoresearch::open(&c)?;
    store.queue_seal(next)?;
    store.queue_seal(next)?;
    assert_eq!(
        store.pending_scores(ArenaId::CashSwing, next)?,
        [first, next]
    );
    assert_eq!(store.pending_scores(ArenaId::OptionsOpen, next)?, [next]);
    let db = store.into_connection();
    db.execute_batch("CREATE TRIGGER fail_shadow BEFORE INSERT ON swing_shadow BEGIN SELECT RAISE(ABORT,'failed'); END;")?;
    let mut store = autoresearch::open(&c)?;
    let swing = ScoreboardRow {
        sleeve: SleeveId::CashSwing,
        slot: None,
        evidence: Source::SwingDryRun,
        ..scoreboard_row("swing", first, 42)
    };
    let shadow = nivra_store::research_memory::SwingShadow {
        session: first,
        state: b"{}".to_vec(),
    };
    assert!(store.record_swing_score(&swing, &shadow.state).is_err());
    assert!(store.scores(SleeveId::CashSwing)?.is_empty());
    db.execute_batch("DROP TRIGGER fail_shadow")?;
    store.record_swing_score(&swing, &shadow.state)?;
    assert_eq!(autoresearch::open(&c)?.swing_shadow("swing")?, Some(shadow));
    assert!(store.record_swing_score(&swing, b"stale").is_err());
    let tables: i64 = db.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN
         ('lane_messages','lane_message_events','arena','promotion','forward_row')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tables, 5);
    let arenas: ArenaStore = autoresearch::read_arena(&c)?.unwrap();
    assert_eq!(arenas.arena_ledger(ArenaId::CashSwing)?, (0, 0.));
    assert!(autoresearch::sealed_windows(&c)?.is_empty());

    // Data-bound partition clamping & per-arena drawdown overrides.
    struct Capped(NaiveDate);
    impl ArenaRunner for Capped {
        fn engine_sha256(&self, arena: ArenaId) -> String {
            Fake.engine_sha256(arena)
        }
        fn data_max_date(
            &self,
            _c: &Config,
            arena: ArenaId,
            _settings: &crate::runtime::autoresearch::ArenaSettings,
        ) -> Result<Option<NaiveDate>> {
            Ok((arena == ArenaId::OptionsOpen).then_some(self.0))
        }
        fn run(
            &self,
            c: &Config,
            cfg: &PlannerConfig,
            run: &Run<'_>,
            stop: &dyn Fn() -> bool,
        ) -> Result<Ran> {
            Fake.run(c, cfg, run, stop)
        }
    }
    let mut cfg_settings = settings(json!({
        "gates": {"min_dsr": 0.0, "max_drawdown_bps": 1500},
        "forward": {"swing_sessions": 3, "intraday_sessions": 3, "options_sessions": 3,
            "min_check_sessions": 1, "min_trades": 1, "max_drawdown_bps": 1500},
        "arenas": {"options:open": {"look_budget": 5, "max_drawdown_bps": 3000}}
    }));
    assert_eq!(
        cfg_settings
            .gates_for(ArenaId::OptionsOpen)
            .max_drawdown_bps,
        3000
    );
    assert_eq!(
        cfg_settings
            .gates_for(ArenaId::CashIntraday)
            .max_drawdown_bps,
        1500
    );
    assert_eq!(
        cfg_settings
            .forward_policy(ArenaId::OptionsOpen, Some(2000))
            .max_drawdown_bps,
        3000
    );
    let cfg = planner(dir.path(), cfg_settings.clone());
    let mut arenas = autoresearch::open_arena(&c)?;
    let now = 1_797_200_000_000;
    let uncapped = arena::Ctx {
        c: &c,
        cfg: &cfg,
        settings: &cfg_settings,
        runner: &Fake,
        now,
        stop: &|| false,
    };
    assert!(
        arena::ensure_partitions(
            &uncapped,
            &mut arenas,
            date("2026-12-11"),
            date("2026-12-11")
        )?
        .is_empty()
    );
    let v1 = arenas.active_partition(ArenaId::OptionsOpen)?.unwrap();
    assert_eq!(v1.spec.validate[0].to, date("2026-12-11"));
    let capped_runner = Capped(date("2026-07-02"));
    let capped = arena::Ctx {
        runner: &capped_runner,
        now: now + 1,
        ..uncapped
    };
    assert!(
        arena::ensure_partitions(&capped, &mut arenas, date("2026-12-11"), date("2026-12-11"))?
            .is_empty()
    );
    let v2 = arenas.active_partition(ArenaId::OptionsOpen)?.unwrap();
    assert_eq!(v2.version, v1.version + 1);
    assert_eq!(v2.spec.validate[0].to, date("2026-07-02"));
    assert_eq!(v2.spec.validate[0].from, date("2026-01-03"));
    cfg_settings.enabled = true;
    Ok(())
}
