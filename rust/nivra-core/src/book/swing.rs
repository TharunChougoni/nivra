//! The swing sleeve's standing plans and nightly archive-bar rebalance orders.

use super::{BookError, BookResult, named_enum};
use crate::finance::Side;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One planned swing trade, prices in paise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingPlan {
    pub plan_id: String,
    pub symbol: String,
    pub units: u64,
    pub entry_paise: i64,
    pub stop_paise: i64,
    pub target_paise: i64,
    /// The last session the entry may fill.
    pub valid_until: NaiveDate,
}

impl SwingPlan {
    pub fn validate(&self) -> BookResult<()> {
        if self.plan_id.is_empty() || self.symbol.is_empty() || self.units == 0 {
            return Err(BookError("swing_plan_invalid"));
        }
        if !(0 < self.stop_paise
            && self.stop_paise < self.entry_paise
            && self.entry_paise < self.target_paise)
        {
            return Err(BookError("swing_plan_prices_invalid"));
        }
        Ok(())
    }
}

named_enum!(
    /// Where a plan's orders stand.
    SwingOrderState, "swing_order_state_unknown" {
        Pending => "pending",
        Entered => "entered",
        Exited => "exited",
        Cancelled => "cancelled",
        Expired => "expired",
    }
);

impl SwingOrderState {
    /// A plan moves forward only: pending to entered or a terminal state,
    /// entered to exited.
    pub fn can_move_to(self, next: Self) -> bool {
        matches!(
            (self, next),
            (
                Self::Pending,
                Self::Entered | Self::Cancelled | Self::Expired
            ) | (Self::Entered, Self::Exited)
        )
    }
}

/// A plan and its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingOrder {
    pub plan: SwingPlan,
    pub state: SwingOrderState,
    pub updated_ms: i64,
}

named_enum!(
    /// Lifecycle state of one nightly CNC swing rebalance order during the
    /// `09:15–09:45` opening execution window.
    SwingRebalanceState, "swing_rebalance_state_unknown" {
        Pending => "pending",
        Filled => "filled",
        AbandonedShortfall => "abandoned_shortfall",
        AbandonedWindow => "abandoned_window",
        AbandonedCircuit => "abandoned_circuit",
    }
);

impl SwingRebalanceState {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Pending)
    }
}

/// One all-or-nothing CNC order emitted by the nightly `archive_bars_luau_v1`
/// replay for execution at the next session's open (`09:15–09:45` IST).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingRebalanceOrder {
    pub symbol: String,
    pub side: Side,
    pub units: u64,
    /// Reference price (last official close or open) in paise for opening
    /// shortfall telemetry and `max_shortfall_bps` gating.
    pub reference_paise: i64,
}

impl SwingRebalanceOrder {
    pub fn validate(&self) -> BookResult<()> {
        if self.symbol.is_empty() || self.units == 0 || self.reference_paise <= 0 {
            return Err(BookError("swing_rebalance_order_invalid"));
        }
        Ok(())
    }
}

/// Live vs replay holding mismatch reported alongside a nightly `SwingRebalancePlan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingTrackingDiff {
    pub symbol: String,
    pub live_units: u64,
    pub replay_units: u64,
}

/// Nightly CNC swing rebalance plan generated from official archive daily bars
/// adjusted to `basis_date`'s basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwingRebalancePlan {
    pub plan_date: NaiveDate,
    pub basis_date: NaiveDate,
    pub strategy_id: String,
    pub bars_digest: String,
    pub plan_digest: String,
    pub orders: Vec<SwingRebalanceOrder>,
    pub replay_holdings: BTreeMap<String, u64>,
    pub tracking_diffs: Vec<SwingTrackingDiff>,
}

/// Signed adverse shortfall in basis points against `reference_paise`
/// (positive = worse than reference: higher ask on buy, lower bid on sell).
/// Returns `Err(SwingRebalanceState::AbandonedShortfall)` when adverse
/// shortfall exceeds `max_shortfall_bps`.
pub fn evaluate_swing_shortfall(
    side: Side,
    quote_paise: i64,
    reference_paise: i64,
    max_shortfall_bps: u32,
) -> std::result::Result<i64, (i64, SwingRebalanceState)> {
    if quote_paise <= 0 || reference_paise <= 0 {
        return Err((i64::MAX, SwingRebalanceState::AbandonedShortfall));
    }
    let adverse = match side {
        Side::Buy => quote_paise.saturating_sub(reference_paise),
        Side::Sell => reference_paise.saturating_sub(quote_paise),
    };
    let bps = (i128::from(adverse) * 10_000 / i128::from(reference_paise)) as i64;
    if bps > i64::from(max_shortfall_bps) {
        Err((bps, SwingRebalanceState::AbandonedShortfall))
    } else {
        Ok(bps)
    }
}

/// Reconcile live `cash_swing` CNC holdings against the replay book's holdings
/// and report every symbol whose units differ.
pub fn reconcile_swing_holdings(
    live: &BTreeMap<String, u64>,
    replay: &BTreeMap<String, u64>,
) -> Vec<SwingTrackingDiff> {
    let mut keys = std::collections::BTreeSet::new();
    keys.extend(live.keys().cloned());
    keys.extend(replay.keys().cloned());
    keys.into_iter()
        .filter_map(|symbol| {
            let live_units = live.get(&symbol).copied().unwrap_or(0);
            let replay_units = replay.get(&symbol).copied().unwrap_or(0);
            (live_units != replay_units).then_some(SwingTrackingDiff {
                symbol,
                live_units,
                replay_units,
            })
        })
        .collect()
}
