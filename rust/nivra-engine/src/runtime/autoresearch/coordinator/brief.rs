//! Brief construction and night-plan persistence for autonomous research turns.
use super::{FinalistPromotion, finalist_promotion};
use crate::runtime::autoresearch::{AutoresearchSettings, jobs};
use crate::runtime::{Config, Result};
use chrono::NaiveDate;
use nivra_core::autoresearch::{Slot, slot};
use nivra_core::time::ist_date;
use nivra_store::research_memory::{Campaign, Experiment, Store};
use serde_json::{Value, json};

pub(super) const GOAL_TASK: &str = "You are running in ambitious continuous goal-driven hill-climbing mode across three isolated sleeves at 0 brokerage with statutory NSE taxes: (1) Nifty Options 3-Slot Intraday (`strategy_actions_luau_v1` via `option_backtest` on `nifty_options_minute` 2021-2026 and out-of-sample `nifty_options_minute_2017` 2017-2020, explicitly targeting ALL THREE session slots: `open` 09:20-10:30 flatten 10:45, `midday` 10:45-13:00 flatten 13:15, and `afternoon` 13:15-14:55 flatten 15:15, requiring positive after-cost P&L on BOTH `normal_spread` and `double_spread`), (2) Cash Intraday 1m MIS (`archive_bars_luau_v1` via `minute_backtest` over up to 90 days of one-minute NSE_EQ bars, 0 buy STT, 2.5 bps sell STT, Rs 0 DP), and (3) Cash Swing CNC Daily (`archive_bars_luau_v1` via `backtest`, stage `bars`, 10-year `nse_daily` folds under 80% same-day CNC sale credit and sells-first ordering; use `yearly` and `worst_drawdown` diagnostics to aim each mutation at the weakest years). Prioritize filling any Options session slot with 0 accepted strategies first, then hill-climb every track using the full overnight window and trial budget. Actively search the web for novel quantitative papers, arXiv q-fin ideas, Quantpedia/GitHub strategies, and NSE/Nifty microstructure mechanisms. Verify every draft with `nivra strategy-check`, record hypotheses (`idea_record`) and learnings (`finding_record`), maintain `notes/hillclimb-leaderboard.md`, and pivot to fresh families whenever a branch plateaus.";
/// The plan turn's task. The prompt lives beside the lane prompts.
pub(super) const PLAN_TASK: &str =
    include_str!("../../../../../../agent/prompts/tasks/autoresearch_plan.md");
/// The longest night plan the goal brief carries.
const MAX_PLAN_CHARS: usize = 16_000;

/// Where the plan step writes the night's plan in the research workspace.
pub(super) fn plan_path(root: &std::path::Path, night: NaiveDate) -> std::path::PathBuf {
    root.join("plans").join(format!("{night}.md"))
}

pub(super) fn write_plan(path: &std::path::Path, text: &str) -> Result<()> {
    let dir = path.parent().ok_or("research_plan_path_invalid")?;
    std::fs::create_dir_all(dir)?;
    let clipped: String = text.chars().take(MAX_PLAN_CHARS).collect();
    std::fs::write(path, clipped)?;
    Ok(())
}

/// The workspace folder where the plan step writes one detailed idea file per
/// experiment, relative to the research workspace.
pub(super) fn ideas_dir(night: NaiveDate) -> String {
    format!("ideas/{night}")
}

/// The night's idea files, sorted, as workspace-relative paths. A missing
/// folder means the planner wrote none.
pub(super) fn idea_files(root: &std::path::Path, night: NaiveDate) -> Result<Vec<String>> {
    let dir = ideas_dir(night);
    let entries = match std::fs::read_dir(root.join(&dir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("research_ideas_unreadable".into()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| "research_ideas_unreadable")?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".md") && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            files.push(format!("{dir}/{name}"));
        }
    }
    files.sort();
    Ok(files)
}

/// The night's plan, bounded, when the plan step wrote one.
pub(super) fn read_plan(path: &std::path::Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text.chars().take(MAX_PLAN_CHARS).collect())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("research_plan_unreadable".into()),
    }
}

