use super::jobs::{self, BarManifest};
use super::settings::PaperHoldoutMode;
use crate::runtime::harness::research as harness;
use crate::runtime::planner::PlannerConfig;
use crate::runtime::{Config, Result};
use chrono::{Datelike, Months, NaiveDate};
use nivra_core::autoresearch::{Stage, qualification};
use nivra_core::time::{ist_date, ist_midnight_ms};
use nivra_store::research_memory::{Campaign, Experiment, Holdout, Store};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A future-only confirmation window. No date in the freeze month is eligible.
fn future_months(now: i64) -> Result<(NaiveDate, NaiveDate)> {
    let from = ist_date(now)
        .with_day(1)
        .and_then(|d| d.checked_add_months(Months::new(1)))
        .ok_or("research_holdout_window_invalid")?;
    let to = from
        .checked_add_months(Months::new(2))
        .and_then(|d| d.pred_opt())
        .ok_or("research_holdout_window_invalid")?;
    Ok((from, to))
}

/// Run at most one confirmation per campaign. Remember a crash after the first
/// data read as inconclusive, since reopening could expose revised inputs,
/// unless the confirmation reads the selection window of a pinned research
/// history release: that release cannot change, so the read runs again.
pub(super) fn advance(
    c: &Config,
    cfg: &PlannerConfig,
    store: &mut Store,
    campaign: &Campaign,
    last_sealed: NaiveDate,
    now: i64,
    stop: &dyn Fn() -> bool,
) -> Result<&'static str> {
    let selection_holdout = cfg
        .autoresearch
        .as_ref()
        .is_some_and(|a| a.paper_holdout == PaperHoldoutMode::SelectionWindow);
    let holdout = match store.holdout(campaign.id)? {
        Some(holdout) => holdout,
        None => {
            let finalist = store
                .cells(campaign.id)?
                .into_iter()
                .map(|cell| store.experiment(cell.incumbent_experiment_id))
                .collect::<std::result::Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .filter(|e| e.stage == Stage::Bars && e.status == "scored")
                .filter_map(|e| e.score.as_ref().map(|score| (score.net_pnl, e.id)))
                .max_by_key(|&(net, id)| (net, std::cmp::Reverse(id)));
            let Some((_, finalist)) = finalist else {
                return Ok("qualification_no_finalist");
            };
            let (from, to) = if selection_holdout {
                (campaign.selection_from, campaign.development_to)
            } else {
                future_months(now)?
            };
            let Some(_slot) = harness::compute_slot(c)? else {
                return Ok("research_compute_busy");
            };
            if !store.freeze_finalist(campaign.id, finalist, from, to)? {
                return Ok("research_holdout_window_reserved");
            }
            if !selection_holdout {
                return Ok("waiting_for_future_holdout");
            }
            store
                .holdout(campaign.id)?
                .ok_or("research_holdout_window_reserved")?
        }
    };
    let reopen = match holdout.state.as_str() {
        "retired" if holdout.verdict.as_deref() == Some("keep") => {
            return Ok(registered(
                c,
                store,
                last_sealed,
                register_confirmed_swing_finalist(c, store, campaign, &holdout, None, now),
                now,
            ));
        }
        "retired" => return Ok("holdout_finished"),
        "opened" if rerunnable(store, campaign, &holdout, selection_holdout)? => true,
        "opened" => {
            store.finish_holdout(campaign.id, "inconclusive", None)?;
            return Ok("holdout_interrupted");
        }
        _ => false,
    };
    if ist_date(now) <= holdout.to {
        return Ok("waiting_for_future_holdout");
    }
    let dates = holdout_dates(c, store, &holdout, selection_holdout)?;
    if dates.is_empty() && selection_holdout {
        return Ok("waiting_for_holdout_tape");
    }
    let Some(last) = dates.last().filter(|&&day| day <= last_sealed) else {
        return Ok("waiting_for_future_holdout");
    };
    if !holdout_covered(c, store, &holdout, *last, selection_holdout)? {
        return Ok("waiting_for_holdout_tape");
    }
    let Some(_slot) = harness::compute_slot(c)? else {
        return Ok("research_compute_busy");
    };
    if !reopen && !store.open_holdout_once(campaign.id)? {
        return Ok("holdout_already_opened");
    }
    // The paper fast path confirms on the selection window it already saw;
    // every report says which kind of confirmation it is.
    let mode = if selection_holdout {
        "selection_window"
    } else {
        "future_months"
    };
    let (verdict, mut report) = match confirm(c, cfg, store, &holdout, dates, stop) {
        Ok(confirmed) => confirmed,
        // A rerunnable confirmation stopped for trading runs again later.
        Err(_) if stop() && rerunnable(store, campaign, &holdout, selection_holdout)? => {
            return Ok("decision_preempted");
        }
        Err(error) => (
            "inconclusive",
            json!({"reason":crate::runtime::harness::failure_reason(error.as_ref())}),
        ),
    };
    report["confirmation_mode"] = json!(mode);
    let report_bytes = serde_json::to_vec(&report)?;
    let evidence = store.put_object(&report_bytes)?;
    store.finish_holdout(campaign.id, verdict, Some(&evidence))?;
    if verdict != "keep" {
        return Ok("holdout_finished");
    }
    store.funnel_count(
        last_sealed,
        nivra_store::research_memory::FunnelCount::PassedHoldout,
        now,
    )?;
    Ok(registered(
        c,
        store,
        last_sealed,
        register_confirmed_swing_finalist(c, store, campaign, &holdout, Some(&report_bytes), now),
        now,
    ))
}

