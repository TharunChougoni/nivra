//! Direct `cash_swing` CNC execution: nightly rebalance plan storage,
//! idempotent `09:15–09:45` IST opening execution (sells first, 80% same-day
//! `BuyOnly` credit, `max_shortfall_bps` & circuit guards, clean `09:45`
//! window expiry), and rollover corporate-action lot adjustments.

use crate::runtime::{Config, Result, book_db};
use chrono::NaiveDate;
use nivra_core::execution::Scanner;
use nivra_core::{
    book::{
        Availability, CorporateAction, PositionEvent, SleeveId, SwingRebalanceOrder,
        SwingRebalancePlan, SwingRebalanceState, SwingTrackingDiff, evaluate_swing_shortfall,
    },
    corporate::ActionKind,
    execution::{ExitIntent, ExitReason, Instrument, PlanOrder, Portfolio},
    finance::{Amount, CostKind, Price, Side},
    market::MAX_FINANCIAL_AGE_MS,
    time::ist_minute,
};
use nivra_store::market_archive::RecordedCorporateAction;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// One persisted row of `swing_rebalance_orders`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredSwingOrder {
    pub plan_date: NaiveDate,
    pub order: SwingRebalanceOrder,
    pub plan_digest: String,
    pub state: SwingRebalanceState,
    pub fill_idx: Option<usize>,
    pub shortfall_bps: Option<i64>,
    pub filled_units: u64,
}

/// Persist a nightly `SwingRebalancePlan` idempotently into `paper.sqlite`.
/// Returns `Ok(true)` when newly stored, `Ok(false)` when the same plan digest
/// is already stored, and `Err("swing_plan_conflict")` if a different digest
/// already exists for `plan.plan_date`.
pub(crate) fn store_plan(
    db: &mut Connection,
    plan: &SwingRebalancePlan,
    now_ms: i64,
) -> Result<bool> {
    for order in &plan.orders {
        order.validate().map_err(|e| e.0)?;
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT plan_digest FROM swing_rebalance_plans WHERE plan_date = ?1",
            [plan.plan_date.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(digest) = existing {
        if digest == plan.plan_digest {
            return Ok(false);
        }
        return Err("swing_plan_conflict".into());
    }
    tx.execute(
        "INSERT INTO swing_rebalance_plans (
            plan_date, basis_date, strategy_id, bars_digest, plan_digest,
            tracking_diffs_json, created_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            plan.plan_date.to_string(),
            plan.basis_date.to_string(),
            plan.strategy_id,
            plan.bars_digest,
            plan.plan_digest,
            serde_json::to_string(&plan.tracking_diffs)?,
            now_ms,
        ],
    )?;
    for order in &plan.orders {
        tx.execute(
            "INSERT INTO swing_rebalance_orders (
                plan_date, symbol, side, units, reference_paise, plan_digest,
                state, fill_idx, shortfall_bps, updated_ms, filled_units
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', NULL, NULL, ?7, 0)",
            params![
                plan.plan_date.to_string(),
                order.symbol,
                match order.side {
                    Side::Buy => "buy",
                    Side::Sell => "sell",
                },
                i64::try_from(order.units)?,
                order.reference_paise,
                plan.plan_digest,
                now_ms,
            ],
        )?;
    }
    tx.commit()?;
    Ok(true)
}

/// Load all swing rebalance orders for `plan_date`, sells before buys.
pub(crate) fn load_orders(db: &Connection, plan_date: NaiveDate) -> Result<Vec<StoredSwingOrder>> {
    let mut stmt = db.prepare(
        "SELECT symbol, side, units, reference_paise, plan_digest, state, fill_idx, shortfall_bps, filled_units
         FROM swing_rebalance_orders
         WHERE plan_date = ?1
         ORDER BY CASE side WHEN 'sell' THEN 0 ELSE 1 END, symbol",
    )?;
    let mut rows = stmt.query([plan_date.to_string()])?;
    let mut orders = Vec::new();
    while let Some(row) = rows.next()? {
        let side = match row.get::<_, String>(1)?.as_str() {
            "buy" => Side::Buy,
            "sell" => Side::Sell,
            _ => return Err("book_store_row_invalid".into()),
        };
        let state: SwingRebalanceState = row
            .get::<_, String>(5)?
            .parse()
            .map_err(|_| "book_store_row_invalid")?;
        let fill_idx = row
            .get::<_, Option<i64>>(6)?
            .map(usize::try_from)
            .transpose()?;
        orders.push(StoredSwingOrder {
            plan_date,
            order: SwingRebalanceOrder {
                symbol: row.get(0)?,
                side,
                units: u64::try_from(row.get::<_, i64>(2)?)?,
                reference_paise: row.get(3)?,
            },
            plan_digest: row.get(4)?,
            state,
            fill_idx,
            shortfall_bps: row.get(7)?,
            filled_units: u64::try_from(row.get::<_, i64>(8)?)?,
        });
    }
    Ok(orders)
}

/// Symbols of currently `Pending` swing rebalance orders for `plan_date`.
pub(crate) fn pending_order_keys(db: &Connection, plan_date: NaiveDate) -> Result<Vec<String>> {
    let mut stmt = db.prepare(
        "SELECT symbol
         FROM swing_rebalance_orders
         WHERE plan_date = ?1 AND state = 'pending'
         ORDER BY CASE side WHEN 'sell' THEN 0 ELSE 1 END, symbol",
    )?;
    let mut rows = stmt.query([plan_date.to_string()])?;
    let mut keys = Vec::new();
    while let Some(row) = rows.next()? {
        keys.push(row.get(0)?);
    }
    Ok(keys)
}

struct OrderProgress<'a> {
    plan_date: NaiveDate,
    symbol: &'a str,
    state: SwingRebalanceState,
    fill_idx: Option<usize>,
    shortfall_bps: Option<i64>,
    filled_units: Option<u64>,
    now_ms: i64,
}