pub(super) fn experiment_fact(store: &Store, experiment: &Experiment) -> Result<Value> {
    let idea = store.idea(experiment.idea_id)?;
    Ok(json!({
        "experiment_id":experiment.id,"ordinal":experiment.ordinal,"stage":experiment.stage,
        "status":experiment.status,"verdict":experiment.verdict,"reason":experiment.reason,
        "report_sha256":experiment.report_blob,
        "net_pnl":experiment.score.as_ref().map(|s| s.net_pnl),
        "max_drawdown_bps":experiment.score.as_ref().map(|s| s.max_drawdown_bps),
        "source_path":experiment.source_path,"source_sha256":experiment.source_blob,
        "idea":idea.map(|idea| json!({"idea_id":idea.id,"family":idea.family,"regime":idea.regime,
            "hypothesis":idea.hypothesis,"falsifier":idea.falsifier,"parent_experiment_id":idea.parent_experiment_id})),
    }))
}

/// The goal turn's brief: the campaign, its incumbents and recent verdicts,
/// the next slot, unassigned day ideas and the allowance left.
pub(super) fn goal_brief(
    c: &Config,
    store: &Store,
    settings: &AutoresearchSettings,
    campaign: &Campaign,
    now: i64,
) -> Result<Value> {
    let manifest: jobs::BarManifest =
        serde_json::from_slice(&store.object(&campaign.manifest_digest)?)
            .map_err(|_| "autoresearch_campaign_upgrade_required")?;
    let holdout = store.holdout(campaign.id)?;
    let confirmed = holdout
        .as_ref()
        .filter(|h| h.state == "retired" && h.verdict.as_deref() == Some("keep"));
    let promotion = finalist_promotion(c, store, campaign.id)?;
    let needs_quote_translation =
        matches!(promotion, Some(FinalistPromotion::AwaitingQuoteTranslation));
    let trials = store.trials(campaign.id)?;
    let bar_trials_left = campaign.trial_cap.saturating_sub(trials);
    let recent = store.recent_experiments(campaign.id, 8)?;
    let cells = store.cells(campaign.id)?;
    let unassigned_ideas = store.unassigned_ideas(20)?;
    let unassigned_findings = store.unattached_findings(20)?;
    let failure = recent
        .iter()
        .any(|e| e.verdict.as_deref() == Some("reject") || e.status == "invalid");
    let next = slot(u64::from(trials), !cells.is_empty(), failure);
    let mut incumbents = Vec::new();
    for cell in &cells {
        if let Some(experiment) = store.experiment(cell.incumbent_experiment_id)? {
            incumbents.push(experiment_fact(store, &experiment)?);
        }
    }
    let mut stalled = Vec::new();
    for family in ["trend", "reversal", "breakout"] {
        if store.family_stall(campaign.id, family)? >= settings.family_stall {
            stalled.push(family);
        }
    }
    let spent = store.day_spend(ist_date(now))?;
    let limits = settings.day_limits();
    let instructions = if needs_quote_translation && bar_trials_left == 0 {
        "Bar trials have reached the campaign cap and the finalist is confirmed. Submit a `strategy_actions_luau_v1` translation of the confirmed finalist with `stage: quote_replay` (record a new `idea_id` whenever you change source or params — `quote_draft_frozen` only locks edits to the same `idea_id`). While waiting for a fresh held-out quote session, continue climbing `option_backtest` (passing strategies auto-register into the options library) and `minute_backtest`.".to_owned()
    } else if needs_quote_translation {
        format!(
            "{GOAL_TASK} The confirmed finalist awaits a `stage: quote_replay` translation when unseen quote tape is ready (record a new `idea_id` whenever you change source or params); `stage: bars` remains open with {bar_trials_left} trials left, so continue bar research instead of stalling on quote tape."
        )
    } else {
        GOAL_TASK.to_owned()
    };
    let mut brief = json!({
        "kind":"autoresearch_goal",
        "campaign":{"name":campaign.name,"segment":campaign.segment,
            "development_from":campaign.development_from,"development_to":campaign.development_to,
            "selection_from":campaign.selection_from,"capital_rupees":manifest.capital,
            "trials_used":trials,"trial_cap":campaign.trial_cap},
        "confirmed_finalist":confirmed.map(|h| json!({
            "experiment_id":h.finalist,
            "evidence":h.evidence,
            "promotion":match promotion {
                Some(FinalistPromotion::SwingRegistered) => "swing_registered",
                Some(FinalistPromotion::QuoteTranslated) => "quote_translated",
                Some(FinalistPromotion::AwaitingQuoteTranslation) | None => "awaiting_quote_translation",
            },
        })),
        "slot":next,
        "slot_meaning":match next {
            Slot::MutateIncumbent => "Change one thing in an incumbent below and name it as the parent.",
            Slot::RevisitFailure => "Revisit a recorded failure with a distinct causal fix.",
            Slot::NewFamily => "Try a new mechanism from a family without an incumbent.",
        },
        "incumbents":incumbents,
        "recent":recent.iter().map(|e| experiment_fact(store, e)).collect::<Result<Vec<_>>>()?,
        "unassigned_ideas":unassigned_ideas.iter().map(|idea| json!({
            "idea_id":idea.id,"family":idea.family,"regime":idea.regime,
            "mechanism_key":idea.mechanism_key,"hypothesis":idea.hypothesis,
            "falsifier":idea.falsifier,"comparator":idea.comparator,
            "parent_experiment_id":idea.parent_experiment_id,"created_at_ms":idea.created_at_ms
        })).collect::<Vec<_>>(),
        "unassigned_findings":unassigned_findings,
        "closed_families":stalled,
        "allowance":{"day_variants_left":limits.variants.saturating_sub(spent.variants),
            "day_turns_left":limits.turns.saturating_sub(spent.turns),
            "bar_trials_left":bar_trials_left,
            "trials_left":campaign.trial_cap.saturating_add(if needs_quote_translation {
                nivra_core::autoresearch::TRANSLATION_TRIALS
            } else {
                0
            }).saturating_sub(trials)},
        "instructions":instructions,
        "goal":{
            "objective":settings.goal.objective,
            "target_incumbents":settings.goal.target_incumbents,
            "current_incumbents":cells.len(),
            "continuous_until_budget_or_window":settings.goal.target_incumbents == 0,
        },
    });
    if c.nifty_options.enabled {
        let schedule = c.sleeves.options.slot_schedule;
        let library = crate::runtime::strategy_library::root(c)
            .ok()
            .map(crate::runtime::strategy_library::Library::at);
        let mut slot_coverage = serde_json::Map::new();
        for s in nivra_core::book::SessionSlot::ALL {
            let w = schedule.window(s);
            let accepted = library
                .as_ref()
                .and_then(|lib| lib.selectable_options(Some(s)).ok())
                .map_or(0, |entries| entries.len());
            slot_coverage.insert(
                s.as_str().to_owned(),
                json!({
                    "entry_from": w.entry_from,
                    "entry_until": w.entry_until,
                    "flatten_at": w.flatten_at,
                    "accepted_strategies": accepted,
                }),
            );
        }
        brief["options_backtest"] = json!({
            "enabled": true,
            "tool": "option_backtest",
            "abi": "strategy_actions_luau_v1",
            "capital_rupees": c.sleeves.options.capital,
            "slots": slot_coverage,
            "acceptance": "Pass `slot` (`open`, `midday`, or `afternoon`). Gate: sessions.run >= 200; on both normal_spread and double_spread: net_pnl > 0, trades >= 20, no strategy_failures, max_drawdown_bps <= 3000. A pass registers the strategy for that slot.",
            "releases": [
                {"name": "nifty_options_minute", "range": "2021-05-24..2026-07-02", "sessions": 1938},
                {"name": "nifty_options_minute_2017", "range": "2017-01-16..2020-12-31", "sessions": 349}
            ],
            "reference_examples": [
                "reference/strategies/nifty_option_orb_vwap.luau",
                "reference/strategies/nifty_option_momentum_pullback.luau"
            ]
        });
    }
    brief["sleeves"] = json!({
        "options_capital_rupees": c.sleeves.options.capital,
        "cash_intraday_capital_rupees": c.sleeves.cash_intraday.capital,
        "cash_swing_capital_rupees": c.sleeves.cash_swing.capital,
        "daily_bar_rules": "sells_first; 80% same-day CNC sale credit settling next session",
    });
    Ok(brief)
}
