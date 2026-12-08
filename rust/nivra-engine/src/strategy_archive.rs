//! Offline adapters. All source books and journals remain read-only.
use nivra_core::{
    execution::Scanner,
    historical::{Event, EventKind, Manifest},
    strategy::{FeatureSnapshot, extract_features_with_lookback},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_EXECUTION_TAPE_BYTES: usize = 32 * 1024 * 1024;

fn rejected() -> String {
    "strategy_source_rejected".into()
}

/// One `avg_daily_volumes` entry of a tape manifest: the mean daily volume of
/// prepared sessions, mirroring the live history preparation that feeds
/// `rel_volume_tod`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AverageDailyVolume {
    pub average: f64,
    pub sessions: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PaperManifest {
    #[serde(default)]
    paper_costs: Option<nivra_core::finance::CostStack>,
    #[serde(default)]
    avg_daily_volumes: Option<BTreeMap<String, AverageDailyVolume>>,
    schema: u32,
    session: chrono::NaiveDate,
    previous_session: chrono::NaiveDate,
    capital: nivra_core::finance::Amount,
    universe: Vec<nivra_core::execution::Instrument>,
    /// Absent for a tape streamed from the market archive: its digest is
    /// known only after the last event, and the replay reports it.
    #[serde(default)]
    events_sha256: Option<String>,
    #[serde(rename = "synthetic")]
    _synthetic: bool,
    max_observation_gap_ms: i64,
    /// The paper config's `execution` section when the tape was recorded: the
    /// session phase boundaries the controller traded. Absent on tapes written
    /// before it was captured.
    #[serde(default)]
    execution: Option<nivra_core::execution::ExecutionSettings>,
    provenance: Value,
}

/// Accept each producer's actual contract; paper captures have no historical
/// engine/calendar bindings and must never acquire invented ones during import.
pub type ArchiveIdentity = (
    chrono::NaiveDate,
    chrono::NaiveDate,
    Vec<nivra_core::execution::Instrument>,
);
/// What a manifest binds before any event is read: the tape's first and last
/// dates, its universe and, unless the tape is streamed, its events digest.
pub struct TapeIdentity {
    pub first_day: chrono::NaiveDate,
    pub last_day: chrono::NaiveDate,
    pub universe: Vec<nivra_core::execution::Instrument>,
    pub events_sha256: Option<String>,
}

/// An in-memory tape: the manifest must pin the digest of exactly these bytes.
pub fn archive_identity(manifest: &[u8], events: &[u8]) -> Result<ArchiveIdentity, String> {
    let identity = manifest_identity(manifest)?;
    if identity.events_sha256.as_deref() != Some(nivra_core::replay::digest(events).as_str()) {
        return Err("strategy_archive_binding_mismatch".into());
    }
    Ok((identity.first_day, identity.last_day, identity.universe))
}

pub fn manifest_identity(manifest: &[u8]) -> Result<TapeIdentity, String> {
    let value: Value = serde_json::from_slice(manifest).map_err(|_| rejected())?;
    if value.get("schema").is_some() {
        let paper: PaperManifest = serde_json::from_value(value).map_err(|_| rejected())?;
        if paper.schema != 1
            || paper
                .paper_costs
                .as_ref()
                .is_some_and(|costs| costs.validate().is_err())
            || paper.previous_session >= paper.session
            || paper.capital <= nivra_core::finance::Amount::ZERO
            || paper.max_observation_gap_ms <= 0
            || paper
                .execution
                .as_ref()
                .is_some_and(|execution| execution.validate().is_err())
            || paper.universe.is_empty()
            || paper.universe.len() > 10_000
            || !paper.provenance.is_object()
        {
            return Err(rejected());
        }
        if paper
            .provenance
            .get("legacy_quote_purpose_unknown")
            .is_some_and(|count| count.as_u64() != Some(0))
        {
            return Err("strategy_archive_screening_purpose_unknown".into());
        }
        let mut keys = BTreeSet::new();
        for instrument in &paper.universe {
            if instrument.key.is_empty()
                || instrument.key.len() > 128
                || instrument.symbol.is_empty()
                || instrument.symbol.len() > 64
                || instrument.series != "EQ"
                || !keys.insert(&instrument.key)
                || nivra_core::finance::CashOrderGrid::new(1, instrument.tick).is_err()
            {
                return Err(rejected());
            }
        }
        if paper.avg_daily_volumes.as_ref().is_some_and(|volumes| {
            volumes.iter().any(|(key, v)| {
                !keys.contains(key) || !v.average.is_finite() || v.average <= 0.0 || v.sessions == 0
            })
        }) {
            return Err(rejected());
        }
        Ok(TapeIdentity {
            first_day: paper.previous_session,
            last_day: paper.session,
            universe: paper.universe,
            events_sha256: paper.events_sha256,
        })
    } else {
        let historical: Manifest = serde_json::from_value(value).map_err(|_| rejected())?;
        if historical.bindings.engine != nivra_core::replay::engine_fingerprint() {
            return Err("strategy_archive_binding_mismatch".into());
        }
        nivra_core::historical::Runner::new(historical.clone()).map_err(|_| rejected())?;
        Ok(TapeIdentity {
            first_day: historical.warmup_start,
            last_day: historical.session,
            events_sha256: Some(historical.bindings.data),
            universe: historical.universe,
        })
    }
}

pub fn load_daily_volume_baselines(scanner: &mut Scanner, manifest: &[u8]) -> Result<(), String> {
    #[derive(Deserialize)]
    struct Baselines {
        #[serde(default)]
        avg_daily_volumes: BTreeMap<String, AverageDailyVolume>,
    }
    let baselines: Baselines = serde_json::from_slice(manifest).map_err(|_| rejected())?;
    for (key, volume) in baselines.avg_daily_volumes {
        let sample = scanner.samples.entry(key).or_default();
        sample.avg_daily_volume = Some(volume.average);
        sample.avg_daily_volume_sessions = Some(volume.sessions);
    }
    Ok(())
}

/// Validate the exact manifest/events binding without exporting features.
/// This is the same `archive_identity` check used by every archive consumer.
pub fn validate_archive(manifest: &[u8], events: &[u8]) -> Result<(), String> {
    archive_identity(manifest, events).map(|_| ())
}

/// Rebuild the feature cache from the existing paper-replay export format.
/// Execution/protection observations cannot masquerade as screening observations.
/// This evaluates rankings, never simulates orders or claims executable returns.
pub fn export_features(
    manifest: &[u8],
    events: &[u8],
    max_age_ms: i64,
) -> Result<Vec<FeatureSnapshot>, String> {
    export_features_with_lookback(manifest, events, max_age_ms, 20)
}
pub fn export_features_with_lookback(
    manifest: &[u8],
    events: &[u8],
    max_age_ms: i64,
    lookback_samples: usize,
) -> Result<Vec<FeatureSnapshot>, String> {
    export_features_configured(
        manifest,
        events,
        max_age_ms,
        lookback_samples,
        &ArchiveConfig::default(),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArchiveConfig {
    pub max_archive_bytes: u64,
    pub max_observations: usize,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}
impl Default for ArchiveConfig {
    fn default() -> Self {
        Self {
            max_archive_bytes: 32 * 1024 * 1024,
            max_observations: 100_000,
            from_ms: None,
            to_ms: None,
        }
    }
}
impl ArchiveConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=128 * 1024 * 1024).contains(&self.max_archive_bytes)
            || !(1..=1_000_000).contains(&self.max_observations)
            || self
                .from_ms
                .zip(self.to_ms)
                .is_some_and(|(from, to)| from > to)
        {
            return Err("strategy_archive_config_invalid".into());
        }
        Ok(())
    }
}
pub fn export_features_configured(
    manifest: &[u8],
    events: &[u8],
    max_age_ms: i64,
    lookback_samples: usize,
    config: &ArchiveConfig,
) -> Result<Vec<FeatureSnapshot>, String> {
    config.validate()?;
    if manifest.len() > nivra_core::replay::MAX_MANIFEST
        || events.len() as u64 > config.max_archive_bytes
        || !(1..=300_000).contains(&max_age_ms)
        || !(1..=20).contains(&lookback_samples)
    {
        return Err(rejected());
    }
    let (first_date, last_date, universe) = archive_identity(manifest, events)?;
    let instruments: std::collections::BTreeMap<_, _> = universe
        .iter()
        .map(|instrument| (instrument.key.as_str(), instrument))
        .collect();
    let mut scanner = Scanner::default();
    load_daily_volume_baselines(&mut scanner, manifest)?;
    let mut last = None;
    let mut snapshots = Vec::new();
    let mut count = 0usize;
    for raw in events.split(|b| *b == b'\n').filter(|row| !row.is_empty()) {
        if raw.len() > 128 * 1024 {
            return Err(rejected());
        }
        let event: Event = serde_json::from_slice(raw).map_err(|_| rejected())?;
        let date = nivra_core::time::ist_date_opt(event.at).ok_or_else(rejected)?;
        if last.is_some_and(|at| event.at <= at)
            || event.available_at > event.at
            || event.observations.len() > 200
            || date < first_date
            || date > last_date
        {
            return Err("strategy_archive_chronology".into());
        }
        last = Some(event.at);
        let mut keys = BTreeSet::new();
        for observation in &event.observations {
            count += 1;
            if count > config.max_observations
                || !keys.insert(&observation.key)
                || observation.quote.receipt > event.available_at
                || observation.quote.source > observation.quote.receipt
            {
                return Err(rejected());
            }
            let instrument = instruments
                .get(observation.key.as_str())
                .ok_or_else(rejected)?;
            let grid = nivra_core::finance::CashOrderGrid::new(1, instrument.tick)
                .map_err(|_| rejected())?;
            if observation.quote.bid > observation.quote.ask
                || grid.validate(1, observation.quote.bid).is_err()
                || grid.validate(1, observation.quote.ask).is_err()
            {
                return Err("strategy_archive_quote_invalid".into());
            }
            if matches!(event.kind, EventKind::Screen) {
                scanner
                    .observe_fields(
                        event.at,
                        instrument,
                        &observation.quote,
                        &observation.fields(),
                    )
                    .map_err(|_| rejected())?;
            }
        }
        // Validate the entire source and warm the cache before the requested
        // window. Windowing never bypasses late corruption or hash checks.
        if matches!(event.kind, EventKind::Screen)
            && config.from_ms.is_none_or(|from| event.at >= from)
            && config.to_ms.is_none_or(|to| event.at <= to)
        {
            if snapshots.len() >= 10_000 {
                return Err(rejected());
            }
            snapshots.push(extract_features_with_lookback(
                &scanner,
                event.at,
                max_age_ms,
                max_age_ms,
                lookback_samples,
            )?);
        }
    }
    if snapshots.is_empty() {
        return Err("strategy_no_screening_evidence".into());
    }
    Ok(snapshots)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn archive_preserves_receipts_and_sources_are_read_only() {
        let example = nivra_core::replay::example();
        let mut manifest = example["manifest"].clone();
        let events = example["events"].as_str().unwrap().as_bytes();
        let snapshots =
            export_features(&serde_json::to_vec(&manifest).unwrap(), events, 2000).unwrap();
        assert_eq!(snapshots.len(), 16);
        assert!(
            snapshots.last().unwrap().rows[0]
                .features
                .contains_key(&nivra_core::strategy::Feature::Price)
        );
        let session: chrono::NaiveDate =
            serde_json::from_value(manifest["session"].clone()).unwrap();
        let mut paper = json!({
            "schema":1,"session":session,"previous_session":session.pred_opt().unwrap(),
            "capital":"5000","universe":manifest["universe"],
            "events_sha256":nivra_core::replay::digest(events),"synthetic":true,
            "max_observation_gap_ms":60000,
            "provenance":{"legacy_quote_purpose_unknown":0}
        });
        let paper_snapshots =
            export_features(&serde_json::to_vec(&paper).unwrap(), events, 2000).unwrap();
        assert_eq!(
            serde_json::to_value(&snapshots).unwrap(),
            serde_json::to_value(&paper_snapshots).unwrap()
        );
        let mut window = ArchiveConfig {
            max_archive_bytes: 128 * 1024 * 1024,
            max_observations: 1_000_000,
            from_ms: Some(snapshots[5].observed_ms),
            to_ms: Some(snapshots[7].observed_ms),
        };
        let windowed = export_features_configured(
            &serde_json::to_vec(&paper).unwrap(),
            events,
            2000,
            20,
            &window,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&windowed).unwrap(),
            serde_json::to_value(&snapshots[5..8]).unwrap()
        );
        // Even a three-tick output validates/counts all source observations.
        window.max_observations = 8;
        assert!(
            export_features_configured(
                &serde_json::to_vec(&paper).unwrap(),
                events,
                2000,
                20,
                &window
            )
            .is_err()
        );
        window.max_archive_bytes = 129 * 1024 * 1024;
        assert!(window.validate().is_err());
        paper["events_sha256"] = json!("0".repeat(64));
        assert_eq!(
            export_features(&serde_json::to_vec(&paper).unwrap(), events, 2000).unwrap_err(),
            "strategy_archive_binding_mismatch"
        );
        paper["events_sha256"] = json!(nivra_core::replay::digest(events));
        paper["provenance"]["legacy_quote_purpose_unknown"] = json!(1);
        assert_eq!(
            export_features(&serde_json::to_vec(&paper).unwrap(), events, 2000).unwrap_err(),
            "strategy_archive_screening_purpose_unknown"
        );
        let mut rows: Vec<Value> = std::str::from_utf8(events)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let at = rows[0]["at"].as_i64().unwrap();
        rows[0]["observations"][0]["quote"]["receipt"] = json!(at + 1);
        let future = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        manifest["bindings"]["data"] = json!(nivra_core::replay::digest(future.as_bytes()));
        assert!(
            export_features(
                &serde_json::to_vec(&manifest).unwrap(),
                future.as_bytes(),
                2000
            )
            .is_err()
        );
    }
}
