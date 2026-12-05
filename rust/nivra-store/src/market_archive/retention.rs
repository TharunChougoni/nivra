//! Retention: a configured window per table, applied by an operator-run
//! maintenance pass. Nothing is deleted unless the caller asks for it, and no
//! pass ever reaches into the current or previous session.
//!
//! Two shapes of evidence are pruned differently. A time hypertable loses
//! whole chunks, which is what a compressed archive can actually release and
//! what keeps a replay reading one chunk per session. The small tables keyed
//! by IST day lose rows in batches. Receipt bodies are released only when
//! nothing can reference them any more: quote and pushed-feed receipts are
//! older than every remaining quote chunk, and no imported book quote names
//! them.

use super::{
    ArchiveClient, Result,
    backup::{self, BackupVerification},
    layout::{DAY_MS, LayoutStatus},
};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

/// Receipt bodies one delete statement may release.
const RECEIPT_BATCH: i64 = 2_000;
/// Delete statements one pass may spend on receipt bodies.
const RECEIPT_BATCHES: usize = 24;
/// Rows one delete statement may clear from a day-keyed table.
const ROW_BATCH: i64 = 50_000;
/// Delete statements one pass may spend per day-keyed table.
const ROW_BATCHES: usize = 24;

/// How long each table keeps its evidence. The defaults below are a starting
/// point, not a policy: how much history a research campaign needs is the
/// owner's call. Changing one only changes what a later `--apply` releases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionWindows {
    pub quote_obs_days: i64,
    pub feed_obs_days: i64,
    pub minute_bars_days: i64,
    pub option_evidence_days: i64,
    pub coverage_days: i64,
    pub session_universes_days: i64,
    pub receipt_days: i64,
}

impl Default for RetentionWindows {
    fn default() -> Self {
        Self {
            // A quarter keeps every receipt a typical research campaign replays.
            quote_obs_days: 90,
            feed_obs_days: 90,
            // Candle evidence backs the feature store; keep two years.
            minute_bars_days: 730,
            // Option evidence is large, and research reads one sealed cohort.
            option_evidence_days: 180,
            // Coverage is small and history backfill reads a year.
            coverage_days: 400,
            session_universes_days: 730,
            receipt_days: 90,
        }
    }
}

impl RetentionWindows {
    pub fn validate(&self) -> Result<()> {
        let windows = [
            self.quote_obs_days,
            self.feed_obs_days,
            self.minute_bars_days,
            self.option_evidence_days,
            self.coverage_days,
            self.session_universes_days,
            self.receipt_days,
        ];
        if windows.iter().any(|days| !(1..=36_500).contains(days)) {
            return Err("archive_retention_window_invalid".into());
        }
        Ok(())
    }
}

/// One maintenance pass. `floor_ms` is the start of the previous session, and
/// every cutoff is clamped to it, so the current and previous session always
/// survive whatever windows the owner configures.
pub struct Request<'a> {
    pub windows: &'a RetentionWindows,
    pub now_ms: i64,
    pub floor_ms: i64,
    pub floor_session: NaiveDate,
    pub apply: bool,
    /// When set, verify this quote backup directory and confirm every recorded
    /// quote session scheduled for removal is covered before deleting anything.
    pub require_verified_backup: Option<&'a Path>,
}

#[derive(Debug, Serialize)]
pub struct MaintenanceReport {
    pub dry_run: bool,
    pub floor_ms: i64,
    pub floor_session: String,
    pub layout: Vec<LayoutStatus>,
    pub tables: Vec<TableRetention>,
    pub freed_bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_backup: Option<BackupVerification>,
}

#[derive(Debug, Serialize)]
pub struct TableRetention {
    pub table: &'static str,
    pub window_days: i64,
    /// Rows older than this instant are released, by chunk or by row.
    pub cutoff_ms: i64,
    /// The IST session date of `cutoff_ms`; day-keyed tables keep this day.
    pub cutoff_session: String,
    /// `drop_chunks`, `delete_rows` or `none`.
    pub action: &'static str,
    /// What this pass planned (and, once applied, released).
    pub chunks: i64,
    pub chunk_bytes: i64,
    pub rows: i64,
    pub row_bytes: i64,
    /// Rows still eligible after the pass. Zero when it drained them, and
    /// equal to `rows` when the pass was a dry run.
    pub remaining_rows: i64,
}

