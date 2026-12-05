use super::{Config, MarketArchiveSettings, Result, failure_code, millis, private};
use clap::{Args, Subcommand};
use nivra_store::market_archive::{self, ArchiveClient};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

mod book;
#[cfg(test)]
pub(super) use book::import as import_book;
pub(super) mod capture;
pub(super) mod corporate;
mod history;
#[cfg(test)]
pub(super) use history::{ImportSummary, import};
mod maintenance;
mod nse_actions;
pub(crate) mod option_backtest;

pub(super) mod normalize;
pub(super) mod options;
mod spreads;
#[cfg(test)]
mod tests;
mod universes;

#[derive(Args)]
pub(crate) struct Options {
    /// Paper configuration containing market_archive.
    #[arg(long)]
    config: PathBuf,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Create or upgrade the archive schema. Safe to repeat.
    Init(Options),
    /// Create or upgrade the read-only research history schema. Safe to repeat.
    InitResearchHistory(Options),
    /// Print the schema version and table counts.
    Check(Options),
    /// Fill the replay fields of archived quotes after a schema upgrade.
    BackfillQuotes {
        #[command(flatten)]
        options: Options,
        /// Chunks this run may finish before it reports the remainder.
        #[arg(long, default_value_t = 4)]
        max_chunks: usize,
    },
    /// Report the measured layout and a retention pass; delete only with --apply.
    Maintenance {
        #[command(flatten)]
        options: Options,
        /// Drop the planned chunks and rows.
        #[arg(long)]
        apply: bool,
        /// Report only. This is the default and the flag names it in a script.
        #[arg(long, conflicts_with = "apply")]
        dry_run: bool,
        /// Require a verified quote backup directory covering every recorded
        /// session whose chunks or receipts would be released.
        #[arg(long)]
        require_verified_backup: Option<PathBuf>,
    },
    /// Export recorded quote tables for completed sessions into a verified zstd
    /// bundle, or verify an existing backup directory against its manifest.
    BackupQuotes {
        /// Paper configuration containing market_archive (required for export).
        #[arg(long)]
        config: Option<PathBuf>,
        /// Destination directory for the compressed quote backup bundle.
        #[arg(long, conflicts_with = "verify")]
        out: Option<PathBuf>,
        /// Completed IST session date(s) (YYYY-MM-DD) to export. Omit to export
        /// all completed sessions not yet in the destination manifest.
        #[arg(long = "session", conflicts_with = "verify")]
        sessions: Vec<chrono::NaiveDate>,
        /// Verify an existing backup directory against its manifest.json hashes.
        #[arg(long, conflicts_with = "out")]
        verify: Option<PathBuf>,
    },
    /// Record dated corporate actions from a reviewed JSON file.
    ImportCorporateActions {
        #[command(flatten)]
        options: Options,
        file: PathBuf,
    },
    /// Record dated splits and bonuses from an NSE corporate-action CSV.
    ImportNseActions {
        #[command(flatten)]
        options: Options,
        file: PathBuf,
        /// NSE security list or bhavcopy CSV that maps each symbol and series
        /// to its ISIN, for an actions file without an ISIN column.
        #[arg(long)]
        securities: Option<PathBuf>,
        /// Print the converted rows without opening the archive.
        #[arg(long)]
        dry_run: bool,
    },
    /// Report daily bars whose price scale jumps with no recorded split or bonus.
    CheckScales(Options),
    /// Print dated Nifty option tape coverage.
    OptionCoverage {
        #[command(flatten)]
        options: Options,
        #[arg(long)]
        session: chrono::NaiveDate,
    },
    /// Audit pre-ranking eligibility and executable exit coverage across option expiries.
    OptionEligibility {
        #[command(flatten)]
        options: Options,
        #[arg(long = "session", required = true)]
        sessions: Vec<chrono::NaiveDate>,
    },
    /// Replay a pinned Nifty weekly option rule against the frozen gate and cash over full-session archive tapes.
    OptionReplay {
        #[command(flatten)]
        options: Options,
        #[arg(long = "session", required = true)]
        sessions: Vec<chrono::NaiveDate>,
        /// Optional frozen watermark per session as YYYY-MM-DD=ID.
        #[arg(long = "watermark")]
        watermarks: Vec<String>,
        /// Simulated decision latency in milliseconds for entry revalidation.
        #[arg(long, default_value_t = 0)]
        decision_latency_ms: i64,
        /// Maximum archived option evidence events per session.
        #[arg(
            long,
            default_value_t = nivra_store::market_archive::options::DEFAULT_MAX_TAPE_EVENTS
        )]
        max_events: usize,
        /// Maximum decoded option observations per session.
        #[arg(
            long,
            default_value_t = nivra_store::market_archive::options::DEFAULT_MAX_TAPE_OBSERVATIONS
        )]
        max_observations: usize,
    },
    /// Advance a virtual option shadow with one closed archive session.
    OptionShadow {
        #[command(flatten)]
        options: Options,
        /// Close date in IST.
        #[arg(long)]
        session: chrono::NaiveDate,
        /// Archive evidence ID for the close. Defaults to the visible session tail.
        #[arg(long)]
        watermark: Option<i64>,
        /// Checkpoint path. Reuse it for each later session.
        #[arg(long)]
        state: PathBuf,
    },
    /// Load legacy history receipts and HTTP 400 exclusions.
    ImportHistory {
        #[command(flatten)]
        options: Options,
        directory: PathBuf,
    },
    /// Write bounded daily datasets for the offline analysis runtime.
    ExportDailyHistory {
        #[command(flatten)]
        options: Options,
        directory: PathBuf,
        #[arg(long)]
        start: chrono::NaiveDate,
        #[arg(long)]
        end: chrono::NaiveDate,
    },
    /// Import receipts from a closed, checkpointed paper book.
    ImportBook {
        #[command(flatten)]
        options: Options,
        book_dir: PathBuf,
        /// Replace verified legacy quote bodies with archive references.
        #[arg(long)]
        rewrite: bool,
    },
    /// Backfill dated session universes from wide-universe.json manifests.
    ImportUniverses {
        #[command(flatten)]
        options: Options,
        /// Book directories, sessions roots, or wide-universe.json files.
        /// Defaults to the configured sessions_root and current session.
        paths: Vec<PathBuf>,
    },
    /// Measure recorded bid/ask spreads from quote_obs, feed_obs and option_evidence into a JSON model.
    MeasureSpreads {
        #[command(flatten)]
        options: Options,
        /// Optional first IST session to include, inclusive.
        #[arg(long)]
        from: Option<chrono::NaiveDate>,
        /// Optional last IST session to include, inclusive.
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// New output JSON file; an existing file is never replaced.
        #[arg(long)]
        output: PathBuf,
    },
}

