//! Pure numeric helpers for strategy scripts: exact tick prices, IST time,
//! statistics, European option values and bounded rolling windows.
//!
//! Prices that can reach an order are integer paise and never pass through
//! `f64`. Everything else is `f64` analytics: a function that cannot give a
//! finite answer returns `None`, and a plain `f64 -> f64` function propagates
//! NaN. Nothing here panics, reads a clock or does I/O.

use crate::time::Timestamp;
use chrono::{Datelike, TimeZone};
use chrono_tz::Asia::Kolkata;
use rust_decimal::Decimal;
use std::f64::consts::{FRAC_1_SQRT_2, PI, SQRT_2};

// ---- Exact prices ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickRounding {
    Down,
    Up,
    /// A price midway between two ticks rounds up, as fee rounding does.
    Nearest,
}

/// Basis points are read to nine decimals, so this many units make 100%.
const BPS_DECIMALS: u32 = 9;
const BPS_UNITS_PER_ONE: i128 = 10_000 * 10i128.pow(BPS_DECIMALS);

/// Put a price on the tick grid. The result is always a valid price: a
/// positive multiple of the tick.
pub fn round_tick_paise(
    price_paise: i64,
    tick_paise: i64,
    mode: TickRounding,
) -> Result<i64, &'static str> {
    round_ratio(price_paise.into(), 1, tick_paise, mode)
}

/// `price * (1 + bps / 10_000)` on the tick grid, with one exact rounding.
///
/// `bps` is read as a decimal with nine places. That makes `0.1 + 0.2` mean
/// 0.3, so float noise in the caller's basis points cannot move a directed
/// rounding by a whole tick.
pub fn adjust_tick_paise(
    price_paise: i64,
    bps: f64,
    tick_paise: i64,
    mode: TickRounding,
) -> Result<i64, &'static str> {
    if !bps.is_finite() {
        return Err("bps_not_finite");
    }
    // Two negatives would multiply to a valid-looking price.
    if price_paise <= 0 {
        return Err("price_must_be_positive");
    }
    let bps = Decimal::from_f64_retain(bps)
        .ok_or("bps_out_of_range")?
        .round_dp(BPS_DECIMALS);
    let factor = bps
        .mantissa()
        .checked_mul(10i128.pow(BPS_DECIMALS - bps.scale()))
        .and_then(|units| units.checked_add(BPS_UNITS_PER_ONE))
        .ok_or("bps_out_of_range")?;
    let numerator = i128::from(price_paise)
        .checked_mul(factor)
        .ok_or("price_out_of_range")?;
    round_ratio(numerator, BPS_UNITS_PER_ONE, tick_paise, mode)
}

/// Round `numerator / denominator` paise to the grid. The denominator is at
/// most `BPS_UNITS_PER_ONE`, so a step and twice a remainder fit in `i128`.
fn round_ratio(
    numerator: i128,
    denominator: i128,
    tick_paise: i64,
    mode: TickRounding,
) -> Result<i64, &'static str> {
    if tick_paise <= 0 {
        return Err("tick_must_be_positive");
    }
    if numerator <= 0 {
        return Err("price_must_be_positive");
    }
    let step = denominator * i128::from(tick_paise);
    let (whole, rest) = (numerator / step, numerator % step);
    let up = match mode {
        TickRounding::Down => false,
        TickRounding::Up => rest != 0,
        TickRounding::Nearest => rest * 2 >= step,
    };
    let price = (whole + i128::from(up))
        .checked_mul(tick_paise.into())
        .and_then(|price| i64::try_from(price).ok())
        .ok_or("price_out_of_range")?;
    if price == 0 {
        return Err("price_must_be_positive");
    }
    Ok(price)
}

/// How far `a` is from `b`, in basis points of `b`.
pub fn bps_diff(a: f64, b: f64) -> Option<f64> {
    finite((a - b) / b * 10_000.0)
}

// ---- IST time ----

/// Minutes since IST midnight, 0 to 1439. An instant outside years 1 to 9999
/// gives 0.
pub fn ist_minute(epoch_ms: i64) -> i32 {
    Timestamp::from_epoch_millis(epoch_ms).map_or(0, |at| at.ist_time().minute_of_day() as i32)
}

/// The IST calendar day as `YYYYMMDD`. An instant outside years 1 to 9999
/// gives 0, which is no date.
pub fn ist_day(epoch_ms: i64) -> i32 {
    Timestamp::from_epoch_millis(epoch_ms).map_or(0, |at| {
        let day = at.ist_date().naive_date();
        day.year() * 10_000 + day.month() as i32 * 100 + day.day() as i32
    })
}

/// Epoch milliseconds of `hour:minute:00` IST on the IST day of `epoch_ms`.
pub fn ist_cutoff_ms(epoch_ms: i64, hour: u32, minute: u32) -> Option<i64> {
    let day = Timestamp::from_epoch_millis(epoch_ms).ok()?.ist_date();
    let local = day.naive_date().and_hms_opt(hour, minute, 0)?;
    Some(
        Kolkata
            .from_local_datetime(&local)
            .single()?
            .timestamp_millis(),
    )
}

// ---- Special functions ----

pub fn log1p(x: f64) -> f64 {
    x.ln_1p()
}

pub fn expm1(x: f64) -> f64 {
    x.exp_m1()
}

pub fn hypot(x: f64, y: f64) -> f64 {
    x.hypot(y)
}

pub fn erf(x: f64) -> f64 {
    if x.abs() >= 0.5 {
        return (1.0 - 2.0 * normal_tail(x.abs() * SQRT_2)).copysign(x);
    }
    // Near zero the tail form cancels, so sum the Maclaurin series. Its terms
    // are below one part in 1e17 by the fourteenth for |x| < 0.5.
    let (mut power, mut sum) = (x, x);
    for n in 1..14 {
        let n = f64::from(n);
        power *= -x * x / n;
        sum += power / (2.0 * n + 1.0);
    }
    sum * 2.0 / PI.sqrt()
}

pub fn norm_cdf(x: f64) -> f64 {
    let tail = normal_tail(x.abs());
    if x > 0.0 { 1.0 - tail } else { tail }
}

/// The standard normal quantile of `p`, for `0 < p < 1`. Acklam's rational
/// approximation with one Halley step against `norm_cdf`.
pub fn norm_inv(p: f64) -> Option<f64> {
    if !(p > 0.0 && p < 1.0) {
        return None;
    }
    if p > 0.5 {
        return norm_inv(1.0 - p).map(|x| -x);
    }
    const A: [f64; 6] = [
        -3.969683028665376e1,
        2.209460984245205e2,
        -2.759285104469687e2,
        1.38357751867269e2,
        -3.066479806614716e1,
        2.506628277459239,
    ];
    const B: [f64; 6] = [
        -5.447609879822406e1,
        1.615858368580409e2,
        -1.556989798598866e2,
        6.680131188771972e1,
        -1.328068155288572e1,
        1.0,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-3,
        -3.223964580411365e-1,
        -2.400758277161838,
        -2.549732539343734,
        4.374664141464968,
        2.938163982698783,
    ];
    const D: [f64; 5] = [
        7.784695709041462e-3,
        3.224671290700398e-1,
        2.445134137142996,
        3.754408661907416,
        1.0,
    ];
    let x = if p < 0.02425 {
        let q = (-2.0 * p.ln()).sqrt();
        polynomial(&C, q) / polynomial(&D, q)
    } else {
        let q = p - 0.5;
        q * polynomial(&A, q * q) / polynomial(&B, q * q)
    };
    // Below this the density underflows and the step would be noise.
    if p < 1e-300 {
        return Some(x);
    }
    let step = (norm_cdf(x) - p) / normal_density(x);
    Some(x - step / (1.0 + x * step / 2.0))
}

