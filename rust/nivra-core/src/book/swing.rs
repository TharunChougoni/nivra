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
    /// The replay book's settled cash at the basis close.
    pub replay_cash: crate::finance::Amount,
    /// The replay book's sale proceeds not yet settled at the basis close.
    pub replay_unsettled: crate::finance::Amount,
    pub tracking_diffs: Vec<SwingTrackingDiff>,
}

/// The `strategy_id` of a [`protective_swing_plan`].
pub const PROTECTIVE_SWING_PLAN: &str = "protective_exits";

/// The plan for a session no swing version may run, because it was demoted,
/// refused or stood down: every held lot is sold at the open, gated against
/// its last mark, so no lot is left without an exit. `held` maps each symbol
/// to its units and last mark in paise. `None` when nothing is held.
pub fn protective_swing_plan(
    plan_date: NaiveDate,
    basis_date: NaiveDate,
    held: &BTreeMap<String, (u64, i64)>,
) -> BookResult<Option<SwingRebalancePlan>> {
    if held.is_empty() {
        return Ok(None);
    }
    let mut orders = Vec::with_capacity(held.len());
    for (symbol, &(units, mark_paise)) in held {
        let order = SwingRebalanceOrder {
            symbol: symbol.clone(),
            side: Side::Sell,
            units,
            reference_paise: mark_paise,
        };
        order.validate()?;
        orders.push(order);
    }
    let payload = serde_json::json!({
        "plan_date": plan_date,
        "basis_date": basis_date,
        "strategy_id": PROTECTIVE_SWING_PLAN,
        "orders": orders,
    });
    Ok(Some(SwingRebalancePlan {
        plan_date,
        basis_date,
        strategy_id: PROTECTIVE_SWING_PLAN.into(),
        bars_digest: String::new(),
        plan_digest: crate::hash::sha256_hex(payload.to_string().as_bytes()),
        orders,
        replay_holdings: BTreeMap::new(),
        replay_cash: crate::finance::Amount::ZERO,
        replay_unsettled: crate::finance::Amount::ZERO,
        tracking_diffs: Vec::new(),
    }))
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
    /// The replay book's cash at the basis close, in paise, its unsettled
    /// sale proceeds included: they settle before the next open.
    pub cash_paise: i64,
    /// Each held symbol's official close on the basis session, in paise,
    /// which values the starting book.
    pub basis_close: &'a BTreeMap<String, i64>,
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
    /// not even one unit affordable.
    pub refusals: u64,
    pub holdings: BTreeMap<String, u64>,
    pub cash_paise: i64,
    /// Cash plus holdings at the basis close, before the open.
    pub opening_paise: i64,
    /// Cash plus holdings at the session's official close.
    pub marked_paise: i64,
}

impl SwingOpenResult {
    /// The session's P&L after costs, in paise.
    pub fn net_paise(&self) -> i64 {
        self.marked_paise - self.opening_paise
    }
}

