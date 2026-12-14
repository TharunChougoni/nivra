//! Local staging QA smoke harness (`nivra-tools qa-smoke`).
//!
//! Runs against a sanitized local staging clone under `.qa/` (backed by the
//! local TimescaleDB Docker mirror) using the real `Archive` runner, real
//! evaluators, and real `strategy_library::Library` — never mocks, never prod
//! credentials, and never mutates `.qa/snapshot/`.
use crate::runtime::{
    Config, Result,
    autoresearch::{
        self,
        arena::{self, Ctx},
        runner::{Archive, ArenaRunner, Run},
    },
    planner::PlannerConfig,
    strategy_library::{self, Author, Library, reference},
};
use chrono::Datelike;
use nivra_core::{
    book::SessionSlot,
    research::{ArenaId, SpreadScenario, Tier, weekly_lower_bound},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

#[derive(Clone, Debug, clap::Args)]
pub struct Args {
    /// Path to the git-ignored local QA directory created by `scripts/qa-sync.sh`.
    #[arg(long, default_value = ".qa")]
    pub qa_dir: PathBuf,
    /// Optional JSON summary report path (defaults to `<qa_dir>/last-report.json`).
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// Skip the real-DB Validate + Library registration checks (run partition check only).
    #[arg(long, default_value_t = false)]
    pub partitions_only: bool,
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn prepare_run_config(qa_dir: &Path, run_dir: &Path) -> Result<(Config, PlannerConfig)> {
    let snap = qa_dir.join("snapshot");
    let raw = fs::read_to_string(snap.join("paper.qa.json"))
        .map_err(|_| "qa_snapshot_paper_json_missing (run scripts/qa-sync.sh first)")?;
    let mut value: Value = serde_json::from_str(&raw)?;
    let session = value["session"]
        .as_str()
        .ok_or("qa_snapshot_session_missing")?
        .to_owned();
    let sessions_root = run_dir.join("sessions");
    let session_dir = sessions_root.join(&session);
    fs::create_dir_all(&session_dir)?;
    fs::create_dir_all(sessions_root.join("research"))?;
    fs::create_dir_all(run_dir.join("stage"))?;

    let src_research = snap.join("research.sqlite");
    if src_research.exists() {
        fs::copy(
            &src_research,
            sessions_root.join("research/research.sqlite"),
        )?;
    }
    let src_universe_dir = snap.join("universe");
    if src_universe_dir.exists() {
        copy_dir_recursive(&src_universe_dir, &session_dir)?;
    } else {
        let src_universe = snap.join("wide-universe.json");
        if src_universe.exists() {
            fs::copy(&src_universe, session_dir.join("wide-universe.json"))?;
        }
    }
    let src_lib = snap.join("strategy-library");
    if src_lib.exists() {
        copy_dir_recursive(&src_lib, &sessions_root.join("strategy-library"))?;
    }

    value["directory"] = json!(session_dir);
    value["sessions_root"] = json!(sessions_root);
    if let Some(rt) = value["planner"]["research_tools"].as_object_mut() {
        rt.insert("queue".into(), json!(run_dir.join("candidate-jobs.sqlite")));
        rt.insert("stage_root".into(), json!(run_dir.join("stage")));
    }
    let run_cfg_path = run_dir.join("paper.run.json");
    fs::write(&run_cfg_path, serde_json::to_vec_pretty(&value)?)?;

    let cfg = Config::read(&run_cfg_path)?;
    let planner = cfg.planner.clone().ok_or("qa_planner_config_missing")?;
    Ok((cfg, planner))
}

fn qa_author(c: &Config, label: &str) -> Author {
    Author {
        lane: "qa_smoke".into(),
        model: Some("qa_smoke".into()),
        model_revision: Some(0),
        turn_id: Some(label.into()),
        session: Some(c.session),
    }
}

pub fn run(args: &Args) -> Result<()> {
    let started = Instant::now();
    let now = crate::runtime::millis();
    let qa_dir = fs::canonicalize(&args.qa_dir)
        .map_err(|_| "qa_dir_missing (run scripts/qa-sync.sh first)")?;
    let run_dir = qa_dir.join("runs").join(format!("smoke-{now}"));
    fs::create_dir_all(&run_dir)?;

    let (c, cfg) = prepare_run_config(&qa_dir, &run_dir)?;
    let settings = autoresearch::enabled(&cfg).ok_or("qa_autoresearch_disabled")?;
    settings.validate()?;

    let last_sealed = c.previous_session;
    let runner = Archive;
    let stop = || false;
    let ctx = Ctx {
        c: &c,
        cfg: &cfg,
        settings,
        runner: &runner,
        now,
        stop: &stop,
    };

    // 1. Real-DB partition clamping & auto-roll across all 5 arenas.
    let t_part = Instant::now();
    let mut arenas = autoresearch::open_arena(&c)?;
    let blocked = arena::ensure_partitions(&ctx, &mut arenas, last_sealed, last_sealed)?;
    if !blocked.is_empty() {
        return Err(format!("qa_partitions_blocked: {blocked:?}").into());
    }
    let mut partition_summary = serde_json::Map::new();
    for arena_id in ArenaId::ALL {
        let p = arenas
            .active_partition(arena_id)?
            .ok_or_else(|| format!("qa_partition_missing:{arena_id}"))?;
        let val0 = p.spec.validate.first().ok_or("qa_validate_range_missing")?;
        if (val0.to - val0.from).num_days() < 45 {
            return Err(format!(
                "qa_validate_window_too_short:{arena_id} {}..{}",
                val0.from, val0.to
            )
            .into());
        }
        if arena_id.slot().is_some()
            && !p
                .spec
                .validate
                .iter()
                .any(|r| p.spec.historical_challenge(*r))
        {
            return Err(format!("qa_options_challenge_missing:{arena_id}").into());
        }
        partition_summary.insert(
            arena_id.as_str().into(),
            json!({
                "version": p.version,
                "explore": p.spec.explore,
                "validate": p.spec.validate,
                "look_budget": p.look_budget,
                "max_drawdown_bps": settings.gates_for(arena_id).max_drawdown_bps,
            }),
        );
    }
    let partitions_ms = t_part.elapsed().as_millis();
    eprintln!("[qa-smoke] partitions OK ({partitions_ms} ms): all 5 arenas unblocked & clamped");

    let mut checks = serde_json::Map::new();
    checks.insert(
        "partitions".into(),
        json!({"status": "ok", "ms": partitions_ms, "arenas": partition_summary}),
    );

    if !args.partitions_only {
        let library = Library::at(strategy_library::root(&c)?);

        // 2. cash_swing Validate + Library::register_swing
        let t0 = Instant::now();
        let swing_strat =
            reference::swing("swing_regime_trend").ok_or("qa_missing_swing_regime_trend")?;
        let swing_p = arenas
            .active_partition(ArenaId::CashSwing)?
            .ok_or("qa_swing_partition_missing")?;
        let swing_s = settings.arena(ArenaId::CashSwing);
        let swing_g = settings.gates_for(ArenaId::CashSwing);
        let swing_ran = runner.run(
            &c,
            &cfg,
            &Run {
                arena: ArenaId::CashSwing,
                tier: Tier::Validate,
                spec: &swing_p.spec,
                settings: &swing_s,
                gates: &swing_g,
                source: std::str::from_utf8(swing_strat.source)?,
                params: &swing_strat.params,
            },
            &stop,
        )?;
        let swing_normal = swing_ran
            .evidence
            .scenario(SpreadScenario::Normal)
            .ok_or("qa_swing_normal_missing")?;
        let swing_double = swing_ran
            .evidence
            .scenario(SpreadScenario::Double)
            .ok_or("qa_swing_double_missing")?;
        let swing_daily: Vec<_> = swing_ran
            .evidence
            .daily
            .iter()
            .map(|(d, v)| (*d, v.to_f64()))
            .collect();
        let swing_lb = weekly_lower_bound(&swing_daily, swing_g.alpha(swing_p.look_budget)?)
            .ok_or("qa_swing_bootstrap_unavailable")?;
        let swing_report = swing_ran
            .report
            .as_deref()
            .ok_or("qa_swing_report_missing")?;
        let (swing_entry, _) = library.register_swing(
            swing_strat.source,
            &swing_strat.params,
            c.session,
            swing_report,
            swing_ran.summary.clone(),
            qa_author(&c, "qa-swing"),
            now,
        )?;
        library
            .swing_entry(&swing_entry.strategy_id)?
            .ok_or("qa_swing_library_verify_failed")?;
        let swing_ms = t0.elapsed().as_millis();
        eprintln!(
            "[qa-smoke] cash_swing Validate + register OK ({swing_ms} ms): trades={} normal={} double={} weekly_lb={:.2}",
            swing_ran.evidence.trades, swing_normal.net_pnl, swing_double.net_pnl, swing_lb
        );
        checks.insert(
            "cash_swing_validate".into(),
            json!({
                "status": "ok",
                "ms": swing_ms,
                "strategy": swing_strat.name,
                "trades": swing_ran.evidence.trades,
                "days": swing_ran.evidence.daily.len(),
                "normal_pnl": swing_normal.net_pnl,
                "double_pnl": swing_double.net_pnl,
                "max_drawdown_bps": swing_ran.evidence.max_drawdown_bps,
                "weekly_lower_bound": swing_lb,
                "registered_id": swing_entry.strategy_id,
            }),
        );

        // 3. cash_intraday Validate + Library::register_intraday
        let t0 = Instant::now();
        let intra_strat = reference::action("intraday_liquidity_surge")
            .ok_or("qa_missing_intraday_liquidity_surge")?;
        let intra_p = arenas
            .active_partition(ArenaId::CashIntraday)?
            .ok_or("qa_intraday_partition_missing")?;
        let intra_s = settings.arena(ArenaId::CashIntraday);
        let intra_g = settings.gates_for(ArenaId::CashIntraday);
        let intra_ran = runner.run(
            &c,
            &cfg,
            &Run {
                arena: ArenaId::CashIntraday,
                tier: Tier::Validate,
                spec: &intra_p.spec,
                settings: &intra_s,
                gates: &intra_g,
                source: std::str::from_utf8(intra_strat.source)?,
                params: &intra_strat.params,
            },
            &stop,
        )?;
        let intra_normal = intra_ran
            .evidence
            .scenario(SpreadScenario::Normal)
            .ok_or("qa_intraday_normal_missing")?;
        let intra_double = intra_ran
            .evidence
            .scenario(SpreadScenario::Double)
            .ok_or("qa_intraday_double_missing")?;
        let intra_weeks: BTreeSet<_> = intra_ran
            .evidence
            .daily
            .iter()
            .map(|(d, _)| d.iso_week())
            .collect();
        if intra_weeks.len() < 8 {
            return Err(format!("qa_intraday_too_few_weeks:{}", intra_weeks.len()).into());
        }
        let intra_daily: Vec<_> = intra_ran
            .evidence
            .daily
            .iter()
            .map(|(d, v)| (*d, v.to_f64()))
            .collect();
        let intra_lb = weekly_lower_bound(&intra_daily, intra_g.alpha(intra_p.look_budget)?)
            .ok_or("qa_intraday_bootstrap_unavailable")?;
        let intra_report = intra_ran
            .report
            .as_deref()
            .ok_or("qa_intraday_report_missing")?;
        library.register_intraday(
            intra_strat.source,
            &intra_strat.params,
            intra_report,
            intra_ran.summary.clone(),
            qa_author(&c, "qa-intraday"),
            now,
        )?;
        let intra_id = strategy_library::strategy_id(
            &nivra_core::replay::digest(intra_strat.source),
            &intra_strat.params,
        )?;
        let intra_entry = library
            .get(&intra_id)?
            .ok_or("qa_intraday_library_verify_failed")?;
        if let Some(mismatch) = library.entry_build_mismatch(&intra_entry)? {
            return Err(format!("qa_intraday_build_mismatch:{mismatch}").into());
        }
        let intra_ms = t0.elapsed().as_millis();
        eprintln!(
            "[qa-smoke] cash_intraday Validate + register OK ({intra_ms} ms): trades={} weeks={} normal={} double={} weekly_lb={:.2}",
            intra_ran.evidence.trades,
            intra_weeks.len(),
            intra_normal.net_pnl,
            intra_double.net_pnl,
            intra_lb
        );
        checks.insert(
            "cash_intraday_validate".into(),
            json!({
                "status": "ok",
                "ms": intra_ms,
                "strategy": intra_strat.name,
                "trades": intra_ran.evidence.trades,
                "days": intra_ran.evidence.daily.len(),
                "iso_weeks": intra_weeks.len(),
                "normal_pnl": intra_normal.net_pnl,
                "double_pnl": intra_double.net_pnl,
                "max_drawdown_bps": intra_ran.evidence.max_drawdown_bps,
                "weekly_lower_bound": intra_lb,
                "registered_id": intra_id,
                "mode": intra_ran.diagnostics.get("mode"),
            }),
        );

        // 4. options:open Validate (dual-block: recent + 2017–2020) + Library::register_options
        let t0 = Instant::now();
        let opt_strat = reference::action("nifty_open_trend_drive")
            .ok_or("qa_missing_nifty_open_trend_drive")?;
        let opt_p = arenas
            .active_partition(ArenaId::OptionsOpen)?
            .ok_or("qa_options_partition_missing")?;
        let opt_s = settings.arena(ArenaId::OptionsOpen);
        let opt_g = settings.gates_for(ArenaId::OptionsOpen);
        let opt_ran = runner.run(
            &c,
            &cfg,
            &Run {
                arena: ArenaId::OptionsOpen,
                tier: Tier::Validate,
                spec: &opt_p.spec,
                settings: &opt_s,
                gates: &opt_g,
                source: std::str::from_utf8(opt_strat.source)?,
                params: &opt_strat.params,
            },
            &stop,
        )?;
        let opt_normal = opt_ran
            .evidence
            .scenario(SpreadScenario::Normal)
            .ok_or("qa_options_normal_missing")?;
        let opt_double = opt_ran
            .evidence
            .scenario(SpreadScenario::Double)
            .ok_or("qa_options_double_missing")?;
        let opt_hist_normal = opt_ran
            .evidence
            .scenario(SpreadScenario::HistoricalNormal)
            .ok_or("qa_options_historical_normal_missing")?;
        let opt_hist_double = opt_ran
            .evidence
            .scenario(SpreadScenario::HistoricalDouble)
            .ok_or("qa_options_historical_double_missing")?;
        let opt_daily: Vec<_> = opt_ran
            .evidence
            .daily
            .iter()
            .map(|(d, v)| (*d, v.to_f64()))
            .collect();
        let opt_lb = weekly_lower_bound(&opt_daily, opt_g.alpha(opt_p.look_budget)?)
            .ok_or("qa_options_bootstrap_unavailable")?;
        let opt_report = opt_ran
            .report
            .as_deref()
            .ok_or("qa_options_report_missing")?;
        let (opt_entry, _) = library.register_options(
            opt_strat.source,
            &opt_strat.params,
            SessionSlot::Open,
            opt_report,
            opt_ran.summary.clone(),
            qa_author(&c, "qa-options"),
            now,
        )?;
        library
            .options_entry_for_slot(SessionSlot::Open, &opt_entry.strategy_id)?
            .ok_or("qa_options_library_verify_failed")?;
        let opt_ms = t0.elapsed().as_millis();
        eprintln!(
            "[qa-smoke] options:open Validate (dual-block) + register OK ({opt_ms} ms): trades={} normal={} double={} hist_normal={} hist_double={} weekly_lb={:.2}",
            opt_ran.evidence.trades,
            opt_normal.net_pnl,
            opt_double.net_pnl,
            opt_hist_normal.net_pnl,
            opt_hist_double.net_pnl,
            opt_lb
        );
        checks.insert(
            "options_open_validate".into(),
            json!({
                "status": "ok",
                "ms": opt_ms,
                "strategy": opt_strat.name,
                "trades": opt_ran.evidence.trades,
                "days": opt_ran.evidence.daily.len(),
                "normal_pnl": opt_normal.net_pnl,
                "double_pnl": opt_double.net_pnl,
                "historical_normal_pnl": opt_hist_normal.net_pnl,
                "historical_double_pnl": opt_hist_double.net_pnl,
                "max_drawdown_bps": opt_ran.evidence.max_drawdown_bps,
                "weekly_lower_bound": opt_lb,
                "registered_id": opt_entry.strategy_id,
            }),
        );
    }

    let report = json!({
        "status": "passed",
        "elapsed_ms": started.elapsed().as_millis(),
        "run_dir": run_dir,
        "checks": checks,
    });
    let out_path = args
        .output
        .clone()
        .unwrap_or_else(|| qa_dir.join("last-report.json"));
    fs::write(&out_path, serde_json::to_vec_pretty(&report)?)?;
    // Clean up disposable run dir after pass so `.qa/runs` stays tiny.
    let _ = fs::remove_dir_all(&run_dir);
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
