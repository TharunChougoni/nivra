use super::{ArchiveClient, Result, normalize};
use nivra_store::market_archive::{QuoteBodies, import_quotes, quote_reference};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use serde_json::{Value, json};
use std::path::Path;

/// Import exact quote receipts from a closed book. The archive commits each
/// receipt before its SQLite row can become a reference.
pub(in crate::runtime) fn import(
    db: &mut ArchiveClient,
    directory: &Path,
    rewrite: bool,
) -> Result<Value> {
    let path = directory.join("paper.sqlite");
    let snapshot = crate::runtime::open_book_immutable(&path)?;
    let mut book = if rewrite {
        drop(snapshot);
        let connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        connection.busy_timeout(std::time::Duration::ZERO)?;
        connection
    } else {
        snapshot
    };
    let tx = book.transaction_with_behavior(if rewrite {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    })?;
    let (binding, state): (String, String) =
        tx.query_row("SELECT binding, body FROM state WHERE id=1", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let portfolio: nivra_core::execution::Portfolio = serde_json::from_str(&state)?;
    if !portfolio.closed {
        return Err("archive_import_requires_closed_book".into());
    }
    let universe_path = directory.join("wide-universe.json");
    let universe_status = match std::fs::symlink_metadata(&universe_path) {
        Ok(_) => {
            let (_, inserted_universe) = super::universes::import_manifest(db, &universe_path)?;
            if inserted_universe {
                "inserted"
            } else {
                "verified"
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing",
        Err(_) => return Err("archive_session_universe_unreadable".into()),
    };
    let mut inserted = 0;
    let mut verified = 0;
    let mut compacted = 0;
    let mut updates = Vec::new();
    let mut gaps = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT id, at, receipt, body, event FROM ticks
             WHERE event IN ('wide_quotes','scanner_metadata','archive_quote_gap') ORDER BY id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let raw: String = row.get(3)?;
            let value: Value = serde_json::from_str(&raw)?;
            let event: String = row.get(4)?;
            if event == "archive_quote_gap" || value["kind"] == "compacted_quote_receipt" {
                compacted += 1;
                if rewrite && event != "archive_quote_gap" {
                    gaps.push((row.get::<_, i64>(0)?, json!({"sha256":value["sha256"]})));
                }
                continue;
            }
            let receipt = row
                .get::<_, Option<i64>>(2)?
                .ok_or("archive_receipt_time_invalid")?;
            let is_reference = value["kind"] == "market_archive_quote";
            let raw = if is_reference {
                QuoteBodies::read(db, &raw, Some(receipt))?
            } else {
                raw
            };
            let batch = normalize::capture_quotes(&raw)?;
            if batch.receipt.received_ms != receipt {
                return Err("archive_receipt_conflict".into());
            }
            let id: i64 = row.get(0)?;
            if import_quotes(db, &batch, &binding, id, row.get(1)?)? {
                inserted += 1;
            } else {
                verified += 1;
            }
            if rewrite && !is_reference {
                let purpose = value["purpose"]
                    .as_str()
                    .ok_or("archive_quote_purpose_invalid")?;
                updates.push((id, quote_reference(purpose, &raw)));
            }
        }
    }
    for (id, reference) in &updates {
        tx.execute(
            "UPDATE ticks SET body=?1 WHERE id=?2",
            params![reference, id],
        )?;
    }
    for (id, body) in &gaps {
        tx.execute(
            "UPDATE ticks SET event='archive_quote_gap', body=?1 WHERE id=?2",
            params![body.to_string(), id],
        )?;
    }
    tx.commit()?;
    if rewrite && !(updates.is_empty() && gaps.is_empty()) {
        book.execute_batch("VACUUM")?;
    }
    Ok(
        json!({"inserted": inserted, "verified": verified, "compacted": compacted,
              "rewritten": updates.len(), "universe": universe_status}),
    )
}
