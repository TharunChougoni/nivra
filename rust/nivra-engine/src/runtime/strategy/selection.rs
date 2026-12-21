//! Bounded membership shared by paper action dispatch and tape replay.
use nivra_core::{
    execution::{Quote, Scanner},
    market::MAX_FINANCIAL_AGE_MS,
    strategy::{indexed_features, median_move, screening_move},
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

use super::Prospect;

pub(crate) const MAX_ENTRY_KEYS: usize = 20;
pub(crate) const REFRESH_MS: i64 = 1_000;
const RESIDENCY_MS: i64 = 10_000;
/// A promoted resident that still has no fresh executable quote after this
/// grace period yields its slot so a live liquid candidate can take over.
const STALE_RESIDENCY_MS: i64 = 4_000;
/// Per-key LTPC recency ceiling so silent or halted names cannot remain
/// promotable solely because the shared screening socket is receiving other
/// symbols.
const MAX_SCREENING_AGE_MS: i64 = 60_000;
/// When daily average volumes are loaded across the full exchange universe,
/// screen LTPC nominations within this many top causal-turnover names so
/// illiquid microcaps cannot crowd out liquid stocks on the Full socket.
const DEFAULT_LIQUID_UNIVERSE: usize = 150;
const DEFAULT_BROAD_MIN_PRICE: f64 = 20.0;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Order {
    Rising,
    Falling,
    LargestMove,
    /// Controlled pullback: negative short-term move while remaining elevated
    /// in the lookback range rather than free-falling at session lows.
    Pullback,
}

/// The optional `params.promotion` declaration belongs to the strategy's
/// versioned parameters. It can use only LTPC prices and causal prepared ADV.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Screen {
    order: Order,
    #[serde(default)]
    min_move_bps: f64,
    #[serde(default)]
    max_move_bps: Option<f64>,
    #[serde(default)]
    min_price: Option<f64>,
    #[serde(default)]
    max_price: Option<f64>,
    #[serde(default)]
    min_avg_daily_turnover: Option<f64>,
    #[serde(default)]
    liquid_universe: Option<usize>,
    #[serde(default)]
    min_range_position_bps: Option<u32>,
    #[serde(default)]
    max_range_position_bps: Option<u32>,
    #[serde(default)]
    min_relative_move_bps: Option<f64>,
    #[serde(default)]
    max_relative_move_bps: Option<f64>,
    #[serde(default)]
    max_volatility_bps: Option<f64>,
}

struct ScreenMetrics {
    move_bps: f64,
    relative_move_bps: Option<f64>,
    range_position: Option<f64>,
    volatility_bps: Option<f64>,
}