/// A kept confirmation passes only once its swing finalist is in the library.
/// A registration error fails the step with `swing_registration_failed`, which
/// the loop waits on and names as the night's blocker; the next step retries
/// the registration, which is idempotent.
fn registered(
    c: &Config,
    store: &Store,
    night: NaiveDate,
    registration: Result<bool>,
    now: i64,
) -> &'static str {
    match registration {
        Ok(added) => {
            if added
                && let Err(error) = store.funnel_count(
                    night,
                    nivra_store::research_memory::FunnelCount::Registration,
                    now,
                )
            {
                crate::runtime::diagnostics::note(
                    &c.directory,
                    now,
                    "failure",
                    json!({"stage":"research_funnel","reason":error.0}),
                );
            }
            "holdout_passed"
        }
        Err(error) => {
            crate::runtime::diagnostics::note(
                &c.directory,
                now,
                "failure",
                json!({"stage":"swing_finalist_register","reason":crate::runtime::harness::failure_reason(error.as_ref())}),
            );
            "swing_registration_failed"
        }
    }
}

/// Auto-register a confirmed daily `archive_bars_luau_v1` finalist into the
/// `cash_swing` strategy library so `cash_swing` can execute it directly
/// without manual `quote_replay` translation. `true` when this call added it.
fn register_confirmed_swing_finalist(
    c: &Config,
    store: &Store,
    campaign: &Campaign,
    holdout: &Holdout,
    report_bytes: Option<&[u8]>,
    now: i64,
) -> Result<bool> {
    let finalist = store
        .experiment(holdout.finalist)?
        .ok_or("research_finalist_unavailable")?;
    let manifest: BarManifest = serde_json::from_slice(&store.object(&finalist.manifest_blob)?)?;
    if manifest.window.unit != nivra_store::market_archive::BarUnit::Day {
        return Ok(false);
    }
    let source = store.object(&finalist.source_blob)?;
    let params: Value = serde_json::from_slice(&store.object(&finalist.params_blob)?)?;
    let owned_report;
    let report_slice: &[u8] = if let Some(bytes) = report_bytes {
        bytes
    } else if let Some(blob) = holdout.evidence.as_deref() {
        owned_report = store.object(blob)?;
        &owned_report
    } else {
        owned_report = serde_json::to_vec(&json!({
            "campaign": campaign.name,
            "experiment_id": finalist.id,
            "verdict": "keep",
        }))?;
        &owned_report
    };
    // The holdout's worst drawdown is the baseline the version's later
    // sessions are judged against; the finalist's own score stands in when
    // the confirmation reported none.
    let holdout_max_drawdown_bps = serde_json::from_slice::<Value>(report_slice)
        .ok()
        .and_then(|report| report["score"]["max_drawdown_bps"].as_i64())
        .or(finalist.score.as_ref().map(|s| s.max_drawdown_bps));
    let summary = json!({
        "campaign": campaign.name,
        "experiment_id": finalist.id,
        "net_pnl": finalist.score.as_ref().map(|s| s.net_pnl),
        "holdout_max_drawdown_bps": holdout_max_drawdown_bps,
        "anchor_date": manifest.window.from,
    });
    let root = crate::runtime::strategy_library::root(c)?;
    let library = crate::runtime::strategy_library::Library::at(root);
    let (_, status) = library.register_swing(
        &source,
        &params,
        manifest.window.from,
        report_slice,
        summary,
        crate::runtime::strategy_library::Author {
            lane: "autoresearch".into(),
            model: None,
            model_revision: None,
            turn_id: None,
            session: Some(ist_date(now)),
        },
        now,
    )?;
    Ok(status != crate::runtime::strategy_library::RegistrationStatus::AlreadyRegistered)
}