/// `P(Z > x)` for `x >= 0`, to about 1e-14 of its own size.
///
/// Hart's rational approximation, as given by West (2005), is only that good
/// near the centre: by 7 deviations it is off by 3e-9. From 3 on this uses
/// Laplace's continued fraction, which has converged there in 50 terms.
fn normal_tail(x: f64) -> f64 {
    const N: [f64; 7] = [
        3.52624965998911e-2,
        0.700383064443688,
        6.37396220353165,
        33.912866078383,
        112.079291497871,
        221.213596169931,
        220.206867912376,
    ];
    const D: [f64; 8] = [
        8.83883476483184e-2,
        1.75566716318264,
        16.064177579207,
        86.7807322029461,
        296.564248779674,
        637.333633378831,
        793.826512519948,
        440.413735824752,
    ];
    if x < 3.0 {
        (-x * x / 2.0).exp() * polynomial(&N, x) / polynomial(&D, x)
    } else {
        let fraction = (1..=50).rev().fold(x, |below, n| x + f64::from(n) / below);
        normal_density(x) / fraction
    }
}

fn normal_density(x: f64) -> f64 {
    (-x * x / 2.0).exp() * FRAC_1_SQRT_2 / PI.sqrt()
}

/// Horner evaluation, highest power first.
fn polynomial(coefficients: &[f64], x: f64) -> f64 {
    coefficients.iter().fold(0.0, |sum, c| sum * x + c)
}

fn finite(value: f64) -> Option<f64> {
    value.is_finite().then_some(value)
}

// ---- Statistics ----
//
// Every function returns `None` for too few values, for any non-finite input
// and when the result is undefined, such as a correlation with a constant.

/// Summed as offsets from the first value, so the mean of a constant series is
/// that constant and its variance is exactly zero.
pub fn mean(xs: &[f64]) -> Option<f64> {
    let first = *xs.first()?;
    let offsets: f64 = xs.iter().map(|x| x - first).sum();
    finite(first + offsets / xs.len() as f64)
}

/// Variance with divisor `n - ddof`: 0 for a population, 1 for a sample.
pub fn var(xs: &[f64], ddof: usize) -> Option<f64> {
    let divisor = xs.len().checked_sub(ddof).filter(|n| *n > 0)?;
    let mean = mean(xs)?;
    let squares: f64 = xs.iter().map(|x| (x - mean).powi(2)).sum();
    finite(squares / divisor as f64)
}

pub fn std(xs: &[f64], ddof: usize) -> Option<f64> {
    var(xs, ddof).map(f64::sqrt)
}

pub fn median(xs: &[f64]) -> Option<f64> {
    quantile(xs, 0.5)
}

/// The `q` quantile for `0 <= q <= 1`, interpolated linearly between the two
/// nearest ranks.
pub fn quantile(xs: &[f64], q: f64) -> Option<f64> {
    if xs.is_empty() || !(0.0..=1.0).contains(&q) || xs.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let mut sorted = xs.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    let rank = q * (sorted.len() - 1) as f64;
    let low = sorted[rank.floor() as usize];
    let high = sorted[rank.ceil() as usize];
    finite(low + (high - low) * rank.fract())
}

/// Median absolute deviation from the median, without the 1.4826 normal
/// scaling.
pub fn mad(xs: &[f64]) -> Option<f64> {
    let centre = median(xs)?;
    let deviations: Vec<f64> = xs.iter().map(|x| (x - centre).abs()).collect();
    median(&deviations)
}

/// How many population standard deviations `x` is from the mean of `xs`.
pub fn zscore(x: f64, xs: &[f64]) -> Option<f64> {
    finite((x - mean(xs)?) / std(xs, 0)?)
}

