//! Versioned recorded bid/ask spread model for candle backtests.
//!
//! Candles carry no bid or ask, so a flat slippage assumption flatters thin
//! stocks and far-from-the-money options. This module estimates median full
//! bid/ask spreads (in basis points of mid-price) from recorded two-sided
//! quotes, bucketed by instrument or liquidity tier and IST time of day for
//! cash equities, and by premium band, strike offset from ATM and days to
//! expiry for options.
//!
//! Lookup helpers return full bid/ask spread in basis points (`1x` normal or
//! `2x` adverse) and one-way half-spread basis points for per-leg candle fills.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
};

/// Current serialized schema version of [`SpreadModel`].
pub const SPREAD_MODEL_VERSION: u32 = 1;

/// First calendar date recorded quotes began on the paper host.
pub const RECORDING_START_DATE: &str = "2026-11-25";

/// Session threshold below which the model's caveat warns specifically about
/// small sample size and limited volatile-day coverage.
pub const SMALL_SESSION_THRESHOLD: usize = 20;

/// Conservative fallback full bid/ask spread in bps when no cash quotes were
/// recorded.
pub const DEFAULT_CASH_FALLBACK_BPS: f64 = 10.0;

/// Conservative fallback full bid/ask spread in bps when no option quotes were
/// recorded.
pub const DEFAULT_OPTION_FALLBACK_BPS: f64 = 40.0;

/// Upper bound on any valid spread value (100% of mid-price).
const MAX_SPREAD_BPS: f64 = 10_000.0;

/// IST minute boundaries for NSE continuous cash session (09:15–15:30 IST).
/// - Open: before 09:45 IST (minute < 585), including daily bar midnight stamps.
/// - Mid: 09:45–14:59 IST (585..900).
/// - Close: 15:00 IST onward (minute >= 900).
const OPEN_END_MINUTE: u32 = 585;
const CLOSE_START_MINUTE: u32 = 900;

/// Traded-value thresholds (in paise) for cash liquidity tiers.
/// ₹10 Cr = 10,000,000,000 paise; ₹1 Cr = 1,000,000,000 paise.
const LIQUID_TRADED_VALUE_PAISE: i64 = 10_000_000_000;
const MID_TRADED_VALUE_PAISE: i64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpreadModelError {
    UnsupportedVersion,
    InvalidModel,
}

impl fmt::Display for SpreadModelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedVersion => "spread_model_version_unsupported",
            Self::InvalidModel => "spread_model_invalid",
        })
    }
}

impl Error for SpreadModelError {}

/// Multiplier applied when sizing fills at normal (`1x`) or adverse (`2x`)
/// spread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpreadScale {
    Normal,
    Double,
}

impl SpreadScale {
    pub const fn factor(self) -> f64 {
        match self {
            Self::Normal => 1.0,
            Self::Double => 2.0,
        }
    }
}

/// IST time-of-day bucket for cash equities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeOfDayBucket {
    Open,
    Mid,
    Close,
}

impl TimeOfDayBucket {
    pub const fn from_ist_minute(ist_minute: u32) -> Self {
        if ist_minute < OPEN_END_MINUTE {
            Self::Open
        } else if ist_minute < CLOSE_START_MINUTE {
            Self::Mid
        } else {
            Self::Close
        }
    }
}

/// Liquidity tier inferred from an instrument's peak observed session traded
/// value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiquidityTier {
    Liquid,
    Mid,
    Thin,
}

impl LiquidityTier {
    pub const fn from_traded_value_paise(traded_value_paise: i64) -> Self {
        if traded_value_paise >= LIQUID_TRADED_VALUE_PAISE {
            Self::Liquid
        } else if traded_value_paise >= MID_TRADED_VALUE_PAISE {
            Self::Mid
        } else {
            Self::Thin
        }
    }
}

/// Option premium band based on mid-price in paise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiumBand {
    /// Below ₹25 (< 2,500 paise).
    Low,
    /// ₹25 to < ₹100 (2,500..10,000 paise).
    Mid,
    /// ₹100 to < ₹250 (10,000..25,000 paise).
    High,
    /// ₹250 and above (>= 25,000 paise).
    Deep,
}

