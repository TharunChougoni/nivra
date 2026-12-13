use super::*;
use crate::runtime::autoresearch::{self, AutoresearchSettings, jobs, skills};
use chrono::NaiveDate;
use nivra_store::research_memory::{NewCampaign, NewIdea, Store};
use serde_json::{Value, json};
use std::path::Path;

fn date(s: &str) -> NaiveDate {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
}

fn ist(day: &str, h: u32, m: u32) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&format!("{day}T{h:02}:{m:02}:00+05:30"))
        .unwrap()
        .timestamp_millis()
}

#[test]
fn e2e_autoresearch_goal_defaults_store_lifecycle_and_skill_materialization() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = date("2026-11-26");

    // AutoresearchSettings always defaults to Goal mode (no legacy classic mode).
    let settings = AutoresearchSettings::default();
    assert_eq!(settings.goal.target_incumbents, 0);

    // Open unified research.sqlite, create a campaign, record an idea, and
    // verify crash-recovery settles abandoned turns cleanly.
    let mut store = autoresearch::open(&c).unwrap();
    let manifest_bytes = serde_json::to_vec(&json!({"name": "e2e-campaign"})).unwrap();
    let campaign = store
        .ensure_campaign(&NewCampaign {
            name: "e2e-campaign",
            segment: autoresearch::SEGMENT,
            manifest: &manifest_bytes,
            development_from: date("2026-01-01"),
            development_to: date("2026-09-30"),
            selection_from: date("2026-10-01"),
            trial_cap: 10,
            now: ist("2026-11-26", 16, 0),
        })
        .unwrap();
    assert_eq!(campaign.trial_cap, 10);

    let (idea, duplicate) = store
        .record_idea(&NewIdea {
            campaign_id: Some(campaign.id),
            origin_request_key: None,
            family: "momentum",
            regime: nivra_core::autoresearch::Regime::Trend,
            mechanism: "cross_sectional",
            hypothesis: "daily winners persist over 5 sessions",
            falsifier: "negative net after cost on fold 2",
            comparator: "vwap_trend",
            parent_experiment_id: None,
            now: ist("2026-11-26", 16, 5),
        })
        .unwrap();
    assert!(!duplicate && idea.id > 0);

    // Materialize approved skills into workspace (empty store leaves workspace clean).
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    assert_eq!(skills::materialize(&ws, &store).unwrap(), 0);
    autoresearch::restore_skills(&c, &ws).unwrap();

    // Upfront turn reservation clamps to remaining daily allowance for ALL turn
    // kinds (including SkillReview) when turn.usd == day.usd and prior spend > 0,
    // while still refusing once the day is genuinely exhausted.
    let limits = nivra_core::autoresearch::DayLimits {
        variants: 500,
        turns: 500,
        calls: 10_000,
        usd_micros: 50_000_000,
    };
    let partial = nivra_core::autoresearch::DaySpend {
        variants: 0,
        turns: 7,
        calls: 101,
        usd_micros: 146_196,
    };
    let (calls, usd) =
        autoresearch::coordinator::clamp_turn_reservation(5_000, 50.0, &partial, &limits);
    assert_eq!(calls, 5_000);
    assert_eq!(usd, 50_000_000 - 146_196);
    assert_eq!(limits.turn_refusal(&partial, calls, usd), None);

    let exhausted = nivra_core::autoresearch::DaySpend {
        usd_micros: 50_000_000,
        ..partial
    };
    let (ecalls, eusd) =
        autoresearch::coordinator::clamp_turn_reservation(5_000, 50.0, &exhausted, &limits);
    assert_eq!(
        limits.turn_refusal(&exhausted, ecalls, eusd),
        Some("day_usd_exhausted")
    );

    // RecentArchiveWindow::after must skip replay_exposed dates rather than
    // permanently deadlocking a frozen quote_draft whose first post-freeze day
    // was exposed by Desk or a morning research replay.
    let mut replay_cfg = config(dir.path());
    replay_cfg.session = date("2026-12-14");
    let strategy: crate::runtime::harness::research::CandidateStrategySettings =
        serde_json::from_value(json!({
            "enabled": true,
            "abi": "strategy_actions_luau_v1",
            "recent_archive_sessions": 3
        }))
        .unwrap();
    store
        .record_replay_exposure(date("2026-12-09"), date("2026-12-09"))
        .unwrap();
    let is_blocked = |day: NaiveDate| Ok(store.replay_exposed(day, day)?);
    // Only two unexposed days (Dec 10, Dec 11) exist by Dec 11 evening.
    let before = crate::runtime::harness::research::RecentArchiveWindow::after(
        &replay_cfg,
        &strategy,
        date("2026-12-08"),
        ist("2026-12-11", 23, 0),
        &is_blocked,
    )
    .unwrap();
    assert!(before.is_none());
    // Once Dec 14 seals, the window advances past exposed Dec 09 to Dec 10..14.
    let after = crate::runtime::harness::research::RecentArchiveWindow::after(
        &replay_cfg,
        &strategy,
        date("2026-12-08"),
        ist("2026-12-14", 23, 0),
        &is_blocked,
    )
    .unwrap()
    .expect("unexposed post-freeze window");
    assert_eq!(
        after.sessions,
        vec![date("2026-12-10"), date("2026-12-11"), date("2026-12-14")]
    );
}

#[test]
fn e2e_autoresearch_stall_notice_survives_refusal_and_settles_on_retry() {
    use crate::runtime::autoresearch::stall;

    let waiting = |nights: u32, night: &str| stall::NightWait {
        night: date(night),
        since: date("2026-11-25"),
        nights,
        reason: "waiting_for_tape".into(),
        detail: None,
    };
    let due = stall::due(Vec::new(), Some(&waiting(2, "2026-11-26")));
    assert_eq!(due.len(), 1);
    assert_eq!(due[0]["nights_waited"], 2);

    // A refused alert stays durable until a later tick queues it cleanly.
    let (held, failures) = stall::settle(due.clone(), |_| {
        Err("research_loop_alert_unavailable".into())
    });
    assert_eq!(held, due);
    assert_eq!(failures, vec!["research_loop_alert_unavailable".to_owned()]);

    let refreshed = stall::due(held, Some(&waiting(3, "2026-11-27")));
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0]["nights_waited"], 3);

    let mut delivered = Vec::new();
    let (remaining, failures) = stall::settle(refreshed, |notice| {
        delivered.push(notice);
        Ok(crate::alert::Queued::New)
    });
    assert!(remaining.is_empty());
    assert!(failures.is_empty());
    assert_eq!(delivered.len(), 1);
}

#[test]
fn e2e_research_sqlite_hosts_both_autoresearch_and_lane_messages() {
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(dir.path());
    c.session = date("2026-11-26");
    let store = autoresearch::open(&c).unwrap();
    let db = store.into_connection();

    // Verify unified research.sqlite schema includes lane_messages & lane_message_events.
    let has_table: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('lane_messages', 'lane_message_events')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(has_table, 2);

    let root = autoresearch::research_root(&c).unwrap();
    assert!(root.join("research.sqlite").is_file());
    let _ = Store::open_read_only(&root).unwrap();
}