/// Pearson correlation.
pub fn corr(xs: &[f64], ys: &[f64]) -> Option<f64> {
    let m = Moments::of(xs, ys)?;
    finite(m.sxy / (m.sxx.sqrt() * m.syy.sqrt())).map(|r| r.clamp(-1.0, 1.0))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OlsResult {
    pub slope: f64,
    pub intercept: f64,
    /// Share of the variance of `ys` the line explains. Zero for a constant
    /// `ys`, which has none to explain.
    pub r2: f64,
}

/// Least squares fit of `ys = intercept + slope * xs`.
pub fn ols(xs: &[f64], ys: &[f64]) -> Option<OlsResult> {
    let m = Moments::of(xs, ys)?;
    let slope = finite(m.sxy / m.sxx)?;
    Some(OlsResult {
        slope,
        intercept: finite(m.mean_y - slope * m.mean_x)?,
        r2: if m.syy == 0.0 {
            0.0
        } else {
            finite(slope * m.sxy / m.syy)?.clamp(0.0, 1.0)
        },
    })
}

/// Means and centred sums of products of two series of one length.
struct Moments {
    mean_x: f64,
    mean_y: f64,
    sxx: f64,
    sxy: f64,
    syy: f64,
}

impl Moments {
    fn of(xs: &[f64], ys: &[f64]) -> Option<Self> {
        if xs.len() != ys.len() {
            return None;
        }
        let (mean_x, mean_y) = (mean(xs)?, mean(ys)?);
        let (mut sxx, mut sxy, mut syy) = (0.0, 0.0, 0.0);
        for (x, y) in xs.iter().zip(ys) {
            let (dx, dy) = (x - mean_x, y - mean_y);
            sxx += dx * dx;
            sxy += dx * dy;
            syy += dy * dy;
        }
        finite(sxx + syy)?;
        Some(Self {
            mean_x,
            mean_y,
            sxx,
            sxy,
            syy,
        })
    }
}

// ---- European options, Black-Scholes without dividends ----
//
// `t_years` is in years. `rate` and `vol` are annual fractions, 0.065 for
// 6.5%, and `rate` is continuously compounded.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionKind {
    Call,
    Put,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Greeks {
    pub delta: f64,
    pub gamma: f64,
    /// Change in value per year of passing time. Divide by 365 for a day.
    pub theta: f64,
    /// Change in value per 1.0 of volatility. Divide by 100 for one point.
    pub vega: f64,
}

/// At expiry or at zero volatility this is the discounted intrinsic value.
pub fn bs_price(
    kind: OptionKind,
    spot: f64,
    strike: f64,
    t_years: f64,
    rate: f64,
    vol: f64,
) -> Option<f64> {
    let strike = discounted_strike(spot, strike, t_years, rate)?;
    if !(vol.is_finite() && vol >= 0.0) {
        return None;
    }
    finite(black_value(kind, spot, strike, vol * t_years.sqrt()))
}

/// `None` at expiry and at zero volatility, where the greeks are undefined.
pub fn bs_greeks(
    kind: OptionKind,
    spot: f64,
    strike: f64,
    t_years: f64,
    rate: f64,
    vol: f64,
) -> Option<Greeks> {
    let strike = discounted_strike(spot, strike, t_years, rate)?;
    let root_t = t_years.sqrt();
    let deviation = vol * root_t;
    if !(deviation.is_finite() && deviation > 0.0) {
        return None;
    }
    let (d1, d2) = d1_d2(spot, strike, deviation);
    let density = normal_density(d1);
    let decay = -spot * density * vol / (2.0 * root_t);
    let (delta, carry) = match kind {
        OptionKind::Call => (norm_cdf(d1), -rate * strike * norm_cdf(d2)),
        OptionKind::Put => (-norm_cdf(-d1), rate * strike * norm_cdf(-d2)),
    };
    Some(Greeks {
        delta: finite(delta)?,
        gamma: finite(density / (spot * deviation))?,
        theta: finite(decay + carry)?,
        vega: finite(spot * density * root_t)?,
    })
}

const IV_MAX_STEPS: u32 = 100;

/// The volatility at which `bs_price` equals `price`.
///
/// `None` when the price is at or outside the no-arbitrage bounds. That
/// includes a price whose time value is below one part in 1e12 of the
/// underlying, because `f64` cannot resolve a volatility from it.
pub fn bs_iv(
    kind: OptionKind,
    price: f64,
    spot: f64,
    strike: f64,
    t_years: f64,
    rate: f64,
) -> Option<f64> {
    let strike = discounted_strike(spot, strike, t_years, rate)?;
    if !price.is_finite() || t_years <= 0.0 {
        return None;
    }
    // By put-call parity the time value of an in-the-money option is the price
    // of the out-of-the-money one, which is the better conditioned to solve.
    let target = price - intrinsic(kind, spot, strike);
    let otm = if spot >= strike {
        OptionKind::Put
    } else {
        OptionKind::Call
    };
    let resolution = 1e-12 * spot.max(strike);
    let ceiling = spot.min(strike);
    if target <= resolution || target >= ceiling - resolution {
        return None;
    }

    // Solve for the total deviation, `vol * sqrt(t)`, inside a bracket.
    let (mut low, mut high) = (0.0, 1.0);
    while black_value(otm, spot, strike, high) < target {
        low = high;
        high *= 2.0;
        if high > 64.0 {
            return None;
        }
    }
    let inflexion = (2.0 * (spot / strike).ln().abs()).sqrt();
    let at_the_money = (2.0 * PI).sqrt() * target / ceiling;
    let mut deviation = inflexion.max(at_the_money).clamp(low, high);
    for _ in 0..IV_MAX_STEPS {
        let value = black_value(otm, spot, strike, deviation);
        // The value is a difference of terms as large as the underlying, so
        // this is its rounding error and a smaller miss means nothing.
        if (value - target).abs() <= f64::EPSILON * spot.max(strike) {
            break;
        }
        if value < target {
            low = deviation;
        } else {
            high = deviation;
        }
        // Newton on the logarithm of the price, which stays near linear where
        // the price itself is tiny. A step that leaves the bracket, or is NaN
        // because the price underflowed, becomes a bisection.
        let slope = spot * normal_density(d1_d2(spot, strike, deviation).0);
        let newton = deviation - (value / target).ln() * value / slope;
        let next = if (low..=high).contains(&newton) {
            newton
        } else {
            low + (high - low) / 2.0
        };
        let moved = (next - deviation).abs();
        deviation = next;
        if moved <= 2.0 * f64::EPSILON * deviation {
            break;
        }
    }
    let miss = (black_value(otm, spot, strike, deviation) - target).abs();
    if miss > resolution {
        return None;
    }
    finite(deviation / t_years.sqrt())
}

/// Validate the terms every option function shares and discount the strike.
fn discounted_strike(spot: f64, strike: f64, t_years: f64, rate: f64) -> Option<f64> {
    let valid = spot.is_finite()
        && spot > 0.0
        && strike.is_finite()
        && strike > 0.0
        && t_years.is_finite()
        && t_years >= 0.0
        && rate.is_finite();
    if !valid {
        return None;
    }
    finite(strike * (-rate * t_years).exp()).filter(|strike| *strike > 0.0)
}

fn intrinsic(kind: OptionKind, spot: f64, strike: f64) -> f64 {
    match kind {
        OptionKind::Call => (spot - strike).max(0.0),
        OptionKind::Put => (strike - spot).max(0.0),
    }
}

fn d1_d2(spot: f64, strike: f64, deviation: f64) -> (f64, f64) {
    let moneyness = (spot / strike).ln() / deviation;
    (moneyness + deviation / 2.0, moneyness - deviation / 2.0)
}

/// Option value from a discounted strike and a total deviation.
fn black_value(kind: OptionKind, spot: f64, strike: f64, deviation: f64) -> f64 {
    let floor = intrinsic(kind, spot, strike);
    if deviation == 0.0 {
        return floor;
    }
    let (d1, d2) = d1_d2(spot, strike, deviation);
    let value = match kind {
        OptionKind::Call => spot * norm_cdf(d1) - strike * norm_cdf(d2),
        OptionKind::Put => strike * norm_cdf(-d2) - spot * norm_cdf(-d1),
    };
    value.max(floor)
}

/// Risk-free rate used when inverting Nifty option chain midpoint prices to
/// Black-Scholes implied volatility (matches NSE 91-day T-bill convention).
pub const OPTION_REGIME_RATE: f64 = 0.065;

/// One near-money option row used to summarize chain volatility and skew.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OptionRegimeRow {
    pub option: OptionKind,
    pub strike_paise: i64,
    pub offset: i64,
    pub bid_paise: i64,
    pub ask_paise: i64,
    pub depth_lots: u64,
    pub open_interest: Option<u64>,
}

/// Causal prior-session spot context fed into option regime features.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PriorSpotContext {
    pub prior_close_paise: Option<i64>,
    pub prior_high_paise: Option<i64>,
    pub prior_low_paise: Option<i64>,
    pub rv_20d: Option<f64>,
}

/// Causal chain-level implied volatility, skew, put-call ratio and prior-day
/// regime summary shared between `option_backtest`, `option_evidence` and live
/// options execution.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OptionChainRegime {
    pub atm_iv: Option<f64>,
    pub iv_skew: Option<f64>,
    pub rv_20d: Option<f64>,
    pub iv_rv_ratio: Option<f64>,
    pub pcr_oi: Option<f64>,
    pub pcr_depth: Option<f64>,
    pub prior_close_paise: Option<i64>,
    pub prior_high_paise: Option<i64>,
    pub prior_low_paise: Option<i64>,
    pub overnight_gap_bps: Option<f64>,
}