/// The controller's systemd unit. A heavy archive job started inside its
/// cgroup competes for the controller's own memory and swap.
const CONTROLLER_UNIT: &str = "nivra-paper.service";

fn inside_unit(cgroup: &str, unit: &str) -> bool {
    let child = format!("{unit}/");
    cgroup.lines().any(|line| {
        line.rsplit(':').next().is_some_and(|path| {
            path.split('/')
                .any(|level| level == unit || level.starts_with(&child))
        })
    })
}

/// Refuse archive work that a controller cgroup would pay for. The archive
/// commands are bounded so an operator can run them in their own scope.
fn refuse_controller_cgroup() -> Result<()> {
    let cgroup =
        std::fs::read_to_string("/proc/self/cgroup").map_err(|_| "archive_cgroup_unreadable")?;
    if inside_unit(&cgroup, CONTROLLER_UNIT) {
        return Err("archive_inside_controller_cgroup".into());
    }
    Ok(())
}

fn read_config(path: &Path) -> Result<Config> {
    let config = crate::read_bounded(path, 32768).map_err(|_| "archive_config_unreadable")?;
    serde_json::from_slice(&config).map_err(|_| "archive_config_invalid".into())
}

pub(super) fn open(config: &Config) -> Result<ArchiveClient> {
    connect(config.archive_settings()?)
}

pub(crate) fn connect_from_config(path: &Path) -> Result<ArchiveClient> {
    open(&read_config(path)?)
}

pub(crate) fn connect(archive: &MarketArchiveSettings) -> Result<ArchiveClient> {
    let secret = private(&archive.password_file).map_err(|_| "archive_password_file_invalid")?;
    let password = secret.trim_end_matches(['\r', '\n']);
    if password.is_empty() || password.contains(['\r', '\n', '\0']) {
        return Err("archive_password_invalid".into());
    }
    market_archive::connect(&archive.url, password)
}