impl PremiumBand {
    pub const fn from_paise(premium_paise: i64) -> Self {
        if premium_paise < 2_500 {
            Self::Low
        } else if premium_paise < 10_000 {
            Self::Mid
        } else if premium_paise < 25_000 {
            Self::High
        } else {
            Self::Deep
        }
    }
}

/// Option distance from ATM in strike-ladder steps (`offset.abs()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoneynessBucket {
    /// At the money (`|offset| == 0`).
    Atm,
    /// One to two strikes from ATM (`1 <= |offset| <= 2`).
    Near,
    /// Three or more strikes from ATM (`|offset| >= 3`).
    Far,
}

impl MoneynessBucket {
    pub const fn from_offset(strike_offset: i64) -> Self {
        match strike_offset.unsigned_abs() {
            0 => Self::Atm,
            1 | 2 => Self::Near,
            _ => Self::Far,
        }
    }
}

/// Option days-to-expiry bucket (`(expiry - session).num_days()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DteBucket {
    /// 0 DTE (expiry day).
    ExpiryDay,
    /// 1–2 DTE.
    Short,
    /// 3–7 DTE (weekly).
    Medium,
    /// > 7 DTE (farther weekly / monthly).
    Long,
}

impl DteBucket {
    pub const fn from_dte(dte: i64) -> Self {
        if dte <= 0 {
            Self::ExpiryDay
        } else if dte <= 2 {
            Self::Short
        } else if dte <= 7 {
            Self::Medium
        } else {
            Self::Long
        }
    }
}

/// Median full bid/ask spread (bps) and sample count for a single bucket.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpreadBucketStats {
    pub median_spread_bps: f64,
    pub observations: u64,
}

/// Cash equity spreads by IST time-of-day bucket with a bucket-level fallback.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeOfDaySpreads {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid_bps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_bps: Option<f64>,
    pub fallback_bps: f64,
    pub observations: u64,
}

impl TimeOfDaySpreads {
    fn lookup(&self, bucket: TimeOfDayBucket) -> f64 {
        match bucket {
            TimeOfDayBucket::Open => self.open_bps,
            TimeOfDayBucket::Mid => self.mid_bps,
            TimeOfDayBucket::Close => self.close_bps,
        }
        .unwrap_or(self.fallback_bps)
    }

    fn validate(&self) -> Result<(), SpreadModelError> {
        for value in [self.open_bps, self.mid_bps, self.close_bps]
            .into_iter()
            .flatten()
        {
            validate_bps(value)?;
        }
        validate_bps(self.fallback_bps)
    }
}

/// Cash equity spread lookup table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CashSpreadTable {
    pub by_instrument: BTreeMap<String, TimeOfDaySpreads>,
    pub instrument_tiers: BTreeMap<String, LiquidityTier>,
    pub by_tier: BTreeMap<LiquidityTier, TimeOfDaySpreads>,
    pub by_time_of_day: TimeOfDaySpreads,
    pub fallback_bps: f64,
    pub observations: u64,
}

impl CashSpreadTable {
    fn validate(&self) -> Result<(), SpreadModelError> {
        validate_bps(self.fallback_bps)?;
        self.by_time_of_day.validate()?;
        for entry in self.by_instrument.values() {
            entry.validate()?;
        }
        for entry in self.by_tier.values() {
            entry.validate()?;
        }
        Ok(())
    }
}

/// Full 3D option spread bucket: `(premium, moneyness, dte)`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionSpreadBucket {
    pub premium: PremiumBand,
    pub moneyness: MoneynessBucket,
    pub dte: DteBucket,
    pub median_spread_bps: f64,
    pub observations: u64,
}

/// Coarser 2D option spread fallback bucket: `(premium, moneyness)`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionPremiumMoneynessBucket {
    pub premium: PremiumBand,
    pub moneyness: MoneynessBucket,
    pub median_spread_bps: f64,
    pub observations: u64,
}

/// Option spread lookup table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptionSpreadTable {
    pub buckets: Vec<OptionSpreadBucket>,
    pub by_premium_moneyness: Vec<OptionPremiumMoneynessBucket>,
    pub by_premium: BTreeMap<PremiumBand, SpreadBucketStats>,
    pub fallback_bps: f64,
    pub observations: u64,
}

