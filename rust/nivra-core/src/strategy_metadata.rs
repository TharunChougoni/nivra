//! Typed metadata for one registered strategy version: what it is, what it
//! may trade, when its signals execute, the versions its accepted evidence
//! bound, and where it may run.
//!
//! Rankers score prospects and never trade; bar strategies run on archived
//! bars in research; an executable version is an accepted `strategy_actions_luau_v1`
//! replay and is the only kind whose paper deployment places orders. The
//! metadata is a property of the version itself. Whether a version runs is
//! the control log's choice: eligibility here never says "runs now".
//!
//! The metadata is not part of any execution fingerprint. A registered entry
//! stores a copy, and every read re-derives the metadata from the version's
//! own report, so a rule change here re-validates existing entries without a
//! rebuild of the engine.
use crate::market::PaperMandate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// How far after the observation froze a signal may still execute. One
/// minute bounds the lookahead a replay models; the paper controller
/// executes a signal only while the quote it observed is still the
/// executable quote.
pub const MAX_DECISION_LATENCY_MS: i64 = 60_000;

/// What a version is. Permissions derive from the kind, never from config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategyKind {
    /// Scores scanner prospects. Ranks only; never buys, sells, sizes or exits.
    Ranker,
    /// Runs on archived bars. The paper controller has no bar feed, so a bar
    /// strategy never deploys past research.
    Bar,
    /// An accepted `strategy_actions_luau_v1` replay. The only kind whose paper
    /// deployment places orders.
    Executable,
}

impl StrategyKind {
    /// The modes the current contract authorizes for this kind. A version's
    /// recorded modes must be exactly these; nothing else grants a mode.
    pub fn modes(self) -> BTreeSet<DeploymentMode> {
        match self {
            Self::Ranker | Self::Executable => [
                DeploymentMode::Research,
                DeploymentMode::Shadow,
                DeploymentMode::Paper,
            ]
            .into_iter()
            .collect(),
            Self::Bar => [DeploymentMode::Research].into_iter().collect(),
        }
    }
}

/// Where a version may run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeploymentMode {
    /// Offline: sandbox runs, replays and diagnostics.
    Research,
    /// A forward window beside the paper book.
    Shadow,
    /// The paper book. For a ranker this is ranking only; a ranker never
    /// places orders. Only an executable version's `Paper` places orders.
    Paper,
}

/// When a strategy's signal must execute after the observation that produced
/// it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalHorizon {
    /// A signal executes on the receipt it observed, while that receipt is
    /// still the executable quote. This is what the paper controller runs.
    ObservedReceipt,
    /// A signal executes up to `decision_latency_ms` after the observation
    /// froze; a receipt that replaces the observed quote inside that window
    /// makes the action stale.
    DelayedReceipt { decision_latency_ms: i64 },
}

/// The recorded data a version's evidence read, by digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataVersion {
    pub manifest_sha256: String,
    pub events_sha256: String,
}

/// The versions a version's accepted report binds. Each field is validated
/// against the report's own evidence, never taken on the entry's word.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyVersions {
    /// The action contract the evidence was graded under, for example
    /// `strategy_actions_luau_v1`.
    pub abi: String,
    /// The tape the evidence read.
    pub data: DataVersion,
    /// The engine fingerprint that filled the evidence.
    pub engine: String,
    /// The frozen risk policy's digest; `None` is the legacy uncapped gate.
    pub risk: Option<String>,
    /// The fee schedule the evidence paid, by digest.
    pub fee: String,
}

/// What one registered version is and where it may run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyMetadata {
    pub kind: StrategyKind,
    /// What the version trades. `None` for a kind that cannot trade.
    pub mandate: Option<PaperMandate>,
    pub signal_horizon: SignalHorizon,
    pub versions: StrategyVersions,
    /// The deployment modes this version is eligible for; exactly what its
    /// kind authorizes.
    pub modes: BTreeSet<DeploymentMode>,
}