fn run(command: Command) -> Result<()> {
    match command {
        Command::Init(options) => {
            market_archive::init(&mut connect_from_config(&options.config)?)?;
            println!("archive_initialized");
        }
        Command::InitResearchHistory(options) => {
            market_archive::research_history::init(&mut connect_from_config(&options.config)?)?;
            println!("research_history_initialized");
        }
        Command::Check(options) => {
            let mut db = connect_from_config(&options.config)?;
            println!(
                "{}",
                serde_json::to_string(&market_archive::check(&mut db)?)?
            );
        }
        Command::BackfillQuotes {
            options,
            max_chunks,
        } => {
            refuse_controller_cgroup()?;
            nivra_sandbox::hardening::lower_worker_priority()
                .map_err(|_| "archive_quote_backfill_priority_failed")?;
            let mut db = connect_from_config(&options.config)?;
            market_archive::init(&mut db)?;
            let run =
                market_archive::backfill_quotes(&mut db, max_chunks, normalize::backfill_fields)?;
            println!("{}", serde_json::to_string(&run)?);
        }
        Command::Maintenance {
            options,
            apply,
            dry_run: _,
            require_verified_backup,
        } => {
            refuse_controller_cgroup()?;
            let config = read_config(&options.config)?;
            let report =
                maintenance::run(&config, millis(), apply, require_verified_backup.as_deref())?;
            println!("{}", serde_json::to_string(&report)?);
        }
        Command::BackupQuotes {
            config,
            out,
            sessions,
            verify,
        } => {
            if let Some(dir) = verify {
                let report = market_archive::verify_backup(&dir)?;
                println!("{}", serde_json::to_string(&report)?);
            } else if let Some(dir) = out {
                refuse_controller_cgroup()?;
                let config_path = config.ok_or("archive_config_missing")?;
                let mut db = connect_from_config(&config_path)?;
                let report = market_archive::backup_quotes(&mut db, &dir, &sessions, millis())?;
                println!("{}", serde_json::to_string(&report)?);
            } else {
                return Err("archive_backup_args_invalid".into());
            }
        }
        Command::ImportCorporateActions { options, file } => {
            let config = read_config(&options.config)?;
            println!(
                "{}",
                serde_json::to_string(&corporate::read_and_import(&config, &file)?)?
            );
        }
        Command::ImportNseActions {
            options,
            file,
            securities,
            dry_run,
        } => {
            let converted = nse_actions::read(&file, securities.as_deref())?;
            if dry_run {
                println!("{}", serde_json::to_string(&converted)?);
                return Ok(());
            }
            let rows = corporate::parse(
                &serde_json::to_vec(&converted.actions)?,
                corporate::now_ms()?,
            )?;
            let mut db = open(&read_config(&options.config)?)?;
            market_archive::init(&mut db)?;
            let summary = corporate::import(&mut db, &rows)?;
            println!(
                "{}",
                serde_json::json!({
                    "inserted": summary.inserted,
                    "verified": summary.verified,
                    "instruments": summary.instruments,
                    "actions": summary.actions,
                    "skipped_purposes": converted.skipped_purposes,
                    "unmapped": converted.unmapped,
                })
            );
        }
        Command::CheckScales(options) => {
            let mut db = connect_from_config(&options.config)?;
            let report = market_archive::daily_scale_breaks(&mut db)?;
            println!("{}", serde_json::to_string(&report)?);
            if !report.breaks.is_empty() {
                return Err("archive_daily_scale_breaks".into());
            }
        }
        Command::OptionCoverage { options, session } => {
            let mut db = connect_from_config(&options.config)?;
            println!(
                "{}",
                serde_json::to_string(&market_archive::options::option_coverage(
                    &mut db, session
                )?,)?
            );
        }
        Command::OptionEligibility {
            options,
            mut sessions,
        } => {
            use nivra_research::option_replay::coverage::read_and_assess;

            refuse_controller_cgroup()?;
            sessions.sort_unstable();
            sessions.dedup();
            let config = read_config(&options.config)?;
            let (policy, mandate) = option_replay_inputs(&config)?;
            let report =
                read_and_assess(&mut open(&config)?, &policy, &mandate, &sessions, &|| false)?;
            println!("{}", serde_json::to_string(&report)?);
        }
        Command::OptionReplay {
            options,
            mut sessions,
            watermarks,
            decision_latency_ms,
            max_events,
            max_observations,
        } => {
            use nivra_research::option_replay::session::{PinnedRuleConfig, read_and_replay};
            use nivra_store::market_archive::options::OptionTapeBounds;

            refuse_controller_cgroup()?;
            if decision_latency_ms < 0 {
                return Err("option_replay_latency_invalid".into());
            }
            sessions.sort_unstable();
            sessions.dedup();
            let pinned_watermarks = parse_watermarks(&watermarks, &sessions)?;
            let bounds = OptionTapeBounds {
                max_events,
                max_observations,
            };
            bounds.validate()?;
            let config = read_config(&options.config)?;
            let policy = option_session_policy(&config)?;
            let rule = PinnedRuleConfig {
                decision_latency_ms,
                ..PinnedRuleConfig::default()
            };
            let (report, _db) = read_and_replay(
                open(&config)?,
                &policy,
                &rule,
                &sessions,
                &pinned_watermarks,
                bounds,
                &|| false,
            )?;
            println!("{}", serde_json::to_string(&report)?);
        }
        Command::OptionShadow {
            options,
            session,
            watermark,
            state,
        } => {
            refuse_controller_cgroup()?;
            super::options::shadow::run(
                &read_config(&options.config)?,
                &state,
                session,
                watermark,
            )?;
        }
        Command::ImportHistory { options, directory } => {
            let mut db = connect_from_config(&options.config)?;
            let summary = history::import(&mut db, &directory)?;
            println!("{}", serde_json::to_string(&summary)?);
        }
        Command::ExportDailyHistory {
            options,
            directory,
            start,
            end,
        } => {
            let config = read_config(&options.config)?;
            history::export(&config, &directory, start, end)?;
        }
        Command::ImportBook {
            options,
            book_dir,
            rewrite,
        } => {
            let mut db = connect_from_config(&options.config)?;
            println!("{}", book::import(&mut db, &book_dir, rewrite)?);
        }
        Command::ImportUniverses { options, paths } => {
            let config = read_config(&options.config)?;
            let mut db = open(&config)?;
            println!(
                "{}",
                universes::import_from_paths(&mut db, &config, &paths)?
            );
        }
        Command::MeasureSpreads {
            options,
            from,
            to,
            output,
        } => {
            refuse_controller_cgroup()?;
            let mut db = connect_from_config(&options.config)?;
            let summary = spreads::run(&mut db, from, to, &output)?;
            println!("{summary}");
        }
    }
    Ok(())
}

