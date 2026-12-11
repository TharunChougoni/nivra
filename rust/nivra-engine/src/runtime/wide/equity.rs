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

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS equity_point(at INTEGER NOT NULL,session TEXT NOT NULL,cash TEXT NOT NULL,equity TEXT NOT NULL,stale_marks INTEGER,PRIMARY KEY(session,at));";

/// Open the session's checkpoint store, creating it on first use. A lost
/// last checkpoint costs the curve one point, so commits do not wait for the
/// disk.
pub(crate) fn open(directory: &std::path::Path) -> Result<Connection> {
    let db = Connection::open(directory.join("equity.sqlite"))
        .map_err(|_| "equity_checkpoint_open_failed")?;
    db.busy_timeout(Duration::from_secs(1))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.execute_batch(SCHEMA)
        .map_err(|_| "equity_checkpoint_open_failed")?;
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
pub(crate) fn restore(
    db: &Connection,
    session: NaiveDate,
    series: &mut EquitySeries,
) -> Result<()> {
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