/// Annualized realized volatility from chronologically ordered daily closes
/// (sample standard deviation of daily log-returns scaled by `sqrt(252)`).
pub fn annualized_rv(closes_paise: &[i64]) -> Option<f64> {
    if closes_paise.len() < 5 {
        return None;
    }
    let mut rets = Vec::with_capacity(closes_paise.len() - 1);
    for w in closes_paise.windows(2) {
        if w[0] > 0 && w[1] > 0 {
            let r = (w[1] as f64 / w[0] as f64).ln();
            if r.is_finite() {
                rets.push(r);
            }
        }
    }
    if rets.len() < 4 {
        return None;
    }
    let n = rets.len() as f64;
    let mean = rets.iter().sum::<f64>() / n;
    let var = rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let rv = (var * 252.0).sqrt();
    (rv.is_finite() && rv > 0.0).then_some(rv)
}

/// Summarize current option-chain IV, skew, put-call ratios and prior-session
/// volatility/gap context purely causally.
pub fn compute_option_chain_regime(
    spot_paise: i64,
    days_to_expiry: i64,
    today_open_paise: Option<i64>,
    prior: PriorSpotContext,
    rows: &[OptionRegimeRow],
) -> OptionChainRegime {
    let spot = spot_paise as f64 / 100.0;
    let t_years = (days_to_expiry.max(0) as f64).max(0.25) / 365.0;
    let row_iv = |row: &OptionRegimeRow| -> Option<f64> {
        if spot <= 0.0
            || row.bid_paise <= 0
            || row.ask_paise < row.bid_paise
            || row.strike_paise <= 0
        {
            return None;
        }
        let mid = (row.bid_paise as f64 + row.ask_paise as f64) / 200.0;
        let strike = row.strike_paise as f64 / 100.0;
        bs_iv(row.option, mid, spot, strike, t_years, OPTION_REGIME_RATE)
            .filter(|iv| iv.is_finite() && *iv > 0.01 && *iv < 5.0)
    };

    let mut atm_sum = 0.0;
    let mut atm_cnt = 0u32;
    let mut near_sum = 0.0;
    let mut near_cnt = 0u32;
    let mut otm_put_iv: Option<(i64, f64)> = None;
    let mut otm_call_iv: Option<(i64, f64)> = None;
    let mut put_oi = 0u128;
    let mut call_oi = 0u128;
    let mut put_depth = 0u128;
    let mut call_depth = 0u128;

    for row in rows {
        match row.option {
            OptionKind::Put => {
                put_depth += u128::from(row.depth_lots);
                if let Some(oi) = row.open_interest {
                    put_oi += u128::from(oi);
                }
            }
            OptionKind::Call => {
                call_depth += u128::from(row.depth_lots);
                if let Some(oi) = row.open_interest {
                    call_oi += u128::from(oi);
                }
            }
        }
        if let Some(iv) = row_iv(row) {
            if row.offset == 0 {
                atm_sum += iv;
                atm_cnt += 1;
            } else if row.offset.abs() == 1 {
                near_sum += iv;
                near_cnt += 1;
            }
            if row.option == OptionKind::Put && (-2..=-1).contains(&row.offset) {
                // Prefer -2 OTM put, else -1.
                if otm_put_iv.is_none_or(|(off, _)| row.offset < off) {
                    otm_put_iv = Some((row.offset, iv));
                }
            }
            if row.option == OptionKind::Call && (1..=2).contains(&row.offset) {
                // Prefer +2 OTM call, else +1.
                if otm_call_iv.is_none_or(|(off, _)| row.offset > off) {
                    otm_call_iv = Some((row.offset, iv));
                }
            }
        }
    }

    let atm_iv = if atm_cnt > 0 {
        Some(atm_sum / f64::from(atm_cnt))
    } else if near_cnt > 0 {
        Some(near_sum / f64::from(near_cnt))
    } else {
        None
    };
    let iv_skew = match (otm_put_iv, otm_call_iv) {
        (Some((_, p)), Some((_, c))) if (p - c).is_finite() => Some(p - c),
        _ => None,
    };
    let rv_20d = prior.rv_20d.filter(|v| v.is_finite() && *v > 0.01);
    let iv_rv_ratio = match (atm_iv, rv_20d) {
        (Some(iv), Some(rv)) => {
            let ratio = iv / rv;
            ratio.is_finite().then_some(ratio)
        }
        _ => None,
    };
    let pcr_oi = (put_oi > 0 && call_oi > 0).then(|| put_oi as f64 / call_oi as f64);
    let pcr_depth = (put_depth > 0 && call_depth > 0).then(|| put_depth as f64 / call_depth as f64);
    let overnight_gap_bps = match (today_open_paise, prior.prior_close_paise) {
        (Some(open), Some(prev)) if open > 0 && prev > 0 => {
            let gap = (open as f64 / prev as f64 - 1.0) * 10_000.0;
            gap.is_finite().then_some(gap)
        }
        _ => None,
    };

    OptionChainRegime {
        atm_iv,
        iv_skew,
        rv_20d,
        iv_rv_ratio,
        pcr_oi,
        pcr_depth,
        prior_close_paise: prior.prior_close_paise.filter(|&v| v > 0),
        prior_high_paise: prior.prior_high_paise.filter(|&v| v > 0),
        prior_low_paise: prior.prior_low_paise.filter(|&v| v > 0),
        overnight_gap_bps,
    }
}

// ---- Rolling window ----

/// The last `cap` values with O(1) pushes and O(1) mean and deviation. The
/// other statistics walk the window, at most `MAX_CAP` values.
///
/// `ema`, `wilder_rsi` and `atr` see only the window, so give the ring several
/// periods of capacity when the warm-up matters.
#[derive(Debug, Clone, PartialEq)]
pub struct RingStats {
    cap: usize,
    /// Grows to `cap` and then wraps. `oldest` stays 0 until it is full.
    slots: Vec<Slot>,
    oldest: usize,
    sums: Sums,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Slot {
    value: f64,
    true_range: f64,
}

/// Running sums of offsets from `anchor`, a recent value. Anchoring keeps the
/// digits that squares of raw index levels would lose.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Sums {
    anchor: f64,
    offset: f64,
    square: f64,
    /// Largest `square` since the last recompute: the scale of its rounding.
    peak_square: f64,
}

impl Sums {
    fn add(&mut self, value: f64) {
        let offset = value - self.anchor;
        self.offset += offset;
        self.square += offset * offset;
        self.peak_square = self.peak_square.max(self.square);
    }

    fn remove(&mut self, value: f64) {
        let offset = value - self.anchor;
        self.offset -= offset;
        self.square -= offset * offset;
    }

    /// Sum of squared deviations from the mean of `n` values.
    fn centred(&self, n: usize) -> f64 {
        (self.square - self.offset * self.offset / n as f64).max(0.0)
    }
}

impl RingStats {
    pub const MAX_CAP: usize = 2048;
    /// Keeps squares, and sums of `MAX_CAP` of them, finite.
    const MAX_MAGNITUDE: f64 = 1e100;
    /// Recompute when the spread falls this far below the sums' peak, because
    /// rounding left by departed values would start to show. Just after a
    /// recompute the ratio is at least `1 / MAX_CAP`, so this does not repeat.
    const STALE_RATIO: f64 = 1e-4;