impl Screen {
    pub(crate) fn parse(params: &Value) -> Result<Option<Self>, &'static str> {
        params.get("promotion").map(Self::decode).transpose()
    }

    fn decode(raw: &Value) -> Result<Self, &'static str> {
        let screen: Self =
            serde_json::from_value(raw.clone()).map_err(|_| "strategy_promotion_invalid")?;
        if !screen.min_move_bps.is_finite() || screen.min_move_bps < 0.0 {
            return Err("strategy_promotion_invalid");
        }
        if screen
            .max_move_bps
            .is_some_and(|v| !v.is_finite() || v <= 0.0 || v < screen.min_move_bps)
            || screen.min_price.is_some_and(|v| !v.is_finite() || v < 0.0)
            || screen.max_price.is_some_and(|v| !v.is_finite() || v <= 0.0)
            || screen
                .min_avg_daily_turnover
                .is_some_and(|v| !v.is_finite() || v < 0.0)
            || screen.liquid_universe == Some(0)
            || screen.min_range_position_bps.is_some_and(|v| v > 10_000)
            || screen.max_range_position_bps.is_some_and(|v| v > 10_000)
            || screen.min_relative_move_bps.is_some_and(|v| !v.is_finite())
            || screen.max_relative_move_bps.is_some_and(|v| !v.is_finite())
            || screen
                .max_volatility_bps
                .is_some_and(|v| !v.is_finite() || v <= 0.0)
        {
            return Err("strategy_promotion_invalid");
        }
        if let (Some(lo), Some(hi)) = (screen.min_price, screen.max_price)
            && lo > hi
        {
            return Err("strategy_promotion_invalid");
        }
        if let (Some(lo), Some(hi)) = (screen.min_range_position_bps, screen.max_range_position_bps)
            && lo > hi
        {
            return Err("strategy_promotion_invalid");
        }
        if let (Some(lo), Some(hi)) = (screen.min_relative_move_bps, screen.max_relative_move_bps)
            && lo > hi
        {
            return Err("strategy_promotion_invalid");
        }
        Ok(screen)
    }

    fn score(&self, metrics: &ScreenMetrics) -> Option<f64> {
        let directional = match self.order {
            Order::Rising => metrics.move_bps,
            Order::Falling | Order::Pullback => -metrics.move_bps,
            Order::LargestMove => metrics.move_bps.abs(),
        };
        if !(directional > 0.0 && directional >= self.min_move_bps) {
            return None;
        }
        if self.max_move_bps.is_some_and(|hi| directional > hi) {
            return None;
        }
        if let Some(lo) = self.min_range_position_bps
            && !metrics
                .range_position
                .is_some_and(|rpos| rpos * 10_000.0 >= f64::from(lo))
        {
            return None;
        }
        if let Some(hi) = self.max_range_position_bps
            && !metrics
                .range_position
                .is_some_and(|rpos| rpos * 10_000.0 <= f64::from(hi))
        {
            return None;
        }
        if let Some(lo) = self.min_relative_move_bps
            && !metrics.relative_move_bps.is_some_and(|mrel| mrel >= lo)
        {
            return None;
        }
        if let Some(hi) = self.max_relative_move_bps
            && !metrics.relative_move_bps.is_some_and(|mrel| mrel <= hi)
        {
            return None;
        }
        if let Some(hi) = self.max_volatility_bps
            && metrics.volatility_bps.is_some_and(|vol| vol > hi)
        {
            return None;
        }
        Some(match self.order {
            Order::Pullback => {
                let rpos = metrics.range_position.unwrap_or(0.5);
                let vol_pen = metrics.volatility_bps.unwrap_or(0.0) * 0.4;
                (rpos * 100.0 + directional.min(60.0) * 0.5 - vol_pen).max(0.01)
            }
            _ => directional,
        })
    }
}

fn sample_seen_recent(sample: &nivra_core::execution::Sample, now: i64) -> bool {
    sample.seen > 0
        && now
            .checked_sub(sample.seen)
            .is_some_and(|age| (0..=MAX_SCREENING_AGE_MS).contains(&age))
        && sample.source.is_none_or(|source| {
            now.checked_sub(source)
                .is_some_and(|age| (0..=MAX_SCREENING_AGE_MS).contains(&age))
        })
}

fn sample_lookback_shape(sample: &nivra_core::execution::Sample) -> (Option<f64>, Option<f64>) {
    let lookback = nivra_core::strategy::default_lookback_samples();
    let start = sample.history.len().saturating_sub(lookback);
    let slice = &sample.history[start..];
    if slice.len() <= 1 {
        return (None, None);
    }
    let Some(current) = sample_price(sample) else {
        return (None, None);
    };
    let mut lo = current;
    let mut hi = current;
    let mut prev: Option<f64> = None;
    let mut returns = Vec::with_capacity(slice.len().saturating_sub(1));
    for price in slice {
        let p = price.amount().to_f64();
        if !p.is_finite() || p <= 0.0 {
            continue;
        }
        lo = lo.min(p);
        hi = hi.max(p);
        if let Some(first) = prev {
            returns.push((p / first - 1.0) * 10_000.0);
        }
        prev = Some(p);
    }
    let range_position = (hi > lo).then(|| (current - lo) / (hi - lo));
    let volatility_bps = (!returns.is_empty()).then(|| {
        let mean = returns.iter().sum::<f64>() / returns.len() as f64;
        (returns.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / returns.len() as f64).sqrt()
    });
    (range_position, volatility_bps)
}

fn sample_book_locked(sample: &nivra_core::execution::Sample, now: i64) -> bool {
    sample.executable.as_ref().is_some_and(|quote| {
        quote.fresh(now, MAX_FINANCIAL_AGE_MS) && (quote.bid_units == 0 || quote.ask_units == 0)
    })
}

fn sample_price(sample: &nivra_core::execution::Sample) -> Option<f64> {
    sample
        .current
        .as_ref()
        .or_else(|| sample.history.last())
        .map(|price| price.amount().to_f64())
        .filter(|price| price.is_finite() && *price > 0.0)
}