/// Execute `run.orders` at the open as the live executor does: sells first,
/// then buys funded by cash and `sale_credit_bps` of the session's sale
/// proceeds, each gated by `max_shortfall_bps` against its reference price.
/// Each fill is priced from the official open with the cost stack's
/// slippage, as live prices a quote, and settles as delivery. A sale closes
/// the whole lot; a buy sizes down to what its buying power affords.
pub fn simulate_swing_open(
    run: &SwingOpenRun<'_>,
) -> Result<SwingOpenResult, crate::finance::FinancialError> {
    use crate::execution::Portfolio;
    use crate::finance::{Amount, CostClass, CostKind, CostOrder, FinancialError, Money, Price};
    let range = || FinancialError::DecimalRange;
    let value = |holdings: &BTreeMap<String, u64>, price: &dyn Fn(&str) -> i64| {
        holdings.iter().try_fold(0_i64, |sum, (symbol, units)| {
            let units = i64::try_from(*units).map_err(|_| range())?;
            price(symbol)
                .checked_mul(units)
                .and_then(|v| sum.checked_add(v))
                .ok_or_else(range)
        })
    };
    // A held name with no bar is valued at nothing.
    let opening_paise = run
        .cash_paise
        .checked_add(value(run.holdings, &|symbol| {
            run.basis_close.get(symbol).copied().unwrap_or(0)
        })?)
        .ok_or_else(range)?;
    // The replay book's precision unit, not an exchange tick.
    let tick = Price::try_from(Amount::from_paise(1))?;
    let mut result = SwingOpenResult {
        fills: 0,
        refusals: 0,
        holdings: run.holdings.clone(),
        cash_paise: run.cash_paise,
        opening_paise,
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
        let buy = order.side == Side::Buy;
        let price = Portfolio::execution_with_costs(
            Price::try_from(Amount::from_paise(open))?,
            tick,
            buy,
            run.costs,
        )
        .map_err(|_| range())?;
        let held = result.holdings.entry(order.symbol.clone()).or_default();
        let units = if buy {
            let affordable = run.costs.affordable_cash_lots(
                price,
                Amount::from_paise(buying_power.max(0)),
                i64::try_from(order.units).map_err(|_| range())?,
                CostKind::delivery(CostClass::Equity),
                false,
                0,
            )?;
            order.units.min(affordable)
        } else if *held < order.units {
            0
        } else {
            order.units
        };
        if units == 0 {
            result.refusals += 1;
            continue;
        }
        let notional = Money::try_from(price.amount().checked_mul(Amount::from_unsigned(units))?)?;
        let cost =
            run.costs
                .settle(CostOrder::delivery(order.side, CostClass::Equity, notional))?;
        let notional = notional.to_paise().ok_or_else(range)?;
        if buy {
            *held += units;
            result.cash_paise -= notional + cost;
            buying_power -= notional + cost;
        } else {
            *held -= units;
            let credit =
                i64::try_from(i128::from(notional) * i128::from(run.sale_credit_bps) / 10_000)
                    .map_err(|_| range())?;
            result.cash_paise += notional - cost;
            buying_power += credit - cost;
        }
        result.fills += 1;
    }
    result.holdings.retain(|_, units| *units > 0);
    result.marked_paise = result
        .cash_paise
        .checked_add(value(&result.holdings, &|symbol| {
            run.bars.get(symbol).map_or(0, |bar| bar.1)
        })?)
        .ok_or_else(range)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_run_open_prices_like_live_sizes_buys_down_and_starts_from_replay_cash() {
        let mut costs: serde_json::Value =
            serde_json::from_str(include_str!("../../../../fixtures/paper-costs-zero.json"))
                .unwrap();
        costs["slippage_bps"] = "100".into();
        let costs: crate::finance::CostStack = serde_json::from_value(costs).unwrap();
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
            // Affordable only in part after A: live sizes it down.
            order("B", Side::Buy, 5, 10_000),
            order("Z", Side::Buy, 1, 10_000),
            // More units than the book holds, then a sale that funds 80%.
            order("A", Side::Sell, 9, 10_000),
            order("B", Side::Sell, 2, 10_000),
        ];
        let held = BTreeMap::from([("B".to_string(), 2)]);
        let basis_close = BTreeMap::from([("B".to_string(), 9_500)]);
        let run = SwingOpenRun {
            orders: &orders,
            holdings: &held,
            cash_paise: 84_000,
            basis_close: &basis_close,
            bars: &bars,
            costs: &costs,
            sale_credit_bps: 8_000,
            max_shortfall_bps: 50,
        };
        let result = simulate_swing_open(&run).unwrap();
        // B sells at 99.00 (19_800, 15_840 of it spendable); A buys at
        // 101.00; 49_340 left buys four of B's five.
        assert_eq!((result.fills, result.refusals), (3, 3));
        assert_eq!(
            result.holdings,
            BTreeMap::from([("A".to_string(), 5), ("B".to_string(), 4)])
        );
        assert_eq!(result.cash_paise, 84_000 + 19_800 - 50_500 - 40_400);
        assert_eq!(result.opening_paise, 84_000 + 2 * 9_500);
        assert_eq!(result.marked_paise, 12_900 + 5 * 11_000 + 4 * 9_000);
        assert_eq!(result.net_paise(), 900);
    }
}