impl OptionSpreadTable {
    fn validate(&self) -> Result<(), SpreadModelError> {
        validate_bps(self.fallback_bps)?;
        for b in &self.buckets {
            validate_bps(b.median_spread_bps)?;
        }
        for b in &self.by_premium_moneyness {
            validate_bps(b.median_spread_bps)?;
        }
        for b in self.by_premium.values() {
            validate_bps(b.median_spread_bps)?;
        }
        Ok(())
    }
}

/// Versioned, JSON-serializable bid/ask spread model measured from recorded
/// quotes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpreadModel {
    pub version: u32,
    pub sessions: Vec<NaiveDate>,
    pub session_count: usize,
    pub caveat: String,
    pub dropped_quotes: u64,
    pub cash: CashSpreadTable,
    pub options: OptionSpreadTable,
}

impl SpreadModel {
    /// Validate schema version, session count consistency, caveat presence and
    /// finite non-negative spread bounds.
    pub fn validate(&self) -> Result<(), SpreadModelError> {
        if self.version != SPREAD_MODEL_VERSION {
            return Err(SpreadModelError::UnsupportedVersion);
        }
        if self.session_count != self.sessions.len() || self.caveat.trim().is_empty() {
            return Err(SpreadModelError::InvalidModel);
        }
        if self.sessions.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(SpreadModelError::InvalidModel);
        }
        self.cash.validate()?;
        self.options.validate()?;
        Ok(())
    }

    /// Estimate a versioned [`SpreadModel`] from cash and option quote samples.
    pub fn estimate(cash: &[CashQuoteSample], options: &[OptionQuoteSample]) -> Self {
        let mut estimator = SpreadEstimator::default();
        for sample in cash {
            estimator.observe_cash(sample.clone());
        }
        for sample in options {
            estimator.observe_option(*sample);
        }
        estimator.finish()
    }

    /// Full bid/ask spread in basis points for a cash equity at `1x` normal
    /// scale. Cascades from instrument+time-of-day -> instrument fallback ->
    /// instrument liquidity tier -> overall time-of-day -> overall fallback.
    pub fn cash_spread_bps(&self, key: &str, ist_minute: u32) -> f64 {
        let tod = TimeOfDayBucket::from_ist_minute(ist_minute);
        if let Some(inst) = self.cash.by_instrument.get(key) {
            return inst.lookup(tod);
        }
        if let Some(tier) = self.cash.instrument_tiers.get(key)
            && let Some(spreads) = self.cash.by_tier.get(tier)
        {
            return spreads.lookup(tod);
        }
        self.cash.by_time_of_day.lookup(tod)
    }

    /// Full bid/ask spread in basis points for a cash equity liquidity tier at
    /// `1x` normal scale.
    pub fn cash_spread_bps_for_tier(&self, tier: LiquidityTier, ist_minute: u32) -> f64 {
        let tod = TimeOfDayBucket::from_ist_minute(ist_minute);
        if let Some(spreads) = self.cash.by_tier.get(&tier) {
            return spreads.lookup(tod);
        }
        self.cash.by_time_of_day.lookup(tod)
    }

    /// Full bid/ask spread in basis points for a cash equity scaled by `1x` or
    /// `2x`.
    pub fn cash_spread_bps_scaled(&self, key: &str, ist_minute: u32, scale: SpreadScale) -> f64 {
        round_bps(self.cash_spread_bps(key, ist_minute) * scale.factor())
    }

    /// One-way half-spread in basis points for a single cash equity leg
    /// (buy above open, sell below open) at `1x` or `2x` scale.
    pub fn cash_half_spread_bps(&self, key: &str, ist_minute: u32, scale: SpreadScale) -> f64 {
        round_bps(self.cash_spread_bps(key, ist_minute) * 0.5 * scale.factor())
    }

    /// Full bid/ask spread in basis points for an option at `1x` normal scale.
    /// Cascades from `(premium, moneyness, dte)` -> `(premium, moneyness)` ->
    /// `premium` -> overall fallback.
    pub fn option_spread_bps(&self, premium_paise: i64, strike_offset: i64, dte: i64) -> f64 {
        let premium = PremiumBand::from_paise(premium_paise);
        let moneyness = MoneynessBucket::from_offset(strike_offset);
        let dte_bucket = DteBucket::from_dte(dte);
        if let Some(bucket) = self
            .options
            .buckets
            .iter()
            .find(|b| b.premium == premium && b.moneyness == moneyness && b.dte == dte_bucket)
        {
            return bucket.median_spread_bps;
        }
        if let Some(bucket) = self
            .options
            .by_premium_moneyness
            .iter()
            .find(|b| b.premium == premium && b.moneyness == moneyness)
        {
            return bucket.median_spread_bps;
        }
        if let Some(stats) = self.options.by_premium.get(&premium) {
            return stats.median_spread_bps;
        }
        self.options.fallback_bps
    }

    /// Full bid/ask spread in basis points for an option scaled by `1x` or `2x`.
    pub fn option_spread_bps_scaled(
        &self,
        premium_paise: i64,
        strike_offset: i64,
        dte: i64,
        scale: SpreadScale,
    ) -> f64 {
        round_bps(self.option_spread_bps(premium_paise, strike_offset, dte) * scale.factor())
    }

    /// One-way half-spread in basis points for a single option leg (buy above
    /// open/mid, sell below open/mid) at `1x` or `2x` scale.
    pub fn option_half_spread_bps(
        &self,
        premium_paise: i64,
        strike_offset: i64,
        dte: i64,
        scale: SpreadScale,
    ) -> f64 {
        round_bps(self.option_spread_bps(premium_paise, strike_offset, dte) * 0.5 * scale.factor())
    }
}

