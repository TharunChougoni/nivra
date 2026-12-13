use super::*;
use chrono::{Datelike, Months};
use nivra_core::autoresearch::{Verdict, qualification};
use nivra_core::finance::{Amount, CostStack};
use nivra_research::archive_bars;
use nivra_store::market_archive::{BarSnapshot, BarUnit, BarWindow, ReleaseRef, research_history};
use nivra_store::research_jobs::BacktestWindows;
use nivra_store::research_memory::{Campaign, NewCampaign, Outcome};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Every bar experiment of a campaign is scored on exactly these inputs.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BarManifest {
    pub protocol: u32,
    pub abi: String,
    pub window: BarWindow,
    pub splits: BacktestWindows,
    pub fold_boundaries_ms: [i64; 2],
    pub embargo_sessions: u32,
    pub snapshot: Option<BarSnapshot>,
    /// The research history release every series of the campaign reads,
    /// pinned by its manifest once the campaign is frozen. Absent reads the
    /// live archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseRef>,
    pub runner_sha256: Option<String>,
    pub max_drawdown_bps: i64,
    pub capital: Amount,
    pub costs: CostStack,
    pub comparator: String,
    pub sandbox: nivra_luau::SandboxConfig,
}

/// The last calendar day of the last complete month on or before `to`.
pub(in crate::runtime::autoresearch) fn complete_month_end(to: NaiveDate) -> Option<NaiveDate> {
    to.succ_opt()?.with_day(1)?.pred_opt()
}

/// The bar manifest a campaign ending on `to` freezes.
pub(crate) fn campaign_manifest(
    c: &Config,
    cfg: &PlannerConfig,
    settings: &AutoresearchSettings,
    to: NaiveDate,
) -> Result<BarManifest> {
    let campaign = &settings.campaign;
    let month_end = complete_month_end(to).ok_or("autoresearch_campaign_invalid")?;
    let end = month_end
        .succ_opt()
        .ok_or("autoresearch_campaign_invalid")?;
    let month_before = |months| {
        end.checked_sub_months(Months::new(months))
            .ok_or("autoresearch_campaign_invalid")
    };
    // The selection window is scored as three folds of whole months.
    let from = month_before(campaign.development_months)?;
    let selection_from = month_before(campaign.selection_months)?;
    let fold = |third: u32| {
        let months = campaign.selection_months.saturating_mul(third) / 3;
        selection_from
            .checked_add_months(Months::new(months))
            .map(ist_midnight_ms)
            .ok_or("autoresearch_campaign_invalid")
    };
    let candidate = candidate_settings(cfg)?;
    // A daily-bar finalist registers into the swing sleeve, so the campaign
    // is scored on the capital that sleeve trades; minute bars are intraday.
    let capital = match campaign.unit {
        BarUnit::Day => c.sleeves.cash_swing.capital,
        BarUnit::Minute => c.sleeves.cash_intraday.capital,
    };
    if capital <= Amount::ZERO {
        return Err("cash_sleeve_capital_required".into());
    }
    Ok(BarManifest {
        protocol: nivra_core::autoresearch::PROTOCOL_VERSION,
        abi: nivra_research::archive_bars::ABI.into(),
        window: BarWindow {
            unit: campaign.unit,
            from,
            to: end.pred_opt().ok_or("autoresearch_campaign_invalid")?,
            instruments: campaign.instruments.clone().map(|mut keys| {
                keys.sort_unstable();
                keys.dedup();
                keys
            }),
            price_basis: Default::default(),
        },
        splits: BacktestWindows {
            training_from_ms: ist_midnight_ms(from),
            training_to_ms: ist_midnight_ms(selection_from) - 1,
            selection_from_ms: ist_midnight_ms(selection_from),
            selection_to_ms: ist_midnight_ms(end) - 1,
        },
        fold_boundaries_ms: [fold(1)?, fold(2)?],
        snapshot: None,
        release: campaign.research_history.clone(),
        runner_sha256: None,
        embargo_sessions: campaign.embargo_sessions,
        max_drawdown_bps: rule(cfg, settings, Stage::Bars).max_drawdown_bps,
        capital,
        costs: c.paper_costs.clone().ok_or("paper_costs_required")?,
        comparator: "cash".into(),
        sandbox: candidate.sandbox,
    })
}

