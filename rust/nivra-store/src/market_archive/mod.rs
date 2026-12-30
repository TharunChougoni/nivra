//! TimescaleDB archive for original market receipts and normalized observations.

mod backtest;
mod backup;
mod corporate;
mod history;
pub mod intraday;
mod layout;
mod paise;
pub use backtest::{
    ArchiveBarWatermark, Bar, BarCoverage, BarSnapshot, BarSnapshotBuilder, BarUnit, BarWindow,
    ZERO_PRICE_BAR, bar_snapshot, bar_snapshot_with_prefix, bar_watermark, minute_daily_turnover,
    read_bar_batches, read_source_batches,
};
pub use backup::{
    BACKUP_MANIFEST_VERSION, BACKUP_TABLES, BackupFileEntry, BackupManifest, BackupReport,
    BackupVerification, SessionBackup, backup_quotes, require_sessions_backed_up, verify_backup,
};
pub use corporate::{
    AppliedBasis, CorporateActionImport, CorporateActionRow, MAX_SOURCE_BYTES,
    RecordedCorporateAction, corporate_actions, import_corporate_actions,
};
pub mod options;
mod quote_replay;
mod reader;
pub mod research_history;
mod retention;
mod scale;
mod spreads;
mod universes;
mod writer;

pub use history::{
    AdjustedDailyBars, AdjustedMinuteBars, ArchiveMinuteBar, CoverageWindow, CoveredDays, DailyBar,
    DailyCoverage, adjust_daily_bars, archive_daily_bars, archive_daily_bars_adjusted,
    archive_minute_bars, archive_minute_bars_adjusted, covered_days, daily_bars,
    daily_bars_adjusted, daily_coverage, daily_instrument_keys, daily_source_sha256, equity_keys,
    last_daily_bar_day, last_minute_bar_day, latest_daily_bars, lock_history_download,
    minute_source_sha256, top_liquid_keys,
};
pub use layout::LayoutStatus;
pub use postgres::Client as ArchiveClient;
pub use quote_replay::{
    QuoteBackfill, QuoteReplayCoverage, QuoteReplayRows, ReplayQuote, ReplayQuoteFields,
    backfill_quotes, quote_obs_sessions_in, quote_replay_coverage,
};
pub use reader::{
    MAX_QUOTE_BODY_BYTES, QuoteBodies, quote_receipt_bodies, quote_receipt_ids, quote_reference,
    quote_watermark,
};
pub use research_history::{
    HistoryIndexBar, HistoryOptionBar, HistoryOptionContract, OptionSessionData, OptionSessionRef,
    ReleaseInfo, ReleaseRef, daily_snapshot, option_session_data, read_daily_batches,
    release_max_date, resolve_daily_release, resolve_release, usable_option_sessions,
};
pub use retention::{
    MaintenanceReport, Request as MaintenanceRequest, RetentionWindows, TableRetention, maintenance,
};
pub use scale::{DailyScaleCheck, InstrumentScaleBreak, SCALE_CONFLICT, daily_scale_breaks};
pub use spreads::measure_spreads;
pub use universes::{
    MAX_SESSION_UNIVERSE_INSTRUMENTS, latest_session_universe, session_universe,
    write_session_universe,
};
pub use writer::{
    CandleBar, CandleBatch, CandleUnit, FailedAttempt, FeedBatch, FeedBidLevel, FeedObservation,
    FeedPurpose, QuoteBatch, QuoteObservation, QuotePurpose, Receipt, import_candles,
    import_quotes, import_unavailable, write_candles, write_failed_attempt, write_failed_range,
    write_feed_quotes, write_feed_quotes_batch, write_quotes,
};

pub use postgres::Client;
use postgres::{Config, NoTls, error::SqlState};
use serde::Serialize;
use std::time::Duration;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SCHEMA_VERSION: i32 = 7;

