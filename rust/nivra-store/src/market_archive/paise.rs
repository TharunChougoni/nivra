//! Schema 7: the session VWAP is archive paise, not a `double precision`.
//!
//! Every other price in `quote_obs` and `feed_obs` is whole paise, so the
//! provider average price was the one column a replay had to re-round from
//! binary noise. The conversion reads the printed decimal of what is stored
//! (`session_vwap::numeric`, so no second binary multiplication), multiplies
//! by 100 and rounds half up, the same rule `archive write` applies to a
//! fresh receipt.
//!
//! Both tables are compressed hypertables. TimescaleDB cannot change the type
//! of a column inside a compressed chunk, so each compressed chunk is
//! decompressed first and compressed back after the table is rewritten. The
//! `init` transaction owns the whole pass: an interrupted run rolls back and
//! leaves the archive on its previous version, and a repeated run finds the
//! column already `bigint` and changes nothing.

use super::Result;
use postgres::Transaction;

/// The one column the pass exists for, and the two tables that carry it.
const TABLES: [&str; 2] = ["quote_obs", "feed_obs"];

pub fn apply(tx: &mut Transaction<'_>) -> Result<()> {
    // A table rewrite is not a 3-second statement, and it is not a read.
    tx.batch_execute("SET LOCAL statement_timeout = 0")?;
    for table in TABLES {
        tx.batch_execute(&migration_sql(table))?;
    }
    Ok(())
}

/// True when this table's `session_vwap` is still the schema-6
/// `double precision`.
fn migration_sql(table: &str) -> String {
    format!(
        "DO $paise$
         DECLARE
             chunk text;
             decompressed text[] := '{{}}';
         BEGIN
             IF NOT EXISTS (
                 SELECT 1 FROM pg_attribute
                  WHERE attrelid = '{table}'::regclass
                    AND attname = 'session_vwap'
                    AND atttypid = 'double precision'::regtype
             ) THEN
                 RETURN;
             END IF;
             FOR chunk IN
                 SELECT format('%I.%I', chunk_schema, chunk_name)
                   FROM timescaledb_information.chunks
                  WHERE hypertable_name = '{table}' AND is_compressed
             LOOP
                 PERFORM decompress_chunk(chunk::regclass, true);
                 decompressed := decompressed || chunk;
             END LOOP;
             ALTER TABLE {table}
                 ALTER COLUMN session_vwap TYPE bigint
                 USING round(session_vwap::numeric * 100)::bigint;
             ALTER TABLE {table}
                 DROP CONSTRAINT IF EXISTS {table}_session_vwap_check,
                 ADD CONSTRAINT {table}_session_vwap_check
                 CHECK (session_vwap IS NULL OR session_vwap >= 0);
             FOREACH chunk IN ARRAY decompressed LOOP
                 PERFORM compress_chunk(chunk::regclass, true);
             END LOOP;
         END
         $paise$"
    )
}