fn sample_turnover(sample: &nivra_core::execution::Sample) -> Option<f64> {
    let price = sample_price(sample)?;
    let adv = sample
        .avg_daily_volume
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let turnover = price * adv;
    turnover.is_finite().then_some(turnover)
}

#[derive(Default)]
pub(crate) struct Selection {
    keys: Vec<String>,
    nominated_at: BTreeMap<String, i64>,
    market_median: Option<f64>,
}

impl Selection {
    pub(crate) fn keys(&self) -> &[String] {
        &self.keys
    }

    pub(crate) fn nominees(&self) -> impl Iterator<Item = &str> {
        self.nominated_at.keys().map(String::as_str)
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn refresh<'a>(
        &mut self,
        scan: &Scanner,
        now: i64,
        screen: Option<&Screen>,
        held: &BTreeSet<String>,
        ranked: impl IntoIterator<Item = &'a str>,
        slots: usize,
    ) {
        let mut moves = Vec::new();
        let mut liquid_ranked = Vec::new();
        for (key, sample) in &scan.samples {
            if !sample_seen_recent(sample, now) {
                continue;
            }
            let Some(value) = screening_move(sample, now) else {
                continue;
            };
            let key = key.as_str();
            moves.push((key, sample, value));
            if !held.contains(key)
                && !sample_book_locked(sample, now)
                && let Some(turnover) = sample_turnover(sample)
            {
                liquid_ranked.push((key, sample, turnover));
            }
        }
        self.market_median = median_move(moves.iter().map(|(_, _, value)| *value));

        let liquid_cap = screen
            .and_then(|s| s.liquid_universe)
            .unwrap_or(DEFAULT_LIQUID_UNIVERSE);
        let broad_universe = liquid_ranked.len() > liquid_cap;
        let min_price = screen
            .and_then(|s| s.min_price)
            .or_else(|| broad_universe.then_some(DEFAULT_BROAD_MIN_PRICE));
        let max_price = screen.and_then(|s| s.max_price);
        let min_turnover = screen.and_then(|s| s.min_avg_daily_turnover);

        let price_ok = |sample: &nivra_core::execution::Sample| -> bool {
            let Some(price) = sample_price(sample) else {
                return min_price.is_none() && max_price.is_none();
            };
            min_price.is_none_or(|lo| price >= lo) && max_price.is_none_or(|hi| price <= hi)
        };
        let turnover_ok = |sample: &nivra_core::execution::Sample| -> bool {
            min_turnover.is_none_or(|floor| sample_turnover(sample).is_some_and(|tv| tv >= floor))
        };

        liquid_ranked.retain(|(_, sample, _)| price_ok(sample) && turnover_ok(sample));
        liquid_ranked.sort_unstable_by(|(a, _, x), (b, _, y)| y.total_cmp(x).then(a.cmp(b)));

        let liquid_pool: Option<BTreeSet<&str>> = broad_universe.then(|| {
            liquid_ranked
                .iter()
                .take(liquid_cap)
                .map(|(key, _, _)| *key)
                .collect()
        });

        let needs_shape = screen.is_some_and(|s| {
            matches!(s.order, Order::Pullback)
                || s.min_range_position_bps.is_some()
                || s.max_range_position_bps.is_some()
                || s.max_volatility_bps.is_some()
        });
        let market_median = self.market_median;
        let mut nominees = moves
            .into_iter()
            .filter(|(key, sample, _)| {
                !held.contains(*key)
                    && !sample_book_locked(sample, now)
                    && price_ok(sample)
                    && turnover_ok(sample)
                    && liquid_pool.as_ref().is_none_or(|pool| pool.contains(key))
            })
            .filter_map(|(key, sample, value)| {
                let screen = screen?;
                let (range_position, volatility_bps) = if needs_shape {
                    sample_lookback_shape(sample)
                } else {
                    (None, None)
                };
                let metrics = ScreenMetrics {
                    move_bps: value,
                    relative_move_bps: market_median.map(|median| value - median),
                    range_position,
                    volatility_bps,
                };
                screen.score(&metrics).map(|score| (key, score))
            })
            .collect::<Vec<_>>();
        nominees.sort_unstable_by(|(a, x), (b, y)| y.total_cmp(x).then(a.cmp(b)));

        let limit = slots.min(MAX_ENTRY_KEYS);
        let mut next = Vec::with_capacity(slots);
        // Retain residents in their prior order while fresh or inside the
        // initial subscription grace period. Stale residents past
        // STALE_RESIDENCY_MS yield their slot so live liquid candidates can
        // take over.
        next.extend(
            self.keys
                .iter()
                .filter(|key| {
                    if held.contains(*key) {
                        return false;
                    }
                    let Some(at) = self.nominated_at.get(*key).copied() else {
                        return false;
                    };
                    let age = now.saturating_sub(at);
                    age < STALE_RESIDENCY_MS
                        || (age < RESIDENCY_MS && executable(scan, key, now).is_some())
                })
                .take(limit)
                .cloned(),
        );
        for (key, _) in nominees {
            if next.len() >= limit {
                break;
            }
            if !next.iter().any(|candidate| candidate == key) {
                next.push(key.to_owned());
            }
        }
        self.nominated_at = next
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    self.nominated_at.get(key).copied().unwrap_or(now),
                )
            })
            .collect();
        for key in ranked {
            if next.len() >= slots {
                break;
            }
            let sample_ok = scan.samples.get(key).is_none_or(|sample| {
                !sample_book_locked(sample, now)
                    && price_ok(sample)
                    && turnover_ok(sample)
                    && liquid_pool.as_ref().is_none_or(|pool| pool.contains(key))
            });
            if sample_ok && !held.contains(key) && !next.iter().any(|candidate| candidate == key) {
                next.push(key.to_owned());
            }
        }
        for (key, _, _) in &liquid_ranked {
            if next.len() >= slots {
                break;
            }
            if !held.contains(*key) && !next.iter().any(|candidate| candidate == key) {
                next.push((*key).to_owned());
            }
        }
        self.keys = next;
    }

    pub(crate) fn prospects(
        &self,
        scan: &Scanner,
        now: i64,
        top_n: usize,
        covered: impl Fn(&str) -> bool,
    ) -> Vec<Prospect> {
        let cap = top_n.min(MAX_ENTRY_KEYS);
        indexed_features(
            scan,
            self.keys.iter().filter(|key| covered(key)),
            now,
            self.market_median,
        )
        .into_iter()
        .take(cap)
        .enumerate()
        .map(|(rank, row)| Prospect {
            key: row.key,
            rank: rank + 1,
            score: row
                .features
                .get(&nivra_core::strategy::Feature::AbsoluteMoveBps)
                .copied()
                .unwrap_or_default(),
            features: row.features,
        })
        .collect()
    }
}

