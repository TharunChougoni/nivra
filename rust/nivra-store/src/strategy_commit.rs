use nivra_core::decision::StrategyCommitId;
use rusqlite::{Transaction, params};

/// Reserve the call in the same transaction as its fills, refusals and book.
/// A rollback releases the reservation with the rest of the transition.
pub fn claim(tx: &Transaction<'_>, id: &StrategyCommitId) -> rusqlite::Result<bool> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS strategy_commit(
            run TEXT NOT NULL, observation_sha256 TEXT NOT NULL,
            PRIMARY KEY(run, observation_sha256)
        ) WITHOUT ROWID",
    )?;
    Ok(tx.execute(
        "INSERT INTO strategy_commit VALUES(?, ?) ON CONFLICT DO NOTHING",
        params![id.run, id.observation_sha256],
    )? == 1)
}
