//! `paper.sqlite` v2 persistence for the live paper runtime.
//!
//! Replaces the monolithic JSON `state` blob with the normalized `STRICT`
//! ledger tables in [`nivra_store::book_store`] (`fills`, `position_events`,
//! `cash_ledger`, `positions`, `sleeve_cash`, `risk_latch`, `sleeve_authority`,
//! `rollovers`) plus small normalized runtime metadata tables. Writes are
//! incremental: only new fills and position events append to the logs, and
//! mark-only checkpoints update only open rows in `positions` /
//! `book_position_meta`.

mod read;
mod write;

pub(crate) use read::{load_bound, load_canonical, sleeve_opening};
pub(crate) use write::{checkpoint_marks, save_tx};

use super::{Config, Fail, Result};
use chrono::NaiveDate;
use nivra_core::book::SleeveId;
use nivra_core::execution::{ExitReason, Portfolio};
use nivra_core::finance::{Amount, CostStack, Money, Price};
use nivra_core::sleeve::Allocation;
use nivra_core::time::Timestamp;
use nivra_store::book_store;
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeMap;

const RUNTIME_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS book_meta (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    binding TEXT NOT NULL,
    policy TEXT NOT NULL,
    cash_cost_stack TEXT REFERENCES cost_stacks (sha256),
    model_led INTEGER NOT NULL CHECK (model_led IN (0, 1)),
    cash_text TEXT NOT NULL,
    high_water_text TEXT NOT NULL,
    halted INTEGER NOT NULL CHECK (halted IN (0, 1)),
    stopped INTEGER NOT NULL CHECK (stopped IN (0, 1)),
    closed INTEGER NOT NULL CHECK (closed IN (0, 1)),
    health TEXT NOT NULL,
    risk_session TEXT,
    risk_baseline_realised TEXT,
    risk_baseline_marked TEXT,
    risk_high_water TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS book_allocations (
    idx INTEGER PRIMARY KEY,
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    amount TEXT NOT NULL,
    at_ms INTEGER NOT NULL,
    reason TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS book_sleeve_risk (
    sleeve TEXT PRIMARY KEY CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    baseline_realised TEXT NOT NULL,
    baseline_marked TEXT,
    high_water TEXT
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS book_risk_stamps (
    kind TEXT NOT NULL CHECK (kind IN ('buy', 'revision')),
    idx INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    PRIMARY KEY (kind, idx)
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS book_fill_meta (
    idx INTEGER PRIMARY KEY,
    fill_seq INTEGER,
    at_ms INTEGER NOT NULL,
    instrument_key TEXT NOT NULL,
    instrument_symbol TEXT NOT NULL,
    instrument_series TEXT NOT NULL,
    instrument_tick TEXT NOT NULL,
    instrument_etf INTEGER NOT NULL CHECK (instrument_etf IN (0, 1)),
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    product TEXT NOT NULL CHECK (product IN ('mis', 'cnc', 'nrml')),
    units INTEGER NOT NULL CHECK (units > 0),
    buy INTEGER NOT NULL CHECK (buy IN (0, 1)),
    price TEXT NOT NULL,
    fee TEXT NOT NULL,
    fee_capped INTEGER NOT NULL CHECK (fee_capped IN (0, 1)),
    sweep_json TEXT,
    exit_reason TEXT,
    expected_price TEXT NOT NULL,
    quote_source INTEGER,
    quote_receipt INTEGER,
    slippage_bps TEXT,
    decision_id TEXT,
    cost_stack TEXT NOT NULL REFERENCES cost_stacks (sha256),
    intraday_units INTEGER NOT NULL CHECK (intraday_units >= 0),
    slot TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS book_position_meta (
    instrument_key TEXT PRIMARY KEY,
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    product TEXT NOT NULL CHECK (product IN ('mis', 'cnc', 'nrml')),
    instrument_symbol TEXT NOT NULL,
    instrument_series TEXT NOT NULL,
    instrument_tick TEXT NOT NULL,
    instrument_etf INTEGER NOT NULL CHECK (instrument_etf IN (0, 1)),
    units INTEGER NOT NULL CHECK (units > 0),
    entry TEXT NOT NULL,
    mark TEXT NOT NULL,
    marked_at INTEGER NOT NULL,
    exit_intent_json TEXT,
    exit_trigger TEXT,
    decision_id TEXT,
    strategy_origin TEXT,
    contract_json TEXT,
    slot TEXT
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS book_settlement_meta (
    idx INTEGER PRIMARY KEY,
    event_seq INTEGER,
    at_ms INTEGER NOT NULL,
    instrument_key TEXT NOT NULL,
    instrument_symbol TEXT NOT NULL,
    instrument_series TEXT NOT NULL,
    instrument_tick TEXT NOT NULL,
    instrument_etf INTEGER NOT NULL CHECK (instrument_etf IN (0, 1)),
    contract_json TEXT NOT NULL,
    units INTEGER NOT NULL CHECK (units > 0),
    entry TEXT NOT NULL,
    expiry TEXT NOT NULL,
    underlying TEXT NOT NULL,
    underlying_receipt INTEGER NOT NULL,
    intrinsic TEXT NOT NULL,
    turnover TEXT NOT NULL,
    fee TEXT NOT NULL,
    fee_capped INTEGER NOT NULL CHECK (fee_capped IN (0, 1)),
    cash TEXT NOT NULL,
    cost_stack TEXT NOT NULL REFERENCES cost_stacks (sha256)
) STRICT;

CREATE TABLE IF NOT EXISTS book_conversion_meta (
    idx INTEGER PRIMARY KEY,
    event_seq INTEGER,
    at_ms INTEGER NOT NULL,
    instrument_key TEXT NOT NULL,
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    from_product TEXT NOT NULL CHECK (from_product IN ('mis', 'cnc', 'nrml')),
    to_product TEXT NOT NULL CHECK (to_product IN ('mis', 'cnc', 'nrml')),
    units INTEGER NOT NULL CHECK (units > 0)
) STRICT;

CREATE TABLE IF NOT EXISTS book_corporate_meta (
    idx INTEGER PRIMARY KEY,
    at_ms INTEGER NOT NULL,
    action_id TEXT NOT NULL,
    instrument_key TEXT NOT NULL,
    sleeve TEXT NOT NULL CHECK (sleeve IN ('options', 'cash_intraday', 'cash_swing')),
    product TEXT NOT NULL CHECK (product IN ('mis', 'cnc', 'nrml')),
    units_before INTEGER NOT NULL CHECK (units_before > 0),
    units_after INTEGER NOT NULL CHECK (units_after > 0),
    entry_after TEXT NOT NULL,
    cash_delta TEXT NOT NULL,
    note TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS swing_rebalance_plans (
    plan_date TEXT PRIMARY KEY,
    basis_date TEXT NOT NULL,
    strategy_id TEXT NOT NULL,
    bars_digest TEXT NOT NULL,
    plan_digest TEXT NOT NULL,
    tracking_diffs_json TEXT NOT NULL,
    created_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS swing_rebalance_orders (
    plan_date TEXT NOT NULL REFERENCES swing_rebalance_plans (plan_date),
    symbol TEXT NOT NULL CHECK (length(symbol) > 0),
    side TEXT NOT NULL CHECK (side IN ('buy', 'sell')),
    units INTEGER NOT NULL CHECK (units > 0),
    reference_paise INTEGER NOT NULL CHECK (reference_paise > 0),
    plan_digest TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('pending', 'filled', 'abandoned_shortfall', 'abandoned_window', 'abandoned_circuit')),
    fill_idx INTEGER,
    shortfall_bps INTEGER,
    updated_ms INTEGER NOT NULL,
    filled_units INTEGER NOT NULL DEFAULT 0 CHECK (filled_units >= 0),
    PRIMARY KEY (plan_date, symbol)
) STRICT, WITHOUT ROWID;
";

pub(super) fn amount_to_paise(amount: Amount) -> Result<i64> {
    Money::try_from(amount)?
        .to_paise()
        .ok_or_else(|| "book_store_paise_precision".into())
}

pub(super) fn price_to_paise(price: Price) -> Result<i64> {
    amount_to_paise(price.amount())
}

pub(super) fn config_capitals(c: &Config) -> Result<BTreeMap<SleeveId, i64>> {
    Ok(BTreeMap::from([
        (
            SleeveId::Options,
            amount_to_paise(c.sleeves.options.capital)?,
        ),
        (
            SleeveId::CashIntraday,
            amount_to_paise(c.sleeves.cash_intraday.capital)?,
        ),
        (
            SleeveId::CashSwing,
            amount_to_paise(c.sleeves.cash_swing.capital)?,
        ),
    ]))
}

pub(super) fn allocations_capitals(allocations: &[Allocation]) -> Result<BTreeMap<SleeveId, i64>> {
    let mut totals = BTreeMap::from([
        (SleeveId::Options, Amount::ZERO),
        (SleeveId::CashIntraday, Amount::ZERO),
        (SleeveId::CashSwing, Amount::ZERO),
    ]);
    for entry in allocations {
        let sum = totals
            .get(&entry.sleeve)
            .copied()
            .unwrap_or(Amount::ZERO)
            .checked_add(entry.amount)?;
        totals.insert(entry.sleeve, sum);
    }
    let mut capitals = BTreeMap::new();
    for (sleeve, amount) in totals {
        capitals.insert(sleeve, amount_to_paise(amount)?);
    }
    Ok(capitals)
}

pub(super) fn ist_day(ms: i64) -> Option<NaiveDate> {
    Timestamp::from_epoch_millis(ms)
        .ok()
        .map(|stamp| stamp.ist_date().naive_date())
}

fn opening_session_for_carry(c: &Config, carried: &Portfolio) -> NaiveDate {
    let mut earliest = c.session;
    for fill in &carried.fills {
        if let Some(day) = ist_day(fill.at)
            && day < earliest
        {
            earliest = day;
        }
    }
    for conv in &carried.conversions {
        if let Some(day) = ist_day(conv.at)
            && day < earliest
        {
            earliest = day;
        }
    }
    for settle in &carried.settlements {
        if let Some(day) = ist_day(settle.at)
            && day < earliest
        {
            earliest = day;
        }
    }
    earliest
}

/// Initialize the v2 `BookStore` tables and normalized runtime tables on a
/// newly opened `paper.sqlite` connection, or validate an existing v2 book.
pub(crate) fn init_book(db: &mut Connection, c: &Config, binding: &str, now_ms: i64) -> Result<()> {
    let carry_path = c.directory.join("carry-over.json");
    let carried: Option<Portfolio> = if !book_store::is_v2(db)? && carry_path.is_file() {
        let bytes = crate::read_bounded(&carry_path, 16_000_000).map_err(|_| "carry_unreadable")?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        serde_json::from_value(value["portfolio"].clone()).ok()
    } else {
        None
    };
    let (capitals, initial_session) = match &carried {
        Some(p) => (
            allocations_capitals(&p.allocations)?,
            opening_session_for_carry(c, p),
        ),
        None => (config_capitals(c)?, c.session),
    };
    book_store::init_connection(db, binding, &capitals, initial_session, now_ms)
        .map_err(|e| Fail::new(e.0))?;
    db.execute_batch(RUNTIME_SCHEMA)?;
    ensure_swing_filled_units(db)?;
    Ok(())
}

/// Existing live books predate the `filled_units` column; add it once and
/// treat earlier `filled` orders as fully filled.
fn ensure_swing_filled_units(db: &Connection) -> Result<()> {
    let mut stmt = db.prepare("PRAGMA table_info(swing_rebalance_orders)")?;
    let mut rows = stmt.query([])?;
    let mut has = false;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)? == "filled_units" {
            has = true;
            break;
        }
    }
    drop(rows);
    drop(stmt);
    if !has {
        db.execute_batch(
            "ALTER TABLE swing_rebalance_orders ADD COLUMN filled_units INTEGER NOT NULL DEFAULT 0 CHECK (filled_units >= 0);
             UPDATE swing_rebalance_orders SET filled_units = units WHERE state = 'filled';",
        )?;
    }
    Ok(())
}

/// Verify the v2 `paper.sqlite` append-only logs equal the materialized views.
pub(crate) fn reconcile(db: &Connection) -> Result<()> {
    book_store::reconcile_connection(db).map_err(|e| Fail::new(e.0).into())
}

/// Fast single-row read of `halted` from `book_meta`, or `None` if uninitialized.
pub(crate) fn is_halted(db: &Connection) -> Result<Option<bool>> {
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='book_meta')",
        [],
        |r| r.get(0),
    )?;
    if !present {
        return Ok(None);
    }
    let halted: Option<i64> = db
        .query_row("SELECT halted FROM book_meta WHERE id = 1", [], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(halted.map(|v| v != 0))
}

/// Read the stored cash `CostStack` without deserializing fills or positions.
pub(crate) fn read_cash_cost_stack(db: &Connection) -> Result<Option<CostStack>> {
    let sha: Option<Option<String>> = db
        .query_row(
            "SELECT cash_cost_stack FROM book_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match sha.flatten() {
        Some(digest) => Ok(Some(
            book_store::read_cost_stack(db, &digest).map_err(|e| Fail::new(e.0))?,
        )),
        None => Ok(None),
    }
}

/// Read `(binding, closed)` directly from `book_meta` (for archive import).
pub(crate) fn read_binding_and_closed(db: &Connection) -> Result<(String, bool)> {
    let (binding, closed): (String, i64) = db.query_row(
        "SELECT binding, closed FROM book_meta WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((binding, closed != 0))
}

pub(super) fn parse_exit_reason(text: &str) -> Result<ExitReason> {
    match text {
        "stop" => Ok(ExitReason::Stop),
        "target" => Ok(ExitReason::Target),
        "time" => Ok(ExitReason::Time),
        "backstop" => Ok(ExitReason::Backstop),
        "halt" => Ok(ExitReason::Halt),
        "expiry" => Ok(ExitReason::Expiry),
        "mis_square_off" => Ok(ExitReason::MisSquareOff),
        "conversion_unwind" => Ok(ExitReason::ConversionUnwind),
        "slot_end" => Ok(ExitReason::SlotEnd),
        "swing_exit" => Ok(ExitReason::SwingExit),
        _ => Err("book_store_row_invalid".into()),
    }
}
