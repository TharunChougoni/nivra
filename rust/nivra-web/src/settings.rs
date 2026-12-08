//! Dashboard server limits, retention settings, and model display pricing.

use crate::instrument_catalog;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DashboardSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrument_catalog: Option<instrument_catalog::Settings>,
    #[serde(skip_serializing_if = "DashboardSettings::default_backtest_timeout_ms")]
    pub backtest_timeout_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_history_max_files")]
    pub history_max_files: usize,
    pub refresh_interval_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_workers")]
    pub workers: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_queue")]
    pub queue: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_gzip_min_bytes")]
    pub gzip_min_bytes: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_history_read_max_bytes")]
    pub history_read_max_bytes: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_sse_max_streams")]
    pub sse_max_streams: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_sse_heartbeat_ms")]
    pub sse_heartbeat_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_sse_write_timeout_ms")]
    pub sse_write_timeout_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_longpoll_hold_ms")]
    pub longpoll_hold_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_transcript_max_bytes")]
    pub transcript_max_bytes: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_transcript_text_max_bytes")]
    pub transcript_text_max_bytes: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_transcript_args_max_bytes")]
    pub transcript_args_max_bytes: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_blob_slice_max_bytes")]
    pub blob_slice_max_bytes: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_series_max_points")]
    pub series_max_points: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_series_max_range_ms")]
    pub series_max_range_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_equity_max_points")]
    pub equity_max_points: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_equity_sample_interval_ms")]
    pub equity_sample_interval_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_price_batch_instruments")]
    pub price_batch_instruments: usize,
    #[serde(skip_serializing_if = "DashboardSettings::default_price_batch_interval_ms")]
    pub price_batch_interval_ms: u64,
    #[serde(skip_serializing_if = "DashboardSettings::default_failed_auth_per_minute")]
    pub failed_auth_per_minute: usize,
    #[serde(default, skip_serializing_if = "RetentionSettings::is_default")]
    pub retention: RetentionSettings,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_prices: std::collections::BTreeMap<String, ModelPrice>,
}