impl TableRetention {
    pub fn bytes(&self) -> i64 {
        self.chunk_bytes + self.row_bytes
    }
}

pub fn maintenance(db: &mut ArchiveClient, request: &Request<'_>) -> Result<MaintenanceReport> {
    request.windows.validate()?;
    if request.floor_ms < 0 || request.floor_ms > request.now_ms {
        return Err("archive_retention_floor_invalid".into());
    }
    super::require_current_version(db)?;
    let quote_cutoff = cutoff(request, request.windows.quote_obs_days)?;
    let feed_cutoff = cutoff(request, request.windows.feed_obs_days)?;
    let minute_cutoff = cutoff(request, request.windows.minute_bars_days)?;
    let option_cutoff = cutoff(request, request.windows.option_evidence_days)?;
    let receipt_cutoff = cutoff(request, request.windows.receipt_days)?;

    let verified_backup = if let Some(backup_dir) = request.require_verified_backup {
        let doomed =
            doomed_quote_sessions(db, quote_cutoff, feed_cutoff, option_cutoff, receipt_cutoff)?;
        Some(backup::require_sessions_backed_up(backup_dir, &doomed)?)
    } else {
        None
    };

    let mut layout = super::layout::status(db)?;
    if request.apply && layout.iter().any(|table| table.action != "none") {
        let mut tx = db.transaction()?;
        tx.batch_execute("SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = 0")?;
        super::layout::apply(&mut tx)?;
        tx.commit()?;
        layout = super::layout::status(db)?;
    }

    let mut tables = Vec::with_capacity(7);
    for (table, days, table_cutoff) in [
        ("quote_obs", request.windows.quote_obs_days, quote_cutoff),
        ("feed_obs", request.windows.feed_obs_days, feed_cutoff),
        (
            "minute_bars",
            request.windows.minute_bars_days,
            minute_cutoff,
        ),
        (
            "option_evidence",
            request.windows.option_evidence_days,
            option_cutoff,
        ),
    ] {
        tables.push(chunk_retention(db, table, days, table_cutoff, request)?);
    }
    for (table, days, column, size) in [
        (
            "coverage",
            request.windows.coverage_days,
            "day",
            "pg_column_size(c)",
        ),
        (
            "session_universes",
            request.windows.session_universes_days,
            "session",
            "pg_column_size(c) + octet_length(c.instruments::text)",
        ),
    ] {
        tables.push(row_retention(
            db,
            table,
            column,
            size,
            days,
            cutoff(request, days)?,
            request,
        )?);
    }
    tables.push(receipt_retention(
        db,
        request.windows.receipt_days,
        receipt_cutoff,
        request,
    )?);

    let freed_bytes = tables.iter().map(TableRetention::bytes).sum();
    Ok(MaintenanceReport {
        dry_run: !request.apply,
        floor_ms: request.floor_ms,
        floor_session: request.floor_session.to_string(),
        layout,
        tables,
        freed_bytes,
        verified_backup,
    })
}