fn sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl StrategyMetadata {
    /// A metadata is valid only when every mode was granted by its kind, only
    /// a trading kind carries a mandate, a signal horizon is inside the
    /// action contract's bound, and every version names a SHA-256 digest.
    pub fn validate(&self) -> Result<(), &'static str> {
        let horizon_ok = match self.signal_horizon {
            SignalHorizon::ObservedReceipt => true,
            SignalHorizon::DelayedReceipt {
                decision_latency_ms,
            } => (1..=MAX_DECISION_LATENCY_MS).contains(&decision_latency_ms),
        };
        let executable = self.kind == StrategyKind::Executable;
        let versions = &self.versions;
        if self.modes != self.kind.modes()
            || !horizon_ok
            || executable != self.mandate.is_some()
            || versions.abi.is_empty()
            || versions.abi.len() > 64
            || !sha256_hex(&versions.data.manifest_sha256)
            || !sha256_hex(&versions.data.events_sha256)
            || !sha256_hex(&versions.engine)
            || versions
                .risk
                .as_deref()
                .is_some_and(|risk| !sha256_hex(risk))
            || !sha256_hex(&versions.fee)
        {
            return Err("strategy_metadata_invalid");
        }
        Ok(())
    }

    /// Whether this version may run in `mode`.
    pub fn authorizes(&self, mode: DeploymentMode) -> bool {
        self.modes.contains(&mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> StrategyMetadata {
        StrategyMetadata {
            kind: StrategyKind::Executable,
            mandate: Some(PaperMandate::CashEquity),
            signal_horizon: SignalHorizon::ObservedReceipt,
            versions: StrategyVersions {
                abi: "strategy_actions_luau_v1".into(),
                data: DataVersion {
                    manifest_sha256: "ab".repeat(32),
                    events_sha256: "cd".repeat(32),
                },
                engine: "ef".repeat(32),
                risk: None,
                fee: "12".repeat(32),
            },
            modes: StrategyKind::Executable.modes(),
        }
    }

    #[test]
    fn permissions_come_from_the_kind_alone() {
        assert_eq!(
            StrategyKind::Ranker.modes(),
            [
                DeploymentMode::Research,
                DeploymentMode::Shadow,
                DeploymentMode::Paper
            ]
            .into_iter()
            .collect()
        );
        assert_eq!(
            StrategyKind::Bar.modes(),
            [DeploymentMode::Research].into_iter().collect()
        );
        assert_eq!(
            StrategyKind::Executable.modes(),
            StrategyKind::Ranker.modes()
        );
        let metadata = metadata();
        assert!(metadata.authorizes(DeploymentMode::Paper));
        let mut edited = metadata.clone();
        edited.modes.remove(&DeploymentMode::Paper);
        assert_eq!(edited.validate(), Err("strategy_metadata_invalid"));
        assert!(!edited.authorizes(DeploymentMode::Paper));
    }

    #[test]
    fn only_a_trading_kind_carries_a_mandate() {
        let mut ranker = metadata();
        ranker.kind = StrategyKind::Ranker;
        assert_eq!(ranker.validate(), Err("strategy_metadata_invalid"));
        ranker.mandate = None;
        assert_eq!(ranker.validate(), Ok(()));
        assert_eq!(metadata().validate(), Ok(()));
        let mut bare = metadata();
        bare.mandate = None;
        assert_eq!(bare.validate(), Err("strategy_metadata_invalid"));
    }

    #[test]
    fn a_horizon_outside_the_action_contract_is_invalid() {
        for latency in [-1, 0, MAX_DECISION_LATENCY_MS + 1] {
            let mut delayed = metadata();
            delayed.signal_horizon = SignalHorizon::DelayedReceipt {
                decision_latency_ms: latency,
            };
            assert_eq!(delayed.validate(), Err("strategy_metadata_invalid"));
        }
        let mut bounded = metadata();
        bounded.signal_horizon = SignalHorizon::DelayedReceipt {
            decision_latency_ms: MAX_DECISION_LATENCY_MS,
        };
        assert_eq!(bounded.validate(), Ok(()));
    }

    #[test]
    fn every_version_names_a_sha256() {
        let mut short = metadata();
        short.versions.data.manifest_sha256 = "not-a-digest".into();
        assert_eq!(short.validate(), Err("strategy_metadata_invalid"));
        let mut capped = metadata();
        capped.versions.risk = Some("34".repeat(32));
        assert_eq!(capped.validate(), Ok(()));
        let mut empty = metadata();
        empty.versions.abi.clear();
        assert_eq!(empty.validate(), Err("strategy_metadata_invalid"));
    }

    #[test]
    fn metadata_round_trips_through_json() {
        let value = serde_json::to_value(metadata()).unwrap();
        assert_eq!(
            serde_json::from_value::<StrategyMetadata>(value).unwrap(),
            metadata()
        );
        assert_eq!(
            serde_json::to_value(metadata()).unwrap()["signal_horizon"],
            "observed_receipt"
        );
        let delayed = StrategyMetadata {
            signal_horizon: SignalHorizon::DelayedReceipt {
                decision_latency_ms: 500,
            },
            ..metadata()
        };
        assert_eq!(
            serde_json::to_value(&delayed).unwrap()["signal_horizon"],
            serde_json::json!({"delayed_receipt": {"decision_latency_ms": 500}})
        );
    }
}