pub(super) fn option_session_policy(
    config: &Config,
) -> Result<nivra_research::option_replay::session::SessionPolicy> {
    let (replay, mandate) = option_replay_inputs(config)?;
    Ok(nivra_research::option_replay::session::SessionPolicy {
        expiry_cutoff_minute: replay.session_end_minute.saturating_sub(30),
        replay,
        mandate,
    })
}

fn option_replay_inputs(
    config: &Config,
) -> Result<(
    nivra_research::option_replay::Policy,
    nivra_research::option_replay::coverage::MandateSpec,
)> {
    use nivra_research::option_replay::coverage::MandateSpec;

    config.nifty_options.validate()?;
    let policy = super::autoresearch::option_replay_policy(config)?;
    let mandate = MandateSpec {
        underlying_key: config.nifty_options.underlying_key.clone(),
        underlying_symbol: config.nifty_options.underlying_symbol.clone(),
        require_weekly: true,
    };
    Ok((policy, mandate))
}

fn parse_watermarks(
    raw: &[String],
    sessions: &[chrono::NaiveDate],
) -> Result<std::collections::BTreeMap<chrono::NaiveDate, i64>> {
    let mut map = std::collections::BTreeMap::new();
    for item in raw {
        let (date, id) = item
            .split_once('=')
            .ok_or("option_replay_watermark_invalid")?;
        let date: chrono::NaiveDate = date
            .parse()
            .map_err(|_| "option_replay_watermark_invalid")?;
        let id: i64 = id
            .parse()
            .ok()
            .filter(|id| *id > 0)
            .ok_or("option_replay_watermark_invalid")?;
        if !sessions.contains(&date) || map.insert(date, id).is_some() {
            return Err("option_replay_watermark_invalid".into());
        }
    }
    Ok(map)
}