    pub fn new(cap: usize) -> Result<Self, &'static str> {
        if !(1..=Self::MAX_CAP).contains(&cap) {
            return Err("ring_capacity_invalid");
        }
        Ok(Self {
            cap,
            slots: Vec::with_capacity(cap),
            oldest: 0,
            sums: Sums::default(),
        })
    }

    /// Add one value. It counts as a bar with no range of its own.
    pub fn push(&mut self, value: f64) -> Result<(), &'static str> {
        self.push_bar(value, value, value)
    }

    /// Add a bar's close, and its true range for `atr`. A refused bar leaves
    /// the window unchanged.
    pub fn push_bar(&mut self, high: f64, low: f64, close: f64) -> Result<(), &'static str> {
        if [high, low, close]
            .iter()
            .any(|v| !v.is_finite() || v.abs() > Self::MAX_MAGNITUDE)
        {
            return Err("ring_value_invalid");
        }
        if high < low {
            return Err("ring_bar_range_invalid");
        }
        let true_range = self.last().map_or(high - low, |previous| {
            high.max(previous) - low.min(previous)
        });
        let slot = Slot {
            value: close,
            true_range,
        };
        if self.is_full() {
            let evicted = std::mem::replace(&mut self.slots[self.oldest], slot);
            self.oldest = (self.oldest + 1) % self.cap;
            self.sums.remove(evicted.value);
        } else {
            self.slots.push(slot);
        }
        self.sums.add(close);
        let wrapped = self.is_full() && self.oldest == 0;
        let spread = self.sums.centred(self.len());
        if wrapped || spread < Self::STALE_RATIO * self.sums.peak_square {
            self.recompute_sums(close);
        }
        Ok(())
    }

    fn recompute_sums(&mut self, anchor: f64) {
        let mut sums = Sums {
            anchor,
            ..Sums::default()
        };
        self.values().for_each(|value| sums.add(value));
        self.sums = sums;
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn is_full(&self) -> bool {
        self.len() == self.cap
    }

    /// The value at `idx`, where 0 is the oldest and `len - 1` the newest.
    pub fn get(&self, idx: usize) -> Option<f64> {
        self.slots().nth(idx).map(|slot| slot.value)
    }

    pub fn last(&self) -> Option<f64> {
        self.get(self.len().checked_sub(1)?)
    }

    pub fn sum(&self) -> f64 {
        self.sums.anchor * self.len() as f64 + self.sums.offset
    }

    pub fn mean(&self) -> Option<f64> {
        (!self.is_empty()).then(|| self.sums.anchor + self.sums.offset / self.len() as f64)
    }

    /// Population standard deviation, as Bollinger bands use.
    pub fn std(&self) -> Option<f64> {
        (!self.is_empty()).then(|| (self.sums.centred(self.len()) / self.len() as f64).sqrt())
    }

    pub fn min(&self) -> Option<f64> {
        self.values().reduce(f64::min)
    }

    pub fn max(&self) -> Option<f64> {
        self.values().reduce(f64::max)
    }

    /// Exponential average with weight `2 / (period + 1)`, started from the
    /// oldest value. Needs `period` values.
    pub fn ema(&self, period: usize) -> Option<f64> {
        if period == 0 || self.len() < period {
            return None;
        }
        let span = period as f64 + 1.0;
        self.values()
            .reduce(|average, value| average + (value - average) * 2.0 / span)
    }

    /// Wilder's relative strength index, 0 to 100. Needs `period + 1` values.
    /// A window that never moved is neutral, 50.
    pub fn wilder_rsi(&self, period: usize) -> Option<f64> {
        let changes = || self.values().zip(self.values().skip(1)).map(|(a, b)| b - a);
        let gain = wilder_average(changes().map(|change| change.max(0.0)), period)?;
        let loss = wilder_average(changes().map(|change| (-change).max(0.0)), period)?;
        let moved = gain + loss;
        Some(if moved == 0.0 {
            50.0
        } else {
            100.0 * gain / moved
        })
    }

    /// Wilder's average true range. Needs `period` bars.
    pub fn atr(&self, period: usize) -> Option<f64> {
        wilder_average(self.slots().map(|slot| slot.true_range), period)
    }

    /// Oldest to newest.
    fn slots(&self) -> impl Iterator<Item = &Slot> {
        let (newer, older) = self.slots.split_at(self.oldest);
        older.iter().chain(newer)
    }

    fn values(&self) -> impl Iterator<Item = f64> {
        self.slots().map(|slot| slot.value)
    }
}

