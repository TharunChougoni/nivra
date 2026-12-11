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
#[test]
fn e2e_a_planned_night_feeds_goal_turns_and_its_funnel_flags_no_backtests() -> Result<()> {
    use crate::runtime::autoresearch::coordinator::{
        Step, TurnEnd, TurnPlan, TurnResult, Turns, status, step,
    };
    use crate::runtime::autoresearch::{TurnKind, funnel};

    struct Scripted(Vec<(TurnKind, Option<String>, Value)>);
    impl Turns for Scripted {
        fn run(&mut self, plan: &TurnPlan) -> Result<TurnEnd> {
            self.0.push((
                plan.kind,
                plan.model.as_ref().map(|m| m.id.clone()),
                plan.brief.clone(),
            ));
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
    let night = date("2026-12-10");
    c.session = night;
    let mut settings: AutoresearchSettings = serde_json::from_value(json!({
        "enabled": true,
        "plan": {"model": {"provider": "openai-codex", "id": "gpt-6.2-astra", "thinking": "high"}}
    }))?;
    settings.skill_review = false;
    assert_eq!(settings.plan.as_ref().map(|plan| plan.max_calls), Some(3));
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

    let mut turns = Scripted(Vec::new());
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
    Ok(())
}