/// Advisory lock keys. Each guards one thing, so a long holder of one never
/// blocks another: schema init, a history download pass, quote id ordering.
const INIT_LOCK: i64 = 6_749_301_730_906_321_426;
pub(crate) const HISTORY_DOWNLOAD_LOCK: i64 = 6_749_301_730_906_321_427;
pub(crate) const QUOTE_ORDER_LOCK: i64 = 6_749_301_730_906_321_428;

fn connection_config(url: &str) -> Result<Config> {
    let invalid = "archive_url_invalid";
    if !url.starts_with("postgresql://") && !url.starts_with("postgres://") {
        return Err(invalid.into());
    }
    let config: Config = url.parse().map_err(|_| invalid)?;
    if config.get_password().is_some()
        || config.get_user().is_none_or(str::is_empty)
        || config.get_dbname().is_none_or(str::is_empty)
        || config.get_hosts().is_empty()
    {
        return Err(invalid.into());
    }
    Ok(config)
}

pub fn validate_url(url: &str) -> Result<()> {
    connection_config(url).map(|_| ())
}

pub fn connect(url: &str, password: &str) -> Result<Client> {
    if password.is_empty() {
        return Err("archive_password_empty".into());
    }
    connection_config(url)?
        .password(password)
        .connect_timeout(Duration::from_secs(3))
        .tcp_user_timeout(Duration::from_secs(5))
        .keepalives_idle(Duration::from_secs(5))
        .keepalives_interval(Duration::from_secs(2))
        .keepalives_retries(2)
        .options("-c statement_timeout=3000 -c lock_timeout=2000")
        .connect(NoTls)
        .map_err(|_| "archive_connection_failed".into())
}

/// A data or integrity error is permanent for this receipt.
pub fn invalid_quote_write(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<postgres::Error>()
        .and_then(postgres::Error::code)
        .is_some_and(|code| matches!(&code.code()[..2], "22" | "23"))
        || matches!(
            error.to_string().as_str(),
            "archive_receipt_conflict" | "archive_receipt_invalid"
        )
}

/// True when the error comes from a transport/socket failure rather than SQL.
pub fn is_connection_error(error: &(dyn std::error::Error + 'static)) -> bool {
    error
        .downcast_ref::<postgres::Error>()
        .is_some_and(|e| e.as_db_error().is_none())
}

pub fn init(db: &mut Client) -> Result<()> {
    let mut tx = db.transaction()?;
    // Serialize version checks and initial DDL across simultaneous commands.
    tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&INIT_LOCK])?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS schema_version (
            singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
            version integer NOT NULL
        )",
    )?;
    let version = tx.query_opt("SELECT version FROM schema_version WHERE singleton", &[])?;
    match version.as_ref().map(|row| row.get::<_, i32>(0)) {
        Some(SCHEMA_VERSION) => {}
        Some(version @ 1..=6) => {
            tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&QUOTE_ORDER_LOCK])?;
            if version <= 3 {
                if version == 1 {
                    tx.batch_execute(include_str!("options.sql"))?;
                }
                if version <= 2 {
                    tx.batch_execute(include_str!("universes.sql"))?;
                }
                // The replay fields arrive as schema 7 stores them: whole
                // paise, like every other price in the table.
                tx.batch_execute(
                    "ALTER TABLE quote_obs
                        ADD COLUMN session_vwap bigint
                            CONSTRAINT quote_obs_session_vwap_check CHECK (session_vwap IS NULL
                                                                          OR session_vwap >= 0),
                        ADD COLUMN total_buy_qty bigint,
                        ADD COLUMN total_sell_qty bigint;
                     DROP TRIGGER append_only ON quote_obs",
                )?;
                tx.batch_execute(include_str!("quote_replay.sql"))?;
                tx.execute(
                    "INSERT INTO quote_replay_backfill
                     SELECT range_start_integer, range_end_integer, watermark.id
                     FROM timescaledb_information.chunks,
                          (SELECT COALESCE(max(id), 0) AS id FROM receipts WHERE kind = 1) watermark
                     WHERE hypertable_schema = current_schema() AND hypertable_name = 'quote_obs'",
                    &[],
                )?;
            }
            if version <= 4 {
                // Pushed Full receipts join the quote receipt kinds.
                tx.batch_execute(
                    "ALTER TABLE receipts DROP CONSTRAINT receipts_kind_check;
                     ALTER TABLE receipts ADD CONSTRAINT receipts_kind_check
                         CHECK (kind IN (1, 2, 3, 4))",
                )?;
                tx.batch_execute(include_str!("feed.sql"))?;
                tx.batch_execute(include_str!("corporate.sql"))?;
            }
            // Schema 7 reads the session VWAP as paise. A table that already
            // carries whole paise is left as it is.
            paise::apply(&mut tx)?;
            tx.execute("UPDATE schema_version SET version = $1", &[&SCHEMA_VERSION])?;
        }
        Some(_) => return Err("archive_schema_version_unsupported".into()),
        None => {
            tx.batch_execute(include_str!("schema.sql"))?;
            tx.batch_execute(include_str!("options.sql"))?;
            tx.batch_execute(include_str!("universes.sql"))?;
            tx.batch_execute(include_str!("quote_replay.sql"))?;
            tx.batch_execute(include_str!("feed.sql"))?;
            tx.batch_execute(include_str!("corporate.sql"))?;
            tx.execute(
                "INSERT INTO schema_version (version) VALUES ($1)",
                &[&SCHEMA_VERSION],
            )?;
        }
    }
    // The measured layout and the retention guard are applied on every run, so
    // an archive restored from a dump or upgraded from an older schema reads
    // the same chunk width, compression and delete rule as a fresh one.
    layout::apply(&mut tx)?;
    tx.batch_execute(include_str!("retention.sql"))?;
    tx.commit()?;
    Ok(())
}