/// Ten years of a loaded `nse_daily` release through the campaign's own
/// manifest, snapshot, coverage and bar job, with shipped Luau strategies.
#[test]
#[ignore = "requires a loaded nse_daily release at NIVRA_RESEARCH_HISTORY_TEST_URL and a built nivra"]
fn a_decade_campaign_reads_research_history_and_runs_luau_strategies() -> Result<()> {
    use nivra_store::market_archive::ReleaseRef;
    use std::{io::Write, os::unix::fs::OpenOptionsExt, time::Instant};
    let Ok(url) = std::env::var("NIVRA_RESEARCH_HISTORY_TEST_URL") else {
        eprintln!("skipped: NIVRA_RESEARCH_HISTORY_TEST_URL is not set");
        return Ok(());
    };
    let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
    let (auth, location) = rest.rsplit_once('@').ok_or("fixture_url")?;
    let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.session = date("2026-11-26");
    let mut settings = AutoresearchSettings {
        enabled: true,
        ..Default::default()
    };
    settings.campaign.development_months = 120;
    settings.campaign.selection_months = 12;
    settings.campaign.research_history = Some(ReleaseRef::active("nse_daily"));
    let cfg = crate::runtime::planner::PlannerConfig {
        autoresearch: Some(settings.clone()),
        ..Default::default()
    };

    let password_file = dir.path().join("history-password");
    std::fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&password_file)?
        .write_all(password.as_bytes())?;
    let archive = MarketArchiveSettings {
        url: format!("{scheme}://{user}@{location}"),
        password_file,
        retention: Default::default(),
    };
    c.market_archive = Some(archive.clone());
    let mut manifest = jobs::campaign_manifest(&c, &cfg, &settings, date("2026-11-26"))?;

    let started = Instant::now();
    let (release, snapshot) = jobs::read_snapshot(&c, manifest.release.as_ref(), &manifest.window)?;
    let first_read = started.elapsed();
    let release = release.ok_or("release_not_frozen")?;
    assert_eq!(release.name, "nse_daily");
    assert!(release.manifest_sha256.is_some() && release.validate());
    manifest.release = Some(release.clone());
    let (pinned, again) = jobs::read_snapshot(&c, Some(&release), &manifest.window)?;
    assert_eq!((pinned.as_ref(), &again), (Some(&release), &snapshot));
    assert!(first_read < jobs::SNAPSHOT_BUDGET, "{first_read:?}");
    assert_eq!(jobs::coverage(&c, &manifest, &snapshot)?, None);

    let candidate = jobs::candidate_settings(&cfg)?;
    let worker = crate::runtime::harness::research::worker_program()?;
    let mut db = crate::runtime::market_archive::connect(&archive)?;
    for name in ["cross_sectional_momentum", "rsi2_reversion"] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../strategies");
        let source = std::fs::read_to_string(root.join(format!("{name}.luau")))?;
        let params: Value =
            serde_json::from_slice(&std::fs::read(root.join(format!("{name}.params.json")))?)?;
        let mut request = crate::runtime::harness::research::bar_request(
            &archive,
            manifest.window.clone(),
            manifest.splits.clone(),
            manifest.capital,
            manifest.costs.clone(),
            params["params"].clone(),
            &candidate,
        )
        .ok_or("candidate_archive_bars_invalid")?;
        request.release = manifest.release.clone();
        request.qualification = Some(nivra_research::archive_bars::Qualification {
            snapshot: snapshot.clone(),
            fold_boundaries_ms: Some(manifest.fold_boundaries_ms),
            embargo_sessions: manifest.embargo_sessions,
        });
        let report: Value = serde_json::from_slice(&nivra_research::archive_bars::run(
            &request,
            &source,
            &worker,
            &mut db,
            std::time::Duration::from_secs(600),
        )?)?;
        assert_eq!(report["abi"], "archive_bars_luau_v1", "{report}");
        assert!(report["training"]["fills"].as_u64().unwrap_or(0) > 0);
    }
    Ok(())
}

