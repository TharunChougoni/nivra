//! `nivra option-backtest`: run a `strategy_actions_luau_v1` option strategy
//! over a `research_history` option minute release. Research only: it reads
//! the archive database and writes one new report file; it never touches a
//! paper book.
use super::{Result, failure_code, open, read_config};
use crate::runtime::strategy::worker::WorkerConfig;
use nivra_core::finance::Amount;
use nivra_research::option_backtest::{self, Report, Request, Settings, Spread, Strategy};
use nivra_store::market_archive::research_history::ReleaseRef;
use serde_json::{Value, json};
use std::{
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Paper configuration: market_archive, the options sleeve and the NSE_FO cost stack.
    #[arg(long)]
    config: PathBuf,
    /// The strategy's Luau source.
    #[arg(long)]
    strategy: PathBuf,
    /// Its parameters; the `.params.json` file beside the source when absent.
    #[arg(long)]
    params: Option<PathBuf>,
    /// The option minute release, such as `nifty_options_minute`.
    #[arg(long)]
    release: String,
    /// Pin the release's manifest SHA-256; any other release is refused.
    #[arg(long)]
    release_sha256: Option<String>,
    #[arg(long, default_value = "NIFTY")]
    underlying: String,
    /// First session, inclusive.
    #[arg(long, default_value = "2000-01-01")]
    from: chrono::NaiveDate,
    /// Last session, inclusive.
    #[arg(long, default_value = "2100-01-01")]
    to: chrono::NaiveDate,
    /// What each fill pays away from its price, in basis points.
    #[arg(long, conflicts_with = "spread_paise")]
    spread_bps: Option<u32>,
    /// What each fill pays away from its price, in paise.
    #[arg(long)]
    spread_paise: Option<u32>,
    /// Options sleeve capital in rupees instead of the config's; the report names it.
    #[arg(long)]
    capital: Option<String>,
    /// New report file; an existing file is never replaced.
    #[arg(long)]
    output: PathBuf,
}

const DEFAULT_SPREAD_BPS: u32 = 10;

/// `{"params":{...}}` as shipped, or the bare parameter object. A file that
/// names another sleeve is refused.
fn params(source: &Path, path: Option<&Path>) -> Result<Value> {
    let beside = source.with_extension("params.json");
    let path = path.unwrap_or(&beside);
    let bytes =
        crate::read_bounded(path, 65_536).map_err(|_| "option_backtest_params_unreadable")?;
    let file: Value =
        serde_json::from_slice(&bytes).map_err(|_| "option_backtest_params_invalid")?;
    if file.get("sleeve").is_some_and(|sleeve| sleeve != "options") {
        return Err("option_backtest_strategy_not_options".into());
    }
    let params = match file.get("params") {
        Some(params) => params.clone(),
        None => file,
    };
    if !params.is_object() {
        return Err("option_backtest_params_invalid".into());
    }
    Ok(params)
}

fn request(args: &Args) -> Result<Request> {
    let config = read_config(&args.config)?;
    let mut policy = super::super::autoresearch::option_replay_policy(&config)?;
    if let Some(capital) = &args.capital {
        policy.capital = Amount::parse(capital).map_err(|_| "option_backtest_capital_invalid")?;
    }
    let source = crate::read_bounded(&args.strategy, 262_144)
        .map_err(|_| "option_backtest_strategy_unreadable")?;
    let source = String::from_utf8(source).map_err(|_| "option_backtest_strategy_not_utf8")?;
    let spread = match args.spread_paise {
        Some(paise) => Spread::Paise(paise),
        None => Spread::Bps(args.spread_bps.unwrap_or(DEFAULT_SPREAD_BPS)),
    };
    let release = match &args.release_sha256 {
        Some(sha) => ReleaseRef::pinned(&args.release, sha),
        None => ReleaseRef::active(&args.release),
    };
    Ok(Request {
        release,
        underlying: args.underlying.clone(),
        from: args.from,
        to: args.to,
        strategy: Strategy {
            params: params(&args.strategy, args.params.as_deref())?,
            source,
        },
        settings: Settings {
            policy,
            spread,
            budget: WorkerConfig::default().budget(),
        },
    })
}

/// What stdout carries: the report without its trade logs.
fn summary(report: &Report, bytes: &[u8], capital_override: bool) -> Value {
    let metrics = |m: &option_backtest::Metrics| {
        let mut value = serde_json::to_value(m).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.remove("trade_log");
        }
        value
    };
    json!({
        "report_sha256": nivra_core::replay::digest(bytes),
        "research_only": report.research_only,
        "release": report.release,
        "strategy": report.strategy,
        "capital": report.capital,
        "capital_override": capital_override,
        "sessions": report.sessions,
        "normal_spread": metrics(&report.normal_spread),
        "double_spread": metrics(&report.double_spread),
        "runtime_ms": report.runtime_ms,
    })
}

fn run(args: &Args) -> Result<Value> {
    let request = request(args)?;
    let mut db = open(&read_config(&args.config)?)?;
    let report = option_backtest::run(&mut db, &request)?;
    let mut value = serde_json::to_value(&report)?;
    value["capital_override"] = json!(args.capital.is_some());
    let bytes = serde_json::to_vec_pretty(&value)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&args.output)
        .map_err(|_| "option_backtest_output_unwritable")?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(summary(&report, &bytes, args.capital.is_some()))
}

pub(crate) fn entry(args: &Args) -> ExitCode {
    match run(args) {
        Ok(summary) => {
            println!("{summary}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("option_backtest_failed: {}", failure_code(error.as_ref()));
            ExitCode::FAILURE
        }
    }
}
