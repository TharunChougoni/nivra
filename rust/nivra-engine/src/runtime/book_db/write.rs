//! Incremental `paper.sqlite` v2 writes and mark-only checkpoints.

use super::{amount_to_paise, ist_day, price_to_paise};
use crate::runtime::{Config, Fail, Result};
use chrono::NaiveDate;
use nivra_core::book::{
    Availability, EventRecord, ExitReason as LedgerExitReason, Fill as LedgerFill, FillSide,
    LatchKind, Mark, PositionEvent, RiskLatch as LedgerRiskLatch, SleeveId,
};
use nivra_core::execution::{Conversion, ExitReason, Fill, OptionSettlement, Portfolio};
use nivra_core::finance::Amount;
use nivra_core::risk::RiskReason;
use nivra_store::book_store::{self, MarkUpdate};
use rusqlite::{Connection, Transaction, params};

fn ledger_exit_reason(reason: Option<ExitReason>) -> LedgerExitReason {
    match reason {
        Some(ExitReason::Stop | ExitReason::Backstop) => LedgerExitReason::Stop,
        Some(ExitReason::Target) => LedgerExitReason::Target,
        Some(ExitReason::Time | ExitReason::SlotEnd) => LedgerExitReason::SlotEnd,
        Some(ExitReason::MisSquareOff) => LedgerExitReason::MisSquareOff,
        Some(ExitReason::ConversionUnwind) => LedgerExitReason::ConversionUnwind,
        Some(ExitReason::Expiry) => LedgerExitReason::ExpirySettle,
        Some(ExitReason::Halt) => LedgerExitReason::Operator,
        Some(ExitReason::SwingExit) => LedgerExitReason::SwingExit,
        None => LedgerExitReason::StrategyExit,
    }
}

fn next_settlement_day(c: &Config, day: NaiveDate) -> NaiveDate {
    let mut next = day.succ_opt().unwrap_or(day);
    for _ in 0..14 {
        if c.is_trading_day(next).unwrap_or(false) {
            return next;
        }
        next = next.succ_opt().unwrap_or(next);
    }
    day.succ_opt().unwrap_or(day)
}

enum NewLedgerItem<'a> {
    Fill {
        idx: usize,
        fill: &'a Fill,
    },
    Conversion {
        idx: usize,
        conv: &'a Conversion,
    },
    Settlement {
        idx: usize,
        settle: &'a OptionSettlement,
    },
}

impl NewLedgerItem<'_> {
    fn sort_key(&self) -> (i64, u8, usize) {
        match self {
            Self::Fill { idx, fill } => (fill.at, 0, *idx),
            Self::Conversion { idx, conv } => (conv.at, 1, *idx),
            Self::Settlement { idx, settle } => (settle.at, 2, *idx),
        }
    }
}

fn advance_session_if_needed(
    tx: &Transaction<'_>,
    current: &mut NaiveDate,
    target: NaiveDate,
    at_ms: i64,
) -> Result<()> {
    if target > *current {
        book_store::close_session_tx(tx, *current, at_ms).map_err(|e| Fail::new(e.0))?;
        book_store::rollover_tx(tx, *current, target, &[], at_ms).map_err(|e| Fail::new(e.0))?;
        *current = target;
    }
    Ok(())
}

