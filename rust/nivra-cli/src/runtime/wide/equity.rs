//! Account-equity checkpoints, kept in memory and in the open paper book.
//!
//! The dashboard's "today's change" and "deepest drawdown" read the equity
//! series. A controller restart mid-session must not restart the session's
//! history, so each checkpoint the series keeps is also written to the book
//! under the session date and replayed into the series at startup. The
//! checkpoints stay display evidence: cash and equity are recorded marks, not
//! an authority to trade.
use super::super::*;
use crate::runtime::web::EquitySeries;
use chrono::NaiveDate;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS equity_point(at INTEGER NOT NULL,session TEXT NOT NULL,cash TEXT NOT NULL,equity TEXT NOT NULL,PRIMARY KEY(session,at));";

/// Record one checkpoint on the series and, when the tail changed, in the book.
pub(super) fn sample(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
    at: i64,
    cash: &str,
    equity: &str,
) -> Result<bool> {
    if !series.observe(at, cash, equity) {
        return Ok(false);
    }
    db.execute_batch(SCHEMA)
        .map_err(|_| "equity_checkpoint_write_failed")?;
    db.execute(
        "INSERT OR REPLACE INTO equity_point(at,session,cash,equity) VALUES(?,?,?,?)",
        rusqlite::params![at, session.to_string(), cash, equity],
    )
    .map_err(|_| "equity_checkpoint_write_failed")?;
    Ok(true)
}

/// Replay this session's recorded checkpoints into a fresh series.
pub(super) fn restore(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
) -> Result<()> {
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='equity_point')",
        [],
        |row| row.get(0),
    )?;
    if !recorded {
        return Ok(());
    }
    let mut statement =
        db.prepare("SELECT at,cash,equity FROM equity_point WHERE session=? ORDER BY at")?;
    let mut rows = statement.query(rusqlite::params![session.to_string()])?;
    while let Some(row) = rows.next()? {
        series.observe(
            row.get::<_, i64>(0)?,
            &row.get::<_, String>(1)?,
            &row.get::<_, String>(2)?,
        );
    }
    Ok(())
}
