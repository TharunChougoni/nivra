use super::operational_health::CalendarCoverage;
use super::*;

/// Operator-chosen warning horizon for the verified embedded calendar. It is
/// not an exchange guarantee, a risk cap or a holiday forecast.
pub(crate) const CALENDAR_EXPIRY_WARNING_DAYS: i64 = 30;

/// Ceiling for an operator-supplied calendar. A reviewed year of NSE holidays
/// is about a kilobyte; the bound keeps a mistyped path from reading a journal.
pub(crate) const CALENDAR_FILE_MAX_BYTES: u64 = 64 * 1024;

pub(crate) fn default_history_preparation_max_fetch_failures() -> usize {
    25
}
pub(crate) fn default_history_avg_daily_volume_min_sessions() -> u32 {
    10
}
pub(crate) fn default_history_preparation_max_attempts() -> usize {
    3
}
pub(crate) fn default_history_preparation_retry_ms() -> i64 {
    60_000
}
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct MarketDataTransportSettings {
    pub http_timeout_ms: u64,
}
impl Default for MarketDataTransportSettings {
    fn default() -> Self {
        Self {
            http_timeout_ms: 7000,
        }
    }
}
impl MarketDataTransportSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct StorageSettings {
    pub read_journal_busy_timeout_ms: u64,
}
impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            read_journal_busy_timeout_ms: 1000,
        }
    }
}
impl StorageSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}
pub use nivra_web::settings::{
    DashboardSettings, ModelPrice, RetentionSettings, default_max_model_file_bytes,
};
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryDownloadSettings {
    pub quota_wait_max_attempts: usize,
    pub quota_wait_poll_ms: u64,
    #[serde(skip_serializing_if = "HistoryDownloadSettings::default_reserve_second")]
    pub reserve_second_reads: u32,
    #[serde(skip_serializing_if = "HistoryDownloadSettings::default_reserve_minute")]
    pub reserve_minute_reads: u32,
    #[serde(skip_serializing_if = "HistoryDownloadSettings::default_reserve")]
    pub reserve_half_hour_reads: u32,
}
impl Default for HistoryDownloadSettings {
    fn default() -> Self {
        Self {
            quota_wait_max_attempts: 1800,
            quota_wait_poll_ms: 1000,
            reserve_second_reads: 2,
            reserve_minute_reads: 30,
            reserve_half_hour_reads: 300,
        }
    }
}
impl HistoryDownloadSettings {
    fn default_reserve_second(value: &u32) -> bool {
        *value == 2
    }
    fn default_reserve_minute(value: &u32) -> bool {
        *value == 30
    }
    fn default_reserve(value: &u32) -> bool {
        *value == 300
    }
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.quota_wait_max_attempts > 1800
            || !(1..=60_000).contains(&self.quota_wait_poll_ms)
            || self.reserve_half_hour_reads >= 1500
            || self.reserve_second_reads >= 5
            || self.reserve_minute_reads >= 120
        {
            return Err("history_download_settings_invalid".into());
        }
        Ok(())
    }
}
pub(crate) fn default_universe_prepare_retry_ms() -> u64 {
    300000
}
pub(crate) fn is_default_universe_prepare_retry_ms(value: &u64) -> bool {
    *value == default_universe_prepare_retry_ms()
}
/// Longest idle loop sleep the config accepts. Operational liveness derives its
/// deadline from this bound, so the two cannot drift (#234).
pub(crate) const MAX_IDLE_POLL_INTERVAL_MS: u64 = 300_000;
pub(crate) fn default_idle_poll_interval_ms() -> u64 {
    15000
}
pub(crate) fn is_default_idle_poll_interval_ms(value: &u64) -> bool {
    *value == default_idle_poll_interval_ms()
}
pub(crate) fn default_daily_history_sessions() -> usize {
    21
}
pub(crate) fn is_default_daily_history_sessions(v: &usize) -> bool {
    *v == 21
}
pub(crate) fn is_default_preparation_start(v: &u32) -> bool {
    *v == 480
}
pub(crate) fn is_default_preparation_cutoff(v: &u32) -> bool {
    *v == 550
}
pub(crate) fn default_preparation_start() -> u32 {
    480
}
pub(crate) fn default_preparation_cutoff() -> u32 {
    550
}

