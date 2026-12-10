//! Row mapping between `paper.sqlite` v2 and the `nivra_core::book` types.
//! Every read parses into a typed value or fails with a code; nothing here
//! decides ledger behaviour.

use super::{Error, Result};
use chrono::NaiveDate;
use nivra_core::book::{
    Availability, BookState, CashEntry, EventRecord, ExitReason, Fill, FillSide, LatchKind, Mark,
    OptionsAuthority, Position, Product, RiskLatch, RiskScope, RiskState, SessionSlot, SleeveBook,
    SleeveCash, SleeveId,
};
use nivra_core::finance::CostClass;
use rusqlite::{Connection, OptionalExtension, Row, params};
use std::collections::BTreeMap;
use std::str::FromStr;

pub(super) fn day(text: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| Error("book_store_row_invalid"))
}

pub(super) fn text(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

fn opt_day(text: Option<String>) -> Result<Option<NaiveDate>> {
    text.as_deref().map(day).transpose()
}

pub(super) fn parse<T: FromStr>(text: &str) -> Result<T> {
    text.parse().map_err(|_| Error("book_store_row_invalid"))
}

fn units(value: i64) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error("book_store_row_invalid"))
}

pub(super) fn signed(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| Error("book_store_value_out_of_range"))
}

pub(super) fn class_name(class: CostClass) -> &'static str {
    match class {
        CostClass::Equity => "equity",
        CostClass::Etf => "etf",
        CostClass::Option => "option",
    }
}

fn class(text: &str) -> Result<CostClass> {
    match text {
        "equity" => Ok(CostClass::Equity),
        "etf" => Ok(CostClass::Etf),
        "option" => Ok(CostClass::Option),
        _ => Err(Error("book_store_row_invalid")),
    }
}

/// The current session: the latest one the book opened.
pub(super) fn current_session(db: &Connection) -> Result<NaiveDate> {
    let session: Option<String> =
        db.query_row("SELECT max(session) FROM sessions", [], |row| row.get(0))?;
    day(&session.ok_or(Error("book_store_uninitialized"))?)
}

/// The whole book from its materialized views only.
pub(super) fn load(db: &Connection) -> Result<BookState> {
    let session = current_session(db)?;
    let mut sleeves: BTreeMap<SleeveId, SleeveBook> = BTreeMap::new();
    let mut statement = db.prepare(
        "SELECT sleeve, product, symbol, units, cost_paise, day_units, opened_session,
                mark_paise, mark_ms FROM positions",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let sleeve: SleeveId = parse(&row.get::<_, String>(0)?)?;
        let product: Product = parse(&row.get::<_, String>(1)?)?;
        let mark = match (row.get::<_, Option<i64>>(7)?, row.get::<_, Option<i64>>(8)?) {
            (Some(paise), Some(ms)) => Some(Mark { paise, ms }),
            _ => None,
        };
        let position = Position {
            units: units(row.get(3)?)?,
            cost_paise: row.get(4)?,
            day_units: units(row.get(5)?)?,
            opened_session: day(&row.get::<_, String>(6)?)?,
            mark,
        };
        sleeves
            .entry(sleeve)
            .or_default()
            .positions
            .insert((product, row.get(2)?), position);
    }
    let mut statement =
        db.prepare("SELECT sleeve, availability, settles_on, paise FROM sleeve_cash")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let sleeve: SleeveId = parse(&row.get::<_, String>(0)?)?;
        let availability =
            Availability::from_parts(&row.get::<_, String>(1)?, opt_day(row.get(2)?)?)?;
        let cash = &mut sleeves.entry(sleeve).or_default().cash;
        match availability {
            Availability::Settled => cash.settled_paise = row.get(3)?,
            Availability::BuyOnly { settles_on } => {
                cash.buy_only_paise.insert(settles_on, row.get(3)?);
            }
        }
    }
    for sleeve in SleeveId::ALL {
        sleeves.entry(*sleeve).or_default();
    }
    let mut risk = RiskState::default();
    let mut statement =
        db.prepare("SELECT scope, kind, session, latched_ms, reason FROM risk_latch")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let session: String = row.get(2)?;
        risk.latch(RiskLatch::new(
            RiskScope::parse(&row.get::<_, String>(0)?)?,
            parse::<LatchKind>(&row.get::<_, String>(1)?)?,
            (!session.is_empty()).then(|| day(&session)).transpose()?,
            row.get(3)?,
            row.get(4)?,
        )?)?;
    }
    let authority = authority(db)?;
    Ok(BookState::from_parts(session, sleeves, risk, authority)?)
}