/// Stamp a campaign manifest with the bar evaluator and the archive snapshot
/// it is scored on, and return its canonical bytes. A later submission that
/// stamps the same snapshot under the same evaluator gets the same bytes, so
/// a release that leaves the evaluator alone keeps the campaign's scores.
pub(crate) fn stamp(manifest: &mut BarManifest, snapshot: BarSnapshot) -> Result<Vec<u8>> {
    manifest.snapshot = Some(snapshot);
    manifest.runner_sha256 = Some(archive_bars::evaluator_sha256());
    canonical(&serde_json::to_value(&*manifest)?)
}

/// The named campaign, created and frozen on first use.
pub(in crate::runtime::autoresearch) fn ensure_campaign(
    store: &mut Store,
    c: &Config,
    cfg: &PlannerConfig,
    settings: &AutoresearchSettings,
    to: NaiveDate,
    now: i64,
) -> Result<Campaign> {
    let mut manifest = campaign_manifest(c, cfg, settings, to)?;
    if store.holdout_overlaps(manifest.window.from, manifest.window.to)? {
        return Err("research_holdout_sealed".into());
    }
    let (release, snapshot) = read_snapshot(c, manifest.release.as_ref(), &manifest.window)?;
    manifest.release = release;
    let bytes = stamp(&mut manifest, snapshot)?;
    if let Some(gap) = coverage(
        c,
        &manifest,
        manifest.snapshot.as_ref().expect("frozen snapshot"),
    )? {
        return Err(Box::new(gap));
    }
    Ok(store.ensure_campaign(&NewCampaign {
        name: &settings.campaign.name,
        segment: super::super::SEGMENT,
        manifest: &bytes,
        development_from: manifest.window.from,
        development_to: manifest.window.to,
        selection_from: ist_date(manifest.splits.selection_from_ms),
        trial_cap: settings.campaign.trial_cap,
        now,
    })?)
}

#[derive(Deserialize)]
struct BarReport {
    bar_snapshot: BarSnapshot,
    test: qualification::Fold,
    folds: Vec<qualification::Fold>,
}

impl BarReport {
    fn read(bytes: &[u8]) -> Result<(BarSnapshot, Vec<qualification::Fold>)> {
        let report: Self =
            serde_json::from_slice(bytes).map_err(|_| "archive_bars_report_invalid")?;
        let mut folds = vec![report.test];
        folds.extend(report.folds);
        if folds.len() != 3 {
            return Err("archive_bars_report_invalid".into());
        }
        Ok((report.bar_snapshot, folds))
    }
}