/// The night's plan step runs once on its own model before the first goal
/// turn, the goal turn carries the saved plan, and the funnel shows a night
/// of goal turns without a backtest as one that earns the no-progress alert.
/// A plan answered on the planner's last allowed model call is kept.
#[test]
fn e2e_a_planned_night_feeds_goal_turns_and_its_funnel_flags_no_backtests() -> Result<()> {
    use crate::runtime::autoresearch::coordinator::{
        Step, TurnEnd, TurnPlan, TurnResult, Turns, status, step,
    };
    use crate::runtime::autoresearch::{TurnKind, funnel};

    /// Records each turn's brief and the loop state published while it ran.
    struct Scripted(
        Vec<(TurnKind, Option<String>, Value)>,
        Option<std::path::PathBuf>,
        Vec<Value>,
    );
    impl Turns for Scripted {
        fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd> {
            self.0.push((
                plan.kind,
                plan.model.as_ref().map(|m| m.id.clone()),
                plan.brief.clone(),
            ));
            if let Some(root) = &self.1 {
                let state = nivra_store::research_memory::Store::open_read_only(root)?
                    .loop_state()?
                    .unwrap_or_default();
                self.2.push(state["report"]["state"].clone());
            }
            Ok(TurnEnd {
                result: TurnResult::Ok,
                calls: 1,
                cost_usd: 0.01,
                skill_verdicts: Vec::new(),
                text: match plan.kind {
                    TurnKind::Plan => {
                        "1. Hypothesis: gap fade. Sleeve: cash_swing. Stop: two rejects.".into()
                    }
                    _ => "Recorded a finding about the research record.".into(),
                },
            })
        }
    }

    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves.cash_swing.capital = "150000".parse()?;
    let night = date("2026-12-10");
    c.session = night;
    let mut settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "plan": {"model": {"provider": "openai-codex", "id": "gpt-6.2-astra", "thinking": "high"}}
    }))?;
    settings.skill_review = false;
    let cfg = crate::runtime::planner::PlannerConfig {
        autoresearch: Some(settings.clone()),
        workspace: Some(serde_json::from_value(json!({"enabled": true}))?),
        research_tools: Some(serde_json::from_value(json!({
            "queue": dir.path().join("jobs.sqlite"),
            "stage_root": dir.path().join("stage"),
            "registrations": [],
            "candidate_compute": {
                "enabled": true,
                "sandbox": nivra_luau::SandboxConfig::default(),
                "max_source_bytes": 65536,
                "max_params_bytes": 8192,
                "wall_millis": 60000,
                "datasets": []
            }
        }))?),
        ..Default::default()
    };
    let manifest = jobs::campaign_manifest(&c, &cfg, &settings, night)?;
    autoresearch::open(&c)?.ensure_campaign(&NewCampaign {
        name: &settings.campaign.name,
        segment: autoresearch::SEGMENT,
        manifest: &serde_json::to_vec(&manifest)?,
        development_from: manifest.window.from,
        development_to: manifest.window.to,
        selection_from: date("2026-09-01"),
        trial_cap: 60,
        now: ist("2026-12-10", 21, 0),
    })?;

    let mut turns = Scripted(
        Vec::new(),
        Some(autoresearch::research_root(&c)?),
        Vec::new(),
    );
    let run_step = |at: i64, turns: &mut Scripted| {
        let clock = move || at;
        let mut tape = |_| Ok(true);
        step(&mut Step {
            c: &c,
            cfg: &cfg,
            owner: "test:1",
            clock: &clock,
            turns,
            stop: &|| false,
            tape: &mut tape,
            trading_today: false,
            sealed_today: false,
            last_sealed: night,
        })
    };
    assert_eq!(
        run_step(ist("2026-12-10", 22, 0), &mut turns)?.state,
        "night_planned"
    );
    // The planner writes one detailed idea file per experiment in the
    // workspace; every goal turn's brief lists them.
    let ideas = crate::runtime::workspace::WorkspaceRoot::research(&c, &cfg)?
        .path()
        .join("ideas/2026-12-10");
    std::fs::create_dir_all(&ideas)?;
    std::fs::write(
        ideas.join("01-gap-fade.md"),
        "# Gap fade\n\nz = (open - close_prev) / atr\n",
    )?;
    std::fs::write(ideas.join("notes.txt"), "not an idea")?;
    assert_eq!(
        run_step(ist("2026-12-10", 22, 30), &mut turns)?.state,
        "goal_step_finished"
    );
    assert_eq!(
        run_step(ist("2026-12-10", 23, 0), &mut turns)?.state,
        "goal_step_finished"
    );

    // One plan turn on the planner's model, then goal turns on the lane's own
    // model that carry the saved plan.
    let kinds: Vec<_> = turns
        .0
        .iter()
        .map(|(kind, model, _)| (*kind, model.clone()))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (TurnKind::Plan, Some("gpt-6.2-astra".to_owned())),
            (TurnKind::Goal, None),
            (TurnKind::Goal, None),
        ]
    );
    assert_eq!(turns.0[0].2["kind"], "autoresearch_plan");
    // While a turn runs, the published loop state names it.
    assert_eq!(
        turns.2,
        [
            json!("plan_turn_running"),
            json!("goal_turn_running"),
            json!("goal_turn_running")
        ]
    );
    assert_eq!(turns.0[0].2["ideas_dir"], "ideas/2026-12-10");
    assert_eq!(
        turns.0[1].2["night_plan"]["ideas"],
        json!(["ideas/2026-12-10/01-gap-fade.md"])
    );
    // The model gets the brief as a Markdown prompt: the standing task from
    // its prompt file, tonight's plan and idea files, then the facts. No JSON.
    let prompt = crate::runtime::autoresearch::coordinator::render_prompt(&turns.0[1].2);
    assert!(
        prompt.starts_with("# Research goal turn\n\n## Your task\n\nYou are the research lane."),
        "{prompt}"
    );
    for part in [
        "## Tonight's plan",
        "- `ideas/2026-12-10/01-gap-fade.md`",
        "gap fade",
        "## Context",
        "### Campaign",
        "- Capital rupees: 150000",
    ] {
        assert!(prompt.contains(part), "{part} missing from:\n{prompt}");
    }
    assert!(!prompt.contains("{\""), "{prompt}");
    let planner = crate::runtime::autoresearch::coordinator::render_prompt(&turns.0[0].2);
    assert!(
        planner.starts_with("# Night plan turn\n\n## Your task\n\n# Night plan"),
        "{planner}"
    );
    assert!(planner.contains("## The research lane's standing task"));
    // The second goal turn of the day continues today's pi session: it gets
    // the task and plan pointers, not the full facts again.
    assert!(turns.0[1].2.get("continuing").is_none());
    assert_eq!(turns.0[2].2["continuing"], true);
    let next = crate::runtime::autoresearch::coordinator::render_prompt(&turns.0[2].2);
    assert!(
        next.starts_with("# Research goal turn, continuing\n"),
        "{next}"
    );
    assert!(next.contains("`goal_status`") && next.contains("- `ideas/2026-12-10/01-gap-fade.md`"));
    assert!(
        !next.contains("## Context") && !next.contains("### The plan"),
        "{next}"
    );
    // A continuing turn still names the families idea_record refuses.
    let mut closed = turns.0[2].2.clone();
    closed["closed_families"] = json!(["intraday-orb"]);
    let closed = crate::runtime::autoresearch::coordinator::render_prompt(&closed);
    assert!(
        closed.contains("## Closed families") && closed.contains("intraday-orb"),
        "{closed}"
    );
    // A daily-bar campaign promotes into the swing sleeve, so it is scored on
    // that sleeve's capital, not the intraday sleeve's.
    assert_eq!(turns.0[1].2["campaign"]["capital_rupees"], "150000");
    assert!(turns.0[0].2["funnel"].is_object());
    let plan = &turns.0[1].2["night_plan"];
    assert_eq!(plan["path"], "plans/2026-12-10.md");
    assert!(
        plan["text"]
            .as_str()
            .is_some_and(|text| text.contains("gap fade"))
    );

    // The funnel names the night: a plan, two goal turns and no backtest.
    let store = autoresearch::open(&c)?;
    let row = store.funnel(night)?.ok_or("funnel_row_missing")?;
    assert_eq!(row.plan_state.as_deref(), Some("written"));
    assert_eq!(
        (row.goal_turns, row.backtests(), row.registrations),
        (2, 0, 0)
    );
    let notice = funnel::idle_notice(&row).ok_or("idle_notice_missing")?;
    assert_eq!(notice["night"], "2026-12-10");
    assert_eq!(notice["goal_turns"], 2);
    c.previous_session = night;
    let shown = status(&c, &cfg, ist("2026-12-10", 23, 5));
    let nights = [&shown["funnel"]["tonight"], &shown["funnel"]["previous"][0]];
    assert!(
        nights
            .iter()
            .any(|n| n["night"] == "2026-12-10" && n["goal_turns"] == 2),
        "{shown}"
    );

    // The research lane tracks the goal with tools: it marks an idea file
    // and reads the night back, including the stop rule.
    let grant = Some(autoresearch::AutoGrant {
        generation: 0,
        kind: TurnKind::Goal,
        night,
    });
    let at = ist("2026-12-10", 23, 10);
    let call = |name: &str, args: Value| {
        autoresearch::execute(
            &c,
            &cfg,
            grant,
            autoresearch::parse_tool(name, args)?,
            at,
            &|| false,
        )
    };
    let marked = call(
        "idea_update",
        json!({"path":"ideas/2026-12-10/01-gap-fade.md","status":"exhausted",
            "note":"Falsified on both folds.","experiment_ids":[]}),
    )?;
    assert_eq!(marked["status"], "exhausted");
    let unknown = call(
        "idea_update",
        json!({"path":"ideas/2026-12-10/notes.txt","status":"open","note":"x","experiment_ids":[]}),
    );
    assert_eq!(
        unknown.map_err(|e| e.to_string()).unwrap_err(),
        "research_idea_file_unknown"
    );
    // A shipped baseline can be screened as it is; other paths stay refused.
    let screen = |path: &str| {
        call(
            "minute_backtest",
            json!({"source_path":path,"params":"{}","from":"2026-09-01","to":"2026-09-30","top_liquid":null}),
        )
        .map(|_| String::new())
        .unwrap_or_else(|error| error.to_string())
    };
    assert_ne!(
        screen("reference/strategies/minute_opening_range_breakout.luau"),
        "research_source_path_invalid"
    );
    assert_eq!(
        screen("scratch/ref/minute_opening_range_breakout.luau"),
        "research_source_path_invalid"
    );
    let goal = call("goal_status", json!({}))?;
    assert_eq!(goal["ideas"][0]["status"], "exhausted", "{goal}");
    assert_eq!(
        goal["stop_rule"],
        json!({"goal_turns_without_backtest":2,"night_ends_at":2})
    );
    // Two goal turns in a row ran no backtest, so the night stops there.
    let mut more = Scripted(Vec::new(), None, Vec::new());
    let clock = move || ist("2026-12-10", 23, 30);
    let mut tape = |_| Ok(true);
    let report = step(&mut Step {
        c: &c,
        cfg: &cfg,
        owner: "test:1",
        clock: &clock,
        turns: &mut more,
        stop: &|| false,
        tape: &mut tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(report.reason.as_deref(), Some("ideas_exhausted"));
    assert!(more.0.is_empty());

    // The planner has a goal turn's allowance (`turn.calls`, 8 here), not a
    // small cap of its own: a plan that reads for seven calls and answers on
    // the eighth is saved. A model that still asks for a tool on its last
    // allowed call is stopped.
    assert_eq!(plan_state_after_calls(8)?.as_deref(), Some("written"));
    assert_eq!(
        plan_state_after_calls(9)?.as_deref(),
        Some("plan_turn_failed")
    );
    Ok(())
}

/// The night's plan state after a plan turn on the pi client, allowed 8
/// model calls by `turn.calls`, that asks for a tool on each call before
/// `calls` and answers on it.
fn plan_state_after_calls(calls: u64) -> Result<Option<String>> {
    use super::fake_pi::{Act, Script};
    use crate::runtime::agent::lanes::{LaneRunner, TurnContext};
    use crate::runtime::agent::service::{LaneBackend, WorkerKind};
    use crate::runtime::agent::{Agent, AgentSettings};
    use crate::runtime::autoresearch::cli::RunnerTurns;
    use crate::runtime::autoresearch::coordinator::{Step, step};

    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves.cash_swing.capital = "150000".parse()?;
    let night = date("2026-12-10");
    c.session = night;
    open_book(&c)?;
    let mut settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "turn": {"calls": 8, "usd": 1.0},
        "plan": {"model": {"provider": "openai-codex", "id": "gpt-6.2-astra", "thinking": "high"}}
    }))?;
    settings.skill_review = false;
    let agent: AgentSettings = serde_json::from_value(json!({
        "mode":"paper","node":"/nonexistent/node","entry":"/nonexistent/agent/dist/src/main.js",
        "agent_dir":"/nonexistent/pi",
        "lanes":{"research":{"model":{"provider":"fake","id":"scripted"},"daily_calls":100,
            "daily_cost_usd":1.0,"turn_timeout_ms":60000}}
    }))?;
    agent.validate()?;
    let cfg = crate::runtime::planner::PlannerConfig {
        agent: Some(agent.clone()),
        autoresearch: Some(settings.clone()),
        workspace: Some(serde_json::from_value(json!({"enabled": true}))?),
        research_tools: Some(serde_json::from_value(json!({
            "queue": dir.path().join("jobs.sqlite"),
            "stage_root": dir.path().join("stage"),
            "registrations": [],
            "candidate_compute": {
                "enabled": true,
                "sandbox": nivra_luau::SandboxConfig::default(),
                "max_source_bytes": 65536,
                "max_params_bytes": 8192,
                "wall_millis": 60000,
                "datasets": []
            }
        }))?),
        ..Default::default()
    };
    let manifest = jobs::campaign_manifest(&c, &cfg, &settings, night)?;
    autoresearch::open(&c)?.ensure_campaign(&NewCampaign {
        name: &settings.campaign.name,
        segment: autoresearch::SEGMENT,
        manifest: &serde_json::to_vec(&manifest)?,
        development_from: manifest.window.from,
        development_to: manifest.window.to,
        selection_from: date("2026-09-01"),
        trial_cap: 60,
        now: ist("2026-12-10", 21, 0),
    })?;

    let spawn = Script::new([Act::Calls(calls)]).spawner();
    let mut pi = Agent::new(Box::new(move || spawn(WorkerKind::Background)));
    let at = ist("2026-12-10", 22, 0);
    let clock = move || at;
    let mut runner = LaneRunner::new(&mut pi, &agent, &c, &cfg, &clock);
    let mut context = TurnContext {
        bundle: json!({}),
        backend: Box::new(LaneBackend(None)),
        web: Box::new(crate::runtime::web_tools::Network),
    };
    let mut tape = |_| Ok(true);
    let report = step(&mut Step {
        c: &c,
        cfg: &cfg,
        owner: "test:1",
        clock: &clock,
        turns: &mut RunnerTurns {
            runner: &mut runner,
            context: &mut context,
        },
        stop: &|| false,
        tape: &mut tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(report.state, "night_planned");
    let row = autoresearch::open(&c)?
        .funnel(night)?
        .ok_or("funnel_row_missing")?;
    Ok(row.plan_state)
}

/// A confirmed daily swing finalist registers into `swing-entries/` without
/// freezing subsequent `stage: bars` submissions or sealing its own selection
/// window, while an active unretired holdout still freezes bar trials and
/// records the blocker in `research_funnel`.
#[test]
fn e2e_confirmed_finalist_does_not_freeze_bar_research() -> Result<()> {
    use crate::runtime::autoresearch::coordinator::{
        Step, TurnEnd, TurnPlan, TurnResult, Turns, status, step,
    };
    use crate::runtime::autoresearch::{MemoryOp, SubmitArgs, execute};
    use crate::runtime::strategy_library::{self, Library};
    use crate::runtime::workspace::{WorkspaceRoot, ensure};
    use nivra_core::autoresearch::{Comparator, Regime, Rule, Score, Stage, keep};
    use nivra_core::finance::Amount;
    use nivra_store::research_memory::{Outcome, Reserved, Submission};

    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves.cash_swing.capital = "150000".parse()?;
    let night = date("2026-12-10");
    c.session = night;
    c.previous_session = night;

    let mut settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "paper_holdout": "selection_window",
        "campaign": {
            "name": "nse-daily-v2-swing-150k",
            "trial_cap": 10
        },
        "goal": {
            "target_incumbents": 1
        }
    }))?;
    settings.skill_review = false;
    let ws_settings: crate::runtime::workspace::WorkspaceSettings =
        serde_json::from_value(json!({"enabled": true}))?;
    let cfg = crate::runtime::planner::PlannerConfig {
        autoresearch: Some(settings.clone()),
        workspace: Some(ws_settings.clone()),
        research_tools: Some(serde_json::from_value(json!({
            "queue": dir.path().join("jobs.sqlite"),
            "stage_root": dir.path().join("stage"),
            "registrations": [],
            "candidate_compute": {
                "enabled": true,
                "sandbox": nivra_luau::SandboxConfig::default(),
                "max_source_bytes": 65536,
                "max_params_bytes": 8192,
                "wall_millis": 60000,
                "datasets": [],
                "strategy": {
                    "enabled": true,
                    "abi": "strategy_actions_luau_v1",
                    "recent_archive_sessions": 3
                }
            }
        }))?),
        ..Default::default()
    };

    let manifest = jobs::campaign_manifest(&c, &cfg, &settings, night)?;
    let manifest_bytes = serde_json::to_vec(&manifest)?;
    let now = ist("2026-12-10", 22, 0);
    let mut store = autoresearch::open(&c)?;
    let campaign = store.ensure_campaign(&NewCampaign {
        name: &settings.campaign.name,
        segment: autoresearch::SEGMENT,
        manifest: &manifest_bytes,
        development_from: manifest.window.from,
        development_to: manifest.window.to,
        selection_from: date("2026-09-01"),
        trial_cap: 10,
        now,
    })?;

    // Seed one kept daily-bar incumbent and retire its selection_window holdout as keep.
    let source = b"function on_bars(obs)\n    return {}\nend\n";
    let params = b"{}";
    let source_blob = store.put_object(source)?;
    let params_blob = store.put_object(params)?;
    let manifest_blob = store.put_object(&manifest_bytes)?;
    let report_blob =
        store.put_object(br#"{"verdict":"keep","confirmation_mode":"selection_window"}"#)?;
    let lease = store
        .acquire_lease(autoresearch::LEASE, "seed", 1, now, 60_000, &|_| true)?
        .ok_or("seed_lease_failed")?;
    let (idea1, _) = store.record_idea(&NewIdea {
        campaign_id: Some(campaign.id),
        origin_request_key: None,
        family: "momentum",
        regime: Regime::Trend,
        mechanism: "daily swing baseline",
        hypothesis: "top momentum names beat cash",
        falsifier: "negative net after costs",
        comparator: "cash",
        parent_experiment_id: None,
        now,
    })?;
    let Reserved::New(finalist, attempt) = store.reserve(&Submission {
        campaign_id: campaign.id,
        idea_id: idea1.id,
        stage: Stage::Bars,
        quote_window: None,
        source_path: "strategies/swing_one/draft.luau",
        source_blob: &source_blob,
        params_blob: &params_blob,
        manifest_blob: &manifest_blob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: &"1".repeat(64),
        lease_generation: lease.generation,
        deadline_ms: now + 60_000,
        day: night,
        limits: settings.day_limits(),
        now,
    })?
    else {
        return Err("seed_reserve_failed".into());
    };
    let score = Score {
        net_pnl: Amount::from_integer(5_000),
        max_drawdown_bps: 120,
        closed_trades: 24,
        open_positions: 0,
    };
    let outcome = Outcome::Scored {
        decision: keep(
            &score,
            &[Comparator::Cash],
            Rule {
                max_drawdown_bps: 1_500,
                require_flat: false,
            },
        ),
        score,
        report_blob: report_blob.clone(),
    };
    assert!(store.finish(attempt.id, lease.generation, &outcome, now + 1)?);
    assert!(store.freeze_finalist(
        campaign.id,
        finalist.id,
        campaign.selection_from,
        campaign.development_to,
    )?);
    assert!(store.open_holdout_once(campaign.id)?);
    assert!(store.finish_holdout(campaign.id, "keep", Some(&report_blob))?);
    store.release_lease(autoresearch::LEASE, "seed")?;

    // Write a second candidate draft in the workspace and record a new idea.
    let ws = ensure(&WorkspaceRoot::research(&c, &cfg)?, &ws_settings)?;
    std::fs::create_dir_all(ws.join("strategies/swing_two"))?;
    std::fs::write(ws.join("strategies/swing_two/draft.luau"), source)?;
    let (idea2, _) = store.record_idea(&NewIdea {
        campaign_id: Some(campaign.id),
        origin_request_key: None,
        family: "reversal",
        regime: Regime::Range,
        mechanism: "daily swing challenger",
        hypothesis: "mean reversion adds orthogonal return",
        falsifier: "negative net after costs",
        comparator: "cash",
        parent_experiment_id: None,
        now: now + 2,
    })?;
    drop(store);

    struct SubmitBarsTurn<'a> {
        c: &'a Config,
        cfg: &'a crate::runtime::planner::PlannerConfig,
        idea_id: i64,
        now: i64,
        briefs: Vec<Value>,
        answers: Vec<std::result::Result<Value, String>>,
    }
    impl Turns for SubmitBarsTurn<'_> {
        fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd> {
            self.briefs.push(plan.brief.clone());
            let answer = execute(
                self.c,
                self.cfg,
                Some(plan.grant),
                MemoryOp::Submit(SubmitArgs {
                    idea_id: self.idea_id,
                    source_path: "strategies/swing_two/draft.luau".into(),
                    params: "{}".into(),
                    stage: "bars".into(),
                }),
                self.now,
                &|| false,
            )
            .map_err(|e| crate::runtime::harness::failure_reason(e.as_ref()));
            self.answers.push(answer);
            Ok(TurnEnd {
                result: TurnResult::Ok,
                calls: 1,
                cost_usd: 0.01,
                skill_verdicts: Vec::new(),
                text: "submitted next bar trial".into(),
            })
        }
    }

    let mut turns = SubmitBarsTurn {
        c: &c,
        cfg: &cfg,
        idea_id: idea2.id,
        now: ist("2026-12-10", 22, 30),
        briefs: Vec::new(),
        answers: Vec::new(),
    };
    let clock = || ist("2026-12-10", 22, 30);
    let mut tape = |_| Ok(true);
    let report = step(&mut Step {
        c: &c,
        cfg: &cfg,
        owner: "test:swing",
        clock: &clock,
        turns: &mut turns,
        stop: &|| false,
        tape: &mut tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(report.state, "goal_step_finished");

    // 1. Confirmed daily swing finalist auto-registered in `swing-entries/` and
    //    counted in `research_funnel.registrations`.
    let library = Library::at(strategy_library::root(&c)?);
    assert_eq!(library.swing_entries()?.len(), 1);
    // Its later shadow sessions are judged against the finalist's drawdown.
    let entry = &library.swing_entries()?[0];
    assert_eq!(entry.summary["holdout_max_drawdown_bps"], 120);
    assert_eq!(library.swing_holdout_drawdown_bps(entry), Some(120));
    let funnel_row = autoresearch::open(&c)?
        .funnel(night)?
        .ok_or("funnel_row_missing")?;
    assert_eq!(funnel_row.registrations, 1);

    // 2. Subsequent `stage: bars` submission is NOT refused with
    //    `research_finalist_frozen` or `research_holdout_sealed`.
    match &turns.answers[0] {
        Ok(value) => {
            let reason = value["reason"].as_str();
            assert_ne!(
                reason,
                Some("research_finalist_frozen"),
                "confirmed finalist must not freeze bar research: {value}"
            );
            assert_ne!(
                reason,
                Some("research_holdout_sealed"),
                "selection_window confirmation must not seal development bars: {value}"
            );
        }
        Err(reason) => {
            // Without a live Postgres archive in the E2E fixture, passing both
            // finalist-freeze and holdout-sealed guards reaches the runner/archive step.
            assert!(
                matches!(
                    reason.as_str(),
                    "archive_bars_worker_unavailable" | "archive_config_missing"
                ),
                "unexpected error after passing freeze/holdout guards: {reason}"
            );
        }
    }

    // 3. Goal brief reports `swing_registered` and does NOT claim bars are frozen.
    assert_eq!(turns.briefs.len(), 1);
    assert_eq!(
        turns.briefs[0]["confirmed_finalist"]["promotion"],
        "swing_registered"
    );
    assert_eq!(turns.briefs[0]["allowance"]["bar_trials_left"], 9);
    assert!(
        !turns.briefs[0]["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("stage: bars` is frozen"),
        "brief must not freeze bars after swing registration: {}",
        turns.briefs[0]["instructions"]
    );

    // 4. Status no longer reports a false `quote_replay` promotion blocker for a
    //    registered daily swing finalist.
    let shown = status(&c, &cfg, ist("2026-12-10", 22, 35));
    assert_eq!(shown["promotion_blocker"], Value::Null, "{shown}");

    // 5. Once `trials >= trial_cap`, a registered daily swing finalist finishes
    //    cleanly (`goal_achieved` with `target_incumbents > 0`, `holdout_passed`
    //    with `target_incumbents == 0`) instead of spinning forever for quote_replay.
    let mut spent_cfg = cfg.clone();
    spent_cfg.autoresearch.as_mut().unwrap().campaign.trial_cap = 1;
    let mut noop_turns = SubmitBarsTurn {
        c: &c,
        cfg: &spent_cfg,
        idea_id: idea2.id,
        now: ist("2026-12-10", 22, 40),
        briefs: Vec::new(),
        answers: Vec::new(),
    };
    let clock = || ist("2026-12-10", 22, 40);
    let mut tape = |_| Ok(true);
    let done_report = step(&mut Step {
        c: &c,
        cfg: &spent_cfg,
        owner: "test:swing-done",
        clock: &clock,
        turns: &mut noop_turns,
        stop: &|| false,
        tape: &mut tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(
        (done_report.state, done_report.reason.as_deref()),
        ("waiting", Some("goal_achieved"))
    );
    assert!(noop_turns.briefs.is_empty());

    // 6. A confirmed minute-bar finalist genuinely needing unseen quote tape
    //    tracks its `quote_replay` wait independently (in status + funnel)
    //    without freezing `stage: bars` while bar trials remain.
    let dir_min = tempfile::tempdir()?;
    let mut c_min = config(dir_min.path());
    c_min.sleeves.cash_swing.capital = "150000".parse()?;
    c_min.session = night;
    c_min.previous_session = night;
    let mut min_settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "paper_holdout": "selection_window",
        "campaign": {
            "name": "nse-minute-v2",
            "unit": "minute",
            "trial_cap": 10
        },
        "goal": {
            "target_incumbents": 1
        }
    }))?;
    min_settings.skill_review = false;
    let cfg_min = crate::runtime::planner::PlannerConfig {
        autoresearch: Some(min_settings.clone()),
        workspace: Some(ws_settings.clone()),
        research_tools: cfg.research_tools.clone(),
        ..Default::default()
    };
    let min_manifest = jobs::campaign_manifest(&c_min, &cfg_min, &min_settings, night)?;
    let min_manifest_bytes = serde_json::to_vec(&min_manifest)?;
    let mut min_store = autoresearch::open(&c_min)?;
    let min_campaign = min_store.ensure_campaign(&NewCampaign {
        name: &min_settings.campaign.name,
        segment: autoresearch::SEGMENT,
        manifest: &min_manifest_bytes,
        development_from: min_manifest.window.from,
        development_to: min_manifest.window.to,
        selection_from: date("2026-09-01"),
        trial_cap: 10,
        now,
    })?;
    let min_src = min_store.put_object(source)?;
    let min_params = min_store.put_object(params)?;
    let min_mblob = min_store.put_object(&min_manifest_bytes)?;
    let min_rblob =
        min_store.put_object(br#"{"verdict":"keep","confirmation_mode":"selection_window"}"#)?;
    let min_lease = min_store
        .acquire_lease(autoresearch::LEASE, "seed", 1, now, 60_000, &|_| true)?
        .ok_or("min_lease_failed")?;
    let (min_idea1, _) = min_store.record_idea(&NewIdea {
        campaign_id: Some(min_campaign.id),
        origin_request_key: None,
        family: "breakout",
        regime: Regime::Trend,
        mechanism: "minute breakout baseline",
        hypothesis: "intraday breakouts beat cash",
        falsifier: "negative net after costs",
        comparator: "cash",
        parent_experiment_id: None,
        now,
    })?;
    let Reserved::New(min_finalist, min_attempt) = min_store.reserve(&Submission {
        campaign_id: min_campaign.id,
        idea_id: min_idea1.id,
        stage: Stage::Bars,
        quote_window: None,
        source_path: "strategies/min_one/draft.luau",
        source_blob: &min_src,
        params_blob: &min_params,
        manifest_blob: &min_mblob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: &"2".repeat(64),
        lease_generation: min_lease.generation,
        deadline_ms: now + 60_000,
        day: night,
        limits: min_settings.day_limits(),
        now,
    })?
    else {
        return Err("min_reserve_failed".into());
    };
    let min_score = Score {
        net_pnl: Amount::from_integer(3_000),
        max_drawdown_bps: 100,
        closed_trades: 30,
        open_positions: 0,
    };
    let min_outcome = Outcome::Scored {
        decision: keep(
            &min_score,
            &[Comparator::Cash],
            Rule {
                max_drawdown_bps: 1_500,
                require_flat: false,
            },
        ),
        score: min_score,
        report_blob: min_rblob.clone(),
    };
    assert!(min_store.finish(min_attempt.id, min_lease.generation, &min_outcome, now + 1)?);
    assert!(min_store.freeze_finalist(
        min_campaign.id,
        min_finalist.id,
        min_campaign.selection_from,
        min_campaign.development_to,
    )?);
    assert!(min_store.open_holdout_once(min_campaign.id)?);
    assert!(min_store.finish_holdout(min_campaign.id, "keep", Some(&min_rblob))?);
    // Mark tonight's held-out quote session already exposed (matching the host
    // scenario where quote_replay waits for tomorrow's unseen close).
    min_store.record_replay_exposure(night, night)?;
    min_store.release_lease(autoresearch::LEASE, "seed")?;
    let ws_min = ensure(&WorkspaceRoot::research(&c_min, &cfg_min)?, &ws_settings)?;
    std::fs::create_dir_all(ws_min.join("strategies/min_trans"))?;
    std::fs::write(
        ws_min.join("strategies/min_trans/draft.luau"),
        b"function on_observation(obs)\n    return {}\nend\n",
    )?;
    std::fs::create_dir_all(ws_min.join("strategies/min_two"))?;
    std::fs::write(ws_min.join("strategies/min_two/draft.luau"), source)?;
    let (min_trans_idea, _) = min_store.record_idea(&NewIdea {
        campaign_id: Some(min_campaign.id),
        origin_request_key: None,
        family: "breakout",
        regime: Regime::Trend,
        mechanism: "minute breakout quote translation",
        hypothesis: "action translation survives quotes",
        falsifier: "negative net on quotes",
        comparator: "parent",
        parent_experiment_id: Some(min_finalist.id),
        now: now + 2,
    })?;
    let (min_bar_idea, _) = min_store.record_idea(&NewIdea {
        campaign_id: Some(min_campaign.id),
        origin_request_key: None,
        family: "reversal",
        regime: Regime::Range,
        mechanism: "minute challenger bars",
        hypothesis: "reversion improves intraday",
        falsifier: "negative net after costs",
        comparator: "cash",
        parent_experiment_id: None,
        now: now + 3,
    })?;
    drop(min_store);

    struct QuoteWaitThenBarsTurn<'a> {
        c: &'a Config,
        cfg: &'a crate::runtime::planner::PlannerConfig,
        trans_idea: i64,
        bar_idea: i64,
        now: i64,
        briefs: Vec<Value>,
        quote_answer: Option<Value>,
        bar_answer: Option<std::result::Result<Value, String>>,
    }
    impl Turns for QuoteWaitThenBarsTurn<'_> {
        fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd> {
            self.briefs.push(plan.brief.clone());
            self.quote_answer = Some(execute(
                self.c,
                self.cfg,
                Some(plan.grant),
                MemoryOp::Submit(SubmitArgs {
                    idea_id: self.trans_idea,
                    source_path: "strategies/min_trans/draft.luau".into(),
                    params: "{}".into(),
                    stage: "quote_replay".into(),
                }),
                self.now,
                &|| false,
            )?);
            self.bar_answer = Some(
                execute(
                    self.c,
                    self.cfg,
                    Some(plan.grant),
                    MemoryOp::Submit(SubmitArgs {
                        idea_id: self.bar_idea,
                        source_path: "strategies/min_two/draft.luau".into(),
                        params: "{}".into(),
                        stage: "bars".into(),
                    }),
                    self.now + 1,
                    &|| false,
                )
                .map_err(|e| crate::runtime::harness::failure_reason(e.as_ref())),
            );
            Ok(TurnEnd {
                result: TurnResult::Ok,
                calls: 1,
                cost_usd: 0.01,
                skill_verdicts: Vec::new(),
                text: "checked quote tape and kept running bars".into(),
            })
        }
    }

    let mut min_turns = QuoteWaitThenBarsTurn {
        c: &c_min,
        cfg: &cfg_min,
        trans_idea: min_trans_idea.id,
        bar_idea: min_bar_idea.id,
        now: ist("2026-12-10", 22, 30),
        briefs: Vec::new(),
        quote_answer: None,
        bar_answer: None,
    };
    let min_clock = || ist("2026-12-10", 22, 30);
    let mut min_tape = |_| Ok(true);
    let min_report = step(&mut Step {
        c: &c_min,
        cfg: &cfg_min,
        owner: "test:minute",
        clock: &min_clock,
        turns: &mut min_turns,
        stop: &|| false,
        tape: &mut min_tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(min_report.state, "goal_step_finished");
    assert!(
        Library::at(strategy_library::root(&c_min)?)
            .swing_entries()?
            .is_empty()
    );
    assert_eq!(
        min_turns.briefs[0]["confirmed_finalist"]["promotion"],
        "awaiting_quote_translation"
    );
    assert_eq!(
        min_turns.quote_answer.as_ref().unwrap()["reason"],
        "waiting_for_unseen_quote_tape"
    );
    // The quote-replay refusal is recorded as the night's blocker in `research_funnel`.
    let min_funnel = autoresearch::open(&c_min)?
        .funnel(night)?
        .ok_or("min_funnel_missing")?;
    assert_eq!(
        min_funnel.blocking_reason.as_deref(),
        Some("waiting_for_unseen_quote_tape")
    );
    // Bar submission in the same turn is NOT frozen while quote replay waits.
    match min_turns.bar_answer.as_ref().unwrap() {
        Ok(value) => {
            assert_ne!(value["reason"].as_str(), Some("research_finalist_frozen"));
            assert_ne!(value["reason"].as_str(), Some("research_holdout_sealed"));
        }
        Err(reason) => assert!(
            matches!(
                reason.as_str(),
                "archive_bars_worker_unavailable" | "archive_config_missing"
            ),
            "{reason}"
        ),
    }
    let min_status = status(&c_min, &cfg_min, ist("2026-12-10", 22, 35));
    assert_eq!(
        min_status["promotion_blocker"], "quote_replay",
        "{min_status}"
    );
    // Even after bar `trial_cap` is reached, an untranslated intraday finalist
    // keeps `TRANSLATION_TRIALS` open for `quote_replay` instead of closing early.
    let mut min_cap_cfg = cfg_min.clone();
    min_cap_cfg
        .autoresearch
        .as_mut()
        .unwrap()
        .campaign
        .trial_cap = 1;
    let mut cap_turns = QuoteWaitThenBarsTurn {
        c: &c_min,
        cfg: &min_cap_cfg,
        trans_idea: min_trans_idea.id,
        bar_idea: min_bar_idea.id,
        now: ist("2026-12-10", 22, 40),
        briefs: Vec::new(),
        quote_answer: None,
        bar_answer: None,
    };
    let cap_clock = || ist("2026-12-10", 22, 40);
    let mut cap_tape = |_| Ok(true);
    let cap_report = step(&mut Step {
        c: &c_min,
        cfg: &min_cap_cfg,
        owner: "test:minute-cap",
        clock: &cap_clock,
        turns: &mut cap_turns,
        stop: &|| false,
        tape: &mut cap_tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(cap_report.state, "goal_step_finished");
    assert_eq!(cap_turns.briefs[0]["allowance"]["bar_trials_left"], 0);
    assert_eq!(
        cap_turns.briefs[0]["allowance"]["trials_left"],
        nivra_core::autoresearch::TRANSLATION_TRIALS
    );

    // 7. While a `future_months` finalist holdout is still unretired (`reserved`),
    //    its future dates stay sealed, the loop waits on `waiting_for_future_holdout`,
    //    bar submissions still return `research_finalist_frozen`, and `research_funnel`
    //    records both blockers.
    let dir_fut = tempfile::tempdir()?;
    let mut c_fut = config(dir_fut.path());
    c_fut.sleeves.cash_swing.capital = "150000".parse()?;
    c_fut.session = night;
    c_fut.previous_session = night;
    let mut fut_settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "paper_holdout": "future_months",
        "campaign": {
            "name": "nse-daily-future-v1",
            "trial_cap": 10
        },
        "goal": {
            "target_incumbents": 1
        }
    }))?;
    fut_settings.skill_review = false;
    let cfg_fut = crate::runtime::planner::PlannerConfig {
        autoresearch: Some(fut_settings.clone()),
        workspace: Some(ws_settings.clone()),
        research_tools: cfg.research_tools.clone(),
        ..Default::default()
    };
    let fut_manifest = jobs::campaign_manifest(&c_fut, &cfg_fut, &fut_settings, night)?;
    let fut_manifest_bytes = serde_json::to_vec(&fut_manifest)?;
    let mut fut_store = autoresearch::open(&c_fut)?;
    let fut_campaign = fut_store.ensure_campaign(&NewCampaign {
        name: &fut_settings.campaign.name,
        segment: autoresearch::SEGMENT,
        manifest: &fut_manifest_bytes,
        development_from: fut_manifest.window.from,
        development_to: fut_manifest.window.to,
        selection_from: date("2026-09-01"),
        trial_cap: 10,
        now,
    })?;
    let fut_src = fut_store.put_object(source)?;
    let fut_params = fut_store.put_object(params)?;
    let fut_mblob = fut_store.put_object(&fut_manifest_bytes)?;
    let fut_rblob = fut_store.put_object(br#"{"verdict":"keep"}"#)?;
    let fut_lease = fut_store
        .acquire_lease(autoresearch::LEASE, "seed", 1, now, 60_000, &|_| true)?
        .ok_or("fut_lease_failed")?;
    let (fut_idea1, _) = fut_store.record_idea(&NewIdea {
        campaign_id: Some(fut_campaign.id),
        origin_request_key: None,
        family: "momentum",
        regime: Regime::Trend,
        mechanism: "future holdout baseline",
        hypothesis: "beats cash",
        falsifier: "loses to cash",
        comparator: "cash",
        parent_experiment_id: None,
        now,
    })?;
    let Reserved::New(fut_finalist, fut_attempt) = fut_store.reserve(&Submission {
        campaign_id: fut_campaign.id,
        idea_id: fut_idea1.id,
        stage: Stage::Bars,
        quote_window: None,
        source_path: "strategies/fut_one/draft.luau",
        source_blob: &fut_src,
        params_blob: &fut_params,
        manifest_blob: &fut_mblob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: &"3".repeat(64),
        lease_generation: fut_lease.generation,
        deadline_ms: now + 60_000,
        day: night,
        limits: fut_settings.day_limits(),
        now,
    })?
    else {
        return Err("fut_reserve_failed".into());
    };
    let fut_score = Score {
        net_pnl: Amount::from_integer(4_000),
        max_drawdown_bps: 110,
        closed_trades: 20,
        open_positions: 0,
    };
    let fut_outcome = Outcome::Scored {
        decision: keep(
            &fut_score,
            &[Comparator::Cash],
            Rule {
                max_drawdown_bps: 1_500,
                require_flat: false,
            },
        ),
        score: fut_score,
        report_blob: fut_rblob,
    };
    assert!(fut_store.finish(fut_attempt.id, fut_lease.generation, &fut_outcome, now + 1)?);
    let (future_from, future_to) = (date("2027-01-01"), date("2027-02-28"));
    assert!(fut_store.freeze_finalist(fut_campaign.id, fut_finalist.id, future_from, future_to)?);
    assert!(fut_store.holdout_overlaps(future_from, future_to)?);
    assert_eq!(fut_store.holdout_windows()?, vec![(future_from, future_to)]);
    fut_store.release_lease(autoresearch::LEASE, "seed")?;
    let ws_fut = ensure(&WorkspaceRoot::research(&c_fut, &cfg_fut)?, &ws_settings)?;
    std::fs::create_dir_all(ws_fut.join("strategies/fut_two"))?;
    std::fs::write(ws_fut.join("strategies/fut_two/draft.luau"), source)?;
    let (fut_idea2, _) = fut_store.record_idea(&NewIdea {
        campaign_id: Some(fut_campaign.id),
        origin_request_key: None,
        family: "reversal",
        regime: Regime::Range,
        mechanism: "future holdout blocked challenger",
        hypothesis: "reversion",
        falsifier: "loses to cash",
        comparator: "cash",
        parent_experiment_id: None,
        now: now + 2,
    })?;
    drop(fut_store);

    let mut fut_turns = SubmitBarsTurn {
        c: &c_fut,
        cfg: &cfg_fut,
        idea_id: fut_idea2.id,
        now: ist("2026-12-10", 22, 30),
        briefs: Vec::new(),
        answers: Vec::new(),
    };
    let fut_clock = || ist("2026-12-10", 22, 30);
    let mut fut_tape = |_| Ok(true);
    let fut_report = step(&mut Step {
        c: &c_fut,
        cfg: &cfg_fut,
        owner: "test:future",
        clock: &fut_clock,
        turns: &mut fut_turns,
        stop: &|| false,
        tape: &mut fut_tape,
        trading_today: false,
        sealed_today: false,
        last_sealed: night,
    })?;
    assert_eq!(
        (fut_report.state, fut_report.reason.as_deref()),
        ("waiting", Some("waiting_for_future_holdout"))
    );
    assert_eq!(
        autoresearch::open(&c_fut)?
            .funnel(night)?
            .and_then(|row| row.blocking_reason)
            .as_deref(),
        Some("waiting_for_future_holdout")
    );
    // On a fresh night, a bar submission while holdout is still `reserved` is
    // refused with `research_finalist_frozen` and recorded in `research_funnel`.
    let next_night = date("2026-12-11");
    let frozen = execute(
        &c_fut,
        &cfg_fut,
        Some(autoresearch::AutoGrant {
            generation: 1,
            kind: autoresearch::TurnKind::Goal,
            night: next_night,
        }),
        MemoryOp::Submit(SubmitArgs {
            idea_id: fut_idea2.id,
            source_path: "strategies/fut_two/draft.luau".into(),
            params: "{}".into(),
            stage: "bars".into(),
        }),
        ist("2026-12-11", 22, 30),
        &|| false,
    )?;
    assert_eq!(frozen["status"], "not_dispatched");
    assert_eq!(frozen["reason"], "research_finalist_frozen");
    assert_eq!(
        autoresearch::open(&c_fut)?
            .funnel(next_night)?
            .and_then(|row| row.blocking_reason)
            .as_deref(),
        Some("research_finalist_frozen")
    );

    Ok(())
}

/// A release that leaves the bar evaluator alone keeps a campaign's scores:
/// the next bar submission stamps the same manifest bytes, so the kept
/// incumbent and its cell survive instead of failing as
/// `archive_bars_snapshot_changed`.
#[test]
fn e2e_a_release_with_the_same_bar_evaluator_keeps_campaign_scores() -> Result<()> {
    use nivra_core::autoresearch::{Comparator, Regime, Rule, Score, Stage, keep};
    use nivra_core::finance::Amount;
    use nivra_store::market_archive::BarSnapshot;
    use nivra_store::research_memory::{Outcome, Reserved, Submission};

    let dir = tempfile::tempdir()?;
    let mut c = config(dir.path());
    c.sleeves.cash_swing.capital = "150000".parse()?;
    let night = date("2026-12-10");
    c.session = night;
    let settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "campaign": {"name": "nse-daily-v2-swing-150k", "trial_cap": 10}
    }))?;
    let cfg = crate::runtime::planner::PlannerConfig {
        autoresearch: Some(settings.clone()),
        research_tools: Some(serde_json::from_value(json!({
            "queue": dir.path().join("jobs.sqlite"),
            "stage_root": dir.path().join("stage"),
            "registrations": [],
            "candidate_compute": {
                "enabled": true,
                "sandbox": nivra_luau::SandboxConfig::default(),
                "max_source_bytes": 65536,
                "max_params_bytes": 8192,
                "wall_millis": 60000,
                "datasets": []
            }
        }))?),
        ..Default::default()
    };
    let snapshot = BarSnapshot {
        ordered_sha256: "a".repeat(64),
        dates: vec![date("2026-11-27")],
        bars: 1,
    };
    let mut frozen = jobs::campaign_manifest(&c, &cfg, &settings, night)?;
    let frozen_bytes = jobs::stamp(&mut frozen, snapshot.clone())?;
    let now = ist("2026-12-10", 22, 0);
    let mut store = autoresearch::open(&c)?;
    let campaign = store.ensure_campaign(&NewCampaign {
        name: &settings.campaign.name,
        segment: autoresearch::SEGMENT,
        manifest: &frozen_bytes,
        development_from: frozen.window.from,
        development_to: frozen.window.to,
        selection_from: date("2026-09-01"),
        trial_cap: 10,
        now,
    })?;
    let lease = store
        .acquire_lease(autoresearch::LEASE, "seed", 1, now, 60_000, &|_| true)?
        .ok_or("seed_lease_failed")?;
    let (idea, _) = store.record_idea(&NewIdea {
        campaign_id: Some(campaign.id),
        origin_request_key: None,
        family: "momentum",
        regime: Regime::Trend,
        mechanism: "daily swing baseline",
        hypothesis: "top momentum names beat cash",
        falsifier: "negative net after costs",
        comparator: "cash",
        parent_experiment_id: None,
        now,
    })?;
    let report = store.put_object(br#"{"verdict":"keep"}"#)?;
    let source_blob = store.put_object(b"function on_bars(obs) return {} end")?;
    let params_blob = store.put_object(b"{}")?;
    let manifest_blob = store.put_object(&frozen_bytes)?;
    let Reserved::New(incumbent, attempt) = store.reserve(&Submission {
        campaign_id: campaign.id,
        idea_id: idea.id,
        stage: Stage::Bars,
        quote_window: None,
        source_path: "strategies/swing_one/draft.luau",
        source_blob: &source_blob,
        params_blob: &params_blob,
        manifest_blob: &manifest_blob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: &"1".repeat(64),
        lease_generation: lease.generation,
        deadline_ms: now + 60_000,
        day: night,
        limits: settings.day_limits(),
        now,
    })?
    else {
        return Err("seed_reserve_failed".into());
    };
    let score = Score {
        net_pnl: Amount::from_integer(5_000),
        max_drawdown_bps: 120,
        closed_trades: 24,
        open_positions: 0,
    };
    let rule = Rule {
        max_drawdown_bps: 1_500,
        require_flat: false,
    };
    let outcome = Outcome::Scored {
        decision: keep(&score, &[Comparator::Cash], rule),
        score,
        report_blob: report,
    };
    assert!(store.finish(attempt.id, lease.generation, &outcome, now + 1)?);
    assert_eq!(store.cells(campaign.id)?.len(), 1);

    // The next night, after a release: the bar submission re-reads the
    // campaign's manifest and stamps the unchanged snapshot.
    let mut again = serde_json::from_slice(&store.object(&campaign.manifest_digest)?)?;
    let again_bytes = jobs::stamp(&mut again, snapshot)?;
    assert_eq!(again_bytes, frozen_bytes);
    let again_blob = store.put_object(&again_bytes)?;
    store.invalidate_old_bar_scores(campaign.id, &again_blob, now + 2)?;
    let kept = store.experiment(incumbent.id)?.ok_or("incumbent_missing")?;
    assert_eq!(kept.status, "scored", "{:?}", kept.reason);
    assert_eq!(store.cells(campaign.id)?.len(), 1);
    Ok(())
}