/// One recorded cash equity quote sample.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CashQuoteSample {
    pub session: NaiveDate,
    pub instrument_key: String,
    pub ist_minute: u32,
    pub bid_paise: i64,
    pub ask_paise: i64,
    /// Optional cumulative session traded value (`ltp * volume`) in paise,
    /// used to classify the instrument into a [`LiquidityTier`].
    pub traded_value_paise: Option<i64>,
}

/// One recorded option quote sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionQuoteSample {
    pub session: NaiveDate,
    pub strike_offset: i64,
    pub dte: i64,
    pub bid_paise: i64,
    pub ask_paise: i64,
}

/// Full bid/ask spread in basis points for a `(bid_paise, ask_paise)` touch.
/// Returns `None` for zero, negative or crossed quotes (`ask < bid`).
pub fn quote_spread_bps(bid_paise: i64, ask_paise: i64) -> Option<f64> {
    if bid_paise <= 0 || ask_paise <= 0 || ask_paise < bid_paise {
        return None;
    }
    let diff = (ask_paise - bid_paise) as f64;
    let mid = (bid_paise as f64 + ask_paise as f64) * 0.5;
    if !mid.is_finite() || mid <= 0.0 {
        return None;
    }
    let bps = (diff / mid) * 10_000.0;
    if bps.is_finite() && bps <= MAX_SPREAD_BPS {
        Some(bps)
    } else {
        None
    }
}

/// Streaming pure estimator that accumulates cash and option quote observations
/// and produces a versioned [`SpreadModel`].
#[derive(Default)]
pub struct SpreadEstimator {
    sessions: BTreeSet<NaiveDate>,
    dropped_quotes: u64,
    cash_observations: u64,
    cash_all: Vec<f64>,
    cash_by_tod: BTreeMap<TimeOfDayBucket, Vec<f64>>,
    cash_by_inst: BTreeMap<String, BTreeMap<TimeOfDayBucket, Vec<f64>>>,
    cash_peak_traded_value: BTreeMap<String, i64>,
    option_observations: u64,
    option_all: Vec<f64>,
    option_by_3d: BTreeMap<(PremiumBand, MoneynessBucket, DteBucket), Vec<f64>>,
    option_by_2d: BTreeMap<(PremiumBand, MoneynessBucket), Vec<f64>>,
    option_by_1d: BTreeMap<PremiumBand, Vec<f64>>,
}

impl SpreadEstimator {
    /// Observe one cash quote. Returns `true` if kept, `false` if dropped
    /// because the quote was zero, negative or crossed.
    pub fn observe_cash(&mut self, sample: CashQuoteSample) -> bool {
        let Some(bps) = quote_spread_bps(sample.bid_paise, sample.ask_paise) else {
            self.dropped_quotes += 1;
            return false;
        };
        let tod = TimeOfDayBucket::from_ist_minute(sample.ist_minute);
        self.sessions.insert(sample.session);
        self.cash_observations += 1;
        self.cash_all.push(bps);
        self.cash_by_tod.entry(tod).or_default().push(bps);
        self.cash_by_inst
            .entry(sample.instrument_key.clone())
            .or_default()
            .entry(tod)
            .or_default()
            .push(bps);
        let value = sample.traded_value_paise.unwrap_or(0).max(0);
        self.cash_peak_traded_value
            .entry(sample.instrument_key)
            .and_modify(|peak| *peak = (*peak).max(value))
            .or_insert(value);
        true
    }

