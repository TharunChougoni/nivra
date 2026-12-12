//! Account-equity checkpoints, kept in memory and in the session's
//! `equity.sqlite`.
//!
//! The dashboard's "today's change" and "deepest drawdown" read the equity
//! series. A controller restart mid-session must not restart the session's
//! history, so each checkpoint the series keeps is also written under the
//! session date and replayed into the series at startup. The dashboard view
//! builder samples and writes it, off the controller thread and outside the
//! paper book, so the book keeps a single writer. The checkpoints stay display
//! evidence: cash and equity are recorded marks, not an authority to trade.
use super::super::*;
use crate::runtime::web::{EquityCheckpoint, EquitySeries};
use chrono::NaiveDate;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS equity_point(at INTEGER NOT NULL,session TEXT NOT NULL,cash TEXT NOT NULL,equity TEXT NOT NULL,stale_marks INTEGER,sleeves TEXT,PRIMARY KEY(session,at));";

/// Open the session's checkpoint store, creating it on first use. A lost
/// last checkpoint costs the curve one point, so commits do not wait for the
/// disk.
pub(crate) fn open(directory: &std::path::Path) -> Result<Connection> {
    let db = Connection::open(directory.join("equity.sqlite"))
        .map_err(|_| "equity_checkpoint_open_failed")?;
    db.busy_timeout(Duration::from_secs(1))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS sleeve_day(session TEXT PRIMARY KEY,opening TEXT NOT NULL,marks TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS slot_runner(slot TEXT NOT NULL,runner TEXT NOT NULL,PRIMARY KEY(slot,runner));")?;
    db.execute_batch(SCHEMA)
        .map_err(|_| "equity_checkpoint_open_failed")?;
    // Older checkpoints have no per-sleeve evidence. Leave them NULL.
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('equity_point') WHERE name='sleeves')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        db.execute("ALTER TABLE equity_point ADD COLUMN sleeves TEXT", [])
            .map_err(|_| "equity_checkpoint_upgrade_failed")?;
    }
    Ok(db)
}

/// Record one checkpoint on the series and, when the tail changed, in `db`.
pub(crate) fn sample(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
    checkpoint: EquityCheckpoint<'_>,
) -> Result<bool> {
    if !series.observe(checkpoint) {
        return Ok(false);
    }
    db.execute(
        "INSERT OR REPLACE INTO equity_point(at,session,cash,equity,stale_marks,sleeves) VALUES(?,?,?,?,?,?)",
        rusqlite::params![
            checkpoint.at,
            session.to_string(),
            checkpoint.cash,
            checkpoint.equity,
            checkpoint
                .stale_marks
                .map(|count| i64::try_from(count).unwrap_or(i64::MAX)),
            checkpoint.sleeves.map(serde_json::to_string).transpose()?
        ],
    )
    .map_err(|_| "equity_checkpoint_write_failed")?;
    Ok(true)
}

/// Each sleeve's equity (its cash plus its marked lots) and stale marks at
/// `at`. The sleeves add up to the account's equity.
pub(crate) fn sleeves(
    p: &nivra_core::execution::Portfolio,
    at: i64,
) -> Result<
    std::collections::BTreeMap<nivra_core::book::SleeveId, crate::runtime::web::SleeveCheckpoint>,
> {
    nivra_core::book::SleeveId::ALL
        .into_iter()
        .map(|sleeve| {
            Ok((
                sleeve,
                crate::runtime::web::SleeveCheckpoint {
                    equity: p.sleeve_equity(sleeve)?,
                    stale_marks: p.sleeve_evidence(sleeve, at).stale_marks,
                },
            ))
        })
        .collect()
}

/// Replay this session's recorded checkpoints into a fresh series.
pub(crate) fn restore(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
) -> Result<()> {
    let mut statement = db.prepare(
        "SELECT at,cash,equity,stale_marks,sleeves FROM equity_point WHERE session=? ORDER BY at",
    )?;
    let mut rows = statement.query(rusqlite::params![session.to_string()])?;
    while let Some(row) = rows.next()? {
        let cash = row.get::<_, String>(1)?;
        let equity = row.get::<_, String>(2)?;
        let at = row.get(0)?;
        // One unreadable breakdown loses that row's sleeves, not the rest of the curve.
        let sleeves = row
            .get::<_, Option<String>>(4)?
            .as_deref()
            .and_then(|text| {
                serde_json::from_str(text)
                    .inspect_err(|_| eprintln!("equity_checkpoint_sleeves_invalid at={at}"))
                    .ok()
            });
        series.observe(EquityCheckpoint {
            at,
            sleeves: sleeves.as_ref(),
            cash: &cash,
            equity: &equity,
            stale_marks: row
                .get::<_, Option<i64>>(3)?
                .map(usize::try_from)
                .transpose()?,
        });
    }
    Ok(())
}

/// Record observed writers separately from the library's next choices.
pub(super) fn record_slots(db: &Connection, view: &mut serde_json::Value) -> Result<()> {
    let authority = &view["options_authority"];
    let Some(slots) = authority["slots"].as_object() else {
        return Ok(());
    };
    let active = authority["authority"]["slot"].as_str();
    let writer = view["sleeves"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["sleeve"] == "options")
        .and_then(|r| r["entries"]["writers"][0]["id"].as_str());
    if let (Some(slot), Some(id)) = (active, writer) {
        db.execute("INSERT OR IGNORE INTO slot_runner VALUES(?,?)", [slot, id])?;
    }
    let mut observed = serde_json::json!({});
    let mut stmt = db.prepare("SELECT runner FROM slot_runner WHERE slot=? ORDER BY rowid")?;
    for slot in slots.keys() {
        observed[slot] = serde_json::json!(
            stmt.query_map([slot], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        );
    }
    view["options_authority"]["observed"] = observed;
    Ok(())
}