/// Config-driven quote-key allowlist. The default admits only the NSE cash
/// equity prefix, so behaviour is unchanged until an operator configures more.
/// Keys one Upstox `market-quote/quotes` call accepts.
/// https://upstox.com/developer/api-documentation/get-full-market-quote
pub(crate) const UPSTOX_MAX_QUOTE_KEYS: usize = 500;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct QuoteKeySettings {
    /// Instrument-key prefixes including the trailing `|`, e.g. `NSE_EQ|`.
    pub prefixes: Vec<String>,
    /// Request cap for one quote call, at most the provider's ceiling.
    pub max_keys: usize,
}
impl Default for QuoteKeySettings {
    fn default() -> Self {
        Self {
            prefixes: vec!["NSE_EQ|".into()],
            // Serialized into the book binding: changing it re-identifies
            // every open book. Raise it per host in config instead.
            max_keys: 200,
        }
    }
}
impl QuoteKeySettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.max_keys == 0
            || self.max_keys > UPSTOX_MAX_QUOTE_KEYS
            || self.prefixes.is_empty()
            || self
                .prefixes
                .iter()
                .any(|prefix| !admissible_prefix(prefix))
        {
            return Err("quote_key_settings_invalid".into());
        }
        Ok(())
    }
    /// Prefix plus a bounded instrument id. Spaces are allowed inside the id
    /// (`NSE_INDEX|Nifty 50`); empty ids and path/query metacharacters are not.
    pub(crate) fn admits(&self, key: &str) -> bool {
        self.prefixes.iter().any(|prefix| {
            key.strip_prefix(prefix.as_str())
                .is_some_and(valid_instrument_id)
        })
    }
}
fn admissible_prefix(prefix: &str) -> bool {
    prefix.strip_suffix('|').is_some_and(|segment| {
        nivra_core::market::Segment::from_key(&format!("{segment}|X")).is_some()
    })
}
fn valid_instrument_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with(' ')
        && !id.ends_with(' ')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b' ')
}

/// Non-tradeable NSE index feeds. Disabled by default; enabling requires the
/// operator to also allow the `NSE_INDEX|` quote-key prefix (fail closed).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct IndexFeedSettings {
    pub enabled: bool,
    /// Upstox instrument keys, never invented: the three documented NSE indices.
    pub keys: Vec<String>,
    /// Optional advisory regime thresholds for index-level digest context only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regime: Option<nivra_core::regime::RegimeConfig>,
}
pub(crate) fn default_index_feed_keys() -> Vec<String> {
    vec![
        "NSE_INDEX|Nifty 50".into(),
        "NSE_INDEX|Nifty Bank".into(),
        "NSE_INDEX|India VIX".into(),
    ]
}
impl Default for IndexFeedSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            keys: default_index_feed_keys(),
            regime: None,
        }
    }
}
impl IndexFeedSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub(crate) fn validate(&self, quote_keys: &QuoteKeySettings) -> Result<()> {
        if self.keys.len() > 64
            || self
                .keys
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.keys.len()
            || self.keys.iter().any(|key| {
                nivra_core::market::Segment::from_key(key)
                    != Some(nivra_core::market::Segment::NseIndex)
            })
        {
            return Err("index_feeds_settings_invalid".into());
        }
        if self.enabled {
            if self.keys.is_empty() {
                return Err("index_feeds_settings_invalid".into());
            }
            if self.keys.iter().any(|key| !quote_keys.admits(key)) {
                return Err("index_feeds_prefix_not_allowed".into());
            }
        }
        if let Some(regime) = &self.regime {
            regime
                .validate()
                .map_err(|_| "index_feeds_regime_invalid")?;
            if regime.min_instruments > self.keys.len() {
                return Err("index_feeds_regime_invalid".into());
            }
        }
        Ok(())
    }
}

