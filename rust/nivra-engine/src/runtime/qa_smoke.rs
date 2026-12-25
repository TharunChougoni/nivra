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
    research::{
        ArenaId, Evidence, Gates, Ledger, SpreadScenario, Tier, explore_gate, validate_gate,
        weekly_lower_bound,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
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
    /// Allow a shipped baseline to report zero trades without failing the smoke run.
    #[arg(long, default_value_t = false)]
    pub allow_zero_trades: bool,
    /// Shipped cash action strategy to replay on the intraday validation partition.
    #[arg(long, default_value = "intraday_liquidity_surge")]
    pub intraday_strategy: String,
}

#[derive(Clone, Debug, clap::Args)]
pub struct EvalArgs {
    /// Paper configuration JSON (e.g. `.qa/snapshot/paper.qa.json`).
    #[arg(long)]
    pub config: PathBuf,
    /// Arena (`cash_swing`, `cash_intraday`, `options:open`, `options:midday`, `options:afternoon`).
    #[arg(long)]
    pub arena: String,
    /// Tier (`explore` or `validate`).
    #[arg(long, default_value = "explore")]
    pub tier: String,
    /// Strategy `.luau` file path.
    #[arg(long)]
    pub strategy: PathBuf,
    /// Strategy `.params.json` file path (versioned wrapper or plain object).
    #[arg(long)]
    pub params: PathBuf,
    /// Optional explicit output JSON file (report is always printed to stdout).
    #[arg(long)]
    pub output: Option<PathBuf>,
}