    /// Observe one option quote. Returns `true` if kept, `false` if dropped
    /// because the quote was zero, negative or crossed.
    pub fn observe_option(&mut self, sample: OptionQuoteSample) -> bool {
        let Some(bps) = quote_spread_bps(sample.bid_paise, sample.ask_paise) else {
            self.dropped_quotes += 1;
            return false;
        };
        let mid_paise = sample
            .bid_paise
            .saturating_add(sample.ask_paise)
            .div_euclid(2);
        let premium = PremiumBand::from_paise(mid_paise);
        let moneyness = MoneynessBucket::from_offset(sample.strike_offset);
        let dte = DteBucket::from_dte(sample.dte);
        self.sessions.insert(sample.session);
        self.option_observations += 1;
        self.option_all.push(bps);
        self.option_by_3d
            .entry((premium, moneyness, dte))
            .or_default()
            .push(bps);
        self.option_by_2d
            .entry((premium, moneyness))
            .or_default()
            .push(bps);
        self.option_by_1d.entry(premium).or_default().push(bps);
        true
    }

    /// Finalize all medians, liquidity tiers, fallbacks and the weakness caveat.
    pub fn finish(mut self) -> SpreadModel {
        let sessions: Vec<NaiveDate> = self.sessions.into_iter().collect();
        let session_count = sessions.len();

        let cash_fallback = median(&mut self.cash_all).unwrap_or(DEFAULT_CASH_FALLBACK_BPS);
        let cash_by_time_of_day = build_tod_spreads(&mut self.cash_by_tod, cash_fallback);

        let instrument_tiers: BTreeMap<String, LiquidityTier> = self
            .cash_peak_traded_value
            .into_iter()
            .map(|(key, peak)| (key, LiquidityTier::from_traded_value_paise(peak)))
            .collect();

        let mut tier_buckets: BTreeMap<LiquidityTier, BTreeMap<TimeOfDayBucket, Vec<f64>>> =
            BTreeMap::new();
        let mut by_instrument = BTreeMap::new();
        for (key, mut tod_map) in self.cash_by_inst {
            let tier = instrument_tiers
                .get(&key)
                .copied()
                .unwrap_or(LiquidityTier::Thin);
            for (&tod, values) in &tod_map {
                tier_buckets
                    .entry(tier)
                    .or_default()
                    .entry(tod)
                    .or_default()
                    .extend_from_slice(values);
            }
            let spreads = build_tod_spreads(&mut tod_map, cash_fallback);
            by_instrument.insert(key, spreads);
        }

        let by_tier: BTreeMap<LiquidityTier, TimeOfDaySpreads> = tier_buckets
            .into_iter()
            .map(|(tier, mut tod_map)| (tier, build_tod_spreads(&mut tod_map, cash_fallback)))
            .collect();

        let option_fallback = median(&mut self.option_all).unwrap_or(DEFAULT_OPTION_FALLBACK_BPS);
        let buckets: Vec<OptionSpreadBucket> = self
            .option_by_3d
            .into_iter()
            .filter_map(|((premium, moneyness, dte), mut values)| {
                let observations = values.len() as u64;
                let median_spread_bps = median(&mut values)?;
                Some(OptionSpreadBucket {
                    premium,
                    moneyness,
                    dte,
                    median_spread_bps,
                    observations,
                })
            })
            .collect();
        let by_premium_moneyness: Vec<OptionPremiumMoneynessBucket> = self
            .option_by_2d
            .into_iter()
            .filter_map(|((premium, moneyness), mut values)| {
                let observations = values.len() as u64;
                let median_spread_bps = median(&mut values)?;
                Some(OptionPremiumMoneynessBucket {
                    premium,
                    moneyness,
                    median_spread_bps,
                    observations,
                })
            })
            .collect();
        let by_premium: BTreeMap<PremiumBand, SpreadBucketStats> = self
            .option_by_1d
            .into_iter()
            .filter_map(|(premium, mut values)| {
                let observations = values.len() as u64;
                let median_spread_bps = median(&mut values)?;
                Some((
                    premium,
                    SpreadBucketStats {
                        median_spread_bps,
                        observations,
                    },
                ))
            })
            .collect();

        let caveat = build_caveat(
            session_count,
            self.cash_observations,
            self.option_observations,
        );

        SpreadModel {
            version: SPREAD_MODEL_VERSION,
            sessions,
            session_count,
            caveat,
            dropped_quotes: self.dropped_quotes,
            cash: CashSpreadTable {
                by_instrument,
                instrument_tiers,
                by_tier,
                by_time_of_day: cash_by_time_of_day,
                fallback_bps: cash_fallback,
                observations: self.cash_observations,
            },
            options: OptionSpreadTable {
                buckets,
                by_premium_moneyness,
                by_premium,
                fallback_bps: option_fallback,
                observations: self.option_observations,
            },
        }
    }
}

