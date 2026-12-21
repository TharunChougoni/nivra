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
    min_price: Option<f64>,
    #[serde(default)]
    max_price: Option<f64>,
    #[serde(default)]
    min_avg_daily_turnover: Option<f64>,
    #[serde(default)]
    liquid_universe: Option<usize>,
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
        if screen.min_price.is_some_and(|v| !v.is_finite() || v < 0.0)
            || screen.max_price.is_some_and(|v| !v.is_finite() || v <= 0.0)
            || screen
                .min_avg_daily_turnover
                .is_some_and(|v| !v.is_finite() || v < 0.0)
            || screen.liquid_universe == Some(0)
        {
            return Err("strategy_promotion_invalid");
        }
        if let (Some(lo), Some(hi)) = (screen.min_price, screen.max_price)
            && lo > hi
        {
            return Err("strategy_promotion_invalid");
        }
        Ok(screen)
    }

    fn score(&self, price_move: f64) -> Option<f64> {
        let score = match self.order {
            Order::Rising => price_move,
            Order::Falling => -price_move,
            Order::LargestMove => price_move.abs(),
        };
        (score > 0.0 && score >= self.min_move_bps).then_some(score)
    }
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
            let Some(value) = screening_move(sample, now) else {
                continue;
            };
            let key = key.as_str();
            moves.push((key, sample, value));
            if !held.contains(key)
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

        let mut nominees = moves
            .into_iter()
            .filter(|(key, sample, _)| {
                !held.contains(*key)
                    && price_ok(sample)
                    && turnover_ok(sample)
                    && liquid_pool.as_ref().is_none_or(|pool| pool.contains(key))
            })
            .filter_map(|(key, _, value)| screen?.score(value).map(|score| (key, score)))
            .collect::<Vec<_>>();
        nominees.sort_unstable_by(|(a, x), (b, y)| y.total_cmp(x).then(a.cmp(b)));

        let limit = slots.min(MAX_ENTRY_KEYS);
        let mut next = Vec::with_capacity(slots);
        // Retain residents in their prior order. The new ranking fills the
        // vacancies in that set, then the ranker and causal liquid leaders fill
        // any remaining slots.
        next.extend(
            self.keys
                .iter()
                .filter(|key| {
                    !held.contains(*key)
                        && self
                            .nominated_at
                            .get(*key)
                            .is_some_and(|at| now.saturating_sub(*at) < RESIDENCY_MS)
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
            if !held.contains(key) && !next.iter().any(|candidate| candidate == key) {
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
        indexed_features(
            scan,
            self.keys
                .iter()
                .filter(|key| covered(key))
                .take(top_n.min(MAX_ENTRY_KEYS)),
            now,
            self.market_median,
        )
        .into_iter()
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
}