/// The mean of the first `period` values, then each later value at weight
/// `1 / period`.
fn wilder_average(mut values: impl Iterator<Item = f64>, period: usize) -> Option<f64> {
    if period == 0 {
        return None;
    }
    let mut seed = 0.0;
    for _ in 0..period {
        seed += values.next()?;
    }
    let n = period as f64;
    Some(values.fold(seed / n, |average, value| average + (value - average) / n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use TickRounding::{Down, Nearest, Up};

    #[track_caller]
    fn close(actual: f64, expected: f64, relative: f64) {
        assert!(
            (actual - expected).abs() <= relative * expected.abs().max(f64::MIN_POSITIVE),
            "{actual:e} is not {expected:e}"
        );
    }

    #[test]
    fn tick_prices_round_once_and_exactly() {
        for (price, down, up, nearest) in [
            (10_000, 10_000, 10_000, 10_000),
            (10_001, 10_000, 10_005, 10_000),
            (10_003, 10_000, 10_005, 10_005),
        ] {
            assert_eq!(round_tick_paise(price, 5, Down), Ok(down));
            assert_eq!(round_tick_paise(price, 5, Up), Ok(up));
            assert_eq!(round_tick_paise(price, 5, Nearest), Ok(nearest));
        }
        assert_eq!(round_tick_paise(10_005, 10, Nearest), Ok(10_010));

        // 100.00 plus 10 bps is exactly 100.10, but f64 lands just below it
        // and floors a whole tick lower.
        let naive = (10_000.0 * (1.0 + 10.0 / 10_000.0) / 5.0_f64).floor() as i64 * 5;
        assert_eq!(naive, 10_005);
        assert_eq!(adjust_tick_paise(10_000, 10.0, 5, Down), Ok(10_010));
        // Noise in the basis points themselves must not buy a tick either.
        assert_eq!(
            adjust_tick_paise(1_000_000, 0.1 + 0.2, 5, Up),
            adjust_tick_paise(1_000_000, 0.3, 5, Up)
        );
        // Hundredths of a basis point agree with integer arithmetic.
        for hundredths in (-30_000..30_000_i64).step_by(7) {
            let bps = hundredths as f64 / 100.0;
            for (price, tick) in [(10_000, 5), (1_000_000, 5), (2_471_335, 10), (87, 1)] {
                let exact = price * (1_000_000 + hundredths);
                let step = 1_000_000 * tick;
                let down = exact.div_euclid(step) * tick;
                let up = -(-exact).div_euclid(step) * tick;
                let nearest = (2 * exact + step).div_euclid(2 * step) * tick;
                assert_eq!(adjust_tick_paise(price, bps, tick, Down), Ok(down));
                assert_eq!(adjust_tick_paise(price, bps, tick, Up), Ok(up));
                assert_eq!(adjust_tick_paise(price, bps, tick, Nearest), Ok(nearest));
            }
        }
    }

    #[test]
    fn tick_prices_refuse_what_is_not_a_price() {
        for bps in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(adjust_tick_paise(10_000, bps, 5, Up), Err("bps_not_finite"));
        }
        for (price, bps) in [(0, 1.0), (-100, -20_000.0), (100, -10_000.0), (100, -2e4)] {
            assert_eq!(
                adjust_tick_paise(price, bps, 5, Down),
                Err("price_must_be_positive")
            );
        }
        // Below one tick there is no lower price on the grid.
        assert_eq!(round_tick_paise(3, 5, Down), Err("price_must_be_positive"));
        assert_eq!(round_tick_paise(3, 5, Up), Ok(5));
        assert_eq!(round_tick_paise(3, 0, Up), Err("tick_must_be_positive"));
        assert_eq!(round_tick_paise(i64::MAX, 1, Up), Ok(i64::MAX));
        assert_eq!(
            round_tick_paise(i64::MAX, 10, Up),
            Err("price_out_of_range")
        );
        assert_eq!(
            adjust_tick_paise(i64::MAX, 1.0, 1, Down),
            Err("price_out_of_range")
        );
        assert_eq!(
            adjust_tick_paise(i64::MAX, 1e25, 1, Down),
            Err("price_out_of_range")
        );
        assert_eq!(
            adjust_tick_paise(1, f64::MAX, 1, Down),
            Err("bps_out_of_range")
        );
        close(bps_diff(101.0, 100.0).unwrap(), 100.0, 1e-12);
        assert_eq!(bps_diff(1.0, 0.0), None);
        assert_eq!(bps_diff(0.0, 0.0), None);
        assert_eq!(bps_diff(f64::NAN, 1.0), None);
        assert_eq!(bps_diff(1.0, f64::INFINITY), None);
    }

    #[test]
    fn ist_days_turn_at_ist_midnight() {
        const MIDNIGHT: i64 = 1_796_322_600_000; // 2026-12-04T00:00+05:30
        for (at, day, minute) in [
            (MIDNIGHT - 1, 20_261_203, 1439),
            (MIDNIGHT, 20_261_204, 0),
            (MIDNIGHT + 59_999, 20_261_204, 0),
            (MIDNIGHT + 555 * 60_000, 20_261_204, 555),
            (0, 19_700_101, 330),
            (-1, 19_700_101, 329),
            (i64::MAX, 0, 0),
            (i64::MIN, 0, 0),
        ] {
            assert_eq!((ist_day(at), ist_minute(at)), (day, minute), "{at}");
        }
        let cutoff = MIDNIGHT + (15 * 60 + 20) * 60_000;
        for at in [MIDNIGHT, cutoff, MIDNIGHT + 86_399_999] {
            assert_eq!(ist_cutoff_ms(at, 15, 20), Some(cutoff));
        }
        assert_eq!(ist_cutoff_ms(MIDNIGHT, 24, 0), None);
        assert_eq!(ist_cutoff_ms(MIDNIGHT, 9, 60), None);
        assert_eq!(ist_cutoff_ms(i64::MAX, 9, 15), None);
    }

    #[test]
    fn normal_functions_match_reference_values_and_invert() {
        // Reference values from the C library, and from 50-digit arithmetic for
        // the tails.
        for (x, expected) in [
            (0.1, 0.1124629160182849),
            (0.49, 0.511668261188523),
            (0.5, 0.5204998778130465),
            (1.0, 0.8427007929497149),
            (2.5, 0.999593047982555),
        ] {
            close(erf(x), expected, 1e-14);
            close(erf(-x), -expected, 1e-14);
        }
        for (x, expected) in [
            (-30.0, 4.906713927148187e-198),
            (-10.0, 7.619853024160525e-24),
            (-7.2, 3.0106279811174375e-13),
            (-7.0, 1.279812543885835e-12),
            (-3.0, 0.0013498980316300946),
            (-1.0, 0.15865525393145707),
            (0.3, 0.6179114221889527),
            (1.96, 0.9750021048517795),
        ] {
            close(norm_cdf(x), expected, 1e-13);
        }
        assert_eq!((erf(0.0), norm_cdf(0.0)), (0.0, 0.5));
        assert_eq!((erf(f64::INFINITY), norm_cdf(f64::INFINITY)), (1.0, 1.0));
        assert_eq!(norm_cdf(f64::NEG_INFINITY), 0.0);
        for f in [erf, norm_cdf, log1p, expm1] {
            assert!(f(f64::NAN).is_nan());
        }
        assert_eq!((log1p(1e-20), expm1(1e-20)), (1e-20, 1e-20));
        close(hypot(3e200, 4e200), 5e200, 1e-15);

        for step in -3_700..=800 {
            let x = f64::from(step) / 100.0;
            let p = norm_cdf(x);
            // Above the median one ulp of `p` is worth ever more of `x`.
            let lost = f64::EPSILON / normal_density(x);
            let tolerance = 1e-10 + if x > 0.0 { lost } else { 0.0 };
            let back = norm_inv(p).unwrap();
            assert!((back - x).abs() <= tolerance, "{x} came back as {back}");
        }
        close(norm_inv(0.975).unwrap(), 1.959963984540054, 1e-14);
        for p in [0.0, 1.0, -0.1, 1.1, f64::NAN, f64::INFINITY] {
            assert_eq!(norm_inv(p), None);
        }
    }

    #[test]
    fn statistics_are_defined_or_none() {
        let xs = [4.0, 1.0, 3.0, 2.0];
        assert_eq!(mean(&xs), Some(2.5));
        assert_eq!((var(&xs, 0), var(&xs, 1)), (Some(1.25), Some(5.0 / 3.0)));
        assert_eq!(std(&xs, 0), Some(1.25_f64.sqrt()));
        assert_eq!((median(&xs), median(&xs[..3])), (Some(2.5), Some(3.0)));
        assert_eq!(quantile(&xs, 0.0), Some(1.0));
        assert_eq!(quantile(&xs, 0.25), Some(1.75));
        assert_eq!(quantile(&xs, 1.0), Some(4.0));
        assert_eq!(mad(&[1.0, 1.0, 2.0, 2.0, 4.0, 6.0, 9.0]), Some(1.0));
        assert_eq!(zscore(3.5, &[1.0, 3.0]), Some(1.5));

        let line: Vec<f64> = xs.iter().map(|x| 7.0 - 2.0 * x).collect();
        close(corr(&xs, &line).unwrap(), -1.0, 1e-15);
        let fit = ols(&xs, &line).unwrap();
        assert_eq!((fit.slope, fit.intercept, fit.r2), (-2.0, 7.0, 1.0));
        let fit = ols(&[1.0, 2.0, 3.0], &[1.0, 3.0, 2.0]).unwrap();
        close(fit.slope, 0.5, 1e-15);
        close(fit.r2, 0.25, 1e-15);

        // A constant has no spread, even one whose plain sum would round.
        let flat = [0.1; 3];
        assert_eq!((mean(&flat), var(&flat, 1)), (Some(0.1), Some(0.0)));
        assert_eq!(zscore(0.2, &flat), None);
        assert_eq!(corr(&flat, &[1.0, 2.0, 3.0]), None);
        assert_eq!(ols(&flat, &[1.0, 2.0, 3.0]), None);
        assert_eq!(ols(&[1.0, 2.0, 3.0], &flat).map(|f| f.r2), Some(0.0));

        assert_eq!(var(&[1.0], 1), None);
        assert_eq!(corr(&xs, &xs[..3]), None);
        assert_eq!(ols(&[1.0], &[1.0]), None);
        for q in [-0.1, 1.1, f64::NAN] {
            assert_eq!(quantile(&xs, q), None);
        }
        let unusable: [&[f64]; 4] = [
            &[],
            &[1.0, f64::NAN, 2.0],
            &[f64::INFINITY, 1.0, 2.0],
            &[1.0, 2.0, f64::NEG_INFINITY],
        ];
        for bad in unusable {
            for f in [mean, median, mad] {
                assert_eq!(f(bad), None);
            }
            assert_eq!((std(bad, 0), quantile(bad, 0.0)), (None, None));
            assert_eq!((zscore(1.0, bad), corr(bad, bad)), (None, None));
            assert_eq!(ols(bad, bad), None);
        }
    }

    #[test]
    fn option_prices_keep_parity_and_greeks_match_differences() {
        use OptionKind::{Call, Put};
        // Hull, "Options, Futures and Other Derivatives": 4.76 and 0.81.
        close(
            bs_price(Call, 42.0, 40.0, 0.5, 0.1, 0.2).unwrap(),
            4.759422,
            1e-6,
        );
        close(
            bs_price(Put, 42.0, 40.0, 0.5, 0.1, 0.2).unwrap(),
            0.808599,
            1e-6,
        );

        let (spot, t, rate) = (25_000.0, 7.0 / 365.0, 0.065);
        for strike in [23_000.0, 24_950.0, 25_000.0, 27_000.0] {
            for vol in [0.08, 0.15, 0.6] {
                let call = bs_price(Call, spot, strike, t, rate, vol).unwrap();
                let put = bs_price(Put, spot, strike, t, rate, vol).unwrap();
                let forward = spot - strike * (-rate * t).exp();
                assert!((call - put - forward).abs() < 1e-9);
                for kind in [Call, Put] {
                    let at =
                        |s: f64, t: f64, v: f64| bs_price(kind, s, strike, t, rate, v).unwrap();
                    let g = bs_greeks(kind, spot, strike, t, rate, vol).unwrap();
                    let (up, mid, down) = (
                        at(spot + 1.0, t, vol),
                        at(spot, t, vol),
                        at(spot - 1.0, t, vol),
                    );
                    let (dt, dv) = (1e-6, 1e-5);
                    let theta = (at(spot, t - dt, vol) - at(spot, t + dt, vol)) / (2.0 * dt);
                    let vega = (at(spot, t, vol + dv) - at(spot, t, vol - dv)) / (2.0 * dv);
                    assert!((g.delta - (up - down) / 2.0).abs() < 1e-6);
                    assert!((g.gamma - (up - 2.0 * mid + down)).abs() < 1e-7);
                    assert!((g.theta - theta).abs() < 0.1, "{} {theta}", g.theta);
                    assert!((g.vega - vega).abs() < 0.01, "{} {vega}", g.vega);
                }
            }
        }
        // Expiry and zero volatility have a value but no greeks.
        assert_eq!(bs_price(Call, 105.0, 100.0, 0.0, 0.05, 0.2), Some(5.0));
        assert_eq!(bs_price(Put, 105.0, 100.0, 1.0, 0.0, 0.0), Some(0.0));
        assert_eq!(bs_greeks(Call, 105.0, 100.0, 0.0, 0.05, 0.2), None);
        assert_eq!(bs_greeks(Call, 105.0, 100.0, 1.0, 0.05, 0.0), None);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            for at in 0..5 {
                let mut x = [100.0, 100.0, 1.0, 0.05, 0.2];
                x[at] = bad;
                if at == 3 && bad == -1.0 {
                    continue; // A negative rate is allowed.
                }
                assert_eq!(bs_price(Call, x[0], x[1], x[2], x[3], x[4]), None);
                assert_eq!(bs_greeks(Put, x[0], x[1], x[2], x[3], x[4]), None);
            }
        }
    }

    #[test]
    fn implied_volatility_inverts_the_price_or_refuses() {
        use OptionKind::{Call, Put};
        let spot = 25_000.0;
        let mut solved = 0;
        for minutes in [1.0, 60.0, 1_440.0, 10_080.0, 525_600.0] {
            let t = minutes / 525_600.0;
            for vol in [0.01, 0.05, 0.12, 0.3, 1.0, 4.0] {
                for step in -40..=40 {
                    let strike = spot + f64::from(step) * 250.0;
                    for (kind, rate) in [(Call, 0.065), (Put, 0.065), (Call, -0.01)] {
                        let price = bs_price(kind, spot, strike, t, rate, vol).unwrap();
                        let carried = strike * (-rate * t).exp();
                        let time_value = price - intrinsic(kind, spot, carried);
                        let iv = bs_iv(kind, price, spot, strike, t, rate);
                        // A ten-thousandth of a paisa is far below any quote.
                        if time_value < 1e-6 {
                            continue;
                        }
                        let iv = iv.unwrap_or_else(|| panic!("{kind:?} {strike} {t} {vol}"));
                        close(iv, vol, 1e-5);
                        solved += 1;
                    }
                }
            }
        }
        assert!(solved > 2_000, "{solved}");

        let iv = |kind, price| bs_iv(kind, price, 100.0, 90.0, 1.0, 0.0);
        for price in [-1.0, 0.0, 9.0, 10.0, 100.0, 101.0, f64::NAN, f64::INFINITY] {
            assert_eq!(iv(Call, price), None, "{price}");
        }
        for price in [-1.0, 0.0, 90.0, 95.0] {
            assert_eq!(iv(Put, price), None, "{price}");
        }
        assert!(iv(Call, 99.9).is_some() && iv(Put, 89.9).is_some());
        assert_eq!(bs_iv(Call, 5.0, 100.0, 100.0, 0.0, 0.0), None);
        assert_eq!(bs_iv(Call, 5.0, f64::NAN, 100.0, 1.0, 0.0), None);

        // Option chain regime and annualized realized vol helpers.
        let closes: Vec<i64> = (0..10)
            .map(|i| 2_500_000 + if i % 2 == 0 { 10_000 } else { -8_000 })
            .collect();
        let rv = annualized_rv(&closes).expect("annualized rv");
        assert!(rv > 0.05 && rv < 0.5, "unexpected rv={rv}");
        let t = 5.0 / 365.0;
        let atm_c = bs_price(Call, 25_000.0, 25_000.0, t, OPTION_REGIME_RATE, 0.14).unwrap();
        let atm_p = bs_price(Put, 25_000.0, 25_000.0, t, OPTION_REGIME_RATE, 0.14).unwrap();
        let otm_p = bs_price(Put, 25_000.0, 24_900.0, t, OPTION_REGIME_RATE, 0.17).unwrap();
        let otm_c = bs_price(Call, 25_000.0, 25_100.0, t, OPTION_REGIME_RATE, 0.12).unwrap();
        let rows = [
            OptionRegimeRow {
                option: Call,
                strike_paise: 2_500_000,
                offset: 0,
                bid_paise: (atm_c * 100.0).round() as i64 - 5,
                ask_paise: (atm_c * 100.0).round() as i64 + 5,
                depth_lots: 10,
                open_interest: Some(1000),
            },
            OptionRegimeRow {
                option: Put,
                strike_paise: 2_500_000,
                offset: 0,
                bid_paise: (atm_p * 100.0).round() as i64 - 5,
                ask_paise: (atm_p * 100.0).round() as i64 + 5,
                depth_lots: 12,
                open_interest: Some(1200),
            },
            OptionRegimeRow {
                option: Put,
                strike_paise: 2_490_000,
                offset: -2,
                bid_paise: (otm_p * 100.0).round() as i64 - 5,
                ask_paise: (otm_p * 100.0).round() as i64 + 5,
                depth_lots: 8,
                open_interest: Some(800),
            },
            OptionRegimeRow {
                option: Call,
                strike_paise: 2_510_000,
                offset: 2,
                bid_paise: (otm_c * 100.0).round() as i64 - 5,
                ask_paise: (otm_c * 100.0).round() as i64 + 5,
                depth_lots: 10,
                open_interest: Some(1000),
            },
        ];
        let regime = compute_option_chain_regime(
            2_500_000,
            5,
            Some(2_505_000),
            PriorSpotContext {
                prior_close_paise: Some(2_495_000),
                prior_high_paise: Some(2_510_000),
                prior_low_paise: Some(2_485_000),
                rv_20d: Some(rv),
            },
            &rows,
        );
        assert!((regime.atm_iv.unwrap() - 0.14).abs() < 0.005);
        assert!((regime.iv_skew.unwrap() - 0.05).abs() < 0.01);
        assert!((regime.pcr_oi.unwrap() - 1.0).abs() < 1e-9);
        assert!((regime.pcr_depth.unwrap() - 1.0).abs() < 1e-9);
        assert!(regime.iv_rv_ratio.unwrap() > 0.0);
        assert!((regime.overnight_gap_bps.unwrap() - 40.08016).abs() < 0.1);
    }

    #[test]
    fn ring_matches_its_window_after_every_push() {
        assert!(RingStats::new(0).is_err() && RingStats::new(2049).is_err());
        assert!(RingStats::new(2048).is_ok());
        for cap in [1, 2, 7, 64] {
            let mut ring = RingStats::new(cap).unwrap();
            assert_eq!((ring.mean(), ring.std(), ring.last()), (None, None, None));
            assert_eq!((ring.min(), ring.sum()), (None, 0.0));
            let mut all = Vec::new();
            let mut seed = 7_u64;
            for step in 0..2_000 {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let noise = (seed >> 40) as f64 / 16_777_216.0;
                // Index levels with calm, frozen and wildly wrong stretches.
                let value = match step % 500 {
                    200 => 1e12,
                    300..=420 => 25_000.1,
                    _ => 25_000.0 + noise,
                };
                ring.push(value).unwrap();
                all.push(value);
                let window = &all[all.len().saturating_sub(cap)..];
                assert_eq!(ring.len(), window.len());
                assert_eq!(ring.is_full(), window.len() == cap);
                assert_eq!((ring.get(0), ring.last()), (Some(window[0]), Some(value)));
                assert_eq!(ring.get(window.len()), None);
                assert_eq!(ring.min(), window.iter().copied().reduce(f64::min));
                assert_eq!(ring.max(), window.iter().copied().reduce(f64::max));
                close(ring.mean().unwrap(), mean(window).unwrap(), 1e-12);
                close(ring.sum(), window.iter().sum(), 1e-12);
                let spread = std(window, 0).unwrap();
                assert!(
                    (ring.std().unwrap() - spread).abs() <= 1e-7 * spread,
                    "{step}"
                );
            }
            assert!(ring.slots.capacity() <= cap.max(4));
        }
    }

    #[test]
    fn ring_indicators_follow_wilder_and_refuse_bad_bars() {
        let mut ring = RingStats::new(20).unwrap();
        let closes = [
            44.34, 44.09, 44.15, 43.61, 44.33, 44.83, 45.10, 45.42, 45.84, 46.08, 45.89, 46.03,
            45.61, 46.28, 46.28, 46.00, 46.03, 46.41, 46.22, 45.64,
        ];
        for (i, value) in closes.into_iter().enumerate() {
            assert_eq!(ring.wilder_rsi(14).is_some(), i >= 15);
            if i == 15 {
                close(ring.wilder_rsi(14).unwrap(), 70.46413502109705, 1e-12);
            }
            ring.push(value).unwrap();
        }
        close(ring.wilder_rsi(14).unwrap(), 57.91502067008556, 1e-12);

        let mut ring = RingStats::new(3).unwrap();
        ring.push_bar(12.0, 8.0, 10.0).unwrap(); // range 4
        assert_eq!(
            (ring.atr(1), ring.atr(2), ring.ema(2)),
            (Some(4.0), None, None)
        );
        ring.push_bar(16.0, 14.0, 15.0).unwrap(); // 6 above the close of 10
        assert_eq!(ring.atr(2), Some(5.0));
        ring.push_bar(13.0, 12.0, 12.0).unwrap(); // 3 below the close of 15
        assert_eq!(ring.atr(2), Some(4.0));
        assert_eq!(ring.ema(1), Some(12.0));
        assert_eq!(ring.ema(3), Some(12.25));
        // The first bar leaves; the next range still uses the close before it.
        ring.push(20.0).unwrap();
        assert_eq!(ring.atr(3), Some((6.0 + 3.0 + 8.0) / 3.0));
        assert_eq!(ring.ema(3), Some(16.75));
        assert_eq!(
            (ring.ema(0), ring.atr(0), ring.wilder_rsi(0)),
            (None, None, None)
        );
        assert_eq!(
            (ring.ema(4), ring.atr(4), ring.wilder_rsi(3)),
            (None, None, None)
        );

        let before = ring.clone();
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e101] {
            assert_eq!(ring.push(bad), Err("ring_value_invalid"));
            assert_eq!(ring.push_bar(bad, 1.0, 1.0), Err("ring_value_invalid"));
            assert_eq!(ring.push_bar(1.0, bad, 1.0), Err("ring_value_invalid"));
        }
        assert_eq!(ring.push_bar(1.0, 2.0, 1.5), Err("ring_bar_range_invalid"));
        assert_eq!(ring, before);

        for (next, rsi) in [(5.0, 50.0), (6.0, 100.0), (4.0, 0.0)] {
            let mut ring = RingStats::new(2).unwrap();
            ring.push(5.0).unwrap();
            ring.push(next).unwrap();
            assert_eq!(ring.wilder_rsi(1), Some(rsi));
        }
    }
}