/// Refuse a maintenance path when the archive is not on the current schema.
pub(crate) fn require_current_version(db: &mut Client) -> Result<()> {
    match db.query_opt("SELECT version FROM schema_version WHERE singleton", &[]) {
        Ok(Some(row)) if row.get::<_, i32>(0) == SCHEMA_VERSION => Ok(()),
        Ok(_) => Err("archive_schema_version_unsupported".into()),
        Err(error) if error.code() == Some(&SqlState::UNDEFINED_TABLE) => {
            Err("archive_schema_missing".into())
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Check {
    pub schema_version: i32,
    pub instruments: i64,
    pub receipts: i64,
    pub quote_obs: i64,
    pub feed_obs: i64,
    pub daily_bars: i64,
    pub minute_bars: i64,
    pub coverage: i64,
    pub session_universes: i64,
    pub corporate_actions: i64,
}

pub fn check(db: &mut Client) -> Result<Check> {
    let mut tx = db.build_transaction().read_only(true).start()?;
    let version = tx.query_opt("SELECT version FROM schema_version WHERE singleton", &[]);
    let schema_version = match version {
        Ok(Some(row)) => row.get(0),
        Ok(None) => return Err("archive_schema_missing".into()),
        Err(e) if e.code() == Some(&SqlState::UNDEFINED_TABLE) => {
            return Err("archive_schema_missing".into());
        }
        Err(e) => return Err(e.into()),
    };
    if schema_version != SCHEMA_VERSION {
        return Err("archive_schema_version_unsupported".into());
    }
    let row = tx.query_one(
        "SELECT (SELECT count(*) FROM instruments), (SELECT count(*) FROM receipts),
                (SELECT count(*) FROM quote_obs), (SELECT count(*) FROM feed_obs),
                (SELECT count(*) FROM daily_bars), (SELECT count(*) FROM minute_bars),
                (SELECT count(*) FROM coverage), (SELECT count(*) FROM session_universes),
                (SELECT count(*) FROM corporate_actions)",
        &[],
    )?;
    tx.commit()?;
    Ok(Check {
        schema_version,
        instruments: row.get(0),
        receipts: row.get(1),
        quote_obs: row.get(2),
        feed_obs: row.get(3),
        daily_bars: row.get(4),
        minute_bars: row.get(5),
        coverage: row.get(6),
        session_universes: row.get(7),
        corporate_actions: row.get(8),
    })
}