/// Opt-in buy-only Nifty weekly options paper settings. Default off and
/// skip-serialized at defaults so existing session JSON keeps parsing.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct NiftyOptionSettings {
    pub enabled: bool,
    /// Spot instrument key; the index feed (`index_feeds`) must carry a fresh point.
    pub underlying_key: String,
    pub underlying_symbol: String,
    /// Sanity check against the contract/BOD payload; never used to invent a lot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_lot_size: Option<u64>,
    /// `nearest_future`, the only value, selects the nearest listed future
    /// Nifty expiry (`expiry > session`) across both weekly and monthly
    /// expiries (keeping today's expiry only while an expiring lot is held).
    pub expiries: Vec<String>,
    /// Strikes kept on each side of spot.
    pub strike_window: u32,
    /// Phase 2 is buy-only; an explicit false is refused rather than ignored.
    pub buy_only: bool,
}
impl Default for NiftyOptionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            underlying_key: "NSE_INDEX|Nifty 50".into(),
            underlying_symbol: "NIFTY".into(),
            expected_lot_size: Some(65),
            expiries: vec!["nearest_future".into()],
            strike_window: 20,
            buy_only: true,
        }
    }
}
impl NiftyOptionSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
    pub(crate) fn validate(&self) -> Result<()> {
        let spot_id = self
            .underlying_key
            .strip_prefix("NSE_INDEX|")
            .filter(|id| !id.is_empty() && id.len() <= 118);
        if spot_id.is_none()
            || self.underlying_symbol.is_empty()
            || self.underlying_symbol.len() > 64
            || !self
                .underlying_symbol
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b' ' || byte == b'&')
            || self.expected_lot_size == Some(0)
            || !(1..=100).contains(&self.strike_window)
            || self.expiries.is_empty()
            || self.expiries.len() > 2
            || self
                .expiries
                .iter()
                .any(|expiry| expiry != "nearest_future")
            || !self.buy_only
        {
            return Err("nifty_options_settings_invalid".into());
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaperCostTransition {
    pub source_session: NaiveDate,
    pub prior_config: PathBuf,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketArchiveSettings {
    pub url: String,
    pub password_file: PathBuf,
    /// Per-table history windows for `nivra archive maintenance`. Defaults are
    /// the starting point in `RetentionWindows`, never an applied policy: only
    /// `--apply` deletes, and nothing inside the two-session floor.
    #[serde(default)]
    pub retention: nivra_store::market_archive::RetentionWindows,
}

impl MarketArchiveSettings {
    pub(super) fn validate(&self) -> Result<()> {
        nivra_store::market_archive::validate_url(&self.url)?;
        if !self.password_file.is_absolute() || self.password_file.file_name().is_none() {
            return Err("archive_password_path_invalid".into());
        }
        self.retention.validate()?;
        Ok(())
    }
}

/// A book closed before its paper config was edited, opened by the binding
/// in its own identity anchor. Only [`super::rollover::controller_config`]
/// sets it, so the controller can run the rollover that binds the edit to
/// the next session.
#[derive(Clone)]
pub(crate) struct ClosedBookBinding {
    pub(crate) directory: PathBuf,
    pub(crate) binding: String,
}

/// Largest paper config the binary reads: the paper settings and the inline
/// planner.
pub const CONFIG_MAX_BYTES: u64 = 262_144;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(
        default = "default_daily_history_sessions",
        skip_serializing_if = "is_default_daily_history_sessions"
    )]
    pub daily_history_sessions: usize,
    #[serde(
        default,
        skip_serializing_if = "nivra_core::execution::ExecutionSettings::is_default"
    )]
    pub execution: nivra_core::execution::ExecutionSettings,
    #[serde(
        default = "default_preparation_start",
        skip_serializing_if = "is_default_preparation_start"
    )]
    pub history_preparation_start_minute: u32,
    #[serde(
        default = "default_preparation_cutoff",
        skip_serializing_if = "is_default_preparation_cutoff"
    )]
    pub history_preparation_cutoff_minute: u32,
    #[serde(default, skip_serializing)]
    pub exit_backtest: exit_backtest::Settings,
    #[serde(default, skip_serializing_if = "HistoryDownloadSettings::is_default")]
    pub history_download: HistoryDownloadSettings,
    #[serde(
        default = "default_universe_prepare_retry_ms",
        skip_serializing_if = "is_default_universe_prepare_retry_ms"
    )]
    pub universe_prepare_retry_ms: u64,
    #[serde(
        default = "default_idle_poll_interval_ms",
        skip_serializing_if = "is_default_idle_poll_interval_ms"
    )]
    pub idle_poll_interval_ms: u64,
    #[serde(
        default,
        skip_serializing_if = "MarketDataTransportSettings::is_default"
    )]
    pub market_data_transport: MarketDataTransportSettings,
    // Operator connection settings do not participate in the paper book binding.
    #[serde(default, skip_serializing)]
    pub market_archive: Option<MarketArchiveSettings>,
    #[serde(default, skip_serializing_if = "StorageSettings::is_default")]
    pub storage: StorageSettings,
    #[serde(default, skip_serializing_if = "DashboardSettings::is_default")]
    pub dashboard: DashboardSettings,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paper_costs: Option<nivra_core::finance::CostStack>,
    /// Optional per-segment fee schedules; `paper_costs` stays the cash schedule.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub paper_costs_by_segment:
        std::collections::BTreeMap<nivra_core::market::Segment, nivra_core::finance::CostStack>,
    /// Quote-key prefix allowlist; default is the NSE cash equity prefix only.
    #[serde(default, skip_serializing_if = "QuoteKeySettings::is_default")]
    pub quote_keys: QuoteKeySettings,
    /// Non-tradeable NSE index data feeds; off by default.
    #[serde(default, skip_serializing_if = "IndexFeedSettings::is_default")]
    pub index_feeds: IndexFeedSettings,
    /// Opt-in buy-only Nifty weekly options paper settings.
    #[serde(default, skip_serializing_if = "NiftyOptionSettings::is_default")]
    pub nifty_options: NiftyOptionSettings,
    /// Explicit prior config evidence for a closed source session's cost-only rollover.
    #[serde(default, skip_serializing)]
    pub paper_cost_transition: Option<PaperCostTransition>,
    /// The planner, pi lanes and research policy, inline. Edited with
    /// `config-apply`; it never enters the book binding.
    #[serde(default, skip_serializing)]
    pub planner: Option<super::planner::PlannerConfig>,
    /// The file this config was read from, when it was read from one. A lane
    /// turn re-reads it to refuse a planner that changed under the turn.
    #[serde(skip)]
    pub source: Option<PathBuf>,
    /// The binding of the closed book in its `directory` when the file was
    /// edited after that close. It applies to no other directory.
    #[serde(skip)]
    pub(crate) closed_book: Option<ClosedBookBinding>,
    #[serde(default, skip_serializing)]
    pub alert_webhook_file: Option<PathBuf>,
    #[serde(default = "default_stale_minutes", skip_serializing)]
    pub alert_stale_minutes: u32,
    /// Warn when available free space on the data filesystem falls below this
    /// percentage (1..=50). Default 10%.
    #[serde(default = "default_low_disk_free_percent", skip_serializing)]
    pub alert_low_disk_free_percent: u8,
    /// Warn when available free space on the data filesystem falls below this
    /// many MiB (64..=1_048_576). Default 2048 MiB (2 GiB).
    #[serde(default = "default_low_disk_free_mb", skip_serializing)]
    pub alert_low_disk_free_mb: u64,
    #[serde(
        default = "default_model_readiness_check_interval_ms",
        skip_serializing
    )]
    pub model_readiness_check_interval_ms: i64,
    pub account: String,
    pub session: NaiveDate,
    pub previous_session: NaiveDate,
    pub calendar_source: String,
    /// Reviewed calendar file for a year the binary does not compile in.
    /// Omitted, the compiled year applies.
    #[serde(default, skip_serializing)]
    pub calendar_file: Option<PathBuf>,
    /// Additional reviewed calendar files stacked in calendar order.
    #[serde(default, skip_serializing)]
    pub calendar_files: Vec<PathBuf>,
    pub directory: PathBuf,
    #[serde(default, skip_serializing)]
    pub sessions_root: Option<PathBuf>,
    /// Opt-in bounded previous-session acquisition before the market opens.
    #[serde(default, skip_serializing)]
    pub history_preparation_enabled: bool,
    #[serde(
        default = "default_history_avg_daily_volume_min_sessions",
        skip_serializing
    )]
    pub history_avg_daily_volume_min_sessions: u32,
    /// Retain explicit provider HTTP 400 exclusions and continue other histories.
    #[serde(default, skip_serializing)]
    pub history_skip_unavailable: bool,
    /// Pre-open preparation skips up to this many instruments whose fetch fails
    /// (timeout/5xx) and keeps downloading the rest; one more aborts it (#35).
    #[serde(
        default = "default_history_preparation_max_fetch_failures",
        skip_serializing
    )]
    pub history_preparation_max_fetch_failures: usize,
    /// Bounded pre-open passes over missing history; zero disables acquisition.
    #[serde(default = "default_history_preparation_max_attempts", skip_serializing)]
    pub history_preparation_max_attempts: usize,
    #[serde(default = "default_history_preparation_retry_ms", skip_serializing)]
    pub history_preparation_retry_ms: i64,
    /// Positive delay after failed attempts, including non-transient failures.
    #[serde(default = "default_history_preparation_retry_ms", skip_serializing)]
    pub history_preparation_failed_retry_ms: i64,
    #[serde(default = "default_history_preparation_retry_ms", skip_serializing)]
    pub history_preparation_check_interval_ms: i64,
    pub token_file: PathBuf,
    pub dashboard_token_file: PathBuf,
    #[serde(default, skip_serializing)]
    pub dashboard_public_host: Option<DashboardPublicHost>,
    pub read_journal: PathBuf,
    pub read_scope: String,
    pub read_journal_device: u64,
    pub read_journal_inode: u64,
    pub strategy: String,
    /// Capital, sizing and risk limits per sleeve. The book's capital is
    /// their sum.
    pub sleeves: nivra_core::sleeve::SleeveConfigs,
}
pub(crate) fn default_model_readiness_check_interval_ms() -> i64 {
    60_000
}
pub(crate) fn default_stale_minutes() -> u32 {
    5
}
pub(crate) fn default_low_disk_free_percent() -> u8 {
    10
}
pub(crate) fn default_low_disk_free_mb() -> u64 {
    2048
}
fn embedded_calendar() -> Result<nivra_core::market::Calendar> {
    Ok(serde_json::from_str(include_str!(
        "nse-calendar-2026.json"
    ))?)
}