/// Every IST session date whose recorded quote observations or receipts would
/// be dropped by this maintenance pass.
fn doomed_quote_sessions(
    db: &mut ArchiveClient,
    quote_cutoff: i64,
    feed_cutoff: i64,
    option_cutoff: i64,
    receipt_cutoff: i64,
) -> Result<Vec<NaiveDate>> {
    let mut sessions = BTreeSet::new();
    for (table, table_cutoff) in [("quote_obs", quote_cutoff), ("feed_obs", feed_cutoff)] {
        let doomed_end: Option<i64> = db
            .query_one(
                &format!(
                    "SELECT max(range_end_integer) FROM timescaledb_information.chunks
                      WHERE hypertable_schema = current_schema()
                        AND hypertable_name = '{table}'
                        AND range_end_integer <= $1"
                ),
                &[&table_cutoff],
            )?
            .get(0);
        if let Some(end_ms) = doomed_end {
            let rows = db.query(
                &format!(
                    "SELECT DISTINCT (to_timestamp(receipt_ms / 1000.0) AT TIME ZONE 'Asia/Kolkata')::date
                       FROM {table}
                      WHERE receipt_ms < $1"
                ),
                &[&end_ms],
            )?;
            for row in rows {
                sessions.insert(row.get::<_, NaiveDate>(0));
            }
        }
    }

    let option_doomed_end: Option<i64> = db
        .query_one(
            "SELECT max(range_end_integer) FROM timescaledb_information.chunks
              WHERE hypertable_schema = current_schema()
                AND hypertable_name = 'option_evidence'
                AND range_end_integer <= $1",
            &[&option_cutoff],
        )?
        .get(0);
    if let Some(end_ms) = option_doomed_end {
        let rows = db.query(
            "SELECT DISTINCT session FROM option_evidence WHERE at_ms < $1",
            &[&end_ms],
        )?;
        for row in rows {
            sessions.insert(row.get::<_, NaiveDate>(0));
        }
    }

    // Surviving quote/feed chunks bound which receipts `receipt_retention` may
    // delete after `drop_chunks` finishes.
    let surviving_start: Option<i64> = db
        .query_one(
            "SELECT min(range_start_integer) FROM timescaledb_information.chunks
              WHERE hypertable_schema = current_schema()
                AND ((hypertable_name = 'quote_obs' AND range_end_integer > $1)
                  OR (hypertable_name = 'feed_obs' AND range_end_integer > $2))",
            &[&quote_cutoff, &feed_cutoff],
        )?
        .get(0);
    let effective_receipt_cutoff =
        surviving_start.map_or(receipt_cutoff, |start| receipt_cutoff.min(start));
    let rows = db.query(
        "SELECT DISTINCT (to_timestamp(r.received_ms / 1000.0) AT TIME ZONE 'Asia/Kolkata')::date
           FROM receipts r
          WHERE r.kind IN (1, 4)
            AND r.received_ms < $1
            AND NOT EXISTS (SELECT 1 FROM book_quote_imports i WHERE i.receipt_id = r.id)",
        &[&effective_receipt_cutoff],
    )?;
    for row in rows {
        sessions.insert(row.get::<_, NaiveDate>(0));
    }

    Ok(sessions.into_iter().collect())
}

/// A configured window, clamped so it can never reach the previous session.
/// Both are upper bounds on the cutoff, so the earlier of them wins: a long
/// window deletes less, a short one stops at the session floor.
fn cutoff(request: &Request<'_>, days: i64) -> Result<i64> {
    let window = request
        .now_ms
        .checked_sub(
            days.checked_mul(DAY_MS)
                .ok_or("archive_retention_window_invalid")?,
        )
        .ok_or("archive_retention_window_invalid")?;
    Ok(window.min(request.floor_ms))
}

fn chunk_retention(
    db: &mut ArchiveClient,
    table: &'static str,
    days: i64,
    cutoff_ms: i64,
    request: &Request<'_>,
) -> Result<TableRetention> {
    let row = db.query_one(
        &format!(
            "SELECT count(*), coalesce(sum(s.total_bytes), 0)::bigint
               FROM chunks_detailed_size('{table}'::regclass) s
               JOIN timescaledb_information.chunks c
                 ON c.chunk_schema = s.chunk_schema AND c.chunk_name = s.chunk_name
              WHERE c.range_end_integer <= $1"
        ),
        &[&cutoff_ms],
    )?;
    let (chunks, chunk_bytes): (i64, i64) = (row.get(0), row.get(1));
    if request.apply && chunks > 0 {
        let mut tx = db.transaction()?;
        tx.batch_execute("SET LOCAL statement_timeout = 0; SET LOCAL lock_timeout = 0")?;
        // A chunk that ends before the cutoff only holds rows older than it,
        // so this can never reach the current or previous session.
        tx.query(
            &format!("SELECT drop_chunks('{table}'::regclass, older_than => $1::bigint)"),
            &[&cutoff_ms],
        )?;
        tx.commit()?;
    }
    Ok(TableRetention {
        table,
        window_days: days,
        cutoff_ms,
        cutoff_session: cutoff_session(cutoff_ms)?.to_string(),
        action: if chunks == 0 { "none" } else { "drop_chunks" },
        chunks,
        chunk_bytes,
        rows: 0,
        row_bytes: 0,
        remaining_rows: 0,
    })
}