fn update_order_state(
    db: &Connection,
    plan_date: NaiveDate,
    symbol: &str,
    state: SwingRebalanceState,
    fill_idx: Option<usize>,
    shortfall_bps: Option<i64>,
    now_ms: i64,
) -> Result<()> {
    update_order_progress(
        db,
        OrderProgress {
            plan_date,
            symbol,
            state,
            fill_idx,
            shortfall_bps,
            filled_units: None,
            now_ms,
        },
    )
}

fn update_order_progress(db: &Connection, progress: OrderProgress<'_>) -> Result<()> {
    db.execute(
        "UPDATE swing_rebalance_orders
         SET state = ?3, fill_idx = ?4, shortfall_bps = ?5, updated_ms = ?6,
             filled_units = COALESCE(?7, filled_units)
         WHERE plan_date = ?1 AND symbol = ?2 AND state = 'pending'",
        params![
            progress.plan_date.to_string(),
            progress.symbol,
            progress.state.as_str(),
            progress.fill_idx.map(|i| i as i64),
            progress.shortfall_bps,
            progress.now_ms,
            progress.filled_units.map(i64::try_from).transpose()?,
        ],
    )?;
    Ok(())
}

/// The header of a stored swing rebalance plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredPlan {
    pub basis_date: String,
    /// The accepted swing version whose replay wrote the plan's orders.
    pub strategy_id: String,
    pub plan_digest: String,
    tracking_diffs_json: String,
}