/// Incrementally persist `p` into the `paper.sqlite` v2 `BookStore` tables and
/// normalized runtime tables inside an active `IMMEDIATE` transaction.
pub(crate) fn save_tx(
    tx: &Transaction<'_>,
    binding: &str,
    c: &Config,
    p: &Portfolio,
    now_ms: i64,
) -> Result<()> {
    // 1. Append only new fills, conversions and expiry settlements in order.
    let recorded_fills: usize = tx.query_row("SELECT count(*) FROM book_fill_meta", [], |r| {
        Ok(r.get::<_, i64>(0)? as usize)
    })?;
    let recorded_conversions: usize =
        tx.query_row("SELECT count(*) FROM book_conversion_meta", [], |r| {
            Ok(r.get::<_, i64>(0)? as usize)
        })?;
    let recorded_settlements: usize =
        tx.query_row("SELECT count(*) FROM book_settlement_meta", [], |r| {
            Ok(r.get::<_, i64>(0)? as usize)
        })?;

    if recorded_fills > p.fills.len()
        || recorded_conversions > p.conversions.len()
        || recorded_settlements > p.settlements.len()
    {
        return Err("book_ledger_truncated".into());
    }

    let current_session_text: String =
        tx.query_row("SELECT max(session) FROM sessions", [], |r| r.get(0))?;
    let mut current_session = NaiveDate::parse_from_str(&current_session_text, "%Y-%m-%d")?;

    let mut pending = Vec::new();
    for (idx, fill) in p.fills.iter().enumerate().skip(recorded_fills) {
        pending.push(NewLedgerItem::Fill { idx, fill });
    }
    for (idx, conv) in p.conversions.iter().enumerate().skip(recorded_conversions) {
        pending.push(NewLedgerItem::Conversion { idx, conv });
    }
    for (idx, settle) in p.settlements.iter().enumerate().skip(recorded_settlements) {
        pending.push(NewLedgerItem::Settlement { idx, settle });
    }
    pending.sort_by_key(NewLedgerItem::sort_key);

    for item in pending {
        match item {
            NewLedgerItem::Fill { idx, fill } => {
                let fill_session = ist_day(fill.at)
                    .unwrap_or(current_session)
                    .max(current_session);
                advance_session_if_needed(tx, &mut current_session, fill_session, fill.at)?;
                let side = if fill.buy {
                    FillSide::Buy
                } else {
                    let proceeds = if fill.intraday_units == fill.units {
                        Availability::Settled
                    } else {
                        Availability::BuyOnly {
                            settles_on: next_settlement_day(c, fill_session),
                        }
                    };
                    FillSide::Sell {
                        proceeds,
                        reason: ledger_exit_reason(fill.exit_reason),
                    }
                };
                let ledger_fill = LedgerFill {
                    order_id: format!("fill:{idx}"),
                    sleeve: fill.sleeve,
                    product: fill.product,
                    symbol: fill.instrument.key.clone(),
                    class: fill.instrument.cost_class(),
                    side,
                    units: fill.units,
                    price_paise: price_to_paise(fill.price)?,
                    session: fill_session,
                    at_ms: fill.at,
                };
                let ledger_costs = if fill
                    .sweep
                    .as_ref()
                    .is_some_and(|sweep| sweep.level + 1 < sweep.levels)
                {
                    let mut level_costs = fill.costs.clone();
                    level_costs.brokerage_per_order = nivra_core::finance::Money::ZERO;
                    level_costs.dp_charge_per_sell = nivra_core::finance::Money::ZERO;
                    level_costs
                } else {
                    fill.costs.clone()
                };
                let outcome = book_store::record_fill_tx(tx, &ledger_fill, &ledger_costs)
                    .map_err(|e| Fail::new(e.0))?;
                let cost_sha = book_store::intern_cost_stack_tx(tx, &fill.costs)
                    .map_err(|e| Fail::new(e.0))?;
                let sweep_json = fill.sweep.as_ref().map(serde_json::to_string).transpose()?;
                tx.execute(
                    "INSERT INTO book_fill_meta (
                        idx, fill_seq, at_ms, instrument_key, instrument_symbol,
                        instrument_series, instrument_tick, instrument_etf, sleeve, product,
                        units, buy, price, fee, fee_capped, sweep_json, exit_reason,
                        expected_price, quote_source, quote_receipt, slippage_bps,
                        decision_id, cost_stack, intraday_units, slot
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25
                     )",
                    params![
                        idx as i64,
                        outcome.seq,
                        fill.at,
                        fill.instrument.key,
                        fill.instrument.symbol,
                        fill.instrument.series,
                        fill.instrument.tick.amount().to_string(),
                        i64::from(fill.instrument.etf),
                        fill.sleeve.as_str(),
                        fill.product.as_str(),
                        i64::try_from(fill.units)?,
                        i64::from(fill.buy),
                        fill.price.amount().to_string(),
                        fill.fee.to_string(),
                        i64::from(fill.fee_capped_at_proceeds),
                        sweep_json,
                        fill.exit_reason.map(ExitReason::as_str),
                        fill.expected_price.amount().to_string(),
                        fill.quote_clock.map(|clk| clk.source),
                        fill.quote_clock.map(|clk| clk.receipt),
                        fill.slippage_bps.map(|bps| bps.to_string()),
                        fill.decision_id,
                        cost_sha,
                        i64::try_from(fill.intraday_units)?,
                        fill.slot.map(nivra_core::book::SessionSlot::as_str),
                    ],
                )?;
            }
            NewLedgerItem::Conversion { idx, conv } => {
                let conv_session = ist_day(conv.at)
                    .unwrap_or(current_session)
                    .max(current_session);
                advance_session_if_needed(tx, &mut current_session, conv_session, conv.at)?;
                let record = EventRecord {
                    event_id: format!("conv:{idx}"),
                    sleeve: conv.sleeve,
                    session: conv_session,
                    at_ms: conv.at,
                    event: PositionEvent::ProductConversion {
                        symbol: conv.instrument_key.clone(),
                        from: conv.from,
                        to: conv.to,
                        units: conv.units,
                    },
                };
                let outcome = book_store::record_position_event_tx(tx, &record)
                    .map_err(|e| Fail::new(e.0))?;
                tx.execute(
                    "INSERT INTO book_conversion_meta (
                        idx, event_seq, at_ms, instrument_key, sleeve, from_product, to_product, units
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        idx as i64,
                        outcome.seq,
                        conv.at,
                        conv.instrument_key,
                        conv.sleeve.as_str(),
                        conv.from.as_str(),
                        conv.to.as_str(),
                        i64::try_from(conv.units)?,
                    ],
                )?;
            }
            NewLedgerItem::Settlement { idx, settle } => {
                let settle_session = ist_day(settle.at)
                    .unwrap_or(current_session)
                    .max(current_session);
                advance_session_if_needed(tx, &mut current_session, settle_session, settle.at)?;
                let record = EventRecord {
                    event_id: format!("settle:{idx}"),
                    sleeve: SleeveId::Options,
                    session: settle_session,
                    at_ms: settle.at,
                    event: PositionEvent::ExpirySettle {
                        symbol: settle.instrument.key.clone(),
                        settle_price_paise: amount_to_paise(settle.intrinsic)?,
                        fee_paise: amount_to_paise(settle.fee)?,
                        proceeds: Availability::Settled,
                    },
                };
                let outcome = book_store::record_position_event_tx(tx, &record)
                    .map_err(|e| Fail::new(e.0))?;
                let cost_sha = book_store::intern_cost_stack_tx(tx, &settle.costs)
                    .map_err(|e| Fail::new(e.0))?;
                tx.execute(
                    "INSERT INTO book_settlement_meta (
                        idx, event_seq, at_ms, instrument_key, instrument_symbol,
                        instrument_series, instrument_tick, instrument_etf, contract_json,
                        units, entry, expiry, underlying, underlying_receipt, intrinsic,
                        turnover, fee, fee_capped, cash, cost_stack
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17, ?18, ?19, ?20
                     )",
                    params![
                        idx as i64,
                        outcome.seq,
                        settle.at,
                        settle.instrument.key,
                        settle.instrument.symbol,
                        settle.instrument.series,
                        settle.instrument.tick.amount().to_string(),
                        i64::from(settle.instrument.etf),
                        serde_json::to_string(&settle.contract)?,
                        i64::try_from(settle.units)?,
                        settle.entry.amount().to_string(),
                        settle.expiry.to_string(),
                        settle.underlying.amount().to_string(),
                        settle.underlying_receipt,
                        settle.intrinsic.to_string(),
                        settle.turnover.to_string(),
                        settle.fee.to_string(),
                        i64::from(settle.fee_capped_at_proceeds),
                        settle.cash.to_string(),
                        cost_sha,
                    ],
                )?;
            }
        }
    }

    // Roll carried books forward onto the active session when open.
    if !p.closed && current_session < c.session {
        advance_session_if_needed(tx, &mut current_session, c.session, now_ms)?;
    }
    if p.closed {
        book_store::close_session_tx(tx, current_session, now_ms).map_err(|e| Fail::new(e.0))?;
    }

    // 2. Append any new allocations.
    let recorded_allocs: usize =
        tx.query_row("SELECT count(*) FROM book_allocations", [], |r| {
            Ok(r.get::<_, i64>(0)? as usize)
        })?;
    for (idx, alloc) in p.allocations.iter().enumerate().skip(recorded_allocs) {
        tx.execute(
            "INSERT INTO book_allocations (idx, sleeve, amount, at_ms, reason)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                idx as i64,
                alloc.sleeve.as_str(),
                alloc.amount.to_string(),
                alloc.at_ms,
                alloc.reason,
            ],
        )?;
    }

    // 2b. Append any new corporate adjustments into `book_corporate_meta` and `BookStore`.
    let recorded_corp: usize =
        tx.query_row("SELECT count(*) FROM book_corporate_meta", [], |r| {
            Ok(r.get::<_, i64>(0)? as usize)
        })?;
    for (idx, adj) in p
        .corporate_adjustments
        .iter()
        .enumerate()
        .skip(recorded_corp)
    {
        let adj_session = ist_day(adj.at)
            .unwrap_or(current_session)
            .max(current_session);
        advance_session_if_needed(tx, &mut current_session, adj_session, adj.at)?;
        let event = if let Some(rest) = adj.note.strip_prefix("split:") {
            let (from_s, to_s) = rest.split_once(':').ok_or("corporate_action_invalid")?;
            PositionEvent::Split {
                symbol: adj.instrument_key.clone(),
                from_units: from_s.parse()?,
                to_units: to_s.parse()?,
            }
        } else if let Some(rest) = adj.note.strip_prefix("bonus:") {
            let (held_s, bonus_s) = rest.split_once(':').ok_or("corporate_action_invalid")?;
            PositionEvent::Bonus {
                symbol: adj.instrument_key.clone(),
                held: held_s.parse()?,
                bonus: bonus_s.parse()?,
            }
        } else {
            let per_unit = if adj.units_before > 0 {
                amount_to_paise(adj.cash_delta)? / i64::try_from(adj.units_before)?
            } else {
                0
            };
            PositionEvent::Dividend {
                symbol: adj.instrument_key.clone(),
                per_unit_paise: per_unit,
                proceeds: Availability::Settled,
            }
        };
        let record = EventRecord {
            event_id: format!("corp:{idx}:{}", adj.action_id),
            sleeve: adj.sleeve,
            session: adj_session,
            at_ms: adj.at,
            event,
        };
        book_store::record_position_event_tx(tx, &record).map_err(|e| Fail::new(e.0))?;
        tx.execute(
            "INSERT INTO book_corporate_meta (
                idx, at_ms, action_id, instrument_key, sleeve, product,
                units_before, units_after, entry_after, cash_delta, note
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                idx as i64,
                adj.at,
                adj.action_id,
                adj.instrument_key,
                adj.sleeve.as_str(),
                adj.product.as_str(),
                i64::try_from(adj.units_before)?,
                i64::try_from(adj.units_after)?,
                adj.entry_after.amount().to_string(),
                adj.cash_delta.to_string(),
                adj.note,
            ],
        )?;
    }

    // 3. Sync open position metadata and BookStore marks.
    tx.execute("DELETE FROM book_position_meta", [])?;
    let mut marks = Vec::with_capacity(p.positions.len());
    {
        let mut insert_pos = tx.prepare(
            "INSERT INTO book_position_meta (
                instrument_key, sleeve, product, instrument_symbol, instrument_series,
                instrument_tick, instrument_etf, units, entry, mark, marked_at,
                exit_intent_json, exit_trigger, decision_id, strategy_origin, contract_json,
                slot
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17
             )",
        )?;
        for (key, pos) in &p.positions {
            let exit_intent_json = pos
                .exit_intent
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            let contract_json = pos
                .contract
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            insert_pos.execute(params![
                key,
                pos.sleeve.as_str(),
                pos.product.as_str(),
                pos.instrument.symbol,
                pos.instrument.series,
                pos.instrument.tick.amount().to_string(),
                i64::from(pos.instrument.etf),
                i64::try_from(pos.units)?,
                pos.entry.amount().to_string(),
                pos.mark.amount().to_string(),
                pos.marked_at,
                exit_intent_json,
                pos.exit_trigger.map(ExitReason::as_str),
                pos.decision_id,
                pos.strategy_origin,
                contract_json,
                pos.slot.map(nivra_core::book::SessionSlot::as_str),
            ])?;
            if let Ok(paise) = price_to_paise(pos.mark)
                && paise > 0
            {
                marks.push(MarkUpdate {
                    sleeve: pos.sleeve,
                    product: pos.product,
                    symbol: key.clone(),
                    mark: Mark {
                        paise,
                        ms: pos.marked_at,
                    },
                });
            }
        }
    }
    if !marks.is_empty() {
        book_store::checkpoint_marks_tx(tx, &marks).map_err(|e| Fail::new(e.0))?;
    }

    // 4. Sync risk state & scoped latches into `risk_latch`, `book_sleeve_risk`, `book_risk_stamps`.
    tx.execute("DELETE FROM book_sleeve_risk", [])?;
    tx.execute("DELETE FROM book_risk_stamps", [])?;
    let mut ledger_latches = Vec::new();
    let (risk_session, risk_base_realised, risk_base_marked, risk_hwm) = match &p.risk {
        Some(risk) => {
            for (sleeve, equity) in &risk.sleeve_baselines {
                let hwm = risk.sleeve_high_water.get(sleeve).map(Amount::to_string);
                tx.execute(
                    "INSERT INTO book_sleeve_risk (sleeve, baseline_realised, baseline_marked, high_water)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        sleeve.as_str(),
                        equity.realised.to_string(),
                        equity.marked.map(|m| m.to_string()),
                        hwm,
                    ],
                )?;
            }
            for (idx, at_ms) in risk.buys.iter().enumerate() {
                tx.execute(
                    "INSERT INTO book_risk_stamps (kind, idx, at_ms) VALUES ('buy', ?1, ?2)",
                    params![idx as i64, *at_ms],
                )?;
            }
            for (idx, at_ms) in risk.revisions.iter().enumerate() {
                tx.execute(
                    "INSERT INTO book_risk_stamps (kind, idx, at_ms) VALUES ('revision', ?1, ?2)",
                    params![idx as i64, *at_ms],
                )?;
            }
            for latch in &risk.latches {
                let (kind, session) = match latch.reason {
                    RiskReason::DailyLoss => {
                        (LatchKind::DailyLoss, Some(risk.session.naive_date()))
                    }
                    RiskReason::Drawdown => (LatchKind::Drawdown, None),
                };
                ledger_latches.push(
                    LedgerRiskLatch::new(
                        latch.scope,
                        kind,
                        session,
                        latch.at_ms,
                        format!("loss={};limit={}", latch.loss, latch.limit),
                    )
                    .map_err(|e| Fail::new(e.0))?,
                );
            }
            (
                Some(risk.session.to_string()),
                Some(risk.baseline.realised.to_string()),
                risk.baseline.marked.map(|m| m.to_string()),
                Some(risk.high_water.to_string()),
            )
        }
        None => (None, None, None, None),
    };
    book_store::sync_risk_latches_tx(tx, &ledger_latches).map_err(|e| Fail::new(e.0))?;

    // 5. Upsert the single normalized `book_meta` row.
    let cash_cost_stack = p
        .costs
        .as_ref()
        .map(|costs| book_store::intern_cost_stack_tx(tx, costs).map_err(|e| Fail::new(e.0)))
        .transpose()?;
    tx.execute(
        "INSERT INTO book_meta (
            id, binding, policy, cash_cost_stack, model_led, cash_text, high_water_text,
            halted, stopped, closed, health, risk_session, risk_baseline_realised,
            risk_baseline_marked, risk_high_water
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT (id) DO UPDATE SET
            binding = excluded.binding,
            policy = excluded.policy,
            cash_cost_stack = excluded.cash_cost_stack,
            model_led = excluded.model_led,
            cash_text = excluded.cash_text,
            high_water_text = excluded.high_water_text,
            halted = excluded.halted,
            stopped = excluded.stopped,
            closed = excluded.closed,
            health = excluded.health,
            risk_session = excluded.risk_session,
            risk_baseline_realised = excluded.risk_baseline_realised,
            risk_baseline_marked = excluded.risk_baseline_marked,
            risk_high_water = excluded.risk_high_water",
        params![
            binding,
            p.policy,
            cash_cost_stack,
            i64::from(p.model_led),
            p.cash.to_string(),
            p.high_water.to_string(),
            i64::from(p.halted),
            i64::from(p.stopped),
            i64::from(p.closed),
            p.health,
            risk_session,
            risk_base_realised,
            risk_base_marked,
            risk_hwm,
        ],
    )?;
    Ok(())
}

/// Checkpoint only open-position marks in `positions` and `book_position_meta`
/// without rewriting fills, cash ledger, book metadata, or ticks.
pub(crate) fn checkpoint_marks(db: &mut Connection, p: &Portfolio) -> Result<usize> {
    if p.positions.is_empty() {
        return Ok(0);
    }
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut marks = Vec::with_capacity(p.positions.len());
    {
        let mut update_meta = tx.prepare(
            "UPDATE book_position_meta SET mark = ?2, marked_at = ?3 WHERE instrument_key = ?1",
        )?;
        for (key, pos) in &p.positions {
            update_meta.execute(params![key, pos.mark.amount().to_string(), pos.marked_at])?;
            if let Ok(paise) = price_to_paise(pos.mark)
                && paise > 0
            {
                marks.push(MarkUpdate {
                    sleeve: pos.sleeve,
                    product: pos.product,
                    symbol: key.clone(),
                    mark: Mark {
                        paise,
                        ms: pos.marked_at,
                    },
                });
            }
        }
    }
    let marked = book_store::checkpoint_marks_tx(&tx, &marks).map_err(|e| Fail::new(e.0))?;
    tx.commit()?;
    Ok(marked)
}
