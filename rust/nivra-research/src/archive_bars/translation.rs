//! Translation probes only expose the bar fields available in an action
//! observation. Compare with the original executable on the same clock.
use super::{simulation::strategy_batch, *};
use nivra_store::market_archive::BarUnit;

#[derive(Clone, Debug)]
pub struct Probe {
    pub bar_closed_at_ms: i64,
    pub prices_paise: BTreeMap<String, i64>,
    pub decisions: BTreeMap<String, bool>,
}

/// Quote observations supply a prospect's last price. Open, high, low and
/// bar volume have no equivalent in this adapter, so the projected run
/// cannot read their values. Order sizes are evaluated by the action ABI.
/// `worker` is a binary that serves `bar-worker`.
pub fn translation_probes(
    request: &Request,
    source: &str,
    worker: &Path,
    db: &mut ArchiveClient,
    budget: Duration,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<Probe>> {
    if !request.valid()
        || request.window.unit != BarUnit::Minute
        || budget.is_zero()
        || budget > Duration::from_secs(300)
    {
        return Err("translation_parity_unavailable".into());
    }
    let qualification = &request
        .qualification
        .as_ref()
        .ok_or("translation_snapshot_missing")?;
    let deadline = Instant::now() + budget;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let start = || {
        BarWorkerProcess::start(
            worker,
            source,
            &request.params,
            &request.sandbox,
            remaining(),
        )
        .map_err(|_| "translation_strategy_start_failed")
    };
    let mut original = start()?;
    let mut projected = start()?;
    let embargoed = qualification.embargoed_dates(&request.splits);
    let mut snapshot = BarSnapshotBuilder::default();
    let mut probes = Vec::new();
    let release = request.release.as_ref();
    market_archive::read_source_batches(db, release, &request.window, budget, |at, keys, bars| {
        if stop() {
            return Err("decision_preempted".into());
        }
        if remaining().is_zero() {
            return Err("translation_wall_budget".into());
        }
        let Some(split) = request.split(at) else {
            return Ok(());
        };
        snapshot.push(at, keys, bars);
        if embargoed.contains(&nivra_core::time::ist_date(at)) {
            return Ok(());
        }
        let admitted = request.admitted(keys, bars);
        let bars = admitted.as_ref();
        if bars.is_empty() {
            return Ok(());
        }
        let call = |worker: &mut BarWorkerProcess, projected| {
            worker
                .on_bars(
                    &strategy_batch(at, split, bars, projected, None, None),
                    remaining(),
                )
                .map_err(|_| "translation_features_unavailable")
        };
        let actions = call(&mut original, false)?;
        if actions != call(&mut projected, true)? {
            return Err("translation_feature_parity_failed".into());
        }
        if split == Split::Test {
            if probes.len() >= 10_000 || bars.len() > 20 {
                return Err("translation_probe_limit".into());
            }
            probes.push(Probe {
                bar_closed_at_ms: at + 60_000,
                prices_paise: bars
                    .iter()
                    .map(|b| (keys[b.instrument].clone(), b.close))
                    .collect(),
                decisions: actions
                    .into_iter()
                    .map(|(row, units)| (keys[bars[row].instrument].clone(), units != 0))
                    .collect(),
            });
        }
        Ok(())
    })?;
    original
        .finish()
        .map_err(|_| "translation_strategy_exit_failed")?;
    projected
        .finish()
        .map_err(|_| "translation_strategy_exit_failed")?;
    if snapshot.finish() != qualification.snapshot {
        return Err("archive_bars_snapshot_changed".into());
    }
    Ok(probes)
}