impl Default for DashboardSettings {
    fn default() -> Self {
        Self {
            instrument_catalog: None,
            refresh_interval_ms: 5000,
            backtest_timeout_ms: 3000,
            history_max_files: 256,
            workers: 4,
            queue: 16,
            gzip_min_bytes: 1024,
            history_read_max_bytes: 8_000_000,
            sse_max_streams: 3,
            sse_heartbeat_ms: 15_000,
            sse_write_timeout_ms: 30_000,
            longpoll_hold_ms: 25_000,
            transcript_max_bytes: 2_097_152,
            transcript_text_max_bytes: 16_384,
            transcript_args_max_bytes: 4096,
            blob_slice_max_bytes: 262_144,
            series_max_points: 2_000,
            series_max_range_ms: 86_400_000,
            equity_max_points: 4_096,
            equity_sample_interval_ms: 15_000,
            price_batch_instruments: 24,
            price_batch_interval_ms: 2_000,
            failed_auth_per_minute: 30,
            retention: RetentionSettings::default(),
            model_prices: std::collections::BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_after_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_after_days: Option<u32>,
    /// `plan.json`, `output.json` and `input.json` above this size become receipts.
    #[serde(default = "default_max_model_file_bytes")]
    pub max_model_file_bytes: u64,
}

pub fn default_max_model_file_bytes() -> u64 {
    65_536
}

impl Default for RetentionSettings {
    fn default() -> Self {
        Self {
            pack_after_days: None,
            delete_after_days: None,
            max_model_file_bytes: default_max_model_file_bytes(),
        }
    }
}

impl RetentionSettings {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub input_inr_per_mtok: String,
    pub output_inr_per_mtok: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_inr_per_mtok: Option<String>,
}

impl DashboardSettings {
    fn default_backtest_timeout_ms(v: &u64) -> bool {
        *v == 3000
    }
    fn default_history_max_files(v: &usize) -> bool {
        *v == 256
    }
    fn default_workers(v: &usize) -> bool {
        *v == 4
    }
    fn default_queue(v: &usize) -> bool {
        *v == 16
    }
    fn default_gzip_min_bytes(v: &usize) -> bool {
        *v == 1024
    }
    fn default_history_read_max_bytes(v: &usize) -> bool {
        *v == 8_000_000
    }
    fn default_sse_max_streams(v: &usize) -> bool {
        *v == 3
    }
    fn default_sse_heartbeat_ms(v: &u64) -> bool {
        *v == 15_000
    }
    fn default_sse_write_timeout_ms(v: &u64) -> bool {
        *v == 30_000
    }
    fn default_longpoll_hold_ms(v: &u64) -> bool {
        *v == 25_000
    }
    fn default_transcript_max_bytes(v: &usize) -> bool {
        *v == 2_097_152
    }
    fn default_transcript_text_max_bytes(v: &usize) -> bool {
        *v == 16_384
    }
    fn default_transcript_args_max_bytes(v: &usize) -> bool {
        *v == 4096
    }
    fn default_blob_slice_max_bytes(v: &usize) -> bool {
        *v == 262_144
    }
    fn default_series_max_points(v: &usize) -> bool {
        *v == 2_000
    }
    fn default_series_max_range_ms(v: &u64) -> bool {
        *v == 86_400_000
    }
    fn default_equity_max_points(v: &usize) -> bool {
        *v == 4_096
    }
    fn default_equity_sample_interval_ms(v: &u64) -> bool {
        *v == 15_000
    }
    fn default_price_batch_instruments(v: &usize) -> bool {
        *v == 24
    }
    fn default_price_batch_interval_ms(v: &u64) -> bool {
        *v == 2_000
    }
    fn default_failed_auth_per_minute(v: &usize) -> bool {
        *v == 30
    }
    pub fn validate(&self) -> crate::Result<()> {
        if !(1..=3000).contains(&self.backtest_timeout_ms)
            || !(1..=256).contains(&self.history_max_files)
            || !(1..=16).contains(&self.workers)
            || !(1..=256).contains(&self.queue)
            || self.gzip_min_bytes > 1_048_576
            || !(1_000_000..=64_000_000).contains(&self.history_read_max_bytes)
            || self.sse_max_streams > 16
            || !(1_000..=60_000).contains(&self.sse_heartbeat_ms)
            || !(1_000..=60_000).contains(&self.sse_write_timeout_ms)
            || !(1_000..=60_000).contains(&self.longpoll_hold_ms)
            || !(65_536..=16_777_216).contains(&self.transcript_max_bytes)
            || !(1_024..=262_144).contains(&self.transcript_text_max_bytes)
            || !(256..=65_536).contains(&self.transcript_args_max_bytes)
            || !(4_096..=4_194_304).contains(&self.blob_slice_max_bytes)
            || !(64..=10_000).contains(&self.series_max_points)
            || !(60_000..=604_800_000).contains(&self.series_max_range_ms)
            || !(64..=65_536).contains(&self.equity_max_points)
            || !(1_000..=300_000).contains(&self.equity_sample_interval_ms)
            || !(1..=256).contains(&self.price_batch_instruments)
            || !(500..=60_000).contains(&self.price_batch_interval_ms)
            || !(1..=600).contains(&self.failed_auth_per_minute)
            || !(1_024..=16_777_216).contains(&self.retention.max_model_file_bytes)
        {
            return Err("dashboard_settings_invalid".into());
        }
        if let Some(settings) = &self.instrument_catalog {
            settings.validate()?;
        }
        for days in [
            self.retention.pack_after_days,
            self.retention.delete_after_days,
        ]
        .into_iter()
        .flatten()
        {
            if !(1..=365).contains(&days) {
                return Err("dashboard_settings_invalid".into());
            }
        }
        if let (Some(pack), Some(delete)) = (
            self.retention.pack_after_days,
            self.retention.delete_after_days,
        ) && delete <= pack
        {
            return Err("dashboard_settings_invalid".into());
        }
        for price in self.model_prices.values() {
            if nivra_core::finance::Amount::parse(&price.input_inr_per_mtok).is_err()
                || nivra_core::finance::Amount::parse(&price.output_inr_per_mtok).is_err()
                || price
                    .cached_inr_per_mtok
                    .as_deref()
                    .is_some_and(|text| nivra_core::finance::Amount::parse(text).is_err())
            {
                return Err("dashboard_settings_invalid".into());
            }
        }
        Ok(())
    }
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
