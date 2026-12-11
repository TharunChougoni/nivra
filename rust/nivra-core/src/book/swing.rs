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

/// One swing plan executed at a session's official open: the shadow dry run
/// of a plan frozen at the previous close, from the replay book it targets.
pub struct SwingOpenRun<'a> {
    pub orders: &'a [SwingRebalanceOrder],
    /// The replay book's holdings the orders start from.
    pub holdings: &'a BTreeMap<String, u64>,
    /// Settled cash beside those holdings, in paise.
    pub cash_paise: i64,
    /// Each symbol's official `(open, close)` on the session, in paise.
    pub bars: &'a BTreeMap<String, (i64, i64)>,
    pub costs: &'a crate::finance::CostStack,
    /// Share of a sale's proceeds that may fund a buy the same session.
    pub sale_credit_bps: u32,
    pub max_shortfall_bps: u32,
}

/// What the open did, and the book marked at the session's close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwingOpenResult {
    pub fills: u64,
    /// Orders not filled: no bar, shortfall past the limit, units not held or
    /// not enough buying power.
    pub refusals: u64,
    pub holdings: BTreeMap<String, u64>,
    pub cash_paise: i64,
    /// Cash plus holdings at the session's official close.
    pub marked_paise: i64,
}

/// Execute `run.orders` at the open as the live executor does: sells first,
/// then buys funded by cash and `sale_credit_bps` of the session's sale
/// proceeds, each order all or nothing and gated by `max_shortfall_bps`
/// against its reference price. The fill price is the official open; costs
/// settle as delivery.
pub fn simulate_swing_open(
    run: &SwingOpenRun<'_>,
) -> Result<SwingOpenResult, crate::finance::FinancialError> {
    use crate::finance::{CostClass, CostOrder, FinancialError, Money};
    let fee = |side, notional: i64| {
        run.costs.settle(CostOrder::delivery(
            side,
            CostClass::Equity,
            Money::from_paise(notional)?,
        ))
    };
    let mut result = SwingOpenResult {
        fills: 0,
        refusals: 0,
        holdings: run.holdings.clone(),
        cash_paise: run.cash_paise,
        marked_paise: 0,
    };
    let mut buying_power = run.cash_paise;
    let sells = run.orders.iter().filter(|o| o.side == Side::Sell);
    let buys = run.orders.iter().filter(|o| o.side == Side::Buy);
    for order in sells.chain(buys) {
        let Some(&(open, _)) = run.bars.get(&order.symbol) else {
            result.refusals += 1;
            continue;
        };
        if evaluate_swing_shortfall(
            order.side,
            open,
            order.reference_paise,
            run.max_shortfall_bps,
        )
        .is_err()
        {
            result.refusals += 1;
            continue;
        }
        let units = i64::try_from(order.units).map_err(|_| FinancialError::DecimalRange)?;
        let notional = open
            .checked_mul(units)
            .ok_or(FinancialError::DecimalRange)?;
        let cost = fee(order.side, notional)?;
        let held = result.holdings.entry(order.symbol.clone()).or_default();
        match order.side {
            Side::Sell if *held < order.units => {
                result.refusals += 1;
                continue;
            }
            Side::Sell => {
                *held -= order.units;
                let credit =
                    i64::try_from(i128::from(notional) * i128::from(run.sale_credit_bps) / 10_000)
                        .map_err(|_| FinancialError::DecimalRange)?;
                result.cash_paise += notional - cost;
                buying_power += credit - cost;
            }
            Side::Buy if notional + cost > buying_power => {
                result.refusals += 1;
                continue;
            }
            Side::Buy => {
                *held += order.units;
                result.cash_paise -= notional + cost;
                buying_power -= notional + cost;
            }
        }
        result.fills += 1;
    }
    result.holdings.retain(|_, units| *units > 0);
    result.marked_paise = result.cash_paise;
    for (symbol, units) in &result.holdings {
        // A held name with no bar on the session is marked at nothing.
        let close = run.bars.get(symbol).map_or(0, |bar| bar.1);
        let units = i64::try_from(*units).map_err(|_| FinancialError::DecimalRange)?;
        result.marked_paise += close
            .checked_mul(units)
            .ok_or(FinancialError::DecimalRange)?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_open_fills_within_shortfall_and_buying_power_and_marks_at_close() {
        let costs: crate::finance::CostStack =
            serde_json::from_str(include_str!("../../../../fixtures/paper-costs-zero.json"))
                .unwrap();
        let order = |symbol: &str, side, units, reference_paise| SwingRebalanceOrder {
            symbol: symbol.into(),
            side,
            units,
            reference_paise,
        };
        let bars = BTreeMap::from([
            ("A".to_string(), (10_000, 11_000)),
            ("B".to_string(), (10_000, 9_000)),
            ("C".to_string(), (20_000, 20_000)),
        ]);
        let orders = [
            order("A", Side::Buy, 5, 10_000),
            // 100 bps over its reference with a 50 bps limit.
            order("C", Side::Buy, 1, 19_800),
            order("B", Side::Buy, 5, 10_000),
            // Not affordable after A and B, and not on the tape.
            order("B", Side::Buy, 1, 10_000),
            order("Z", Side::Buy, 1, 10_000),
            // More units than the book holds, then a sale that funds 80%.
            order("A", Side::Sell, 9, 10_000),
            order("B", Side::Sell, 2, 10_000),
        ];
        let held = BTreeMap::from([("B".to_string(), 2)]);
        let run = SwingOpenRun {
            orders: &orders,
            holdings: &held,
            bars: &bars,
            cash_paise: 84_000,
            costs: &costs,
            sale_credit_bps: 8_000,
            max_shortfall_bps: 50,
        };
        let result = simulate_swing_open(&run).unwrap();
        // Sale credit 16_000 + 84_000 cash buys A and B; the last B is short.
        assert_eq!((result.fills, result.refusals), (3, 4));
        assert_eq!(
            result.holdings,
            BTreeMap::from([("A".to_string(), 5), ("B".to_string(), 5)])
        );
        assert_eq!(result.cash_paise, 4_000);
        assert_eq!(result.marked_paise, 4_000 + 5 * 11_000 + 5 * 9_000);
    }
}