fn build_caveat(session_count: usize, cash_obs: u64, option_obs: u64) -> String {
    let mut parts = Vec::new();
    if session_count == 0 {
        parts.push(format!(
            "No recorded quote sessions observed (recording began {RECORDING_START_DATE}); all lookups use conservative fallback defaults."
        ));
    } else if session_count < SMALL_SESSION_THRESHOLD {
        parts.push(format!(
            "Measured from only {session_count} recorded session(s) (recording began {RECORDING_START_DATE}); it has seen few volatile days and may understate stress spreads."
        ));
    } else {
        parts.push(format!(
            "Measured from {session_count} recorded sessions (recording began {RECORDING_START_DATE}); unobserved instruments, circuit events and tail volatility fall back to bucket medians."
        ));
    }
    if cash_obs == 0 {
        parts.push("No cash equity quotes recorded; cash lookups use fallback defaults.".into());
    }
    if option_obs == 0 {
        parts.push("No option quotes recorded; option lookups use fallback defaults.".into());
    }
    parts.join(" ")
}

fn build_tod_spreads(
    tod_map: &mut BTreeMap<TimeOfDayBucket, Vec<f64>>,
    default_fallback: f64,
) -> TimeOfDaySpreads {
    let mut combined = Vec::new();
    for values in tod_map.values() {
        combined.extend_from_slice(values);
    }
    let observations = combined.len() as u64;
    let fallback_bps = median(&mut combined).unwrap_or(default_fallback);
    let open_bps = tod_map
        .get_mut(&TimeOfDayBucket::Open)
        .and_then(|v| median(v));
    let mid_bps = tod_map
        .get_mut(&TimeOfDayBucket::Mid)
        .and_then(|v| median(v));
    let close_bps = tod_map
        .get_mut(&TimeOfDayBucket::Close)
        .and_then(|v| median(v));
    TimeOfDaySpreads {
        open_bps,
        mid_bps,
        close_bps,
        fallback_bps,
        observations,
    }
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    let raw = if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) * 0.5
    };
    Some(round_bps(raw))
}