fn bar_outcome(store: &mut Store, experiment: &Experiment, report: &[u8]) -> Result<Outcome> {
    let invalid = |reason: &str| Outcome::Invalid {
        reason: reason.into(),
    };
    let mut body: Value = serde_json::from_slice(report)?;
    if body["status"] == "unreproducible" {
        return Ok(invalid("archive_bars_snapshot_changed"));
    }
    let Ok((snapshot, folds)) = BarReport::read(report) else {
        return Ok(invalid("archive_bars_report_invalid"));
    };
    let manifest: BarManifest = serde_json::from_slice(&store.object(&experiment.manifest_blob)?)?;
    if manifest.snapshot.as_ref() != Some(&snapshot) {
        return Ok(invalid("archive_bars_snapshot_changed"));
    }
    let score = qualification::pooled(&folds)?;
    let cash = qualification::paired(&folds, None, manifest.capital)?;
    let mut decision = qualification::verdict(&score, cash.as_ref(), manifest.max_drawdown_bps);
    body["qualification"] = json!({"cash":cash,"parent":null,"incumbent":null,
        "cash_initial_equity":manifest.capital,
        "universe_limitation":universe_limitation(manifest.release.as_ref())});
    let idea = store
        .idea(experiment.idea_id)?
        .ok_or("research_idea_unknown")?;
    let incumbent = store
        .cells(experiment.campaign_id)?
        .into_iter()
        .find(|cell| cell.family == idea.family && cell.regime == idea.regime.as_str())
        .map(|cell| cell.incumbent_experiment_id);
    for (role, id) in [("parent", experiment.parent_id), ("incumbent", incumbent)] {
        let Some(id) = id else { continue };
        let other = store.experiment(id)?.filter(|other| {
            other.stage == Stage::Bars
                && other.status == "scored"
                && other.manifest_blob == experiment.manifest_blob
        });
        let comparison = if let Some(blob) = other.and_then(|other| other.report_blob) {
            let (_, baseline) = BarReport::read(&store.object(&blob)?)?;
            qualification::paired(&folds, Some(&baseline), manifest.capital)?
        } else {
            None
        };
        let paired = qualification::verdict(&score, comparison.as_ref(), manifest.max_drawdown_bps);
        if decision.verdict == Verdict::Keep {
            decision = paired;
        }
        body["qualification"][role] = json!({"experiment_id":id,"comparison":comparison});
    }
    let trial_count = store.trials(experiment.campaign_id)?;
    let moments = qualification::daily_moments(&folds, manifest.capital);
    let mut sharpes: Vec<_> = moments.iter().map(|m| m.sharpe).collect();
    // Each other report is read once; its Sharpe is cached on its score.
    for other in store.bar_sharpes(
        experiment.campaign_id,
        &experiment.manifest_blob,
        experiment.id,
    )? {
        let sharpe = match (other.sharpe, other.report_blob) {
            (Some(cached), _) => cached,
            (None, None) => continue,
            (None, Some(blob)) => {
                let (_, baseline) = BarReport::read(&store.object(&blob)?)?;
                let sharpe =
                    qualification::daily_moments(&baseline, manifest.capital).map(|m| m.sharpe);
                store.cache_sharpe(other.experiment_id, sharpe)?;
                sharpe
            }
        };
        sharpes.extend(sharpe);
    }
    body["qualification"]["deflated_sharpe"] = json!(qualification::deflated_sharpe(
        moments,
        &sharpes,
        trial_count,
        sharpes.len() != trial_count as usize
    ));
    Ok(Outcome::Scored {
        report_blob: store.put_object(&canonical(&body)?)?,
        score,
        decision,
    })
}

fn universe_limitation(release: Option<&ReleaseRef>) -> String {
    match release {
        Some(release) => format!(
            "research history release {} {}: listed and delisted companies with stated splits and bonuses; dividends, rights and demergers unadjusted",
            release.name,
            release.manifest_sha256.as_deref().unwrap_or("unpinned")
        ),
        None => "archived cash keys; historical membership and adjustments unverified".into(),
    }
}

/// Why the archive cannot yet carry the campaign's calendar window. A
/// special session is a real session, so it is accepted when archived and not
/// required when absent; a vendor gap on a Sunday must not stall the loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CoverageGap {
    pub expected_months: usize,
    pub months: usize,
    pub missing: Vec<NaiveDate>,
    pub extra: Vec<NaiveDate>,
}

impl CoverageGap {
    pub(in crate::runtime::autoresearch) fn code(&self) -> &'static str {
        if self.months != self.expected_months {
            "archive_bars_months_incomplete"
        } else {
            "archive_bars_calendar_mismatch"
        }
    }

    pub(in crate::runtime::autoresearch) fn detail(&self) -> Value {
        json!({"expected_months":self.expected_months,"months":self.months,
            "missing":self.missing,"extra":self.extra})
    }
}

