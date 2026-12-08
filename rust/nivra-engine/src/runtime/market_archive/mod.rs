use super::{Config, MarketArchiveSettings, Result, failure_code, millis, private};
use clap::{Args, Subcommand};
use nivra_store::market_archive::{self, ArchiveClient};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

mod book;
pub(super) mod capture;
pub(super) mod corporate;
mod history;
mod maintenance;
mod nse_actions;
pub mod option_backtest;

pub(super) mod normalize;
pub(super) mod options;
mod spreads;
mod universes;

#[derive(Args)]
pub struct Options {
    /// Paper configuration containing market_archive.
    #[arg(long)]
    config: PathBuf,
}

#[derive(Subcommand)]
pub enum Command {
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
            nivra_luau::hardening::lower_worker_priority()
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

pub fn entry(command: Command) -> ExitCode {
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