/// Whether an opened confirmation may run again: one over the campaign's own
/// selection window on a research history release pinned by its checksum,
/// whose bars cannot change between two reads.
fn rerunnable(
    store: &Store,
    campaign: &Campaign,
    holdout: &Holdout,
    selection_holdout: bool,
) -> Result<bool> {
    if !selection_holdout
        || holdout.from != campaign.selection_from
        || holdout.to != campaign.development_to
    {
        return Ok(false);
    }
    let finalist = store
        .experiment(holdout.finalist)?
        .ok_or("research_finalist_unavailable")?;
    let manifest: BarManifest = serde_json::from_slice(&store.object(&finalist.manifest_blob)?)?;
    Ok(manifest
        .release
        .is_some_and(|release| release.manifest_sha256.is_some()))
}

/// Whether the finalist's own source has bars on `last`. A campaign on a
/// research history release confirms only from that release, so it waits
/// instead of opening its one confirmation on the live archive's coverage.
fn holdout_covered(
    c: &Config,
    store: &Store,
    holdout: &Holdout,
    last: NaiveDate,
    selection_holdout: bool,
) -> Result<bool> {
    let finalist = store
        .experiment(holdout.finalist)?
        .ok_or("research_finalist_unavailable")?;
    let manifest: BarManifest = serde_json::from_slice(&store.object(&finalist.manifest_blob)?)?;
    let Some(release) = manifest.release else {
        return super::cli::archive_covers(c, last);
    };
    let window = nivra_store::market_archive::BarWindow {
        from: if selection_holdout {
            holdout.from
        } else {
            last
        },
        to: if selection_holdout { holdout.to } else { last },
        ..manifest.window
    };
    let (_, snapshot) = jobs::read_snapshot(c, Some(&release), &window)?;
    if selection_holdout {
        Ok(!snapshot.dates.is_empty())
    } else {
        Ok(snapshot.dates == [last])
    }
}

/// Expected trading dates for the confirmation window. In `selection_window`
/// mode against a `research_history` release, the selection window can span
/// years outside the bundled live exchange calendar (for example Dec 2025 with
/// a 2026 calendar), so read dates from the finalist's pinned release snapshot
/// instead of calling `is_trading_day`.
fn holdout_dates(
    c: &Config,
    store: &Store,
    holdout: &Holdout,
    selection_holdout: bool,
) -> Result<Vec<NaiveDate>> {
    if selection_holdout {
        let finalist = store
            .experiment(holdout.finalist)?
            .ok_or("research_finalist_unavailable")?;
        let manifest: BarManifest =
            serde_json::from_slice(&store.object(&finalist.manifest_blob)?)?;
        if let Some(release) = manifest.release {
            let window = nivra_store::market_archive::BarWindow {
                from: holdout.from,
                to: holdout.to,
                ..manifest.window
            };
            let (_, snapshot) = jobs::read_snapshot(c, Some(&release), &window)?;
            return Ok(snapshot.dates);
        }
    }
    exchange_dates(c, holdout.from, holdout.to)
}

pub(super) fn exchange_dates(c: &Config, from: NaiveDate, to: NaiveDate) -> Result<Vec<NaiveDate>> {
    let mut expected = Vec::new();
    for date in from.iter_days().take_while(|day| *day <= to) {
        if c.is_trading_day(date)
            .map_err(|_| "qualification_calendar_unavailable")?
        {
            expected.push(date);
        }
    }
    Ok(expected)
}

