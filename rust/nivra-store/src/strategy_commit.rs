use nivra_core::decision::StrategyCommitId;
use rusqlite::{Transaction, params};

const CREATE_TABLE: &str = "CREATE TABLE IF NOT EXISTS strategy_commit(
    run TEXT NOT NULL, observation_sha256 TEXT NOT NULL,
    PRIMARY KEY(run, observation_sha256)
) WITHOUT ROWID";
const CLAIM_SQL: &str = "INSERT INTO strategy_commit VALUES(?, ?) ON CONFLICT DO NOTHING";

fn is_missing_table(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(_, Some(msg)) if msg.contains("no such table"))
}

/// Reserve the call in the same transaction as its fills, refusals and book.
/// A rollback releases the reservation with the rest of the transition.
pub fn claim(tx: &Transaction<'_>, id: &StrategyCommitId) -> rusqlite::Result<bool> {
    let inserted = match tx.prepare(CLAIM_SQL) {
        Ok(mut stmt) => stmt.execute(params![id.run, id.observation_sha256])?,
        Err(ref error) if is_missing_table(error) => {
            tx.execute_batch(CREATE_TABLE)?;
            let mut stmt = tx.prepare(CLAIM_SQL)?;
            stmt.execute(params![id.run, id.observation_sha256])?
        }
        Err(error) => return Err(error),
    };
    Ok(inserted == 1)
}