/// The plan stored for `plan_date`, if any.
pub(crate) fn stored_plan(db: &Connection, plan_date: NaiveDate) -> Result<Option<StoredPlan>> {
    Ok(db
        .query_row(
            "SELECT basis_date, strategy_id, plan_digest, tracking_diffs_json
             FROM swing_rebalance_plans WHERE plan_date = ?1",
            [plan_date.to_string()],
            |row| {
                Ok(StoredPlan {
                    basis_date: row.get(0)?,
                    strategy_id: row.get(1)?,
                    plan_digest: row.get(2)?,
                    tracking_diffs_json: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Summary JSON for `/api/v1/summary` covering today's swing plan, execution
/// counts, opening shortfall telemetry, and live-vs-replay tracking diffs.
pub(crate) fn summary(db: &Connection, plan_date: NaiveDate) -> Result<Value> {
    let Some(StoredPlan {
        basis_date,
        strategy_id,
        plan_digest,
        tracking_diffs_json: diffs_json,
    }) = stored_plan(db, plan_date)?
    else {
        return Ok(json!({
            "plan_date": plan_date,
            "present": false,
        }));
    };
    let orders = load_orders(db, plan_date)?;
    let (mut pending, mut filled, mut shortfall, mut window, mut circuit) = (0_u64, 0, 0, 0, 0);
    let (mut sf_sum, mut sf_count) = (0_i64, 0_i64);
    let (mut ordered_units, mut filled_units) = (0_u64, 0_u64);
    for row in &orders {
        ordered_units = ordered_units.saturating_add(row.order.units);
        filled_units = filled_units.saturating_add(row.filled_units);
        match row.state {
            SwingRebalanceState::Pending => pending += 1,
            SwingRebalanceState::Filled => filled += 1,
            SwingRebalanceState::AbandonedShortfall => shortfall += 1,
            SwingRebalanceState::AbandonedWindow => window += 1,
            SwingRebalanceState::AbandonedCircuit => circuit += 1,
        }
        if let Some(bps) = row.shortfall_bps {
            sf_sum = sf_sum.saturating_add(bps);
            sf_count += 1;
        }
    }
    let tracking_diffs: Vec<SwingTrackingDiff> = serde_json::from_str(&diffs_json)?;
    Ok(json!({
        "plan_date": plan_date,
        "present": true,
        "basis_date": basis_date,
        "strategy_id": strategy_id,
        "plan_digest": plan_digest,
        "orders_total": orders.len(),
        "ordered_units": ordered_units,
        "filled_units": filled_units,
        "pending": pending,
        "filled": filled,
        "abandoned_shortfall": shortfall,
        "abandoned_window": window,
        "abandoned_circuit": circuit,
        "avg_shortfall_bps": (sf_count > 0).then(|| sf_sum / sf_count),
        "tracking_diffs": tracking_diffs,
    }))
}

fn price_paise(price: Price) -> Result<i64> {
    Ok(i64::try_from(
        price.amount().checked_floor_ratio(Amount::from_paise(1))?,
    )?)
}

/// Outcome of one opening swing pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SwingOpenOutcome {
    /// True if any fill or order state change occurred.
    pub changed: bool,
    /// True if no `Pending` orders remain for `c.session` (so the controller
    /// can skip SQLite reads for the rest of the session).
    pub complete: bool,
}

/// Idempotent `09:15–09:45` IST CNC swing opening executor.
///
/// - Executes all `Pending` **sells first** so 80% `BuyOnly` CNC sale credit
///   immediately funds same-session buys.
/// - Executes `Pending` **buys only after zero pending sells remain**.
/// - Gates every fill by `MAX_FINANCIAL_AGE_MS`, circuit depth (`> 0`), and
///   `sleeves.cash_swing.max_shortfall_bps` against the plan's reference price.
/// - Abandons any order still `Pending` at/after `open_until_minute` (`09:45`)
///   as `abandoned_window` (never chasing past the open).
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_open(
    db: &mut Connection,
    c: &Config,
    p: &mut Portfolio,
    scan: &Scanner,
    tradable_by_key: &BTreeMap<String, usize>,
    tradable: &[Instrument],
    now_ms: i64,
    persist_fill: &mut impl FnMut(&mut Connection, &Config, &Portfolio, i64, &str) -> Result<()>,
) -> Result<SwingOpenOutcome> {
    if c.sleeves.cash_swing.capital <= Amount::ZERO || p.halted || p.stopped || p.closed {
        return Ok(SwingOpenOutcome {
            changed: false,
            complete: false,
        });
    }
    let orders = load_orders(db, c.session)?;
    if orders.is_empty() || orders.iter().all(|row| row.state.is_terminal()) {
        return Ok(SwingOpenOutcome {
            changed: false,
            complete: true,
        });
    }
    let minute = ist_minute(now_ms);
    if minute < c.sleeves.cash_swing.open_from_minute {
        return Ok(SwingOpenOutcome {
            changed: false,
            complete: false,
        });
    }
    let mut changed = false;
    if minute >= c.sleeves.cash_swing.open_until_minute {
        for row in &orders {
            if !row.state.is_terminal() {
                update_order_state(
                    db,
                    c.session,
                    &row.order.symbol,
                    SwingRebalanceState::AbandonedWindow,
                    None,
                    None,
                    now_ms,
                )?;
                changed = true;
            }
        }
        return Ok(SwingOpenOutcome {
            changed,
            complete: true,
        });
    }

    let max_shortfall = c.sleeves.cash_swing.max_shortfall_bps;
    let mut pending_sells_remaining = false;

    // Phase 1: Sells first.
    for row in orders
        .iter()
        .filter(|r| r.state == SwingRebalanceState::Pending && r.order.side == Side::Sell)
    {
        let symbol = &row.order.symbol;
        let Some(held) = p
            .positions
            .get(symbol)
            .filter(|pos| pos.sleeve == SleeveId::CashSwing)
            .cloned()
        else {
            // Already flat (e.g. closed externally or tracking diff): mark window-complete.
            update_order_state(
                db,
                c.session,
                symbol,
                SwingRebalanceState::AbandonedWindow,
                None,
                None,
                now_ms,
            )?;
            changed = true;
            continue;
        };
        let Some(quote) = scan
            .samples
            .get(symbol)
            .and_then(|s| s.executable.as_ref())
            .filter(|q| q.fresh(now_ms, MAX_FINANCIAL_AGE_MS))
            .cloned()
        else {
            pending_sells_remaining = true;
            continue;
        };
        if quote.bid_units == 0 {
            update_order_state(
                db,
                c.session,
                symbol,
                SwingRebalanceState::AbandonedCircuit,
                None,
                None,
                now_ms,
            )?;
            changed = true;
            continue;
        }
        let bid_paise = price_paise(quote.bid)?;
        let shortfall_bps = match evaluate_swing_shortfall(
            Side::Sell,
            bid_paise,
            row.order.reference_paise,
            max_shortfall,
        ) {
            Ok(bps) => bps,
            Err((bps, state)) => {
                update_order_state(db, c.session, symbol, state, None, Some(bps), now_ms)?;
                changed = true;
                continue;
            }
        };
        let before_fills = p.fills.len();
        let flat = p.sell_protected(
            now_ms,
            symbol,
            &quote,
            ExitReason::SwingExit,
            Some("swing_plan_sell"),
        )?;
        if flat && p.fills.len() > before_fills {
            persist_fill(db, c, p, now_ms, "swing_rebalance_sell")?;
            update_order_progress(
                db,
                OrderProgress {
                    plan_date: c.session,
                    symbol,
                    state: SwingRebalanceState::Filled,
                    fill_idx: row.fill_idx.or(Some(before_fills)),
                    shortfall_bps: Some(shortfall_bps),
                    filled_units: Some(row.order.units),
                    now_ms,
                },
            )?;
            changed = true;
        } else {
            // Partial or unfilled: stay pending until fully flat or window expires.
            let _ = held;
            pending_sells_remaining = true;
        }
    }

    if pending_sells_remaining {
        return Ok(SwingOpenOutcome {
            changed,
            complete: false,
        });
    }

    // Phase 2: Buys only after zero pending sells remain.
    let mut pending_buys_remaining = false;
    for row in orders
        .iter()
        .filter(|r| r.state == SwingRebalanceState::Pending && r.order.side == Side::Buy)
    {
        let symbol = &row.order.symbol;
        let ordered = row.order.units;
        let filled_before = row.filled_units;
        if p.positions
            .get(symbol)
            .is_some_and(|pos| pos.sleeve != SleeveId::CashSwing)
        {
            update_order_state(
                db,
                c.session,
                symbol,
                SwingRebalanceState::AbandonedWindow,
                None,
                None,
                now_ms,
            )?;
            changed = true;
            continue;
        }
        let remaining = ordered.saturating_sub(filled_before);
        if remaining == 0 {
            update_order_progress(
                db,
                OrderProgress {
                    plan_date: c.session,
                    symbol,
                    state: SwingRebalanceState::Filled,
                    fill_idx: row.fill_idx,
                    shortfall_bps: row.shortfall_bps,
                    filled_units: Some(ordered),
                    now_ms,
                },
            )?;
            changed = true;
            continue;
        }
        let Some(&idx) = tradable_by_key.get(symbol) else {
            pending_buys_remaining = true;
            continue;
        };
        let instrument = &tradable[idx];
        let Some(quote) = scan
            .samples
            .get(symbol)
            .and_then(|s| s.executable.as_ref())
            .filter(|q| q.fresh(now_ms, MAX_FINANCIAL_AGE_MS))
            .cloned()
        else {
            pending_buys_remaining = true;
            continue;
        };
        if quote.ask_units == 0 {
            update_order_state(
                db,
                c.session,
                symbol,
                SwingRebalanceState::AbandonedCircuit,
                None,
                None,
                now_ms,
            )?;
            changed = true;
            continue;
        }
        let ask_paise = price_paise(quote.ask)?;
        let shortfall_bps = match evaluate_swing_shortfall(
            Side::Buy,
            ask_paise,
            row.order.reference_paise,
            max_shortfall,
        ) {
            Ok(bps) => bps,
            Err((bps, state)) => {
                update_order_state(db, c.session, symbol, state, None, Some(bps), now_ms)?;
                changed = true;
                continue;
            }
        };
        // Size strictly against CashSwing's spendable cash (settled + 80% BuyOnly)
        // and max_position_bps cap so a catch-up buy never loops on risk refusal.
        let spendable = p.sleeve_spendable_cash(SleeveId::CashSwing, now_ms)?;
        let sleeve_equity = p.sleeve_equity(SleeveId::CashSwing)?;
        let pos_cap = sleeve_equity
            .max(Amount::ZERO)
            .checked_mul(Amount::from_unsigned(u64::from(
                c.sleeves.cash_swing.sizing.max_position_bps,
            )))?
            .checked_div(Amount::from_integer(10_000))?;
        let held_value = match p.positions.get(symbol) {
            Some(pos) if pos.sleeve == SleeveId::CashSwing => pos
                .mark
                .amount()
                .checked_mul(Amount::from_unsigned(pos.units))?,
            _ => Amount::ZERO,
        };
        let remaining_cap = pos_cap.checked_sub(held_value)?.max(Amount::ZERO);
        let budget = spendable.min(remaining_cap);
        let fee_policy = p.fee_policy(symbol)?;
        let exec_ask =
            Portfolio::execution_with_costs(quote.ask, instrument.tick, true, &fee_policy)?;
        let max_units = remaining.min(quote.ask_units);
        let affordable = fee_policy.affordable_cash_lots(
            exec_ask,
            budget,
            i64::try_from(max_units)?,
            CostKind::delivery(instrument.cost_class()),
            false,
            0,
        )?;
        let units = remaining.min(affordable);
        if units == 0 {
            update_order_progress(
                db,
                OrderProgress {
                    plan_date: c.session,
                    symbol,
                    state: SwingRebalanceState::AbandonedWindow,
                    fill_idx: row.fill_idx,
                    shortfall_bps: Some(shortfall_bps),
                    filled_units: Some(filled_before),
                    now_ms,
                },
            )?;
            changed = true;
            continue;
        }
        let before_fills = p.fills.len();
        let res = p.execute_plan(
            now_ms,
            instrument,
            &quote,
            PlanOrder {
                sleeve: SleeveId::CashSwing,
                buy: true,
                units,
                max_price: exec_ask,
                exit: ExitIntent::default(),
                decision: "swing_plan_buy",
            },
        )?;
        match res {
            Ok(()) => {
                persist_fill(db, c, p, now_ms, "swing_rebalance_buy")?;
                let filled_now = filled_before.saturating_add(units).min(ordered);
                let fill_idx = row.fill_idx.or(Some(before_fills));
                if filled_now >= ordered {
                    update_order_progress(
                        db,
                        OrderProgress {
                            plan_date: c.session,
                            symbol,
                            state: SwingRebalanceState::Filled,
                            fill_idx,
                            shortfall_bps: Some(shortfall_bps),
                            filled_units: Some(ordered),
                            now_ms,
                        },
                    )?;
                    changed = true;
                } else {
                    // Depth-limited partial: keep the order pending with its
                    // filled units so the next pass buys only the residual.
                    update_order_progress(
                        db,
                        OrderProgress {
                            plan_date: c.session,
                            symbol,
                            state: SwingRebalanceState::Pending,
                            fill_idx,
                            shortfall_bps: Some(shortfall_bps),
                            filled_units: Some(filled_now),
                            now_ms,
                        },
                    )?;
                    changed = true;
                    pending_buys_remaining = true;
                }
            }
            Err(_) => {
                // Drawdown latch or sizing refusal: leave pending until window closes or cleared.
                pending_buys_remaining = true;
            }
        }
    }

    Ok(SwingOpenOutcome {
        changed,
        complete: !pending_buys_remaining,
    })
}

/// The plan for `plan_date` when no swing version may run: every held
/// `cash_swing` lot is sold at the open, against its last mark. None when
/// the sleeve holds nothing.
pub(crate) fn protective_plan(
    p: &Portfolio,
    plan_date: NaiveDate,
    basis_date: NaiveDate,
) -> Result<Option<SwingRebalancePlan>> {
    let mut held = BTreeMap::new();
    for (symbol, position) in &p.positions {
        if position.sleeve == SleeveId::CashSwing && position.units > 0 {
            held.insert(
                symbol.clone(),
                (position.units, price_paise(position.mark)?),
            );
        }
    }
    Ok(nivra_core::book::protective_swing_plan(
        plan_date, basis_date, &held,
    )?)
}

/// Convert official archive corporate actions whose `ex_date == session` into
/// core [`CorporateAction`]s and apply them to held CNC lots in `p`.
pub(crate) fn apply_corporate_actions_for_session(
    p: &mut Portfolio,
    session: NaiveDate,
    recorded: &[RecordedCorporateAction],
    now_ms: i64,
) -> Result<usize> {
    let mut applied = 0_usize;
    for row in recorded.iter().filter(|row| row.ex_date == session) {
        let action_id = format!(
            "{}:{}:{}",
            row.instrument_key,
            row.ex_date,
            row.kind.as_str()
        );
        if p.corporate_adjustments
            .iter()
            .any(|existing| existing.action_id == action_id)
        {
            continue;
        }
        let event = match row.kind {
            ActionKind::Split => {
                let Some(ratio) = row.ratio else {
                    continue;
                };
                PositionEvent::Split {
                    symbol: row.instrument_key.clone(),
                    from_units: u64::from(ratio.before),
                    to_units: u64::from(ratio.after),
                }
            }
            ActionKind::Bonus => {
                let Some(ratio) = row.ratio else {
                    continue;
                };
                if ratio.after <= ratio.before {
                    continue;
                }
                PositionEvent::Bonus {
                    symbol: row.instrument_key.clone(),
                    held: u64::from(ratio.before),
                    bonus: u64::from(ratio.after - ratio.before),
                }
            }
            ActionKind::Dividend => {
                let Some(paise) = row.amount_paise.filter(|&v| v > 0) else {
                    continue;
                };
                PositionEvent::Dividend {
                    symbol: row.instrument_key.clone(),
                    per_unit_paise: paise,
                    proceeds: Availability::Settled,
                }
            }
        };
        let action = CorporateAction { action_id, event };
        if p.apply_corporate_action(now_ms, &action)?.is_some() {
            applied += 1;
        }
    }
    Ok(applied)
}

/// Persist `p` in an `IMMEDIATE` transaction for `execute_open`.
pub(crate) fn persist_swing_fill(
    db: &mut Connection,
    c: &Config,
    p: &Portfolio,
    now_ms: i64,
    event: &str,
) -> Result<()> {
    let binding = crate::runtime::book_binding(c)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO ticks(at,receipt,body,event) VALUES(?,NULL,?,?)",
        params![now_ms, json!({"sleeve":"cash_swing"}).to_string(), event],
    )?;
    book_db::save_tx(&tx, &binding, c, p, now_ms)?;
    tx.commit()?;
    Ok(())
}

struct SwingSourcePlan<'a> {
    strategy_id: &'a str,
    source: &'a str,
    params: &'a Value,
    anchor_date: NaiveDate,
    plan_date: NaiveDate,
    basis_date: NaiveDate,
    live_holdings: &'a BTreeMap<String, u64>,
}

fn generate_plan_from_source(c: &Config, req: &SwingSourcePlan<'_>) -> Result<SwingRebalancePlan> {
    let archive = c
        .market_archive
        .as_ref()
        .ok_or("swing_plan_archive_missing")?;
    let costs = c.paper_costs.as_ref().ok_or("swing_plan_costs_missing")?;
    let mut db = crate::runtime::market_archive::connect(archive)?;
    let input = nivra_research::archive_bars::plan::SwingPlanInput {
        plan_date: req.plan_date,
        anchor_date: req.anchor_date,
        basis_date: req.basis_date,
        strategy_id: req.strategy_id,
        source: req.source,
        params: req.params,
        capital: c.sleeves.cash_swing.capital,
        costs,
        sale_credit_bps: c.sleeves.cash_swing.sale_credit_bps,
        wall_ms: 120_000,
        live_holdings: req.live_holdings,
    };
    nivra_research::archive_bars::plan::generate_swing_plan(&mut db, None, &input)
}

/// Generate a nightly `SwingRebalancePlan` from the TimescaleDB daily bar
/// archive for the active `cash_swing` accepted strategy. Runs on a background
/// thread in `Controller::prepare_swing_plan`.
pub(crate) fn generate_plan_from_archive(
    c: &Config,
    entry: &crate::runtime::strategy_library::SwingEntry,
    plan_date: NaiveDate,
    basis_date: NaiveDate,
    live_holdings: &BTreeMap<String, u64>,
) -> Result<SwingRebalancePlan> {
    let root = crate::runtime::strategy_library::root(c)?;
    let source = String::from_utf8(
        crate::runtime::strategy_library::Library::at(root).source_bytes(&entry.source_sha256)?,
    )
    .map_err(|_| "swing_plan_source_invalid")?;
    generate_plan_from_source(
        c,
        &SwingSourcePlan {
            strategy_id: &entry.strategy_id,
            source: &source,
            params: &entry.params,
            anchor_date: entry.anchor_date,
            plan_date,
            basis_date,
            live_holdings,
        },
    )
}

/// Generate a nightly `SwingRebalancePlan` for a shipped `cash_swing` fallback
/// reference, replaying trailing daily bars up to one year before `basis_date`.
pub(crate) fn generate_fallback_plan_from_archive(
    c: &Config,
    reference: &crate::runtime::strategy_library::reference::ReferenceSwing,
    plan_date: NaiveDate,
    basis_date: NaiveDate,
    live_holdings: &BTreeMap<String, u64>,
) -> Result<SwingRebalancePlan> {
    let source = std::str::from_utf8(reference.source).map_err(|_| "swing_plan_source_invalid")?;
    let anchor_date = basis_date - chrono::Duration::days(365);
    generate_plan_from_source(
        c,
        &SwingSourcePlan {
            strategy_id: &reference.run_id(),
            source,
            params: &reference.params,
            anchor_date,
            plan_date,
            basis_date,
            live_holdings,
        },
    )
}
