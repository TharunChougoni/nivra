//! Frozen manifests, submission and inline evaluation. The model names an
//! idea, a workspace script and params; everything else that sets a score
//! comes from the frozen campaign.
use super::{AutoGrant, AutoresearchSettings, SubmitArgs};
use crate::runtime::harness::research::{self as harness, CandidateComputeSettings};
use crate::runtime::planner::PlannerConfig;
use crate::runtime::workspace::{self, WorkspaceOp, WorkspaceRoot, WorkspaceScope};
use crate::runtime::{Config, Result, digest};
use chrono::NaiveDate;
use nivra_core::autoresearch::{ExperimentIdentity, Rule, Stage};

use nivra_core::time::{ist_date, ist_midnight_ms};
use nivra_store::market_archive;
use nivra_store::research_memory::{Experiment, Outcome, Reserved, Store, Submission};
use serde_json::{Value, json};
use std::path::Component;

mod bars;
mod quotes;
pub(super) use bars::{BarManifest, CoverageGap, complete_month_end, ensure_campaign};
pub(crate) use bars::{SNAPSHOT_BUDGET, read_snapshot};
#[cfg(test)]
pub(crate) use bars::{campaign_manifest, coverage, stamp};
use quotes::{QuoteManifest, Translation, run_quote};

/// Canonical JSON for hashing: keys sorted, compact. Floats are kept as the
/// evaluator receives them.
fn canonical(value: &Value) -> Result<Vec<u8>> {
    let mut value = value.clone();
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}

/// The candidate compute limits every loop evaluation runs under.
pub(crate) fn candidate_settings(cfg: &PlannerConfig) -> Result<CandidateComputeSettings> {
    cfg.research_tools
        .as_ref()
        .ok_or("autoresearch_research_tools_missing")?
        .candidate_compute
        .clone()
        .filter(|candidate| candidate.enabled)
        .ok_or_else(|| "candidate_compute_disabled".into())
}

/// A stable key of an experiment, so its replay records group across attempts.
pub(super) fn task_key(experiment: &Experiment) -> String {
    format!("ar-{}", &experiment.experiment_key[..40])
}