fn read_calendar_file(path: &Path) -> Result<nivra_core::market::Calendar> {
    let bytes = crate::read_bounded(path, CALENDAR_FILE_MAX_BYTES)
        .map_err(|_| Fail::new("calendar_file_unreadable"))?;
    let calendar: nivra_core::market::Calendar =
        serde_json::from_slice(&bytes).map_err(|_| Fail::new("calendar_file_invalid"))?;
    if !nse_circular(calendar.source()) {
        return Err(Fail::new("calendar_source_invalid").into());
    }
    Ok(calendar)
}

fn load_calendar(
    calendar_file: Option<&Path>,
    calendar_files: &[PathBuf],
) -> Result<nivra_core::market::Calendar> {
    let mut calendar = embedded_calendar()?;
    let mut overlays = Vec::new();
    if let Some(path) = calendar_file {
        overlays.push(read_calendar_file(path)?);
    }
    for path in calendar_files {
        overlays.push(read_calendar_file(path)?);
    }
    overlays.sort_by_key(|overlay| (overlay.valid_from(), overlay.valid_to()));
    for overlay in overlays {
        calendar = calendar.merge(&overlay)?;
    }
    Ok(calendar)
}

fn verified_calendar_for(
    calendar_source: &str,
    calendar_file: Option<&Path>,
    calendar_files: &[PathBuf],
) -> Result<nivra_core::market::Calendar> {
    if !nse_circular(calendar_source) {
        return Err(Fail::new("calendar_source_invalid").into());
    }
    if calendar_file.is_some_and(|file| !file.is_absolute())
        || calendar_files.iter().any(|file| !file.is_absolute())
    {
        return Err(Fail::new("calendar_file_not_absolute").into());
    }
    let calendar = load_calendar(calendar_file, calendar_files)?;
    if calendar.synthetic() {
        return Err(Fail::new("calendar_file_synthetic").into());
    }
    if calendar.source() != calendar_source {
        return Err(Fail::new("calendar_source_mismatch").into());
    }
    Ok(calendar)
}