pub fn eval_strategy(args: &EvalArgs) -> Result<()> {
    let started = Instant::now();
    let arena_id = ArenaId::ALL
        .iter()
        .copied()
        .find(|a| a.as_str() == args.arena)
        .ok_or_else(|| format!("arena_eval_unknown_arena:{}", args.arena))?;
    let tier = match args.tier.as_str() {
        "explore" => Tier::Explore,
        "validate" => Tier::Validate,
        other => return Err(format!("arena_eval_unknown_tier:{other}").into()),
    };
    let c = Config::read(&args.config)?;
    let cfg = c.planner.clone().ok_or("arena_eval_planner_missing")?;
    let settings = autoresearch::enabled(&cfg).ok_or("arena_eval_autoresearch_disabled")?;
    settings.validate()?;
    let source = fs::read_to_string(&args.strategy)?;
    let raw_params: Value = serde_json::from_str(&fs::read_to_string(&args.params)?)?;
    let params = raw_params
        .get("params")
        .filter(|v| v.is_object())
        .unwrap_or(&raw_params);
    let arena_s = settings.arena(arena_id);
    let gates = settings.gates_for(arena_id);
    let runner = Archive;
    let stop = || false;
    let max_date = runner
        .data_max_date(&c, arena_id, &arena_s)?
        .unwrap_or(c.previous_session);
    let effective_sealed = c.previous_session.min(max_date);
    let spec = arena::partition_spec(&c, settings, arena_id, effective_sealed)?;
    let mut ran = runner.run(
        &c,
        &cfg,
        &Run {
            arena: arena_id,
            tier,
            spec: &spec,
            settings: &arena_s,
            gates: &gates,
            source: &source,
            params,
        },
        &stop,
    )?;
    ran.evidence.param_count = params.as_object().map(|m| m.len() as u32);
    let ev = &ran.evidence;
    let normal = ev.scenario(SpreadScenario::Normal);
    let double = ev.scenario(SpreadScenario::Double);
    let hist_normal = ev.scenario(SpreadScenario::HistoricalNormal);
    let hist_double = ev.scenario(SpreadScenario::HistoricalDouble);
    let alpha = gates.alpha(arena_s.look_budget)?;
    let daily_f64: Vec<_> = ev.daily.iter().map(|(d, v)| (*d, v.to_f64())).collect();
    let weekly_lb = weekly_lower_bound(&daily_f64, alpha);
    let gate = match tier {
        Tier::Explore => {
            let ledger = Ledger {
                lifetime_trials: 1,
                effective_trials: 1.0,
                comparable_sharpes: ev.sharpe().into_iter().collect(),
            };
            explore_gate(ev, None, None, &ledger, &gates)
        }
        Tier::Validate => validate_gate(ev, ev, None, alpha, &gates),
    };
    let report = json!({
        "arena": arena_id.as_str(),
        "tier": args.tier,
        "elapsed_ms": started.elapsed().as_millis(),
        "explore_range": spec.explore,
        "validate_ranges": spec.validate,
        "capital": ev.capital,
        "days": ev.daily.len(),
        "trades": ev.trades,
        "active_sessions": ev.active_sessions,
        "trades_per_year": ev.trades_per_year(),
        "max_zero_trade_streak": ev.max_zero_trade_streak(),
        "param_count": ev.param_count,
        "sharpe": ev.sharpe(),
        "max_drawdown_bps": ev.max_drawdown_bps,
        "failures": ev.failures,
        "normal_pnl": normal.map(|s| s.net_pnl),
        "double_pnl": double.map(|s| s.net_pnl),
        "historical_normal_pnl": hist_normal.map(|s| s.net_pnl),
        "historical_double_pnl": hist_double.map(|s| s.net_pnl),
        "weekly_lower_bound": weekly_lb,
        "gate_passed": gate.passed,
        "gate_reason": gate.reason,
        "gate_diagnostics": gate.diagnostics,
        "folds": ev.folds.iter().enumerate().map(|(idx, f)| json!({
            "fold": idx + 1,
            "net_pnl": f.qualification_net_pnl,
            "trades": f.closed_trades,
            "max_drawdown_bps": f.max_drawdown_bps,
        })).collect::<Vec<_>>(),
    });
    if let Some(out) = &args.output {
        fs::write(out, serde_json::to_vec_pretty(&report)?)?;
    }
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

/// The git revision and dirty flag the smoke ran from, for the report.
fn git_revision() -> (String, bool) {
    let head = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let dirty = Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .is_some_and(|out| !out.stdout.is_empty());
    (head, dirty)
}

/// Fail the smoke infrastructure check when a shipped baseline made no
/// trades, unless explicitly allowed for a deliberately quiet snapshot.
fn check_baseline_trades(arena: ArenaId, trades: u64, allow_zero_trades: bool) -> Result<()> {
    if trades == 0 && !allow_zero_trades {
        return Err(format!("qa_zero_trade_baseline:{arena}").into());
    }
    Ok(())
}

/// Structured validation-gate outcome for one baseline run. A negative
/// bootstrap lower bound is a promotion-gate failure, not an infrastructure
/// smoke failure, so callers report it without aborting the harness.
fn validation_gate(evidence: &Evidence, gates: &Gates, alpha: f64) -> (bool, &'static str) {
    let gate = validate_gate(evidence, evidence, None, alpha, gates);
    (gate.passed, gate.reason)
}

fn report_document(
    elapsed_ms: u128,
    run_dir: &Path,
    checks: &serde_json::Map<String, Value>,
    git_head: &str,
    git_dirty: bool,
    promotion_gates_passed: Option<bool>,
) -> Value {
    let mut report = json!({
        "status": "passed",
        "git_head": git_head,
        "git_dirty": git_dirty,
        "elapsed_ms": elapsed_ms,
        "run_dir": run_dir,
        "checks": checks,
    });
    if let Some(passed) = promotion_gates_passed {
        report["promotion_gates_passed"] = json!(passed);
    }
    report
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
    let (git_head, git_dirty) = git_revision();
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

    let mut promotion_gates_passed: Option<bool> = None;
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
        check_baseline_trades(
            ArenaId::CashSwing,
            swing_ran.evidence.trades,
            args.allow_zero_trades,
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
        let swing_alpha = swing_g.alpha(swing_p.look_budget)?;
        let swing_lb = weekly_lower_bound(&swing_daily, swing_alpha)
            .ok_or("qa_swing_bootstrap_unavailable")?;
        let (swing_gate_passed, swing_gate_reason) =
            validation_gate(&swing_ran.evidence, &swing_g, swing_alpha);
        promotion_gates_passed = Some(swing_gate_passed);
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
                "gate_passed": swing_gate_passed,
                "gate_reason": swing_gate_reason,
                "registered_id": swing_entry.strategy_id,
            }),
        );

        // 3. cash_intraday Validate + Library::register_intraday
        let t0 = Instant::now();
        let intra_strat = reference::action(&args.intraday_strategy)
            .filter(|a| a.sleeve == nivra_core::book::SleeveId::CashIntraday)
            .ok_or("qa_intraday_strategy_invalid")?;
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
        check_baseline_trades(
            ArenaId::CashIntraday,
            intra_ran.evidence.trades,
            args.allow_zero_trades,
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
        let intra_alpha = intra_g.alpha(intra_p.look_budget)?;
        let intra_lb = weekly_lower_bound(&intra_daily, intra_alpha)
            .ok_or("qa_intraday_bootstrap_unavailable")?;
        let (intra_gate_passed, intra_gate_reason) =
            validation_gate(&intra_ran.evidence, &intra_g, intra_alpha);
        if let Some(passed) = promotion_gates_passed.as_mut() {
            *passed &= intra_gate_passed;
        }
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
                "gate_passed": intra_gate_passed,
                "gate_reason": intra_gate_reason,
                "registered_id": intra_id,
                "mode": intra_ran.diagnostics.get("mode"),
                "diagnostics": intra_ran.diagnostics,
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
        check_baseline_trades(
            ArenaId::OptionsOpen,
            opt_ran.evidence.trades,
            args.allow_zero_trades,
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
        let opt_alpha = opt_g.alpha(opt_p.look_budget)?;
        let opt_lb =
            weekly_lower_bound(&opt_daily, opt_alpha).ok_or("qa_options_bootstrap_unavailable")?;
        let (opt_gate_passed, opt_gate_reason) =
            validation_gate(&opt_ran.evidence, &opt_g, opt_alpha);
        if let Some(passed) = promotion_gates_passed.as_mut() {
            *passed &= opt_gate_passed;
        }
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
                "gate_passed": opt_gate_passed,
                "gate_reason": opt_gate_reason,
                "registered_id": opt_entry.strategy_id,
            }),
        );
    }

    let report = report_document(
        started.elapsed().as_millis(),
        &run_dir,
        &checks,
        &git_head,
        git_dirty,
        promotion_gates_passed,
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use nivra_core::finance::Amount;

    #[test]
    fn zero_trade_gate_and_revision_report_fields_are_reported() {
        let (head, dirty) = git_revision();
        assert!(!head.is_empty());
        assert_eq!(head.trim(), head);
        assert!(check_baseline_trades(ArenaId::CashIntraday, 0, false).is_err());
        assert!(check_baseline_trades(ArenaId::CashIntraday, 0, true).is_ok());
        assert!(check_baseline_trades(ArenaId::CashIntraday, 1, false).is_ok());

        let day = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let evidence = Evidence {
            daily: vec![
                (day, Amount::from_integer(10)),
                (day.succ_opt().unwrap(), Amount::from_integer(20)),
            ],
            folds: Vec::new(),
            trades: 0,
            active_sessions: 0,
            max_drawdown_bps: 0,
            failures: 0,
            open_positions: 0,
            capital: Amount::from_integer(100_000),
            scenarios: Vec::new(),
            param_count: None,
        };
        let gates = Gates::default();
        let (passed, reason) = validation_gate(&evidence, &gates, 0.05);
        assert!(!passed);
        assert_eq!(reason, "insufficient_activity");

        let mut checks = serde_json::Map::new();
        checks.insert(
            "cash_intraday_validate".into(),
            json!({"status":"ok","gate_passed":passed,"gate_reason":reason}),
        );
        let report = report_document(
            12,
            Path::new("/tmp/qa-run"),
            &checks,
            &head,
            dirty,
            Some(false),
        );
        assert_eq!(report["status"], "passed");
        assert_eq!(report["git_head"], head);
        assert_eq!(report["git_dirty"], dirty);
        assert_eq!(report["promotion_gates_passed"], false);
        assert_eq!(
            report["checks"]["cash_intraday_validate"]["gate_reason"],
            "insufficient_activity"
        );
    }
}