pub(super) fn read_script(c: &Config, cfg: &PlannerConfig, path: &str) -> Result<String> {
    let rel = workspace::normalize_rel(path)?;
    let parts: Vec<_> = rel
        .components()
        .filter_map(|part| match part {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    let script = match parts.as_slice() {
        ["strategies", name, "draft.luau"] => workspace::research::strategy_name_ok(name),
        ["scratch", file] => file.ends_with(".luau"),
        // The shipped baselines, so a candidate can be compared with them as
        // they are. The host rewrites `reference/` on every start.
        ["reference", "strategies", file] => file.ends_with(".luau"),
        _ => false,
    };
    if !script {
        return Err("research_source_path_invalid".into());
    }
    let settings = cfg.workspace.as_ref().ok_or("harness_workspace_disabled")?;
    let read = workspace::execute_in_root(
        &WorkspaceRoot::research(c, cfg)?,
        settings,
        WorkspaceScope::ResearchSandbox,
        WorkspaceOp::Read(path.to_owned()),
    )?;
    Ok(read["text"]
        .as_str()
        .ok_or("research_source_unreadable")?
        .to_owned())
}

/// The keep rule's limits for a stage.
fn rule(cfg: &PlannerConfig, settings: &AutoresearchSettings, stage: Stage) -> Rule {
    Rule {
        max_drawdown_bps: settings.max_drawdown_bps.unwrap_or_else(|| {
            i64::from(
                cfg.strategy_acceptance
                    .clone()
                    .unwrap_or_default()
                    .max_drawdown_bps,
            )
        }),
        require_flat: matches!(stage, Stage::QuoteReplay),
    }
}

/// Mirror one experiment into the workspace's `experiments/<campaign>/<n>/`:
/// its source, params and current state. Research memory stays the record.
pub(super) fn mirror_experiment(
    c: &Config,
    cfg: &PlannerConfig,
    store: &Store,
    experiment_id: i64,
) -> Result<()> {
    let experiment = store
        .experiment(experiment_id)?
        .ok_or("research_experiment_unknown")?;
    let campaign = store
        .campaign_by_id(experiment.campaign_id)?
        .ok_or("research_campaign_unavailable")?;
    let hypothesis = store.idea(experiment.idea_id)?.map(|idea| idea.hypothesis);
    let root = WorkspaceRoot::research(c, cfg)?;
    let write = |file: &str, bytes: &[u8]| {
        workspace::research::record_experiment(
            &root,
            &campaign.name,
            experiment.ordinal,
            file,
            bytes,
        )
    };
    write("source.luau", &store.object(&experiment.source_blob)?)?;
    write("params.json", &store.object(&experiment.params_blob)?)?;
    let mut record = view(&experiment);
    record["campaign"] = json!(campaign.name);
    record["idea_id"] = json!(experiment.idea_id);
    record["hypothesis"] = json!(hypothesis);
    record["source_path"] = json!(experiment.source_path);
    let mut bytes = serde_json::to_vec_pretty(&record)?;
    bytes.push(b'\n');
    write("experiment.json", &bytes)?;
    Ok(())
}

fn view(experiment: &Experiment) -> Value {
    json!({"experiment_id":experiment.id,"ordinal":experiment.ordinal,"stage":experiment.stage,
        "status":experiment.status,"verdict":experiment.verdict,"reason":experiment.reason,
        "score":experiment.score,"source_sha256":experiment.source_blob})
}

/// The `backtest` of an autonomous turn: freeze, reserve, then evaluate.
#[allow(clippy::too_many_arguments)]
pub(super) fn submit(
    c: &Config,
    cfg: &PlannerConfig,
    settings: &AutoresearchSettings,
    store: &mut Store,
    grant: AutoGrant,
    args: &SubmitArgs,
    now: i64,
    preempted: &dyn Fn() -> bool,
) -> Result<Value> {
    let stage = Stage::parse(&args.stage).ok_or("research_memory_args_invalid")?;
    let campaign = store
        .campaign(&settings.campaign.name)?
        .filter(|campaign| campaign.status == "active")
        .ok_or("research_campaign_unavailable")?;
    let idea = store
        .idea(args.idea_id)?
        .filter(|idea| idea.campaign_id.is_none_or(|id| id == campaign.id))
        .ok_or("research_idea_unknown")?;
    let candidate = candidate_settings(cfg)?;
    let source = read_script(c, cfg, &args.source_path)?;
    if source.len() > candidate.max_source_bytes as usize
        || crate::runtime::transcript::redact(&json!(source)).as_str() != Some(source.as_str())
    {
        return Ok(json!({"status":"not_dispatched","reason":"candidate_source_invalid"}));
    }
    let params: Value =
        serde_json::from_str(&args.params).map_err(|_| "candidate_params_invalid")?;
    if !params.is_object() || args.params.len() > candidate.max_params_bytes as usize {
        return Ok(json!({"status":"not_dispatched","reason":"candidate_params_invalid"}));
    }
    let source_blob = store.put_object(source.as_bytes())?;
    let params_blob = store.put_object(&canonical(&params)?)?;
    let mut exposure = None;
    let (manifest, runner, abi) = match stage {
        Stage::Bars => {
            if store
                .holdout(campaign.id)?
                .is_some_and(|holdout| holdout.state != "retired")
            {
                return Ok(json!({"status":"not_dispatched","reason":"research_finalist_frozen"}));
            }
            let mut manifest: BarManifest =
                serde_json::from_slice(&store.object(&campaign.manifest_digest)?)
                    .map_err(|_| "autoresearch_campaign_upgrade_required")?;
            if store.holdout_overlaps(manifest.window.from, manifest.window.to)? {
                return Ok(json!({"status":"not_dispatched","reason":"research_holdout_sealed"}));
            }
            // A new bar evaluator, like revised bars, gives the campaign a new
            // manifest: earlier scores become unreproducible below and the
            // campaign keeps running, instead of refusing every bar
            // experiment until the owner renames it. A release that leaves
            // the evaluator alone keeps the manifest and its scores.
            let snapshot = bars::current_snapshot(c, &manifest)?;
            let bytes = bars::stamp(&mut manifest, snapshot.clone())?;
            let runner = nivra_research::archive_bars::evaluator_sha256();
            store.invalidate_old_bar_scores(campaign.id, &digest(&bytes), now)?;
            if let Some(gap) = bars::coverage(c, &manifest, &snapshot)? {
                return Ok(
                    json!({"status":"not_dispatched","reason":gap.code(),"detail":gap.detail()}),
                );
            }
            let declared = |name: &str| {
                params
                    .get(name)
                    .map_or(Some(0), Value::as_u64)
                    .ok_or("archive_bars_horizon_invalid")
            };
            let warmup = snapshot
                .dates
                .partition_point(|day| ist_midnight_ms(*day) < manifest.splits.selection_from_ms)
                .saturating_sub(manifest.embargo_sessions as usize);
            if declared("required_warmup_sessions")? > warmup as u64 {
                return Ok(
                    json!({"status":"not_dispatched","reason":"archive_bars_warmup_unavailable"}),
                );
            }
            if declared("label_horizon_sessions")? > u64::from(manifest.embargo_sessions) {
                return Ok(
                    json!({"status":"not_dispatched","reason":"archive_bars_embargo_too_short"}),
                );
            }
            (bytes, runner, nivra_research::archive_bars::ABI)
        }
        Stage::QuoteReplay => {
            if let Some(previous) = store
                .recent_experiments(campaign.id, campaign.trial_cap as usize)?
                .into_iter()
                .find(|e| {
                    e.stage == Stage::QuoteReplay
                        && e.idea_id == idea.id
                        && e.source_blob == source_blob
                        && e.params_blob == params_blob
                })
            {
                return Ok(json!({"status":"duplicate","experiment":view(&previous)}));
            }
            let parent = idea
                .parent_experiment_id
                .map(|id| store.experiment(id))
                .transpose()?
                .flatten();
            let translation = parent.as_ref().filter(|e| e.stage == Stage::Bars);
            if let Some(parent) = translation {
                if parent.source_blob == source_blob {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"translation_source_reused"}),
                    );
                }
                if !store.holdout(campaign.id)?.is_some_and(|h| {
                    h.finalist == parent.id && h.verdict.as_deref() == Some("keep")
                }) {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"translation_holdout_required"}),
                    );
                }
            }
            let Some(frozen_at) =
                store.freeze_quote_draft(idea.id, &source_blob, &params_blob, now)?
            else {
                return Ok(json!({
                    "status":"not_dispatched",
                    "reason":"quote_draft_frozen",
                    "detail":"this idea's quote_replay draft is frozen; record a new idea_id for modified source or params"
                }));
            };
            let frozen_at = ist_date(frozen_at);
            let strategy = candidate
                .strategy
                .as_ref()
                .filter(|s| s.enabled)
                .ok_or("candidate_strategy_disabled")?;
            let library = crate::runtime::strategy_library::Library::at(
                crate::runtime::strategy_library::root(c)?,
            );
            let strategy_id = crate::runtime::strategy_library::strategy_id(&source_blob, &params)?;
            let is_blocked = |day: NaiveDate| -> Result<bool> {
                Ok(store.replay_exposed(day, day)?
                    || store.holdout_overlaps(day, day)?
                    || library.holdout_use(&[day], &strategy_id)?.is_some())
            };
            let (window, window_exposure) = if let Some(window) =
                harness::RecentArchiveWindow::after(c, strategy, frozen_at, now, &is_blocked)?
                && window.sessions.len() >= 3
            {
                let (from, to) = window.session_bounds();
                if from <= frozen_at
                    || store.replay_exposed(from, to)?
                    || store.holdout_overlaps(from, to)?
                {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"waiting_for_unseen_quote_tape"}),
                    );
                }
                (window, (from, to))
            } else if settings.paper_holdout == super::settings::PaperHoldoutMode::SelectionWindow {
                let Ok(window) = harness::RecentArchiveWindow::resolve(c, strategy, now) else {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"waiting_for_unseen_quote_tape"}),
                    );
                };
                let (from, to) = window.session_bounds();
                let Some(split) = crate::runtime::strategy_library::acceptance::split(
                    &window.sessions,
                    window.selection_from_ms,
                    window.selection_to_ms,
                ) else {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"waiting_for_unseen_quote_tape"}),
                    );
                };
                let Some((&holdout_from, &holdout_to)) = split
                    .holdout
                    .sessions
                    .first()
                    .zip(split.holdout.sessions.last())
                else {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"waiting_for_unseen_quote_tape"}),
                    );
                };
                if window.sessions.len() < 3
                    || store.holdout_overlaps(from, to)?
                    || store.replay_exposed(holdout_from, holdout_to)?
                    || library
                        .holdout_use(&split.holdout.sessions, &strategy_id)?
                        .is_some()
                {
                    return Ok(json!({
                        "status":"not_dispatched",
                        "reason":"waiting_for_unseen_quote_tape",
                        "detail":"the latest held-out quote session was already graded; wait for the next market close"
                    }));
                }
                (window, (holdout_from, holdout_to))
            } else {
                return Ok(
                    json!({"status":"not_dispatched","reason":"waiting_for_unseen_quote_tape"}),
                );
            };
            let (from, to) = window.session_bounds();
            let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
            let mut db = crate::runtime::market_archive::connect(archive)
                .map_err(|_| "archive_connection_failed")?;
            let receipt_id = market_archive::quote_watermark(&mut db)
                .map_err(|_| "archive_quote_read_failed")?;
            if receipt_id == 0 {
                return Ok(
                    json!({"status":"not_dispatched","reason":"waiting_for_unseen_quote_tape"}),
                );
            }
            let calendar = c
                .calendar_at(from)
                .map_err(|_| "candidate_archive_calendar_unavailable")?;
            for day in &window.sessions {
                let date = nivra_core::time::ExchangeDate::parse(&day.to_string())?;
                let (open, close) = calendar
                    .hours(date)?
                    .ok_or("candidate_archive_calendar_unavailable")?;
                let at = |time| {
                    chrono::DateTime::parse_from_rfc3339(&format!("{day}T{time}+05:30"))
                        .map(|t| t.timestamp_millis())
                };
                let (first, last) = (at(open)?, at(close)? - 1);
                let edge_ms = 300_000;
                let starts = market_archive::quote_receipt_ids(
                    &mut db,
                    first,
                    first + edge_ms,
                    receipt_id,
                    1,
                )?;
                let ends = market_archive::quote_receipt_ids(
                    &mut db,
                    last - edge_ms,
                    last,
                    receipt_id,
                    1,
                )?;
                if starts.is_empty() || ends.is_empty() {
                    return Ok(
                        json!({"status":"not_dispatched","reason":"waiting_for_complete_quote_tape"}),
                    );
                }
            }
            let worker = cfg.effective_strategy_worker();
            let runner = digest(&canonical(&json!({
                "worker":worker,
                "runner":crate::runtime::strategy::runner_sha256(),
                "adapter":crate::runtime::strategy::replay::adapter_sha256(),
                "engine":nivra_core::replay::engine_fingerprint(),
            }))?);
            let comparator = if let Some(origin) = translation {
                if let Some(parent_id) = origin.parent_id {
                    let parent = store
                        .experiment(parent_id)?
                        .ok_or("research_parent_unavailable")?;
                    // Compare against the parent's quote-replay version when
                    // one exists; a hill-climbed bar parent that was never
                    // translated compares against cash.
                    store
                        .accepted_quote_child(&parent.source_blob, &parent.params_blob)?
                        .map(|action| action.id)
                } else {
                    None
                }
            } else {
                parent
                    .as_ref()
                    .filter(|p| p.stage == Stage::QuoteReplay)
                    .map(|p| p.id)
            };
            let translation = if let Some(parent) = translation {
                let mut origin: BarManifest =
                    serde_json::from_slice(&store.object(&parent.manifest_blob)?)?;
                // Parity replays the bar rule on the quote window's own bars.
                // A daily rule has no bars inside those sessions to compare,
                // so its translation is judged by the replay alone.
                let snapshot = if origin.window.unit == market_archive::BarUnit::Minute {
                    origin.window.to = to;
                    Some(read_snapshot(c, origin.release.as_ref(), &origin.window)?.1)
                } else {
                    None
                };
                Some(Translation {
                    origin_id: parent.id,
                    snapshot,
                })
            } else {
                None
            };
            let manifest = QuoteManifest {
                replay_universe_size: strategy.replay_universe_size,
                decision_latency_ms: u64::try_from(strategy.decision_latency_ms.unwrap_or(0))?,
                protocol: nivra_core::autoresearch::PROTOCOL_VERSION,
                abi: crate::runtime::strategy::ABI.into(),
                dataset_id: harness::RECENT_ARCHIVE_DATASET_ID.into(),
                selection_from_ms: window.selection_from_ms,
                selection_to_ms: window.selection_to_ms,
                receipt_id,
                sessions: window.sessions,
                capital: c.sleeves.cash_intraday.capital,
                sizing: c.sleeves.cash_intraday.sizing.clone(),
                exit_policy: cfg.exit_policy.clone(),
                risk_policy: cfg.risk.clone(),
                worker,
                costs: c.paper_costs.clone().ok_or("paper_costs_required")?,
                max_drawdown_bps: rule(cfg, settings, Stage::QuoteReplay).max_drawdown_bps,
                comparator: idea.comparator.clone(),
                translation,
                comparator_experiment_id: comparator,
            };
            exposure = Some(window_exposure);
            (
                canonical(&serde_json::to_value(&manifest)?)?,
                runner,
                crate::runtime::strategy::ABI,
            )
        }
    };
    let manifest_blob = store.put_object(&manifest)?;
    let key = ExperimentIdentity {
        stage,
        abi,
        source_sha256: &source_blob,
        params_sha256: &params_blob,
        manifest_sha256: &manifest_blob,
        runner_sha256: &runner,
    }
    .key();
    let reserved = store.reserve(&Submission {
        campaign_id: campaign.id,
        idea_id: idea.id,
        stage,
        quote_window: exposure,
        source_path: &args.source_path,
        source_blob: &source_blob,
        params_blob: &params_blob,
        manifest_blob: &manifest_blob,
        evaluator_digest: nivra_core::autoresearch::EVALUATOR,
        experiment_key: &key,
        lease_generation: grant.generation,
        deadline_ms: now.saturating_add(i64::from(candidate.wall_millis)),
        day: ist_date(now),
        limits: settings.day_limits(),
        now,
    })?;
    let (experiment, attempt) = match reserved {
        Reserved::Existing(experiment) => {
            return Ok(json!({"status":"duplicate","experiment":view(&experiment),
                "note":"An identical submission ran before; no trial was spent."}));
        }
        Reserved::Refused(reason) => {
            return Ok(json!({"status":"not_dispatched","reason":reason}));
        }
        Reserved::New(experiment, attempt) => (experiment, attempt),
    };
    mirror_experiment(c, cfg, store, experiment.id)?;
    let Some((outcome, detail)) = evaluate(
        c,
        cfg,
        store,
        &experiment,
        attempt.id,
        grant.generation,
        now,
        preempted,
    )?
    else {
        return Ok(json!({"status":"busy","experiment":view(&experiment),
            "note":"Research compute is busy. The host runs this experiment on its next step; work on analysis meanwhile."}));
    };
    let done = store
        .experiment(experiment.id)?
        .ok_or("research_experiment_unknown")?;
    let trials_used = store.trials(campaign.id)?;
    let mut answer = json!({
        "status": done.status,
        "experiment": view(&done),
        "preempted": matches!(outcome, Outcome::Preempted { .. }),
        "campaign_progress": {
            "trials_used": trials_used,
            "trial_cap": campaign.trial_cap,
            "trials_left": campaign.trial_cap.saturating_sub(trials_used),
            "incumbents": store.cells(campaign.id)?.len(),
            "target_incumbents": settings.goal.target_incumbents,
        },
        "paper_only": true,
    });
    // Bars: where the scored run made and lost money, so the next mutation
    // can target the weak years. Quote replay: what acceptance graded.
    let keys: &[&str] = match stage {
        Stage::Bars => &["yearly", "worst_drawdown", "diagnostics_error"],
        Stage::QuoteReplay => &["acceptance", "summary", "reason"],
    };
    for key in keys {
        answer[*key] = detail[*key].clone();
    }
    Ok(answer)
}