fn calendar_coverage(
    calendar: &nivra_core::market::Calendar,
    session: NaiveDate,
    previous_session: NaiveDate,
    today: NaiveDate,
) -> Result<CalendarCoverage> {
    let from = calendar.valid_from();
    let to = calendar.valid_to();
    let today_exchange = nivra_core::time::ExchangeDate::parse(&today.to_string())?;
    let requested = nivra_core::time::ExchangeDate::parse(&session.to_string())?;
    let historical = nivra_core::time::ExchangeDate::parse(&previous_session.to_string())?;
    let to_date = NaiveDate::parse_from_str(&to.to_string(), "%Y-%m-%d")?;
    let days_remaining = to_date.signed_duration_since(today).num_days();
    Ok(CalendarCoverage {
        source: calendar.source().to_owned(),
        covered_from: from.to_string(),
        covered_to: to.to_string(),
        current_operational_date: today.to_string(),
        covered: today_exchange >= from && today_exchange <= to,
        requested_session: session.to_string(),
        requested_session_covered: requested >= from && requested <= to,
        historical_session: previous_session.to_string(),
        historical_session_covered: historical >= from && historical <= to,
        days_remaining,
        expiring: (0..=CALENDAR_EXPIRY_WARNING_DAYS).contains(&days_remaining),
        expired: days_remaining < 0,
        expiry_warning_days: CALENDAR_EXPIRY_WARNING_DAYS,
        expiry_warning_basis: "operator_chosen_default_not_exchange_guarantee",
        update_prerequisite: "verified_exchange_calendar_update_required",
    })
}

fn calendar_expiry_warning(coverage: &CalendarCoverage) -> Option<String> {
    let code = if coverage.expired {
        "calendar_coverage_expired"
    } else if coverage.expiring {
        "calendar_coverage_expiring"
    } else {
        return None;
    };
    Some(format!(
        "{code} source={} covered_to={} days_remaining={}",
        coverage.source, coverage.covered_to, coverage.days_remaining
    ))
}

#[derive(Deserialize)]
struct PreflightCalendar {
    #[serde(default)]
    session: Option<NaiveDate>,
    #[serde(default)]
    previous_session: Option<NaiveDate>,
    #[serde(default)]
    calendar_source: Option<String>,
    #[serde(default)]
    calendar_file: Option<PathBuf>,
    #[serde(default)]
    calendar_files: Vec<PathBuf>,
}

