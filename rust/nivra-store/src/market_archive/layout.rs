//! Physical layout of the archive hypertables: chunk width and compression.
//!
//! Every width and compression setting below is chosen from measured row
//! sizes on a synthetic cash universe, recorded in
//! [market data](../../docs/MARKET_DATA.md#archive-layout). A cash session
//! runs 03:45–10:00 UTC, so one UTC day per chunk puts a session in a single
//! chunk: a session replay prunes to one chunk and never touches a second.
//! Option evidence is one large JSON object per poll, so it is segmented by
//! session and kind and read by time without decompressing another session.
//!
//! `apply` runs on every `archive init`, so an upgraded archive reads the
//! same layout as a fresh one. `status` reports the difference an operator
//! would apply.

use super::{ArchiveClient, Result};
use postgres::Transaction;
use serde::Serialize;

pub const DAY_MS: i64 = 86_400_000;

pub struct LayoutTable {
    pub table: &'static str,
    pub chunk_ms: i64,
    /// A chunk is compressed once it is closed and this old.
    pub compress_after_ms: i64,
    pub segmentby: &'static str,
    pub orderby: &'static str,
}

/// One entry per archive hypertable, in apply order.
pub const LAYOUT: [LayoutTable; 4] = [
    LayoutTable {
        table: "quote_obs",
        chunk_ms: DAY_MS,
        compress_after_ms: DAY_MS,
        segmentby: "instrument_id",
        orderby: "receipt_ms DESC, receipt_id",
    },
    LayoutTable {
        table: "feed_obs",
        chunk_ms: DAY_MS,
        compress_after_ms: DAY_MS,
        segmentby: "instrument_id",
        orderby: "receipt_ms DESC, receipt_id",
    },
    LayoutTable {
        table: "minute_bars",
        chunk_ms: DAY_MS,
        compress_after_ms: DAY_MS,
        segmentby: "instrument_id",
        orderby: "bar_ms DESC",
    },
    LayoutTable {
        table: "option_evidence",
        chunk_ms: DAY_MS,
        compress_after_ms: DAY_MS,
        segmentby: "session,kind",
        orderby: "at_ms",
    },
];

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct LayoutStatus {
    pub table: &'static str,
    pub chunk_interval_ms: i64,
    pub chunk_interval_target_ms: i64,
    pub compression: bool,
    pub compress_after_ms: Option<i64>,
    pub compress_after_target_ms: i64,
    /// `apply_layout` or `none`.
    pub action: &'static str,
}

impl LayoutStatus {
    fn matches(&self) -> bool {
        self.chunk_interval_ms == self.chunk_interval_target_ms
            && self.compression
            && self.compress_after_ms == Some(self.compress_after_target_ms)
    }
}

/// Set the measured layout. Safe to repeat: the option-evidence conversion is
/// a no-op once the table is a hypertable, and a policy that already carries
/// the target interval is left alone.
pub fn apply(tx: &mut Transaction<'_>) -> Result<()> {
    // Option evidence joins the hypertables once. `id` keeps its identity but
    // loses the unique constraint, which TimescaleDB cannot carry on a
    // hypertable unless it includes the time column.
    tx.batch_execute(
        "ALTER TABLE option_evidence DROP CONSTRAINT IF EXISTS option_evidence_id_key;
         SELECT create_hypertable('option_evidence', by_range('at_ms', 86400000::bigint),
                                  migrate_data => true, if_not_exists => true);
         SELECT set_integer_now_func('option_evidence', 'market_archive_now_ms',
                                   replace_if_exists => true)",
    )?;
    for table in &LAYOUT {
        tx.batch_execute(&format!(
            "SELECT set_chunk_time_interval('{}', {}::bigint);
             ALTER TABLE {} SET (
                 timescaledb.compress,
                 timescaledb.compress_segmentby = '{}',
                 timescaledb.compress_orderby = '{}')",
            table.table, table.chunk_ms, table.table, table.segmentby, table.orderby
        ))?;
        tx.batch_execute(&policy_sql(table))?;
    }
    Ok(())
}

fn policy_sql(table: &LayoutTable) -> String {
    format!(
        "DO $policy$
         DECLARE job record;
         BEGIN
             SELECT job_id, config INTO job
               FROM timescaledb_information.jobs
              WHERE proc_name = 'policy_compression'
                AND hypertable_schema = current_schema()
                AND hypertable_name = '{table}'
              LIMIT 1;
             IF NOT FOUND THEN
                 PERFORM add_compression_policy('{table}'::regclass, {after}::bigint);
             ELSIF (job.config->>'compress_after')::bigint <> {after} THEN
                 PERFORM remove_compression_policy('{table}'::regclass);
                 PERFORM add_compression_policy('{table}'::regclass, {after}::bigint);
             END IF;
         END
         $policy$",
        table = table.table,
        after = table.compress_after_ms
    )
}

/// Read the layout a running archive carries. A table that is not yet a
/// hypertable reports a zero interval, so an upgrade shows as an action.
pub fn status(db: &mut ArchiveClient) -> Result<Vec<LayoutStatus>> {
    let rows = db.query(
        "SELECT h.hypertable_name, coalesce(d.integer_interval, 0), h.compression_enabled,
                (SELECT (j.config->>'compress_after')::bigint
                   FROM timescaledb_information.jobs j
                  WHERE j.proc_name = 'policy_compression'
                    AND j.hypertable_schema = h.hypertable_schema
                    AND j.hypertable_name = h.hypertable_name
                  LIMIT 1)
           FROM timescaledb_information.hypertables h
           LEFT JOIN timescaledb_information.dimensions d
                  ON d.hypertable_schema = h.hypertable_schema
                 AND d.hypertable_name = h.hypertable_name
                 AND d.dimension_number = 1
          WHERE h.hypertable_schema = current_schema()",
        &[],
    )?;
    Ok(LAYOUT
        .iter()
        .map(|table| {
            let found = rows
                .iter()
                .find(|row| row.get::<_, String>(0) == table.table);
            let chunk_interval_ms = found.map_or(0, |row| row.get(1));
            let compression = found.is_some_and(|row| row.get(2));
            let compress_after_ms = found.and_then(|row| row.get(3));
            let mut status = LayoutStatus {
                table: table.table,
                chunk_interval_ms,
                chunk_interval_target_ms: table.chunk_ms,
                compression,
                compress_after_ms,
                compress_after_target_ms: table.compress_after_ms,
                action: "none",
            };
            if !status.matches() {
                status.action = "apply_layout";
            }
            status
        })
        .collect())
}
