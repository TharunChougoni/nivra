use super::*;
use rusqlite::OpenFlags;
use std::path::Path;

fn exists(db: &Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
        [name],
        |r| r.get(0),
    )?)
}

/// For an installed database, take a consistent SQLite snapshot (including
/// committed WAL pages). Never replace an operator's previous backup.
pub fn migrate_file(path: &Path) -> Result<()> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    if exists(&db, "arena")? {
        return Ok(());
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(".pre-v3-migrate");
    let backup = Path::new(&name);
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(backup)?;
    db.execute(
        "VACUUM INTO ?1",
        [backup
            .to_str()
            .ok_or(Error("research_store_path_invalid"))?],
    )?;
    migrate_v2_to_v3(&mut db)
}

/// Protocol version is independent of the legacy store's PRAGMA user_version.
/// The arena table and all imported history commit in one transaction.
pub fn migrate_v2_to_v3(db: &mut Connection) -> Result<()> {
    db.pragma_update(None, "foreign_keys", true)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if exists(&tx, "arena")? {
        return Ok(());
    }
    tx.execute_batch(include_str!("schema.sql"))?;
    let swing: i64 = if exists(&tx, "experiment")? {
        tx.query_row("SELECT count(*) FROM experiment", [], |r| r.get(0))?
    } else {
        0
    };
    let (minute, options): (i64, i64) = if exists(&tx, "research_funnel")? {
        let sql =
            "SELECT coalesce(sum(minute_backtests), 0), coalesce(sum(option_backtests), 0) FROM
             research_funnel";
        tx.query_row(sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?
    } else {
        (0, 0)
    };
    for arena in ArenaId::ALL {
        let trials = match arena {
            ArenaId::CashSwing => swing,
            ArenaId::CashIntraday => minute,
            _ => options,
        };
        // No legacy return clusters. Charge each trial as independent.
        let sql =
            "INSERT INTO arena(id, abi, engine, lifetime_trials, prior_effective_trials) VALUES(?1,
             ?2, ?3, ?4, ?4)";
        tx.execute(
            sql,
            params![arena.as_str(), arena.abi(), arena.engine(), trials],
        )?;
    }
    if exists(&tx, "campaign")? {
        for (from, to) in [
            ("development_from", "development_to"),
            ("validation_from", "validation_to"),
            ("holdout_from", "holdout_to"),
        ] {
            tx.execute(&format!("INSERT INTO data_exposure SELECT 'cash_swing', 'daily_bars', {from}, {to}, 'explore',
             min(created_at_ms) FROM campaign WHERE {from} IS NOT NULL AND {to} IS NOT NULL GROUP BY
             {from}, {to} ON CONFLICT DO NOTHING"),[])?;
        }
    }
    // The funnel did not record per-slot dates. Treat the entire known
    // coverage as seen, including historical reruns.
    for arena in ArenaId::ALL {
        let coverage = match arena {
            ArenaId::CashSwing if swing > 0 => Some(("daily_bars", "2016-01-01")),
            ArenaId::CashIntraday if minute > 0 => Some(("minute_bars", "2016-01-01")),
            _ if arena.slot().is_some() && options > 0 => Some(("option_bars", "2017-01-01")),
            _ => None,
        };
        if let Some((dataset, from)) = coverage {
            let sql = "INSERT INTO data_exposure VALUES(?1, ?2, ?3, '2026-12-31', 'explore', 0) ON CONFLICT DO
             NOTHING";
            tx.execute(sql, params![arena.as_str(), dataset, from])?;
        }
    }
    tx.commit()?;
    Ok(())
}
