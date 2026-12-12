//! Normalized `paper.sqlite` v2 loads and `BookStore` cross-checks.

use super::{parse_exit_reason, reconcile};
use crate::runtime::{Fail, Result};
use nivra_core::book::{LatchKind, Product, SleeveId};
use nivra_core::execution::{
    Conversion, CorporateAdjustment, Fill, Instrument, OptionSettlement, Portfolio, Position,
};
use nivra_core::finance::{Amount, CostStack, Price};
use nivra_core::intraday::Clock;
use nivra_core::risk::{Equity, RiskLatch, RiskReason, RiskState};
use nivra_core::sleeve::Allocation;
use nivra_core::time::ExchangeDate;
use nivra_store::book_store;
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeMap;

fn parse_latch_reason(text: &str) -> Result<(Amount, Amount)> {
    let mut loss = None;
    let mut limit = None;
    for part in text.split(';') {
        if let Some(value) = part.strip_prefix("loss=") {
            loss = Some(Amount::parse(value)?);
        } else if let Some(value) = part.strip_prefix("limit=") {
            limit = Some(Amount::parse(value)?);
        }
    }
    Ok((
        loss.ok_or("book_store_row_invalid")?,
        limit.ok_or("book_store_row_invalid")?,
    ))
}

/// The book's risk session and `sleeve`'s ledger equity when it opened, read
/// without loading the book. `None` before the book keeps a risk state with a
/// baseline for the sleeve.
pub(crate) fn sleeve_opening(
    db: &Connection,
    sleeve: SleeveId,
) -> Result<Option<(ExchangeDate, Amount)>> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='book_meta')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(None);
    }
    let session: Option<String> = db
        .query_row("SELECT risk_session FROM book_meta WHERE id = 1", [], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    let Some(session) = session else {
        return Ok(None);
    };
    let realised: Option<String> = db
        .query_row(
            "SELECT baseline_realised FROM book_sleeve_risk WHERE sleeve = ?1",
            [sleeve.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    realised
        .map(|text| Ok((ExchangeDate::parse(&session)?, Amount::parse(&text)?)))
        .transpose()
}

/// Load `(binding, Portfolio)` from the normalized `paper.sqlite` v2 tables,
/// returning `None` if `book_meta` has not been written yet. Cross-checks open
/// positions against `BookStore::load_connection`.
pub(crate) fn load_bound(db: &Connection) -> Result<Option<(String, Portfolio)>> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='book_meta')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(None);
    }
    let meta = db
        .query_row(
            "SELECT binding, policy, cash_cost_stack, model_led, cash_text, high_water_text,
                    halted, stopped, closed, health, risk_session, risk_baseline_realised,
                    risk_baseline_marked, risk_high_water
             FROM book_meta WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)? != 0,
                    r.get::<_, i64>(7)? != 0,
                    r.get::<_, i64>(8)? != 0,
                    r.get::<_, String>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<String>>(13)?,
                ))
            },
        )
        .optional()?;
    let Some((
        binding,
        policy,
        cash_cost_sha,
        model_led,
        cash_text,
        high_water_text,
        halted,
        stopped,
        closed,
        health,
        risk_session,
        risk_base_realised,
        risk_base_marked,
        risk_hwm,
    )) = meta
    else {
        return Ok(None);
    };

    let book_state = book_store::load_connection(db).map_err(|e| Fail::new(e.0))?;
    let mut cost_cache: BTreeMap<String, CostStack> = BTreeMap::new();
    let mut get_cost = |sha: &str| -> Result<CostStack> {
        if let Some(stack) = cost_cache.get(sha) {
            return Ok(stack.clone());
        }
        let stack = book_store::read_cost_stack(db, sha).map_err(|e| Fail::new(e.0))?;
        cost_cache.insert(sha.to_owned(), stack.clone());
        Ok(stack)
    };
    let costs = cash_cost_sha.as_deref().map(&mut get_cost).transpose()?;

    // Allocations
    let mut allocations = Vec::new();
    {
        let mut stmt =
            db.prepare("SELECT sleeve, amount, at_ms, reason FROM book_allocations ORDER BY idx")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let sleeve: SleeveId = row
                .get::<_, String>(0)?
                .parse()
                .map_err(|_| "book_store_row_invalid")?;
            allocations.push(Allocation {
                sleeve,
                amount: Amount::parse(&row.get::<_, String>(1)?)?,
                at_ms: row.get(2)?,
                reason: row.get(3)?,
            });
        }
    }

    // Risk state (baselines + latches from BookStore `risk_latch`)
    let risk = match (risk_session, risk_base_realised, risk_hwm) {
        (Some(session_text), Some(realised_text), Some(hwm_text)) => {
            let mut sleeve_baselines = BTreeMap::new();
            let mut sleeve_high_water = BTreeMap::new();
            {
                let mut stmt = db.prepare(
                    "SELECT sleeve, baseline_realised, baseline_marked, high_water
                     FROM book_sleeve_risk",
                )?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let sleeve: SleeveId = row
                        .get::<_, String>(0)?
                        .parse()
                        .map_err(|_| "book_store_row_invalid")?;
                    let realised = Amount::parse(&row.get::<_, String>(1)?)?;
                    let marked = row
                        .get::<_, Option<String>>(2)?
                        .map(|s| Amount::parse(&s))
                        .transpose()?;
                    sleeve_baselines.insert(sleeve, Equity { realised, marked });
                    if let Some(hwm) = row.get::<_, Option<String>>(3)? {
                        sleeve_high_water.insert(sleeve, Amount::parse(&hwm)?);
                    }
                }
            }
            let mut buys = Vec::new();
            let mut revisions = Vec::new();
            {
                let mut stmt =
                    db.prepare("SELECT kind, at_ms FROM book_risk_stamps ORDER BY kind, idx")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let kind: String = row.get(0)?;
                    let at_ms: i64 = row.get(1)?;
                    match kind.as_str() {
                        "buy" => buys.push(at_ms),
                        "revision" => revisions.push(at_ms),
                        _ => return Err("book_store_row_invalid".into()),
                    }
                }
            }
            let mut latches = Vec::new();
            for latch in book_state.risk().latches() {
                let reason = match latch.kind {
                    LatchKind::DailyLoss => RiskReason::DailyLoss,
                    LatchKind::Drawdown => RiskReason::Drawdown,
                    LatchKind::Operator | LatchKind::StuckPosition => continue,
                };
                let (loss, limit) = parse_latch_reason(&latch.reason)?;
                latches.push(RiskLatch {
                    scope: latch.scope,
                    reason,
                    at_ms: latch.latched_ms,
                    loss,
                    limit,
                });
            }
            latches.sort_by_key(|latch| (latch.scope, latch.reason));
            Some(RiskState {
                session: ExchangeDate::parse(&session_text)?,
                baseline: Equity {
                    realised: Amount::parse(&realised_text)?,
                    marked: risk_base_marked.as_deref().map(Amount::parse).transpose()?,
                },
                high_water: Amount::parse(&hwm_text)?,
                sleeve_baselines,
                sleeve_high_water,
                latches,
                buys,
                revisions,
            })
        }
        (None, None, None) => None,
        _ => return Err("book_store_row_invalid".into()),
    };

    // Open positions
    let mut positions = BTreeMap::new();
    {
        let mut stmt = db.prepare(
            "SELECT instrument_key, sleeve, product, instrument_symbol, instrument_series,
                    instrument_tick, instrument_etf, units, entry, mark, marked_at,
                    exit_intent_json, exit_trigger, decision_id, strategy_origin, contract_json,
                    slot
             FROM book_position_meta ORDER BY instrument_key",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let sleeve: SleeveId = row
                .get::<_, String>(1)?
                .parse()
                .map_err(|_| "book_store_row_invalid")?;
            let product: Product = row
                .get::<_, String>(2)?
                .parse()
                .map_err(|_| "book_store_row_invalid")?;
            let units = u64::try_from(row.get::<_, i64>(7)?)?;
            let exit_intent = row
                .get::<_, Option<String>>(11)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?;
            let exit_trigger = row
                .get::<_, Option<String>>(12)?
                .as_deref()
                .map(parse_exit_reason)
                .transpose()?;
            let contract = row
                .get::<_, Option<String>>(15)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?;
            let slot = row
                .get::<_, Option<String>>(16)?
                .map(|s| s.parse().map_err(|_| "book_store_row_invalid"))
                .transpose()?;
            positions.insert(
                key.clone(),
                Position {
                    instrument: Instrument {
                        key,
                        symbol: row.get(3)?,
                        series: row.get(4)?,
                        tick: Price::parse(&row.get::<_, String>(5)?)?,
                        etf: row.get::<_, i64>(6)? != 0,
                    },
                    sleeve,
                    product,
                    units,
                    entry: Price::parse(&row.get::<_, String>(8)?)?,
                    mark: Price::parse(&row.get::<_, String>(9)?)?,
                    marked_at: row.get(10)?,
                    exit_intent,
                    exit_trigger,
                    decision_id: row.get(13)?,
                    strategy_origin: row.get(14)?,
                    contract,
                    slot,
                },
            );
        }
    }

    // Cross-check open positions against BookStore's materialized `positions` table.
    let ledger_positions: usize = book_state
        .sleeves()
        .map(|(_, sleeve)| sleeve.positions.len())
        .sum();
    if ledger_positions != positions.len() {
        return Err("reconcile_positions_mismatch".into());
    }
    for (key, pos) in &positions {
        let Some(lot) = book_state
            .sleeve(pos.sleeve)
            .positions
            .get(&(pos.product, key.clone()))
        else {
            return Err("reconcile_positions_mismatch".into());
        };
        if lot.units != pos.units {
            return Err("reconcile_positions_mismatch".into());
        }
    }

    // Fills
    let mut fills = Vec::new();
    {
        let mut stmt = db.prepare(
            "SELECT at_ms, instrument_key, instrument_symbol, instrument_series,
                    instrument_tick, instrument_etf, sleeve, product, units, buy, price,
                    fee, fee_capped, sweep_json, exit_reason, expected_price, quote_source,
                    quote_receipt, slippage_bps, decision_id, cost_stack, intraday_units, slot
             FROM book_fill_meta ORDER BY idx",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let sleeve: SleeveId = row
                .get::<_, String>(6)?
                .parse()
                .map_err(|_| "book_store_row_invalid")?;
            let product: Product = row
                .get::<_, String>(7)?
                .parse()
                .map_err(|_| "book_store_row_invalid")?;
            let sweep = row
                .get::<_, Option<String>>(13)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?;
            let exit_reason = row
                .get::<_, Option<String>>(14)?
                .as_deref()
                .map(parse_exit_reason)
                .transpose()?;
            let quote_clock = match (
                row.get::<_, Option<i64>>(16)?,
                row.get::<_, Option<i64>>(17)?,
            ) {
                (Some(source), Some(receipt)) => Some(Clock::at(source, receipt)),
                (None, None) => None,
                _ => return Err("book_store_row_invalid".into()),
            };
            let slippage_bps = row
                .get::<_, Option<String>>(18)?
                .as_deref()
                .map(Amount::parse)
                .transpose()?;
            let cost_sha: String = row.get(20)?;
            let costs = get_cost(&cost_sha)?;
            let slot = row
                .get::<_, Option<String>>(22)?
                .map(|s| s.parse().map_err(|_| "book_store_row_invalid"))
                .transpose()?;
            fills.push(Fill {
                at: row.get(0)?,
                instrument: Instrument {
                    key: row.get(1)?,
                    symbol: row.get(2)?,
                    series: row.get(3)?,
                    tick: Price::parse(&row.get::<_, String>(4)?)?,
                    etf: row.get::<_, i64>(5)? != 0,
                },
                sleeve,
                product,
                units: u64::try_from(row.get::<_, i64>(8)?)?,
                buy: row.get::<_, i64>(9)? != 0,
                price: Price::parse(&row.get::<_, String>(10)?)?,
                fee: Amount::parse(&row.get::<_, String>(11)?)?,
                fee_capped_at_proceeds: row.get::<_, i64>(12)? != 0,
                sweep,
                exit_reason,
                expected_price: Price::parse(&row.get::<_, String>(15)?)?,
                quote_clock,
                slippage_bps,
                decision_id: row.get(19)?,
                costs,
                intraday_units: u64::try_from(row.get::<_, i64>(21)?)?,
                slot,
            });
        }
    }

    // Expiry settlements
    let mut settlements = Vec::new();
    {
        let mut stmt = db.prepare(
            "SELECT at_ms, instrument_key, instrument_symbol, instrument_series,
                    instrument_tick, instrument_etf, contract_json, units, entry, expiry,
                    underlying, underlying_receipt, intrinsic, turnover, fee, fee_capped,
                    cash, cost_stack
             FROM book_settlement_meta ORDER BY idx",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let cost_sha: String = row.get(17)?;
            let costs = get_cost(&cost_sha)?;
            settlements.push(OptionSettlement {
                at: row.get(0)?,
                instrument: Instrument {
                    key: row.get(1)?,
                    symbol: row.get(2)?,
                    series: row.get(3)?,
                    tick: Price::parse(&row.get::<_, String>(4)?)?,
                    etf: row.get::<_, i64>(5)? != 0,
                },
                contract: serde_json::from_str(&row.get::<_, String>(6)?)?,
                units: u64::try_from(row.get::<_, i64>(7)?)?,
                entry: Price::parse(&row.get::<_, String>(8)?)?,
                expiry: ExchangeDate::parse(&row.get::<_, String>(9)?)?,
                underlying: Price::parse(&row.get::<_, String>(10)?)?,
                underlying_receipt: row.get(11)?,
                intrinsic: Amount::parse(&row.get::<_, String>(12)?)?,
                turnover: Amount::parse(&row.get::<_, String>(13)?)?,
                fee: Amount::parse(&row.get::<_, String>(14)?)?,
                fee_capped_at_proceeds: row.get::<_, i64>(15)? != 0,
                cash: Amount::parse(&row.get::<_, String>(16)?)?,
                costs,
            });
        }
    }

    // MIS -> CNC conversions
    let mut conversions = Vec::new();
    {
        let mut stmt = db.prepare(
            "SELECT at_ms, instrument_key, sleeve, from_product, to_product, units
             FROM book_conversion_meta ORDER BY idx",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            conversions.push(Conversion {
                at: row.get(0)?,
                instrument_key: row.get(1)?,
                sleeve: row
                    .get::<_, String>(2)?
                    .parse()
                    .map_err(|_| "book_store_row_invalid")?,
                from: row
                    .get::<_, String>(3)?
                    .parse()
                    .map_err(|_| "book_store_row_invalid")?,
                to: row
                    .get::<_, String>(4)?
                    .parse()
                    .map_err(|_| "book_store_row_invalid")?,
                units: u64::try_from(row.get::<_, i64>(5)?)?,
            });
        }
    }

    let mut corporate_adjustments = Vec::new();
    {
        let mut stmt = db.prepare(
            "SELECT at_ms, action_id, instrument_key, sleeve, product, units_before,
                    units_after, entry_after, cash_delta, note
             FROM book_corporate_meta ORDER BY idx",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            corporate_adjustments.push(CorporateAdjustment {
                at: row.get(0)?,
                action_id: row.get(1)?,
                instrument_key: row.get(2)?,
                sleeve: row
                    .get::<_, String>(3)?
                    .parse()
                    .map_err(|_| "book_store_row_invalid")?,
                product: row
                    .get::<_, String>(4)?
                    .parse()
                    .map_err(|_| "book_store_row_invalid")?,
                units_before: u64::try_from(row.get::<_, i64>(5)?)?,
                units_after: u64::try_from(row.get::<_, i64>(6)?)?,
                entry_after: Price::parse(&row.get::<_, String>(7)?)?,
                cash_delta: Amount::parse(&row.get::<_, String>(8)?)?,
                note: row.get(9)?,
            });
        }
    }

    let mut portfolio = Portfolio::with_allocations(allocations);
    portfolio.policy = policy;
    portfolio.costs = costs;
    portfolio.model_led = model_led;
    portfolio.cash = Amount::parse(&cash_text)?;
    portfolio.high_water = Amount::parse(&high_water_text)?;
    portfolio.halted = halted;
    portfolio.stopped = stopped;
    portfolio.closed = closed;
    portfolio.positions = positions;
    portfolio.fills = fills;
    portfolio.settlements = settlements;
    portfolio.conversions = conversions;
    portfolio.corporate_adjustments = corporate_adjustments;
    portfolio.health = health;
    portfolio.risk = risk;
    portfolio.options_authority = Some(book_state.authority());
    Ok(Some((binding, portfolio)))
}

/// Load `(binding, canonical_json)` for rollover review and carry verification,
/// after verifying `reconcile_full` on `db`.
pub(crate) fn load_canonical(db: &Connection) -> Result<(String, String)> {
    reconcile(db)?;
    let (binding, portfolio) = load_bound(db)?.ok_or("paper_book_uninitialized")?;
    Ok((binding, serde_json::to_string(&portfolio)?))
}