pub(crate) fn entry(command: Command) -> ExitCode {
    match run(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // Every refusal the archive paths raise is code-shaped evidence
            // (an archive read failure, an invalid action row, a conflict).
            // Only a message that is not a code is replaced by the generic
            // failure, so an operator reads the code that named the refusal.
            let code = failure_code(error.as_ref());
            if code == "paper_runtime_unavailable" {
                eprintln!("archive_request_failed");
            } else {
                eprintln!("{code}");
            }
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn from_paise(paise: i64) -> Result<nivra_core::finance::Amount> {
    use nivra_core::finance::Amount;
    Ok(Amount::from_integer(paise).checked_div(Amount::from_integer(100))?)
}

/// Re-create an older schema in an isolated archive test database.
#[cfg(test)]
pub(crate) fn restore_legacy_schema(db: &mut ArchiveClient, version: i32) -> Result<()> {
    let mut tx = db.transaction()?;
    // Schema 7 stores the session VWAP in whole paise. Restore the
    // `double precision` column this version carried, so `archive init` has
    // to convert it. A compressed chunk is decompressed first: TimescaleDB
    // cannot retype a column inside one.
    if version >= 4 {
        let tables: &[&str] = if version >= 5 {
            &["quote_obs", "feed_obs"]
        } else {
            &["quote_obs"]
        };
        for table in tables {
            tx.batch_execute(&format!(
                "SELECT decompress_chunk(chunk, true) FROM show_chunks('{table}') chunk;
                 ALTER TABLE {table}
                     ALTER COLUMN session_vwap TYPE double precision
                     USING session_vwap::double precision / 100;
                 ALTER TABLE {table} DROP CONSTRAINT IF EXISTS {table}_session_vwap_check"
            ))?;
        }
    }
    if version <= 4 {
        tx.batch_execute(
            "DROP TABLE feed_obs;
             DROP TABLE corporate_actions;
             ALTER TABLE receipts DROP CONSTRAINT receipts_kind_check;
             ALTER TABLE receipts ADD CONSTRAINT receipts_kind_check
                 CHECK (kind IN (1, 2, 3))",
        )?;
    }
    if version <= 3 {
        tx.batch_execute(
            "DROP TABLE quote_replay_backfill;
             ALTER TABLE quote_obs DROP COLUMN session_vwap, DROP COLUMN total_buy_qty,
                                   DROP COLUMN total_sell_qty;
             DROP FUNCTION market_archive_guard_quote_mutation() CASCADE;
             CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON quote_obs
                 FOR EACH ROW EXECUTE FUNCTION market_archive_reject_mutation()",
        )?;
    }
    if version <= 2 {
        tx.batch_execute("DROP TABLE session_universes")?;
    }
    if version == 1 {
        tx.batch_execute("DROP TABLE option_evidence")?;
    }
    tx.execute("UPDATE schema_version SET version = $1", &[&version])?;
    tx.commit()?;
    Ok(())
}

/// Settings for a new, empty database on the disposable TimescaleDB that
/// `NIVRA_ARCHIVE_TEST_URL` names, so ignored tests never see each other's rows.
#[cfg(test)]
pub(crate) fn test_settings(dir: &Path) -> Result<MarketArchiveSettings> {
    use std::{
        io::Write,
        os::unix::fs::OpenOptionsExt,
        sync::atomic::{AtomicU32, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let url = std::env::var("NIVRA_ARCHIVE_TEST_URL")?;
    let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
    let (auth, location) = rest.rsplit_once('@').ok_or("fixture_url")?;
    let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
    let host = location.split_once('/').map_or(location, |(host, _)| host);
    let database = format!(
        "nivra_test_{}_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros()
    );
    let mut admin =
        market_archive::connect(&format!("{scheme}://{user}@{host}/postgres"), password)?;
    // CREATE DATABASE waits for a checkpoint, which can outlast the 3 s client
    // timeout, and it cannot share a multi-statement batch.
    admin.batch_execute("SET statement_timeout = 0")?;
    admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
    let password_file = dir.join("archive-password");
    std::fs::OpenOptions::new()
        .create_new(true)
        .mode(0o600)
        .write(true)
        .open(&password_file)?
        .write_all(password.as_bytes())?;
    Ok(MarketArchiveSettings {
        url: format!("{scheme}://{user}@{host}/{database}"),
        password_file,
        retention: Default::default(),
    })
}