fn round_bps(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn validate_bps(value: f64) -> Result<(), SpreadModelError> {
    if value.is_finite() && (0.0..=MAX_SPREAD_BPS).contains(&value) {
        Ok(())
    } else {
        Err(SpreadModelError::InvalidModel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    #[test]
    fn estimator_measures_cash_and_option_buckets_drops_invalid_quotes_and_scales_1x_vs_2x() {
        let s1 = d("2026-11-25");
        let s2 = d("2026-11-26");

        let cash = vec![
            // Liquid stock: tight spread at mid (~10 bps), wider at open (~20 bps).
            CashQuoteSample {
                session: s1,
                instrument_key: "NSE_EQ|LIQ".into(),
                ist_minute: 560, // Open (09:20)
                bid_paise: 9_990,
                ask_paise: 10_010, // 20 / 10000 = 20 bps
                traded_value_paise: Some(20_000_000_000),
            },
            CashQuoteSample {
                session: s1,
                instrument_key: "NSE_EQ|LIQ".into(),
                ist_minute: 660, // Mid (11:00)
                bid_paise: 9_995,
                ask_paise: 10_005, // 10 bps
                traded_value_paise: Some(20_000_000_000),
            },
            CashQuoteSample {
                session: s2,
                instrument_key: "NSE_EQ|LIQ".into(),
                ist_minute: 910, // Close (15:10)
                bid_paise: 9_992,
                ask_paise: 10_008, // 16 bps
                traded_value_paise: Some(20_000_000_000),
            },
            // Thin stock: wide spread (~100 bps at mid).
            CashQuoteSample {
                session: s1,
                instrument_key: "NSE_EQ|THIN".into(),
                ist_minute: 700,
                bid_paise: 9_950,
                ask_paise: 10_050, // 100 bps
                traded_value_paise: Some(50_000_000),
            },
            // Invalid quotes: zero bid, crossed book — must be dropped.
            CashQuoteSample {
                session: s1,
                instrument_key: "NSE_EQ|THIN".into(),
                ist_minute: 700,
                bid_paise: 0,
                ask_paise: 10_000,
                traded_value_paise: Some(50_000_000),
            },
            CashQuoteSample {
                session: s1,
                instrument_key: "NSE_EQ|THIN".into(),
                ist_minute: 700,
                bid_paise: 10_100,
                ask_paise: 10_000,
                traded_value_paise: Some(50_000_000),
            },
        ];

        let options = vec![
            // ATM High premium (~₹100), 3 DTE: 40 bps full spread (bid 9980, ask 10020).
            OptionQuoteSample {
                session: s1,
                strike_offset: 0,
                dte: 3,
                bid_paise: 9_980,
                ask_paise: 10_020,
            },
            // Far OTM Low premium (~₹10), 0 DTE: 400 bps full spread (bid 980, ask 1020).
            OptionQuoteSample {
                session: s2,
                strike_offset: 3,
                dte: 0,
                bid_paise: 980,
                ask_paise: 1_020,
            },
            // Crossed option quote: dropped.
            OptionQuoteSample {
                session: s2,
                strike_offset: 0,
                dte: 3,
                bid_paise: 10_200,
                ask_paise: 10_000,
            },
        ];

        let model = SpreadModel::estimate(&cash, &options);
        model.validate().unwrap();
        assert_eq!(model.version, SPREAD_MODEL_VERSION);
        assert_eq!(model.sessions, vec![s1, s2]);
        assert_eq!(model.session_count, 2);
        assert_eq!(model.dropped_quotes, 3);
        assert_eq!(model.cash.observations, 4);
        assert_eq!(model.options.observations, 2);

        // Cash lookups by instrument + IST time-of-day bucket.
        assert_eq!(model.cash_spread_bps("NSE_EQ|LIQ", 560), 20.0);
        assert_eq!(model.cash_spread_bps("NSE_EQ|LIQ", 660), 10.0);
        assert_eq!(model.cash_spread_bps("NSE_EQ|LIQ", 910), 16.0);
        assert_eq!(model.cash_spread_bps("NSE_EQ|THIN", 700), 100.0);
        // Unseen time-of-day for observed thin stock uses its instrument fallback (100 bps).
        assert_eq!(model.cash_spread_bps("NSE_EQ|THIN", 560), 100.0);
        // Unseen instrument falls back to overall time-of-day median.
        assert_eq!(model.cash_spread_bps("NSE_EQ|UNKNOWN", 560), 20.0);
        // Liquidity tier lookup directly distinguishes liquid vs thin.
        assert_eq!(
            model.cash_spread_bps_for_tier(LiquidityTier::Liquid, 660),
            10.0
        );
        assert_eq!(
            model.cash_spread_bps_for_tier(LiquidityTier::Thin, 700),
            100.0
        );

        // 1x vs 2x scaling (full and half-spread).
        assert_eq!(
            model.cash_spread_bps_scaled("NSE_EQ|LIQ", 660, SpreadScale::Normal),
            10.0
        );
        assert_eq!(
            model.cash_spread_bps_scaled("NSE_EQ|LIQ", 660, SpreadScale::Double),
            20.0
        );
        assert_eq!(
            model.cash_half_spread_bps("NSE_EQ|LIQ", 660, SpreadScale::Normal),
            5.0
        );
        assert_eq!(
            model.cash_half_spread_bps("NSE_EQ|LIQ", 660, SpreadScale::Double),
            10.0
        );

        // Option lookups: ATM vs far-OTM cheap option, plus DTE fallback and 1x/2x scaling.
        assert_eq!(model.option_spread_bps(10_000, 0, 3), 40.0);
        assert_eq!(model.option_spread_bps(1_000, 3, 0), 400.0);
        // Negative strike offset uses absolute distance from ATM.
        assert_eq!(model.option_spread_bps(1_000, -3, 0), 400.0);
        // Unobserved DTE falls back to (premium, moneyness).
        assert_eq!(model.option_spread_bps(10_000, 0, 10), 40.0);
        // Unobserved (premium, moneyness) falls back to premium band.
        assert_eq!(model.option_spread_bps(10_000, 2, 10), 40.0);
        // Unobserved premium band falls back to overall option median ((40 + 400)/2 = 220).
        assert_eq!(model.option_spread_bps(5_000, 1, 1), 220.0);

        assert_eq!(
            model.option_spread_bps_scaled(1_000, 3, 0, SpreadScale::Normal),
            400.0
        );
        assert_eq!(
            model.option_spread_bps_scaled(1_000, 3, 0, SpreadScale::Double),
            800.0
        );
        assert_eq!(
            model.option_half_spread_bps(1_000, 3, 0, SpreadScale::Normal),
            200.0
        );
        assert_eq!(
            model.option_half_spread_bps(1_000, 3, 0, SpreadScale::Double),
            400.0
        );

        // JSON round-trip preserves exact validated model.
        let encoded = serde_json::to_string(&model).unwrap();
        let decoded: SpreadModel = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, model);
        decoded.validate().unwrap();
    }

    #[test]
    fn caveat_flags_small_session_count_and_missing_segments_and_validation_rejects_bad_models() {
        let empty = SpreadModel::estimate(&[], &[]);
        empty.validate().unwrap();
        assert_eq!(empty.session_count, 0);
        assert!(empty.caveat.contains("No recorded quote sessions"));
        assert!(empty.caveat.contains(RECORDING_START_DATE));
        assert!(empty.caveat.contains("No cash equity quotes"));
        assert!(empty.caveat.contains("No option quotes"));
        assert_eq!(
            empty.cash_spread_bps("NSE_EQ|ANY", 600),
            DEFAULT_CASH_FALLBACK_BPS
        );
        assert_eq!(
            empty.option_spread_bps(10_000, 0, 3),
            DEFAULT_OPTION_FALLBACK_BPS
        );

        // Small sample (< 20 sessions): explicitly warns about few volatile days.
        let few = SpreadModel::estimate(
            &[CashQuoteSample {
                session: d("2026-11-25"),
                instrument_key: "NSE_EQ|A".into(),
                ist_minute: 600,
                bid_paise: 10_000,
                ask_paise: 10_010,
                traded_value_paise: None,
            }],
            &[],
        );
        assert!(few.caveat.contains("only 1 recorded session"));
        assert!(few.caveat.contains("few volatile days"));
        assert!(few.caveat.contains(RECORDING_START_DATE));

        // >= 20 sessions: no longer emits "only N" small-sample warning, still states tail caveat.
        let start = d("2026-11-25");
        let many_samples: Vec<_> = (0..22)
            .map(|offset| CashQuoteSample {
                session: start + chrono::Duration::days(offset),
                instrument_key: "NSE_EQ|A".into(),
                ist_minute: 600,
                bid_paise: 10_000,
                ask_paise: 10_010,
                traded_value_paise: None,
            })
            .collect();
        let many = SpreadModel::estimate(&many_samples, &[]);
        assert_eq!(many.session_count, 22);
        assert!(!many.caveat.contains("few volatile days"));
        assert!(many.caveat.contains("22 recorded sessions"));

        // Validation rejects unsupported version or tampered session_count.
        let mut bad_version = few.clone();
        bad_version.version = 99;
        assert_eq!(
            bad_version.validate().unwrap_err(),
            SpreadModelError::UnsupportedVersion
        );
        let mut bad_count = few;
        bad_count.session_count = 5;
        assert_eq!(
            bad_count.validate().unwrap_err(),
            SpreadModelError::InvalidModel
        );
    }
}
