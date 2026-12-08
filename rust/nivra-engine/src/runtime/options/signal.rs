//! Option chain signals: deterministic moves on the Nifty option chain that
//! the host records in the option archive. One fires when spot, a near-money
//! premium or its open interest moves past a threshold since the last signal,
//! and only while a contract near the money is liquid and affordable enough
//! to act on. A signal starts no model turn and opens no position.
use super::SpotQuote;
use super::chain::{Chain, ChainRow};
use crate::runtime::market_archive::options::spot as archive_spot;
use nivra_core::execution::Scanner;
use nivra_store::market_archive::options::{GateCandidate, GateObservation};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SignalSettings {
    /// Nifty spot move since the reference, in bps.
    pub spot_move_bps: f64,
    /// Mid-premium move of a near-money contract since its reference, in bps.
    pub premium_move_bps: f64,
    /// Open-interest change of a near-money contract since its reference, in %.
    pub oi_shift_pct: f64,
    /// Strikes either side of the at-the-money strike in the chain.
    pub strikes_near: usize,
    /// Widest spread a contract may show, in ticks.
    pub max_spread_ticks: u64,
    /// Lots the thinner side of the best level must hold.
    pub min_depth_lots: u64,
    /// Highest round-trip fees, slippage and spread, in bps of the premium.
    pub max_cost_bps: f64,
    /// Quiet time per instrument and reason after a signal.
    pub cooldown_ms: i64,
    /// Exchange-local minute after which expiry day raises no signal.
    pub expiry_day_last_minute: u32,
}

impl Default for SignalSettings {
    fn default() -> Self {
        Self {
            spot_move_bps: 30.0,
            premium_move_bps: 1_500.0,
            oi_shift_pct: 10.0,
            strikes_near: 2,
            max_spread_ticks: 4,
            min_depth_lots: 2,
            max_cost_bps: 300.0,
            cooldown_ms: 10 * 60_000,
            expiry_day_last_minute: 13 * 60 + 30,
        }
    }
}

impl SignalSettings {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn validate(&self) -> bool {
        [
            self.spot_move_bps,
            self.premium_move_bps,
            self.oi_shift_pct,
            self.max_cost_bps,
        ]
        .iter()
        .all(|value| value.is_finite() && *value > 0.0)
            && (1..=10).contains(&self.strikes_near)
            && (1..=1_000).contains(&self.max_spread_ticks)
            && (1..=1_000).contains(&self.min_depth_lots)
            && (0..=86_400_000).contains(&self.cooldown_ms)
            && self.expiry_day_last_minute < 24 * 60
    }

    /// A contract a long entry could take now: a tight spread, depth
    /// for the minimum lots, at least one affordable lot and room after costs.
    pub(crate) fn tradable(&self, row: &ChainRow) -> bool {
        row.spread_ticks <= self.max_spread_ticks
            && row.depth_lots >= self.min_depth_lots
            && row.affordable_lots >= 1
            && row.round_trip_cost_bps <= self.max_cost_bps
    }
}

/// One chain move past its threshold.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Signal {
    pub reason: &'static str,
    pub instrument_key: String,
    /// The move that fired it: bps, or percent for open interest.
    pub score: f64,
    pub observed_ms: i64,
}

impl Signal {
    fn new(key: &str, reason: &'static str, now: i64, score: f64) -> Self {
        Self {
            reason,
            instrument_key: key.to_owned(),
            score: (score * 100.0).round() / 100.0,
            observed_ms: now,
        }
    }
}

/// References each move is measured from. A signal moves its reference to
/// the value it fired on.
#[derive(Default)]
pub(crate) struct SignalState {
    spot: Option<f64>,
    premium: BTreeMap<String, f64>,
    oi: BTreeMap<String, u64>,
    cooldown_until: BTreeMap<(String, &'static str), i64>,
}

impl SignalState {
    /// True, and the cooldown armed, when this instrument and reason may fire.
    fn arm(&mut self, key: &str, reason: &'static str, now: i64, cooldown_ms: i64) -> bool {
        let slot = (key.to_owned(), reason);
        if self
            .cooldown_until
            .get(&slot)
            .is_some_and(|until| now < *until)
        {
            return false;
        }
        self.cooldown_until.insert(slot, now + cooldown_ms);
        true
    }

    /// Evaluate one scan cycle's chain. `open` is the continuous session
    /// before the pre-close review; outside it a chain only sets references.
    pub(crate) fn observe(
        &mut self,
        s: &SignalSettings,
        chain: &Chain,
        now: i64,
        minute: u32,
        open: bool,
    ) -> Vec<Signal> {
        let live = open && !(chain.expiry_day && minute >= s.expiry_day_last_minute);
        let mut fired = Vec::new();
        let reference = *self.spot.get_or_insert(chain.spot_value);
        let spot_move = bps(reference, chain.spot_value);
        if live
            && spot_move.abs() >= s.spot_move_bps
            && chain.rows.iter().any(|row| s.tradable(row))
            && self.arm(&chain.underlying_key, "spot_move", now, s.cooldown_ms)
        {
            self.spot = Some(chain.spot_value);
            fired.push(Signal::new(
                &chain.underlying_key,
                "spot_move",
                now,
                spot_move,
            ));
        }
        for row in &chain.rows {
            let key = &row.instrument_key;
            let tradable = live && s.tradable(row);
            let reference = *self.premium.entry(key.clone()).or_insert(row.mid);
            let premium_move = bps(reference, row.mid);
            if tradable
                && premium_move.abs() >= s.premium_move_bps
                && self.arm(key, "premium_move", now, s.cooldown_ms)
            {
                self.premium.insert(key.clone(), row.mid);
                fired.push(Signal::new(key, "premium_move", now, premium_move));
            }
            let Some(oi) = row.open_interest else {
                continue;
            };
            let reference = *self.oi.entry(key.clone()).or_insert(oi);
            if reference == 0 {
                self.oi.insert(key.clone(), oi);
                continue;
            }
            let shift = (oi as f64 - reference as f64) / reference as f64 * 100.0;
            if tradable
                && shift.abs() >= s.oi_shift_pct
                && self.arm(key, "oi_shift", now, s.cooldown_ms)
            {
                self.oi.insert(key.clone(), oi);
                fired.push(Signal::new(key, "oi_shift", now, shift));
            }
        }
        fired
    }
}

fn bps(from: f64, to: f64) -> f64 {
    (to - from) / from * 10_000.0
}

/// The archive row for a chain that signalled: the host's own screen over the
/// exact chain, with each displayed contract's original quote. No model ranks
/// it, so the recorded verdict passes and names no prospect.
pub(crate) fn observation(
    settings: &SignalSettings,
    chain: &Chain,
    scanner: &Scanner,
    spot: &SpotQuote,
    signals: &[Signal],
) -> GateObservation {
    let candidates = chain
        .rows
        .iter()
        .filter_map(|row| {
            let quote = scanner
                .samples
                .get(&row.instrument_key)?
                .executable
                .clone()?;
            Some(GateCandidate {
                instrument_key: row.instrument_key.clone(),
                quote,
                offset: row.offset,
                spread_ticks: row.spread_ticks,
                depth_lots: row.depth_lots,
                round_trip_cost_bps: row.round_trip_cost_bps,
                tradable: settings.tradable(row),
            })
        })
        .collect();
    GateObservation {
        spot: Some(archive_spot(spot)),
        candidates,
        input: json!({"chain":chain,"signals":signals,"settings":settings}),
        verdict: Some(json!({"escalate":false,"reason":"no_model_screen","prospects":[]})),
    }
}

#[cfg(test)]
mod tests;