impl std::fmt::Display for CoverageGap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CoverageGap {}

/// Compare the archive's daily-bar dates with the calendar the campaign froze.
/// `None` means the window is complete; `Some` names the days that differ so a
/// waiting loop reports them by date instead of a bare boolean.
pub(crate) fn coverage(
    c: &Config,
    manifest: &BarManifest,
    snapshot: &BarSnapshot,
) -> Result<Option<CoverageGap>> {
    let month_index = |day: NaiveDate| day.year() * 12 + day.month0() as i32;
    let expected_months =
        (month_index(manifest.window.to) - month_index(manifest.window.from) + 1).max(0) as usize;
    let months: std::collections::BTreeSet<_> = snapshot
        .dates
        .iter()
        .map(|day| (day.year(), day.month()))
        .collect();
    let calendar_from = manifest.window.from.max(
        c.calendar_coverage_at(manifest.window.to)?
            .covered_from
            .parse::<NaiveDate>()?,
    );
    let calendar = c.calendar_at(manifest.window.to)?;
    let special = |day: NaiveDate| {
        nivra_core::time::ExchangeDate::parse(&day.to_string())
            .map(|day| calendar.special(day))
            .unwrap_or(false)
    };
    let expected =
        super::super::qualification::exchange_dates(c, calendar_from, manifest.window.to)?;
    let required: std::collections::BTreeSet<_> =
        expected.into_iter().filter(|day| !special(*day)).collect();
    let observed: std::collections::BTreeSet<_> = snapshot
        .dates
        .iter()
        .copied()
        .filter(|day| *day >= calendar_from)
        .collect();
    let missing: Vec<_> = required.difference(&observed).copied().collect();
    let extra: Vec<_> = observed
        .difference(&required)
        .copied()
        .filter(|day| !special(*day))
        .collect();
    if months.len() == expected_months && missing.is_empty() && extra.is_empty() {
        return Ok(None);
    }
    Ok(Some(CoverageGap {
        expected_months,
        months: months.len(),
        missing,
        extra,
    }))
}

/// How long one snapshot read of a campaign window may take.
pub(crate) const SNAPSHOT_BUDGET: Duration = Duration::from_secs(20);

/// The snapshot a new bar submission scores against. A research history
/// release pinned by its checksum cannot change, so only its metadata is
/// checked and the campaign's frozen snapshot reused; the run still verifies
/// every bar it reads against that snapshot. The live archive is read again.
pub(in crate::runtime::autoresearch) fn current_snapshot(
    c: &Config,
    manifest: &BarManifest,
) -> Result<BarSnapshot> {
    let pinned = manifest
        .release
        .as_ref()
        .filter(|release| release.manifest_sha256.is_some());
    let (Some(release), Some(snapshot)) = (pinned, &manifest.snapshot) else {
        return Ok(read_snapshot(c, manifest.release.as_ref(), &manifest.window)?.1);
    };
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)
        .map_err(|_| "archive_connection_failed")?;
    market_archive::resolve_release(&mut db, release).map_err(|error| match error.to_string() {
        code if code.starts_with("research_history_") => code,
        _ => "archive_bars_snapshot_unavailable".into(),
    })?;
    Ok(snapshot.clone())
}

/// The window's snapshot from its one source. A research history release
/// comes back pinned to the manifest the read used, so a campaign that named
/// only the dataset freezes the release that was active.
pub(crate) fn read_snapshot(
    c: &Config,
    release: Option<&ReleaseRef>,
    window: &BarWindow,
) -> Result<(Option<ReleaseRef>, BarSnapshot)> {
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)
        .map_err(|_| "archive_connection_failed")?;
    let Some(release) = release else {
        let snapshot = market_archive::bar_snapshot(&mut db, window, SNAPSHOT_BUDGET)
            .map_err(|_| "archive_bars_snapshot_unavailable")?;
        return Ok((None, snapshot));
    };
    let (info, snapshot) =
        research_history::daily_snapshot(&mut db, release, window, SNAPSHOT_BUDGET).map_err(
            |error| match error.to_string() {
                code if code.starts_with("research_history_") => code,
                _ => "archive_bars_snapshot_unavailable".into(),
            },
        )?;
    Ok((
        Some(ReleaseRef::pinned(info.name, info.manifest_sha256)),
        snapshot,
    ))
}