fn row_retention(
    db: &mut ArchiveClient,
    table: &'static str,
    column: &str,
    size: &str,
    days: i64,
    cutoff_ms: i64,
    request: &Request<'_>,
) -> Result<TableRetention> {
    let day = cutoff_session(cutoff_ms)?;
    let row = db.query_one(
        &format!(
            "SELECT count(*), coalesce(sum({size}), 0)::bigint FROM {table} c WHERE c.{column} < $1"
        ),
        &[&day],
    )?;
    let (planned_rows, planned_bytes): (i64, i64) = (row.get(0), row.get(1));
    let mut remaining = planned_rows;
    if request.apply {
        for _ in 0..ROW_BATCHES {
            let mut tx = db.transaction()?;
            tx.batch_execute(
                "SET LOCAL statement_timeout = 0;
                 SET LOCAL nivra.archive_retention = 'on'",
            )?;
            let deleted = tx.execute(
                &format!(
                    "WITH doomed AS (SELECT ctid FROM {table} c WHERE c.{column} < $1 LIMIT $2)
                     DELETE FROM {table} c USING doomed WHERE c.ctid = doomed.ctid"
                ),
                &[&day, &ROW_BATCH],
            )?;
            tx.commit()?;
            remaining = remaining.saturating_sub(i64::try_from(deleted)?);
            if deleted == 0 {
                break;
            }
        }
    }
    Ok(TableRetention {
        table,
        window_days: days,
        cutoff_ms,
        cutoff_session: day.to_string(),
        action: if planned_rows == 0 {
            "none"
        } else {
            "delete_rows"
        },
        chunks: 0,
        chunk_bytes: 0,
        rows: planned_rows,
        row_bytes: planned_bytes,
        remaining_rows: remaining,
    })
}

fn receipt_retention(
    db: &mut ArchiveClient,
    days: i64,
    cutoff_ms: i64,
    request: &Request<'_>,
) -> Result<TableRetention> {
    // Every remaining quote or pushed-feed row belongs to a chunk that starts
    // at or after this instant, so a receipt older than it has no reference
    // left in either stream.
    let quote_start: Option<i64> = db
        .query_one(
            "SELECT min(range_start_integer) FROM timescaledb_information.chunks
              WHERE hypertable_schema = current_schema()
                AND hypertable_name IN ('quote_obs', 'feed_obs')",
            &[],
        )?
        .get(0);
    let cutoff_ms = quote_start.map_or(cutoff_ms, |start| cutoff_ms.min(start));
    let eligible = "r.kind IN (1, 4) AND r.received_ms < $1
                    AND NOT EXISTS (SELECT 1 FROM book_quote_imports i WHERE i.receipt_id = r.id)";
    let row = db.query_one(
        &format!(
            "SELECT count(*), coalesce(sum(pg_column_size(r) + octet_length(r.body)), 0)::bigint
               FROM receipts r WHERE {eligible}"
        ),
        &[&cutoff_ms],
    )?;
    let (planned_rows, planned_bytes): (i64, i64) = (row.get(0), row.get(1));
    let mut remaining = planned_rows;
    if request.apply {
        for _ in 0..RECEIPT_BATCHES {
            let mut tx = db.transaction()?;
            tx.batch_execute(
                "SET LOCAL statement_timeout = 0;
                 SET LOCAL nivra.archive_retention = 'on'",
            )?;
            let deleted = tx.execute(
                &format!(
                    "WITH doomed AS (SELECT r.id FROM receipts r WHERE {eligible}
                                     ORDER BY r.received_ms, r.id LIMIT $2)
                     DELETE FROM receipts d USING doomed WHERE d.id = doomed.id"
                ),
                &[&cutoff_ms, &RECEIPT_BATCH],
            )?;
            tx.commit()?;
            remaining = remaining.saturating_sub(i64::try_from(deleted)?);
            if deleted == 0 {
                break;
            }
        }
    }
    Ok(TableRetention {
        table: "receipts",
        window_days: days,
        cutoff_ms,
        cutoff_session: cutoff_session(cutoff_ms)?.to_string(),
        action: if planned_rows == 0 {
            "none"
        } else {
            "delete_rows"
        },
        chunks: 0,
        chunk_bytes: 0,
        rows: planned_rows,
        row_bytes: planned_bytes,
        remaining_rows: remaining,
    })
}

fn cutoff_session(ms: i64) -> Result<NaiveDate> {
    nivra_core::time::ist_date_opt(ms).ok_or_else(|| "archive_retention_cutoff_invalid".into())
}
