//! Account-equity checkpoints, kept in memory and in the open paper book.
//!
//! The dashboard's "today's change" and "deepest drawdown" read the equity
//! series. A controller restart mid-session must not restart the session's
//! history, so each checkpoint the series keeps is also written to the book
//! under the session date and replayed into the series at startup. The
//! checkpoints stay display evidence: cash and equity are recorded marks, not
//! an authority to trade.
use super::super::*;
use crate::runtime::web::{EquityCheckpoint, EquitySeries};
use chrono::NaiveDate;

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS equity_point(at INTEGER NOT NULL,session TEXT NOT NULL,cash TEXT NOT NULL,equity TEXT NOT NULL,stale_marks INTEGER,PRIMARY KEY(session,at));";

/// Create the checkpoint table, and add the valuation column to a book written
/// before checkpoints recorded whether their marks were fresh.
fn schema(db: &Connection) -> Result<()> {
    let failed = || "equity_checkpoint_write_failed";
    db.execute_batch(SCHEMA).map_err(|_| failed())?;
    let mut statement = db
        .prepare("SELECT name FROM pragma_table_info('equity_point')")
        .map_err(|_| failed())?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(0))
        .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(|_| failed())?;
    if columns.iter().any(|name| name == "stale_marks") {
        return Ok(());
    }
    db.execute(
        "ALTER TABLE equity_point ADD COLUMN stale_marks INTEGER",
        [],
    )
    .map(|_| ())
    .map_err(|_| -> Box<dyn std::error::Error> { "equity_checkpoint_schema_failed".into() })
}

/// Record one checkpoint on the series and, when the tail changed, in the book.
pub(super) fn sample(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
    checkpoint: EquityCheckpoint<'_>,
) -> Result<bool> {
    if !series.observe(checkpoint) {
        return Ok(false);
    }
    schema(db)?;
    db.execute(
        "INSERT OR REPLACE INTO equity_point(at,session,cash,equity,stale_marks) VALUES(?,?,?,?,?)",
        rusqlite::params![
            checkpoint.at,
            session.to_string(),
            checkpoint.cash,
            checkpoint.equity,
            checkpoint
                .stale_marks
                .map(|count| i64::try_from(count).unwrap_or(i64::MAX))
        ],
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
    schema(db)?;
    let mut statement = db.prepare(
        "SELECT at,cash,equity,stale_marks FROM equity_point WHERE session=? ORDER BY at",
    )?;
    let mut rows = statement.query(rusqlite::params![session.to_string()])?;
    while let Some(row) = rows.next()? {
        let cash = row.get::<_, String>(1)?;
        let equity = row.get::<_, String>(2)?;
        series.observe(EquityCheckpoint {
            at: row.get(0)?,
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