pub(crate) fn executable(scan: &Scanner, key: &str, now: i64) -> Option<Quote> {
    scan.samples
        .get(key)?
        .executable
        .as_ref()
        .filter(|quote| {
            quote.bid_units > 0 && quote.ask_units > 0 && quote.fresh(now, MAX_FINANCIAL_AGE_MS)
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nivra_core::finance::Price;
    use serde_json::json;

    fn add_sample(scan: &mut Scanner, key: &str, first: &str, current: &str, adv: f64, now: i64) {
        let first = Price::parse(first).unwrap();
        let current = Price::parse(current).unwrap();
        scan.observe_price(
            now - 60_000,
            key,
            first,
            now - 60_000,
            now - 60_000,
            2_000,
            None,
        )
        .unwrap();
        scan.observe_price(now, key, current, now, now, 2_000, None)
            .unwrap();
        let sample = scan.samples.get_mut(key).unwrap();
        sample.avg_daily_volume = Some(adv);
        sample.avg_daily_volume_sessions = Some(20);
    }

    #[test]
    fn selection_filters_illiquid_microcaps_and_fills_trailing_slots_with_liquid_leaders() {
        let now = 1_797_829_000_000;
        let mut scan = Scanner::default();
        // Illiquid penny stock with a massive -500 bps drop.
        add_sample(&mut scan, "NSE_EQ|PENNY", "10.00", "9.50", 1_000.0, now);
        // Illiquid mid-price stock with a huge -400 bps drop.
        add_sample(&mut scan, "NSE_EQ|MICRO", "300.00", "288.00", 500.0, now);
        // Over-priced stock above max_price with high turnover and -300 bps drop.
        add_sample(
            &mut scan,
            "NSE_EQ|MRF",
            "50000.00",
            "48500.00",
            20_000.0,
            now,
        );
        // Liquid mover inside [100, 5000] with -80 bps drop.
        add_sample(
            &mut scan,
            "NSE_EQ|LIQ_DROP",
            "1000.00",
            "992.00",
            5_000_000.0,
            now,
        );
        // Liquid flat stock inside [100, 5000] (no drop, should fill trailing slot).
        add_sample(
            &mut scan,
            "NSE_EQ|LIQ_FLAT",
            "500.00",
            "500.50",
            8_000_000.0,
            now,
        );

        let screen = Screen::parse(&json!({
            "promotion": {
                "order": "falling",
                "min_move_bps": 15,
                "min_price": 100,
                "max_price": 5000,
                "liquid_universe": 2
            }
        }))
        .unwrap();

        let mut selection = Selection::default();
        selection.refresh(
            &scan,
            now,
            screen.as_ref(),
            &BTreeSet::new(),
            std::iter::empty(),
            2,
        );

        let nominees: Vec<_> = selection.nominees().collect();
        assert_eq!(nominees, vec!["NSE_EQ|LIQ_DROP"]);
        assert_eq!(
            selection.keys(),
            &["NSE_EQ|LIQ_DROP".to_owned(), "NSE_EQ|LIQ_FLAT".to_owned()]
        );
    }

    #[test]
    fn pullback_order_prefers_elevated_range_and_evicts_stale_residents() {
        let now = 1_797_829_000_000;
        let mut scan = Scanner::default();
        // Free-falling stock: -100 bps move, range_position = 0.0.
        for (i, px) in ["1000.00", "996.00", "993.00", "990.00"].iter().enumerate() {
            let t = now - (3 - i as i64) * 30_000;
            scan.observe_price(
                t,
                "NSE_EQ|CRASH",
                Price::parse(px).unwrap(),
                t,
                t,
                2_000,
                None,
            )
            .unwrap();
        }
        // Controlled pullback: starts 1000, dips to 994, rebounds to 1002, now 998.5
        // (-15 bps move, range_position = (998.5-994)/(1002-994) = 0.5625).
        for (i, px) in ["1000.00", "994.00", "1002.00", "998.50"]
            .iter()
            .enumerate()
        {
            let t = now - (3 - i as i64) * 30_000;
            scan.observe_price(
                t,
                "NSE_EQ|PULLBACK",
                Price::parse(px).unwrap(),
                t,
                t,
                2_000,
                None,
            )
            .unwrap();
        }
        // Stale stock whose last LTPC tick was 90s ago even if scan_activity is fresh.
        add_sample(
            &mut scan,
            "NSE_EQ|SILENT",
            "1000.00",
            "998.00",
            9_000_000.0,
            now - 90_000,
        );
        scan.samples.get_mut("NSE_EQ|SILENT").unwrap().scan_activity = Some(now);
        scan.samples.get_mut("NSE_EQ|SILENT").unwrap().fresh_for_ms = Some(120_000);

        for key in ["NSE_EQ|CRASH", "NSE_EQ|PULLBACK"] {
            let s = scan.samples.get_mut(key).unwrap();
            s.avg_daily_volume = Some(5_000_000.0);
            s.avg_daily_volume_sessions = Some(20);
        }

        let screen = Screen::parse(&json!({
            "promotion": {
                "order": "pullback",
                "min_move_bps": 10,
                "max_move_bps": 120,
                "min_range_position_bps": 4500,
                "max_volatility_bps": 100,
                "min_price": 100,
                "max_price": 5000
            }
        }))
        .unwrap();

        let mut selection = Selection::default();
        selection.refresh(
            &scan,
            now,
            screen.as_ref(),
            &BTreeSet::new(),
            std::iter::empty(),
            2,
        );
        // Only PULLBACK qualifies; CRASH fails min_range_position and SILENT fails per-key recency.
        let nominees: Vec<_> = selection.nominees().collect();
        assert_eq!(nominees, vec!["NSE_EQ|PULLBACK"]);

        // Advance past STALE_RESIDENCY_MS (4s) without any executable quote for PULLBACK.
        // Resident loses residency protection and is evicted when it no longer qualifies.
        let later = now + STALE_RESIDENCY_MS + 500;
        scan.observe_price(
            later,
            "NSE_EQ|PULLBACK",
            Price::parse("1003.00").unwrap(),
            later,
            later,
            2_000,
            None,
        )
        .unwrap();
        selection.refresh(
            &scan,
            later,
            screen.as_ref(),
            &BTreeSet::new(),
            std::iter::empty(),
            2,
        );
        assert!(selection.nominees().next().is_none());
    }
}