/// Calendar coverage from only the calendar fields of a paper config file,
/// for offline preflight commands that do not load the full config.
pub fn preflight_calendar_coverage(
    path: &Path,
) -> std::result::Result<Option<CalendarCoverage>, String> {
    let bytes =
        crate::read_bounded(path, CONFIG_MAX_BYTES).map_err(|_| "config_unreadable".to_owned())?;
    let fields: PreflightCalendar =
        serde_json::from_slice(&bytes).map_err(|_| "config_invalid".to_owned())?;
    let (Some(session), Some(previous_session), Some(calendar_source)) = (
        fields.session,
        fields.previous_session,
        fields.calendar_source,
    ) else {
        return Ok(None);
    };
    let calendar = verified_calendar_for(
        &calendar_source,
        fields.calendar_file.as_deref(),
        &fields.calendar_files,
    )
    .map_err(|error| failure_code(error.as_ref()))?;
    calendar_coverage(
        &calendar,
        session,
        previous_session,
        local(millis()).date_naive(),
    )
    .map(Some)
    .map_err(|error| failure_code(error.as_ref()))
}

impl Config {
    /// The verified exchange calendar: the compiled year with any reviewed
    /// calendar files stacked over it. Adjacent annual files merge into one
    /// continuous range; an installed file spanning the compiled year wins.
    fn verified_calendar(&self) -> Result<nivra_core::market::Calendar> {
        load_calendar(self.calendar_file.as_deref(), &self.calendar_files)
    }
    pub(crate) fn calendar(&self) -> Result<nivra_core::market::Calendar> {
        self.calendar_at(local(millis()).date_naive())
    }
    pub(crate) fn calendar_at(&self, today: NaiveDate) -> Result<nivra_core::market::Calendar> {
        let calendar = self.verified_calendar()?;
        calendar.hours(nivra_core::time::ExchangeDate::parse(&today.to_string())?)?;
        Ok(calendar)
    }
    pub(crate) fn calendar_coverage_at(&self, today: NaiveDate) -> Result<CalendarCoverage> {
        let calendar = self.verified_calendar()?;
        calendar_coverage(&calendar, self.session, self.previous_session, today)
    }
    pub(crate) fn is_trading_day(&self, day: NaiveDate) -> Result<bool> {
        Ok(self
            .calendar_at(day)?
            .hours(nivra_core::time::ExchangeDate::parse(&day.to_string())?)?
            .is_some())
    }
    pub(crate) fn next_sessions(&self, today: NaiveDate) -> Result<(NaiveDate, NaiveDate)> {
        let mut session = self.session.max(today);
        while !self.is_trading_day(session)? {
            session = session.succ_opt().ok_or("session_date_range")?;
        }
        let mut previous = session.pred_opt().ok_or("session_date_range")?;
        while !self.is_trading_day(previous)? {
            previous = previous.pred_opt().ok_or("session_date_range")?;
        }
        Ok((session, previous))
    }
    /// Read and parse the paper config at `path`, remembering where it came
    /// from.
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = crate::read_bounded(path, CONFIG_MAX_BYTES).map_err(|_| "config_unreadable")?;
        let mut c = Self::parse(&bytes)?;
        c.source = Some(path.to_owned());
        Ok(c)
    }

    /// Parse a paper config. A key this build does not read is named in the
    /// refusal, `config_invalid field=<key>`; values are never echoed.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).map_err(|error| {
            let text = error.to_string();
            let field = text
                .strip_prefix("unknown field `")
                .and_then(|rest| rest.split_once('`'))
                .map(|(name, _)| name)
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 64
                        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                });
            match field {
                Some(name) => Fail::new(format!("config_invalid field={name}")).into(),
                None => Fail::new("config_invalid").into(),
            }
        })
    }

    /// The inline planner, validated. `None` when the config names none.
    /// Loading a configured planner also warns once per distinct expiry notice
    /// when the verified calendar is inside its expiry horizon, so
    /// `config-check` and startup surface it without repeating every minute.
    pub(crate) fn planner(&self) -> Result<Option<super::planner::PlannerConfig>> {
        static LAST_CALENDAR_WARNING: std::sync::Mutex<Option<String>> =
            std::sync::Mutex::new(None);
        if let Some(planner) = &self.planner {
            if let Ok(calendar) = self.verified_calendar()
                && let Ok(coverage) = calendar_coverage(
                    &calendar,
                    self.session,
                    self.previous_session,
                    local(millis()).date_naive(),
                )
                && let Some(warning) = calendar_expiry_warning(&coverage)
                && let Ok(mut last) = LAST_CALENDAR_WARNING.lock()
                && last.as_deref() != Some(warning.as_str())
            {
                eprintln!("{warning}");
                *last = Some(warning);
            }
            planner.validate()?;
        }
        Ok(self.planner.clone())
    }

    pub(crate) fn allocation(&self) -> Result<nivra_core::finance::Amount> {
        let capital = self.sleeves.capital()?;
        if capital <= nivra_core::finance::Amount::ZERO {
            return Err(Fail::new("positive_paper_capital_required").into());
        }
        Ok(capital)
    }
    /// The planner's risk policy with this config's per-sleeve loss and
    /// drawdown limits attached, as the live paper book attaches them. Every
    /// research replay and comparison reads the policy through this so its
    /// sleeve latches match live.
    pub(crate) fn risk_policy_with_sleeves(
        &self,
        cfg: &super::planner::PlannerConfig,
    ) -> Option<nivra_core::risk::RiskPolicy> {
        cfg.risk.clone().map(|mut policy| {
            policy.sleeves = self.sleeves.limits();
            policy
        })
    }
    /// Build the per-segment fee lookup. `paper_costs` remains the cash
    /// schedule; `paper_costs_by_segment` only adds non-cash entries.
    pub(crate) fn fee_schedule(&self) -> Result<nivra_core::finance::FeeSchedule> {
        let cash = self.paper_costs.clone().ok_or("paper_costs_required")?;
        let mut schedule = nivra_core::finance::FeeSchedule::new(cash);
        for (segment, fees) in &self.paper_costs_by_segment {
            fees.validate()?;
            schedule = schedule.with_segment(*segment, fees.clone());
        }
        Ok(schedule)
    }
    pub(super) fn archive_settings(&self) -> Result<&MarketArchiveSettings> {
        let archive = self
            .market_archive
            .as_ref()
            .ok_or("archive_config_missing")?;
        archive.validate()?;
        Ok(archive)
    }

    pub(crate) fn disk_space_health(&self) -> super::operational_health::DiskSpaceHealth {
        let path = self
            .sessions_root
            .as_deref()
            .unwrap_or(self.directory.as_path());
        super::operational_health::disk_space_at(
            path,
            self.alert_low_disk_free_mb.saturating_mul(1024 * 1024),
            self.alert_low_disk_free_percent,
        )
    }

    /// Log each sleeve whose one trade may risk more than its daily loss
    /// limit. The book still runs: sizing caps every buy at the sleeve's
    /// daily loss room. `planner config-check` refuses such a file.
    pub(crate) fn log_trade_risk_above_loss_limit(&self) {
        for (sleeve, risk, loss) in self.sleeves.trade_risk_above_loss_limit() {
            eprintln!(
                "sleeve_trade_risk_above_loss_limit sleeve={} risk_per_trade_bps={risk} loss_bps={loss} capped_by=daily_loss_room",
                sleeve.as_str()
            );
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        self.execution.validate()?;
        if let Some(archive) = &self.market_archive {
            archive.validate()?;
        }
        if self.history_preparation_start_minute >= self.history_preparation_cutoff_minute
            || self.history_preparation_cutoff_minute >= 555
        {
            return Err("invalid_preparation_window".into());
        }
        if self.daily_history_sessions < 21 {
            return Err("invalid_daily_history_sessions".into());
        }
        self.history_download.validate()?;
        self.dashboard.validate()?;
        if !(1..=86_400_000).contains(&self.universe_prepare_retry_ms)
            || !(1..=MAX_IDLE_POLL_INTERVAL_MS).contains(&self.idle_poll_interval_ms)
            || !(1..=120_000).contains(&self.market_data_transport.http_timeout_ms)
            || !(1..=60_000).contains(&self.storage.read_journal_busy_timeout_ms)
            || !(1..=300_000).contains(&self.dashboard.refresh_interval_ms)
        {
            return Err(Fail::new("invalid_runtime_timing_settings").into());
        }
        self.paper_costs
            .as_ref()
            .ok_or("paper_costs_required")?
            .validate()?;
        self.sleeves.validate(self.execution.session_end_minute)?;
        if self
            .paper_costs_by_segment
            .contains_key(&nivra_core::market::Segment::NseEq)
        {
            // Cash always uses `paper_costs`; a duplicate NSE_EQ schedule would
            // be silently ignored, so refuse it instead.
            return Err("paper_costs_by_segment_invalid".into());
        }
        for fees in self.paper_costs_by_segment.values() {
            fees.validate()?;
        }
        self.quote_keys.validate()?;
        self.index_feeds.validate(&self.quote_keys)?;
        self.nifty_options.validate()?;
        if self.nifty_options.enabled {
            // Options need their own F&O fee schedule and an admitted NSE_FO
            // quote-key prefix; never borrow the cash 5/7 bps policy.
            if !self
                .paper_costs_by_segment
                .contains_key(&nivra_core::market::Segment::NseFo)
            {
                return Err("nifty_options_fee_schedule_required".into());
            }
            if !self
                .quote_keys
                .prefixes
                .iter()
                .any(|prefix| prefix == "NSE_FO|")
            {
                return Err("nifty_options_quote_keys_required".into());
            }
        }
        if self
            .paper_cost_transition
            .as_ref()
            .is_some_and(|transition| {
                !transition.prior_config.is_absolute() || transition.source_session > self.session
            })
        {
            return Err("paper_cost_transition_invalid".into());
        }
        // Holidays come from reviewed exchange circulars and nothing else.
        // Every installed record carries a circular, and the newest loaded
        // record is the configured circular, so no file can claim dates nobody
        // verified.
        verified_calendar_for(
            &self.calendar_source,
            self.calendar_file.as_deref(),
            &self.calendar_files,
        )?;
        // Preserve account authority while accepting configured session dates.
        if self.model_readiness_check_interval_ms <= 0
            || self.history_preparation_check_interval_ms <= 0
            || self.history_preparation_retry_ms < 0
            || self.history_preparation_failed_retry_ms <= 0
            || self.alert_stale_minutes == 0
            || self.alert_stale_minutes > 1440
            || !(1..=50).contains(&self.alert_low_disk_free_percent)
            || !(64..=1_048_576).contains(&self.alert_low_disk_free_mb)
            || self.account != "tharun-upstox"
            || self.previous_session >= self.session
            || !["model_planner_v1", "model_abstain"].contains(&self.strategy.as_str())
            || self.read_scope != "upstox-market-tharun-upstox"
        {
            return Err(Fail::new("invalid_paper_mandate").into());
        }
        Ok(())
    }
}