/// Run a reserved attempt's frozen job inside the call and commit how it
/// ended. The attempt is marked running first, so a later step that still
/// finds it running knows the process that ran it died. `None` leaves the
/// attempt reserved while another holder has the compute slot.
#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate(
    c: &Config,
    cfg: &PlannerConfig,
    store: &mut Store,
    experiment: &Experiment,
    attempt_id: i64,
    generation: i64,
    now: i64,
    stop: &dyn Fn() -> bool,
) -> Result<Option<(Outcome, Value)>> {
    let (outcome, detail) = match experiment.stage {
        Stage::Bars => {
            let Some(_slot) = harness::compute_slot(c)? else {
                return Ok(None);
            };
            if !store.start_attempt(attempt_id, generation, now)? {
                return Err("research_lease_lost".into());
            }
            bars::run_bar(c, cfg, store, experiment, stop)?
        }
        // The replay takes the compute slot itself and reports a busy slot
        // as a preemption.
        Stage::QuoteReplay => {
            if !store.start_attempt(attempt_id, generation, now)? {
                return Err("research_lease_lost".into());
            }
            run_quote(c, cfg, store, experiment, now, stop)?
        }
    };
    store.finish(attempt_id, generation, &outcome, now)?;
    mirror_experiment(c, cfg, store, experiment.id)?;
    Ok(Some((outcome, detail)))
}
