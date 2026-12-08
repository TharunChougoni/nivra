use super::*;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Settings {
    /// Default-valued blocks are omitted so sealed planner policy hashes stay stable (#66).
    #[serde(
        default,
        skip_serializing_if = "nivra_core::feature_store::FeatureStoreSettings::is_default"
    )]
    pub feature_store: nivra_core::feature_store::FeatureStoreSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screens: Option<nivra_core::execution::ScreenPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market_feed: Option<super::super::market_feed::Settings>,
    pub max_scan_age_ms: i64,
    pub max_prospects: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_batch_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_interval_ms: Option<i64>,
    /// A scanner prospect wakes Luna only when its sampled move reaches this many bps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_move_bps: Option<f64>,
    /// The same prospect cannot wake Luna again within this window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_cooldown_ms: Option<i64>,
    /// Global minimum gap between scanner triggers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trigger_gap_ms: Option<i64>,
    /// Fallback: with no triggered digest, run one after this long since the last
    /// digest of any kind. Absent means no idle digests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_digest_interval_ms: Option<i64>,
    /// Owner-policy cadence: compile fresh facts after this long without a
    /// material event. Absent means 60 s for the owner; legacy policies ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest_cadence_ms: Option<i64>,
    /// Measure scanner moves against the median move of all fresh scanner samples.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_market_relative: Option<bool>,
    /// REST ranking rows older than this are dropped. Absent means 60 s (#41).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranking_window_ms: Option<i64>,
    /// Financial quote freshness gate; may only tighten the two-second rule (#41).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_freshness_ms: Option<i64>,
}
impl Settings {
    pub fn validate(&self) -> Result<()> {
        self.feature_store.validate()?;
        if let Some(screens) = &self.screens {
            screens.validate()?;
        }
        if let Some(feed) = &self.market_feed {
            feed.validate()?;
        }
        if self.max_scan_age_ms <= 0
            || self.max_prospects == 0
            || self
                .scan_batch_size
                .is_some_and(|n| n == 0 || n > crate::runtime::config::UPSTOX_MAX_QUOTE_KEYS)
            || self.scan_interval_ms.is_some_and(|n| n <= 0)
            || self
                .trigger_move_bps
                .is_some_and(|n| !(n.is_finite() && n > 0.0))
            || self.trigger_cooldown_ms.is_some_and(|n| n < 0)
            || self.min_trigger_gap_ms.is_some_and(|n| n < 0)
            || self.idle_digest_interval_ms.is_some_and(|n| n <= 0)
            || self
                .digest_cadence_ms
                .is_some_and(|n| !(1_000..=3_600_000).contains(&n))
            || self.ranking_window_ms.is_some_and(|n| n <= 0)
            || self
                .quote_freshness_ms
                .is_some_and(|n| !(1..=MAX_QUOTE_FRESHNESS_MS).contains(&n))
        {
            return Err("planner_discovery_settings_invalid".into());
        }
        Ok(())
    }
}
pub(crate) const DEFAULT_SCAN_BATCH_SIZE: usize = 200;
pub(crate) const DEFAULT_RANKING_WINDOW_MS: i64 = 60_000;
/// AGENTS.md: the two-second financial freshness gate is a hard upper bound.
pub(crate) const MAX_QUOTE_FRESHNESS_MS: i64 = nivra_core::market::MAX_FINANCIAL_AGE_MS;