fn confirm(
    c: &Config,
    cfg: &PlannerConfig,
    store: &Store,
    holdout: &Holdout,
    expected: Vec<NaiveDate>,
    stop: &dyn Fn() -> bool,
) -> Result<(&'static str, Value)> {
    let finalist = store
        .experiment(holdout.finalist)?
        .filter(|e| e.status == "scored")
        .ok_or("research_finalist_unavailable")?;
    let mut manifest: BarManifest =
        serde_json::from_slice(&store.object(&finalist.manifest_blob)?)?;
    let discovery_to = manifest.window.to;
    manifest.window.to = holdout.to;
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)
        .map_err(|_| "archive_connection_failed")?;
    let (snapshot, prefix) = nivra_store::market_archive::bar_snapshot_with_prefix(
        &mut db,
        manifest.release.as_ref(),
        &manifest.window,
        Some(discovery_to),
        jobs::SNAPSHOT_BUDGET,
    )
    .map_err(|_| "archive_bars_snapshot_unavailable")?;
    if prefix != manifest.snapshot {
        return Err("archive_bars_snapshot_changed".into());
    }
    let observed: Vec<_> = snapshot
        .dates
        .iter()
        .copied()
        .filter(|day| *day >= holdout.from)
        .collect();
    let selection_release_ok = cfg
        .autoresearch
        .as_ref()
        .is_some_and(|a| a.paper_holdout == PaperHoldoutMode::SelectionWindow)
        && manifest.release.is_some()
        && !observed.is_empty();
    if !selection_release_ok && observed != expected {
        return Err("research_holdout_coverage_incomplete".into());
    }
    manifest.splits.training_to_ms = ist_midnight_ms(holdout.from) - 1;
    manifest.splits.selection_from_ms = ist_midnight_ms(holdout.from);
    manifest.splits.selection_to_ms = ist_midnight_ms(
        holdout
            .to
            .succ_opt()
            .ok_or("research_holdout_window_invalid")?,
    ) - 1;
    let candidate = jobs::candidate_settings(cfg)?;
    let deadline = Instant::now()
        + Duration::from_millis(candidate.wall_millis.into()).min(Duration::from_secs(300));
    let mut run = |experiment: &Experiment| -> Result<qualification::Fold> {
        let params = serde_json::from_slice(&store.object(&experiment.params_blob)?)?;
        let mut request = harness::bar_request(
            archive,
            manifest.window.clone(),
            manifest.splits.clone(),
            manifest.capital,
            manifest.costs.clone(),
            params,
            &candidate,
        )
        .ok_or("candidate_archive_bars_invalid")?;
        request.sandbox = manifest.sandbox.clone();
        request.release = manifest.release.clone();
        request.qualification = Some(nivra_research::archive_bars::Qualification {
            snapshot: snapshot.clone(),
            fold_boundaries_ms: None,
            embargo_sessions: manifest.embargo_sessions,
        });
        let source = String::from_utf8(store.object(&experiment.source_blob)?)?;
        let report = nivra_research::archive_bars::run_stoppable(
            &request,
            &source,
            &harness::worker_program()?,
            &mut db,
            deadline.saturating_duration_since(Instant::now()),
            stop,
        )?;
        let mut body: Value = serde_json::from_slice(&report)?;
        if body["status"] == "unreproducible" {
            return Err("archive_bars_snapshot_changed".into());
        }
        Ok(serde_json::from_value(body["test"].take())
            .map_err(|_| "archive_bars_report_invalid")?)
    };
    let candidate = [run(&finalist)?];
    let baseline = if let Some(id) = finalist.parent_id {
        let parent = store
            .experiment(id)?
            .filter(|e| e.manifest_blob == finalist.manifest_blob && e.status == "scored")
            .ok_or("research_parent_unavailable")?;
        Some([run(&parent)?])
    } else {
        None
    };
    let score = qualification::pooled(&candidate)?;
    let comparison = qualification::paired(
        &candidate,
        baseline.as_ref().map(|folds| &folds[..]),
        manifest.capital,
    )?;
    let decision = qualification::verdict(&score, comparison.as_ref(), manifest.max_drawdown_bps);
    Ok((
        decision.verdict.as_str(),
        json!({"score":score,"comparison":comparison,"reason":decision.reason,
        "bar_snapshot_sha256":snapshot.ordered_sha256, "scored_dates":observed.len()}),
    ))
}