pub(super) fn authority(db: &Connection) -> Result<OptionsAuthority> {
    let (state, slot, since_ms, generation): (String, Option<String>, Option<i64>, i64) = db
        .query_row(
            "SELECT state, slot, since_ms, generation FROM sleeve_authority
             WHERE sleeve = 'options'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    let slot = slot.as_deref().map(parse::<SessionSlot>).transpose()?;
    Ok(OptionsAuthority::from_parts(
        &state,
        slot,
        since_ms,
        units(generation)?,
    )?)
}

pub(super) fn write_authority(
    db: &Connection,
    authority: OptionsAuthority,
    now_ms: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO sleeve_authority (sleeve, state, slot, since_ms, generation, updated_ms)
         VALUES ('options', ?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (sleeve) DO UPDATE SET state = ?1, slot = ?2, since_ms = ?3,
             generation = ?4, updated_ms = ?5",
        params![
            authority.state_name(),
            authority.slot().map(SessionSlot::as_str),
            authority.since_ms(),
            signed(authority.generation())?,
            now_ms,
        ],
    )?;
    Ok(())
}

pub(super) fn write_latch(db: &Connection, latch: &RiskLatch) -> Result<()> {
    db.execute(
        "INSERT INTO risk_latch (scope, kind, session, latched_ms, reason)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (scope, kind, session) DO UPDATE SET latched_ms = ?4, reason = ?5",
        params![
            latch.scope.as_str(),
            latch.kind.as_str(),
            latch.session.map(text).unwrap_or_default(),
            latch.latched_ms,
            latch.reason,
        ],
    )?;
    Ok(())
}

/// Rewrite one sleeve's lots, all of them or one symbol's.
pub(super) fn write_positions(
    db: &Connection,
    sleeve: SleeveId,
    symbol: Option<&str>,
    book: &SleeveBook,
) -> Result<()> {
    db.execute(
        "DELETE FROM positions WHERE sleeve = ?1 AND (?2 IS NULL OR symbol = ?2)",
        params![sleeve.as_str(), symbol],
    )?;
    let mut insert = db.prepare(
        "INSERT INTO positions (sleeve, product, symbol, units, cost_paise, day_units,
             opened_session, mark_paise, mark_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    )?;
    for ((product, held), lot) in &book.positions {
        if symbol.is_some_and(|wanted| wanted != held) {
            continue;
        }
        insert.execute(params![
            sleeve.as_str(),
            product.as_str(),
            held,
            signed(lot.units)?,
            lot.cost_paise,
            signed(lot.day_units)?,
            text(lot.opened_session),
            lot.mark.map(|mark| mark.paise),
            lot.mark.map(|mark| mark.ms),
        ])?;
    }
    Ok(())
}

pub(super) fn write_cash(db: &Connection, sleeve: SleeveId, cash: &SleeveCash) -> Result<()> {
    db.execute(
        "DELETE FROM sleeve_cash WHERE sleeve = ?1",
        [sleeve.as_str()],
    )?;
    let mut insert = db.prepare(
        "INSERT INTO sleeve_cash (sleeve, availability, settles_on, paise)
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (availability, paise) in cash.buckets() {
        insert.execute(params![
            sleeve.as_str(),
            availability.as_str(),
            availability.settles_on().map(text),
            paise,
        ])?;
    }
    Ok(())
}

pub(super) fn insert_cash(
    db: &Connection,
    seq: i64,
    at_ms: i64,
    entries: &[CashEntry],
) -> Result<()> {
    let mut insert = db.prepare(
        "INSERT INTO cash_ledger (seq, sleeve, kind, availability, settles_on, delta_paise, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for entry in entries {
        insert.execute(params![
            seq,
            entry.sleeve.as_str(),
            entry.kind.as_str(),
            entry.availability.as_str(),
            entry.availability.settles_on().map(text),
            entry.delta_paise,
            at_ms,
        ])?;
    }
    Ok(())
}

pub(super) fn ledger(db: &Connection) -> Result<Vec<CashEntry>> {
    let mut statement = db.prepare(
        "SELECT sleeve, kind, availability, settles_on, delta_paise FROM cash_ledger ORDER BY id",
    )?;
    let mut rows = statement.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        entries.push(CashEntry {
            sleeve: parse(&row.get::<_, String>(0)?)?,
            kind: parse(&row.get::<_, String>(1)?)?,
            availability: Availability::from_parts(
                &row.get::<_, String>(2)?,
                opt_day(row.get(3)?)?,
            )?,
            delta_paise: row.get(4)?,
        });
    }
    Ok(entries)
}

pub(super) const FILL_COLUMNS: &str = "order_id, sleeve, product, symbol, class, side, units,
    price_paise, availability, settles_on, exit_reason, session, at_ms, fee_paise, cost_stack, seq";

/// A fill row read with [`FILL_COLUMNS`], its fee, digest and sequence.
pub(super) fn fill(row: &Row<'_>) -> Result<(Fill, i64, String, i64)> {
    let availability = Availability::from_parts(&row.get::<_, String>(8)?, opt_day(row.get(9)?)?)?;
    let side = match (
        row.get::<_, String>(5)?.as_str(),
        row.get::<_, Option<String>>(10)?,
    ) {
        ("buy", None) if availability == Availability::Settled => FillSide::Buy,
        ("sell", Some(reason)) => FillSide::Sell {
            proceeds: availability,
            reason: parse::<ExitReason>(&reason)?,
        },
        _ => return Err(Error("book_store_row_invalid")),
    };
    let fill = Fill {
        order_id: row.get(0)?,
        sleeve: parse(&row.get::<_, String>(1)?)?,
        product: parse(&row.get::<_, String>(2)?)?,
        symbol: row.get(3)?,
        class: class(&row.get::<_, String>(4)?)?,
        side,
        units: units(row.get(6)?)?,
        price_paise: row.get(7)?,
        session: day(&row.get::<_, String>(11)?)?,
        at_ms: row.get(12)?,
    };
    Ok((fill, row.get(13)?, row.get(14)?, row.get(15)?))
}

pub(super) fn fill_by_order(
    db: &Connection,
    order_id: &str,
) -> Result<Option<(Fill, i64, String, i64)>> {
    let sql = format!("SELECT {FILL_COLUMNS} FROM fills WHERE order_id = ?1");
    let row = db
        .query_row(&sql, [order_id], |row| Ok(fill(row)))
        .optional()?;
    row.transpose()
}

pub(super) const EVENT_COLUMNS: &str = "event_id, sleeve, session, at_ms, body, seq";

pub(super) fn event(row: &Row<'_>) -> Result<(EventRecord, i64)> {
    let record = EventRecord {
        event_id: row.get(0)?,
        sleeve: parse(&row.get::<_, String>(1)?)?,
        session: day(&row.get::<_, String>(2)?)?,
        at_ms: row.get(3)?,
        event: serde_json::from_str(&row.get::<_, String>(4)?)
            .map_err(|_| Error("book_store_row_invalid"))?,
    };
    Ok((record, row.get(5)?))
}

pub(super) fn event_by_id(db: &Connection, event_id: &str) -> Result<Option<(EventRecord, i64)>> {
    let sql = format!("SELECT {EVENT_COLUMNS} FROM position_events WHERE event_id = ?1");
    let row = db
        .query_row(&sql, [event_id], |row| Ok(event(row)))
        .optional()?;
    row.transpose()
}

pub(super) fn insert_event(db: &Connection, seq: i64, record: &EventRecord) -> Result<()> {
    db.execute(
        "INSERT INTO position_events (seq, event_id, session, sleeve, kind, symbol, body, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            seq,
            record.event_id,
            text(record.session),
            record.sleeve.as_str(),
            record.event.kind(),
            record.event.symbol(),
            serde_json::to_string(&record.event).map_err(|_| Error("book_store_row_invalid"))?,
            record.at_ms,
        ],
    )?;
    Ok(())
}