/// An NSE circular number: `NSE/CMTR/` and up to eight digits, the form the
/// exchange publishes. Never a free-form claim, a date or a provider name.
fn nse_circular(source: &str) -> bool {
    source.strip_prefix("NSE/CMTR/").is_some_and(|digits| {
        (1..=8).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn calendar_file_overlays_compiled_year_and_stacks_more_years() {
        let dir = tempfile::tempdir().unwrap();
        let y2027 = dir.path().join("nse-calendar-2027.json");
        let y2028 = dir.path().join("nse-calendar-2028.json");
        // Fixture dates in temporary files: never shipped calendar data and
        // makes no claim about a real NSE holiday.
        std::fs::write(
            &y2027,
            br#"{"source":"NSE/CMTR/90001","valid_from":"2027-01-01","valid_to":"2027-12-31","holidays":["2027-02-15"],"special":{},"synthetic":false}"#,
        )
        .unwrap();
        std::fs::write(
            &y2028,
            br#"{"source":"NSE/CMTR/90002","valid_from":"2028-01-01","valid_to":"2028-12-31","holidays":[],"special":{},"synthetic":false}"#,
        )
        .unwrap();
        let mut c = super::super::e2e_tests::config(dir.path());
        c.calendar_file = Some(y2027.clone());
        c.calendar_source = "NSE/CMTR/90001".into();
        c.validate().unwrap();
        assert!(c.is_trading_day("2026-12-31".parse().unwrap()).unwrap());
        assert!(c.is_trading_day("2027-01-04".parse().unwrap()).unwrap());
        let mut rolling = c.clone();
        rolling.session = "2027-01-04".parse().unwrap();
        rolling.previous_session = "2026-12-31".parse().unwrap();
        rolling.validate().unwrap();
        assert_eq!(
            rolling
                .next_sessions("2026-12-31".parse().unwrap())
                .unwrap()
                .0,
            "2027-01-04".parse().unwrap()
        );
        let coverage = rolling
            .calendar_coverage_at("2026-12-30".parse().unwrap())
            .unwrap();
        assert_eq!(coverage.source, "NSE/CMTR/90001");
        assert_eq!(coverage.covered_from, "2026-01-01");
        assert_eq!(coverage.covered_to, "2027-12-31");
        assert!(!coverage.expiring);
        // Multiple annual files stack chronologically; the newest circular
        // names the merged calendar.
        c.calendar_file = None;
        c.calendar_files = vec![y2028.clone(), y2027];
        c.calendar_source = "NSE/CMTR/90002".into();
        c.validate().unwrap();
        assert!(c.is_trading_day("2026-12-31".parse().unwrap()).unwrap());
        assert!(c.is_trading_day("2028-01-04".parse().unwrap()).unwrap());
        assert_eq!(
            c.calendar_coverage_at("2026-12-30".parse().unwrap())
                .unwrap()
                .covered_to,
            "2028-12-31"
        );
        // A missing year between installed calendars is a gap, never a forecast.
        let y2029 = dir.path().join("nse-calendar-2029.json");
        std::fs::write(
            &y2029,
            br#"{"source":"NSE/CMTR/90003","valid_from":"2029-01-01","valid_to":"2029-12-31","holidays":[],"special":{},"synthetic":false}"#,
        )
        .unwrap();
        c.calendar_files = vec![y2029];
        c.calendar_source = "NSE/CMTR/90003".into();
        assert_eq!(
            c.validate().unwrap_err().to_string(),
            "calendar_coverage_gap"
        );
    }
}
