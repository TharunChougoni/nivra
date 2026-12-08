//! `discovery.market_feed`: part of the planner policy digest. A setting
//! added after sealed policies existed is omitted at its default so policy
//! hashes stay stable across upgrades (#66).
use super::families::Derivatives;
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    Rest,
    Ltpc,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Settings {
    pub mode: Mode,
    /// `full` opens the second, Full-mode socket. `rest` reads depth by REST.
    pub depth_mode: String,
    /// Sockets Nivra may open. The Full socket needs 2.
    pub max_connections: usize,
    #[serde(skip_serializing_if = "is_default_max_connect_addresses")]
    pub max_connect_addresses: usize,
    #[serde(skip_serializing_if = "is_default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(skip_serializing_if = "is_default_handshake_io_timeout_ms")]
    pub handshake_io_timeout_ms: u64,
    #[serde(skip_serializing_if = "is_default_read_poll_timeout_ms")]
    pub read_poll_timeout_ms: u64,
    #[serde(skip_serializing_if = "is_default_worker_idle_sleep_ms")]
    pub worker_idle_sleep_ms: u64,
    pub shortlist_size: usize,
    pub tick_ms: i64,
    pub stale_age_ms: i64,
    #[serde(skip_serializing_if = "is_default_scan_activity_timeout_ms")]
    pub scan_activity_timeout_ms: i64,
    #[serde(skip_serializing_if = "is_default_fresh_drop_alert_fraction")]
    pub fresh_drop_alert_fraction: f64,
    #[serde(skip_serializing_if = "is_default_telemetry_window_ms")]
    pub telemetry_window_ms: i64,
    pub metadata_poll_ms: i64,
    pub metadata_stale_ms: i64,
    #[serde(skip_serializing_if = "is_default_metadata_preload_max_age_ms")]
    pub metadata_preload_max_age_ms: i64,
    pub depth_poll_ms: i64,
    pub fallback_poll_ms: i64,
    pub rest_batch_size: usize,
    pub reconnect_initial_ms: i64,
    pub reconnect_max_ms: i64,
    pub heartbeat_timeout_ms: i64,
    pub token_check_ms: i64,
    /// Tolerated lead of provider/exchange timestamps over the local receipt clock.
    pub source_clock_skew_ms: i64,
    /// Index options and futures streamed as context on the Full socket.
    #[serde(skip_serializing_if = "Derivatives::is_default")]
    pub derivatives: Derivatives,
}

fn is_default_max_connect_addresses(value: &usize) -> bool {
    *value == 2
}
fn is_default_connect_timeout_ms(value: &u64) -> bool {
    *value == 3000
}
fn is_default_handshake_io_timeout_ms(value: &u64) -> bool {
    *value == 3000
}
fn is_default_read_poll_timeout_ms(value: &u64) -> bool {
    *value == 250
}
fn is_default_worker_idle_sleep_ms(value: &u64) -> bool {
    *value == 25
}
fn is_default_scan_activity_timeout_ms(value: &i64) -> bool {
    *value == 30000
}
fn is_default_fresh_drop_alert_fraction(value: &f64) -> bool {
    *value == 0.5
}
fn is_default_telemetry_window_ms(value: &i64) -> bool {
    *value == 60000
}
fn is_default_metadata_preload_max_age_ms(value: &i64) -> bool {
    *value == 900000
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            mode: Mode::Rest,
            depth_mode: "rest".into(),
            max_connections: 1,
            max_connect_addresses: 2,
            connect_timeout_ms: 3000,
            handshake_io_timeout_ms: 3000,
            read_poll_timeout_ms: 250,
            worker_idle_sleep_ms: 25,
            shortlist_size: 40,
            tick_ms: 2000,
            stale_age_ms: 15000,
            scan_activity_timeout_ms: 30000,
            fresh_drop_alert_fraction: 0.5,
            telemetry_window_ms: 60000,
            metadata_poll_ms: 8000,
            metadata_stale_ms: 300000,
            metadata_preload_max_age_ms: 900000,
            depth_poll_ms: 8000,
            fallback_poll_ms: 8000,
            // Part of the planner policy digest; raise it in config, not here.
            rest_batch_size: 200,
            reconnect_initial_ms: 1000,
            reconnect_max_ms: 60000,
            heartbeat_timeout_ms: 30000,
            token_check_ms: 1000,
            source_clock_skew_ms: 1000,
            derivatives: Derivatives::default(),
        }
    }
}

impl Settings {
    /// Depth is configured to stream on its own socket.
    pub fn full_depth(&self) -> bool {
        self.depth_mode == "full"
    }

    /// The Full socket runs only with depth streaming and a second connection.
    pub fn full_socket(&self) -> bool {
        self.full_depth() && self.max_connections >= 2
    }

    /// One metadata read per `metadata_poll_ms` at most, paced so one walk
    /// of the universe finishes within half of `metadata_stale_ms`.
    pub fn metadata_walk_ms(&self, universe: usize, batch: usize) -> i64 {
        let reads = universe.div_ceil(batch.max(1)).max(1) as i64;
        (self.metadata_stale_ms / 2 / reads).max(self.metadata_poll_ms)
    }

    pub fn validate(&self) -> Result<()> {
        if !(self.fresh_drop_alert_fraction > 0.0
            && self.fresh_drop_alert_fraction <= 1.0
            && (self.depth_mode == "rest" || self.full_depth() && self.mode == Mode::Ltpc)
            && (1..=2).contains(&self.max_connections)
            && (1..=64).contains(&self.max_connect_addresses))
            || [
                self.connect_timeout_ms,
                self.handshake_io_timeout_ms,
                self.read_poll_timeout_ms,
                self.worker_idle_sleep_ms,
            ]
            .into_iter()
            .any(|n| !(1..=86_400_000).contains(&n))
            || self.shortlist_size == 0
            || self.shortlist_size > 200
            || self.rest_batch_size == 0
            || self.rest_batch_size > crate::runtime::config::UPSTOX_MAX_QUOTE_KEYS
            || [
                self.tick_ms,
                self.stale_age_ms,
                self.scan_activity_timeout_ms,
                self.telemetry_window_ms,
                self.metadata_poll_ms,
                self.metadata_stale_ms,
                self.depth_poll_ms,
                self.fallback_poll_ms,
                self.reconnect_initial_ms,
                self.reconnect_max_ms,
                self.heartbeat_timeout_ms,
                self.token_check_ms,
            ]
            .into_iter()
            .any(|n| !(100..=86_400_000).contains(&n))
            || self.reconnect_max_ms < self.reconnect_initial_ms
            || !(0..=86_400_000).contains(&self.metadata_preload_max_age_ms)
            || self.metadata_stale_ms < self.metadata_poll_ms
            || !(0..=5000).contains(&self.source_clock_skew_ms)
        {
            return Err("market_feed_settings_invalid".into());
        }
        if !self.derivatives.underlyings.is_empty() && !self.full_socket() {
            // Families stream only on the Full socket.
            return Err("market_feed_derivatives_need_full_socket".into());
        }
        self.derivatives.validate(self.shortlist_size)
    }
}