/// A bar experiment's frozen job: its source, the request every run of it
/// reads and the candidate limits it runs under.
fn bar_job(
    c: &Config,
    cfg: &PlannerConfig,
    store: &Store,
    experiment: &Experiment,
) -> Result<(Vec<u8>, archive_bars::Request, CandidateComputeSettings)> {
    let code = store.object(&experiment.source_blob)?;
    let params: Value = serde_json::from_slice(&store.object(&experiment.params_blob)?)?;
    let manifest: BarManifest = serde_json::from_slice(&store.object(&experiment.manifest_blob)?)?;
    if manifest.runner_sha256 != Some(archive_bars::evaluator_sha256()) {
        return Err("archive_bars_runner_changed".into());
    }
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let mut candidate = candidate_settings(cfg)?;
    candidate.sandbox = manifest.sandbox.clone();
    let mut request = harness::bar_request(
        archive,
        manifest.window,
        manifest.splits,
        manifest.capital,
        manifest.costs,
        params,
        &candidate,
    )
    .ok_or("candidate_archive_bars_invalid")?;
    request.release = manifest.release;
    request.qualification = Some(archive_bars::Qualification {
        snapshot: manifest
            .snapshot
            .ok_or("archive_bars_snapshot_unavailable")?,
        fold_boundaries_ms: Some(manifest.fold_boundaries_ms),
        embargo_sessions: manifest.embargo_sessions,
    });
    Ok((code, request, candidate))
}

/// Run a bar experiment's frozen job inside the call: the frozen request on
/// the same archive, with only the strategy in its isolated `bar-worker`.
/// The caller holds the compute slot. Returns how it ended and, for a scored
/// run, the report's yearly and worst-drawdown diagnostics.
pub(super) fn run_bar(
    c: &Config,
    cfg: &PlannerConfig,
    store: &mut Store,
    experiment: &Experiment,
    stop: &dyn Fn() -> bool,
) -> Result<(Outcome, Value)> {
    let (code, request, candidate) = bar_job(c, cfg, store, experiment)?;
    let source = String::from_utf8(code).map_err(|_| "research_source_unreadable")?;
    let worker = harness::worker_program()?;
    let archive = c.market_archive.as_ref().ok_or("archive_config_missing")?;
    let ended = |outcome| Ok((outcome, Value::Null));
    let Ok(mut db) = crate::runtime::market_archive::connect(archive) else {
        return ended(Outcome::Failed {
            reason: "archive_connection_failed".into(),
        });
    };
    let wall = match candidate.unit_wall_millis {
        0 => candidate.wall_millis,
        unit => candidate.wall_millis.min(unit),
    };
    let budget = Duration::from_millis(wall.into()).min(Duration::from_secs(600));
    let report =
        match archive_bars::run_stoppable(&request, &source, &worker, &mut db, budget, stop) {
            Ok(report) => report,
            Err(_) if stop() => {
                return ended(Outcome::Preempted {
                    reason: "decision_preempted".into(),
                });
            }
            Err(error) => {
                return ended(Outcome::Invalid {
                    reason: crate::runtime::harness::failure_reason(error.as_ref()),
                });
            }
        };
    let outcome = bar_outcome(store, experiment, &report)?;
    let diagnostics = match &outcome {
        Outcome::Scored { .. } => match archive_bars::report_diagnostics(&report) {
            Ok(found) => json!(found),
            Err(error) => json!({"diagnostics_error":error.to_string()}),
        },
        _ => Value::Null,
    };
    Ok((outcome, diagnostics))
}
