//! Run every bar strategy in a directory through the production archive bar
//! engine (`nivra_research::archive_bars::run_traced`) and write a leaderboard.
use chrono::NaiveDate;
use nivra_core::{
    finance::{Amount, CostStack},
    time::ist_midnight_ms,
};
use nivra_luau::SandboxConfig;
use nivra_research::archive_bars::{
    ABI, MAX_BAR_WORKERS, Request, StrategyFailure, Trace, WorkerUsage, run_traced,
};
use nivra_store::{
    market_archive::{self, BarUnit, BarWindow},
    research_jobs::BacktestWindows,
};
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// One worker per job, and no more than the paper host may run.
pub const MAX_JOBS: usize = MAX_BAR_WORKERS;

pub struct Options {
    /// A binary that serves `bar-worker`.
    pub worker: PathBuf,
    pub archive_url: String,
    pub password_file: PathBuf,
    pub strategies: PathBuf,
    pub only: Vec<String>,
    pub unit: BarUnit,
    pub from: NaiveDate,
    pub test_from: NaiveDate,
    pub to: NaiveDate,
    pub capital: Amount,
    pub costs: PathBuf,
    pub release: Option<String>,
    pub sale_credit_bps: Option<u32>,
    pub budget: Duration,
    pub jobs: usize,
    pub output: PathBuf,
    pub json: Option<PathBuf>,
}

/// One strategy's outcome. `stats` holds the training and test splits.
pub struct Entry {
    pub name: String,
    pub result: std::result::Result<[Stats; 2], String>,
    /// The whole run: archive read, books and strategy.
    pub seconds: f64,
    /// What the strategy worker cost, when it finished.
    pub usage: Option<WorkerUsage>,
    report: Option<Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub return_pct: f64,
    pub realized: f64,
    pub sharpe: f64,
    pub max_drawdown_pct: f64,
    pub turnover: f64,
    pub trades: u64,
    pub fills: u64,
    pub fees: f64,
    pub open_positions: u64,
    pub rejected: u64,
}

fn number(value: &Value) -> f64 {
    match value {
        Value::String(text) => text.parse().unwrap_or(f64::NAN),
        other => other.as_f64().unwrap_or(f64::NAN),
    }
}

fn stats(summary: &Value, trace: &Trace, capital: f64) -> Stats {
    let mut prior = capital;
    let mut peak = capital;
    let mut drawdown: f64 = 0.0;
    let mut returns = Vec::with_capacity(trace.daily_equity.len());
    for (_, equity) in &trace.daily_equity {
        let equity: f64 = equity.to_string().parse().unwrap_or(f64::NAN);
        returns.push(equity / prior - 1.0);
        prior = equity;
        peak = peak.max(equity);
        drawdown = drawdown.max(1.0 - equity / peak);
    }
    let n = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / n.max(1.0);
    let variance = returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0).max(1.0);
    let sharpe = if variance > 0.0 {
        mean / variance.sqrt() * 252f64.sqrt()
    } else {
        0.0
    };
    let traded: f64 = trace
        .traded_notional
        .to_string()
        .parse()
        .unwrap_or(f64::NAN);
    Stats {
        return_pct: number(&summary["mark_to_market_pnl"]) / capital * 100.0,
        realized: number(&summary["realized_net_pnl"]),
        sharpe,
        max_drawdown_pct: drawdown * 100.0,
        turnover: traded / capital,
        trades: summary["closed_trades"].as_u64().unwrap_or(0),
        fills: summary["fills"].as_u64().unwrap_or(0),
        fees: number(&summary["fees"]),
        open_positions: summary["open_positions"].as_u64().unwrap_or(0),
        rejected: summary["rejected_signals"].as_u64().unwrap_or(0),
    }
}

/// `<name>.params.json` declares a bar strategy with
/// `{"abi":"archive_bars_luau_v1","unit":"day"|"minute","params":{...}}`.
fn discover(options: &Options) -> Result<Vec<(String, String, Value)>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(&options.strategies)? {
        let path = entry?.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".params.json"))
        else {
            continue;
        };
        let declared: Value = serde_json::from_slice(&fs::read(&path)?)?;
        if declared["abi"] != ABI
            || serde_json::from_value::<BarUnit>(declared["unit"].clone())? != options.unit
            || (!options.only.is_empty() && !options.only.iter().any(|o| o == name))
        {
            continue;
        }
        let source = fs::read_to_string(path.with_file_name(format!("{name}.luau")))?;
        let params = declared["params"].clone();
        if !params.is_object() {
            return Err(format!("bar_bench_params_not_object {name}").into());
        }
        found.push((name.to_owned(), source, params));
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

fn request(
    options: &Options,
    costs: &CostStack,
    params: Value,
    release: Option<nivra_store::market_archive::ReleaseRef>,
) -> Result<Request> {
    let day = |date: NaiveDate| ist_midnight_ms(date);
    let next = |date: NaiveDate| date.succ_opt().ok_or("bar_bench_date_invalid");
    let request = Request {
        qualification: None,
        window: BarWindow {
            unit: options.unit,
            from: options.from,
            to: options.to,
            instruments: None,
            price_basis: Default::default(),
        },
        splits: BacktestWindows {
            training_from_ms: day(options.from),
            training_to_ms: day(options.test_from) - 1,
            selection_from_ms: day(options.test_from),
            selection_to_ms: day(next(options.to)?) - 1,
        },
        capital: options.capital,
        costs: costs.clone(),
        params,
        sandbox: SandboxConfig {
            cpu_seconds: 30,
            memory_mb: 1024,
            wall_ms: 30_000,
            max_output_bytes: 262_144,
            ..SandboxConfig::default()
        },
        release,
        spread_model: None,
        instrument_split: None,
        sale_credit_bps: options.sale_credit_bps,
        archive_url: options.archive_url.clone(),
        archive_password_file: options.password_file.clone(),
    };
    if !request.valid() {
        return Err("bar_bench_request_invalid".into());
    }
    Ok(request)
}

fn run_one(
    options: &Options,
    password: &str,
    costs: &CostStack,
    item: &(String, String, Value),
) -> Entry {
    let started = Instant::now();
    let capital: f64 = options.capital.to_string().parse().unwrap_or(f64::NAN);
    let outcome = (|| -> Result<(Value, [Stats; 2], WorkerUsage)> {
        let mut db =
            market_archive::connect(&options.archive_url, password).map_err(|e| e.to_string())?;
        let release = match &options.release {
            Some(name) => {
                let row = db
                    .query_one(
                        "SELECT r.manifest_sha256
                         FROM research_history.active_releases a
                         JOIN research_history.releases r ON r.release_id = a.release_id
                         WHERE a.name = $1",
                        &[name],
                    )
                    .map_err(|e| e.to_string())?;
                Some(nivra_store::market_archive::ReleaseRef {
                    name: name.clone(),
                    manifest_sha256: Some(row.get(0)),
                })
            }
            None => None,
        };
        let request = request(options, costs, item.2.clone(), release)?;
        let run = run_traced(
            &request,
            &item.1,
            &options.worker,
            &mut db,
            options.budget,
            &|| false,
        )
        .map_err(|error| match error.downcast_ref::<StrategyFailure>() {
            Some(failure) => format!("{failure}: {}", failure.0.message),
            None => error.to_string(),
        })?;
        let [training, test] = run.traces;
        let report: Value = serde_json::from_slice(&run.report)?;
        let split = [
            stats(&report["training"], &training, capital),
            stats(&report["test"], &test, capital),
        ];
        Ok((report, split, run.usage))
    })();
    let seconds = started.elapsed().as_secs_f64();
    match outcome {
        Ok((report, split, usage)) => Entry {
            name: item.0.clone(),
            result: Ok(split),
            seconds,
            usage: Some(usage),
            report: Some(report),
        },
        Err(error) => Entry {
            name: item.0.clone(),
            result: Err(error.to_string()),
            seconds,
            usage: None,
            report: None,
        },
    }
}

pub fn run(options: &Options) -> Result<Vec<Entry>> {
    if !(options.from < options.test_from && options.test_from <= options.to) {
        return Err("bar_bench_split_invalid: need from < test_from <= to".into());
    }
    let password = fs::read_to_string(&options.password_file)?;
    let password = password.trim_end_matches(['\r', '\n']).to_owned();
    let costs: CostStack = serde_json::from_slice(&fs::read(&options.costs)?)?;
    costs
        .validate()
        .map_err(|e| format!("bar_bench_costs_invalid {e:?}"))?;
    let items = discover(options)?;
    if items.is_empty() {
        return Err("bar_bench_no_strategies".into());
    }
    let next = AtomicUsize::new(0);
    let entries = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..options.jobs.clamp(1, items.len()) {
            scope.spawn(|| {
                while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let entry = run_one(options, &password, &costs, item);
                    eprintln!(
                        "bar_bench {} {:.1}s{} {}",
                        entry.name,
                        entry.seconds,
                        entry.usage.map_or_else(String::new, |usage| format!(
                            " strategy={:.1}s rss={:.0}MiB",
                            usage.strategy_time.as_secs_f64(),
                            rss_mib(&usage).unwrap_or(f64::NAN),
                        )),
                        entry.result.as_ref().err().map_or("ok", String::as_str)
                    );
                    entries.lock().expect("bench results").push(entry);
                }
            });
        }
    });
    let mut entries = entries.into_inner().expect("bench results");
    entries.sort_by(|a, b| {
        let key = |e: &Entry| {
            e.result
                .as_ref()
                .map_or(f64::NEG_INFINITY, |s| s[1].return_pct)
        };
        key(b).total_cmp(&key(a)).then_with(|| a.name.cmp(&b.name))
    });
    fs::write(&options.output, markdown(options, &costs, &entries))?;
    if let Some(path) = &options.json {
        fs::write(
            path,
            serde_json::to_vec_pretty(&json_report(options, &entries))?,
        )?;
    }
    Ok(entries)
}

fn rss_mib(usage: &WorkerUsage) -> Option<f64> {
    usage.peak_rss_kib.map(|kib| kib as f64 / 1024.0)
}

fn unit_name(unit: BarUnit) -> &'static str {
    match unit {
        BarUnit::Day => "day",
        BarUnit::Minute => "minute",
    }
}

fn markdown(options: &Options, costs: &CostStack, entries: &[Entry]) -> String {
    let mut out = String::new();
    let last_training = options.test_from.pred_opt().unwrap_or(options.test_from);
    let _ = writeln!(
        out,
        "Unit `{}`. Training {} to {}, test {} to {} (inclusive IST dates). Capital ₹{}. Costs `{}`: {}.\n",
        unit_name(options.unit),
        options.from,
        last_training,
        options.test_from,
        options.to,
        options.capital,
        options.costs.display(),
        serde_json::to_string(costs).unwrap_or_default(),
    );
    out.push_str("| Strategy | Test return | Test Sharpe | Test max DD | Test turnover | Test trades | Test fees ₹ | Train return | Train Sharpe | Train max DD | Train trades | Open at test end |\n");
    out.push_str(
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n",
    );
    for entry in entries {
        match &entry.result {
            Ok([train, test]) => {
                let _ = writeln!(
                    out,
                    "| `{}` | {:+.2}% | {:.2} | {:.2}% | {:.1}x | {} | {:.0} | {:+.2}% | {:.2} | {:.2}% | {} | {} |",
                    entry.name,
                    test.return_pct,
                    test.sharpe,
                    test.max_drawdown_pct,
                    test.turnover,
                    test.trades,
                    test.fees,
                    train.return_pct,
                    train.sharpe,
                    train.max_drawdown_pct,
                    train.trades,
                    test.open_positions,
                );
            }
            Err(error) => {
                let _ = writeln!(out, "| `{}` | failed: `{error}` |||||||||||", entry.name);
            }
        }
    }
    out.push_str("\n| Strategy | Run s | In strategy s | Strategy peak RSS MiB |\n");
    out.push_str("| --- | ---: | ---: | ---: |\n");
    for (entry, usage) in entries.iter().filter_map(|e| Some((e, e.usage?))) {
        let _ = writeln!(
            out,
            "| `{}` | {:.1} | {:.1} | {:.0} |",
            entry.name,
            entry.seconds,
            usage.strategy_time.as_secs_f64(),
            rss_mib(&usage).unwrap_or(f64::NAN),
        );
    }
    out
}

fn json_report(options: &Options, entries: &[Entry]) -> Value {
    let split = |s: &Stats| {
        json!({
            "return_pct": s.return_pct, "realized_net_pnl": s.realized, "sharpe": s.sharpe,
            "max_drawdown_pct": s.max_drawdown_pct, "turnover": s.turnover,
            "closed_trades": s.trades, "fills": s.fills, "fees": s.fees,
            "open_positions": s.open_positions, "rejected_signals": s.rejected,
        })
    };
    json!({
        "unit": unit_name(options.unit),
        "from": options.from, "test_from": options.test_from, "to": options.to,
        "capital": options.capital,
        "strategies": entries.iter().map(|e| match &e.result {
            Ok([train, test]) => json!({
                "name": e.name, "seconds": e.seconds,
                "strategy_seconds": e.usage.map(|usage| usage.strategy_time.as_secs_f64()),
                "strategy_peak_rss_mib": e.usage.as_ref().and_then(rss_mib),
                "training": split(train), "test": split(test),
                "source_sha256": e.report.as_ref().map(|r| r["source_sha256"].clone()),
                "input_bars_sha256": e.report.as_ref().map(|r| r["input_bars_sha256"].clone()),
            }),
            Err(error) => json!({"name": e.name, "seconds": e.seconds, "error": error}),
        }).collect::<Vec<_>>(),
    })
}

/// Parse `--jobs` for clap.
pub fn parse_jobs(text: &str) -> std::result::Result<usize, String> {
    text.parse()
        .ok()
        .filter(|jobs| (1..=8).contains(jobs))
        .ok_or_else(|| "expected 1 to 8".into())
}

/// Parse `--unit` for clap.
pub fn parse_unit(text: &str) -> std::result::Result<BarUnit, String> {
    serde_json::from_value(json!(text)).map_err(|_| "expected day or minute".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;

    /// Buys on the first bar of each split and sells on the third, so each
    /// split closes one trade on a rising fixture.
    const STRATEGY: &str = r#"function on_bars(_, split, bars, _, params, state)
    local n = (state[split] or 0) + 1
    state[split] = n
    if n == 1 then return { { id = bars.id[1], units = params.units } } end
    if n == 3 then return { { id = bars.id[1], units = 0 } } end
    return {}
end"#;

    #[test]
    #[ignore = "requires NIVRA_ARCHIVE_TEST_URL (a Postgres server it may create a database on) and a built nivra-tools"]
    fn bench_ranks_a_strategy_over_a_fixture_archive() -> Result<()> {
        let url = std::env::var("NIVRA_ARCHIVE_TEST_URL")?;
        let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
        let (auth, host_db) = rest.rsplit_once('@').ok_or("fixture_url")?;
        let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
        let host = host_db.split_once('/').map_or(host_db, |(host, _)| host);
        let admin_url = format!("{scheme}://{user}@{host_db}");
        let database = format!("bar_bench_fixture_{}", std::process::id());
        let fixture_url = format!("{scheme}://{user}@{host}/{database}");
        let mut admin = market_archive::connect(&admin_url, password).map_err(|e| e.to_string())?;
        // CREATE DATABASE waits for a checkpoint, which can outlast the 3 s client timeout.
        admin.batch_execute("SET statement_timeout = 0")?;
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database}"))?;
        admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
        let outcome = (|| -> Result<()> {
            let mut db =
                market_archive::connect(&fixture_url, password).map_err(|e| e.to_string())?;
            market_archive::init(&mut db).map_err(|e| e.to_string())?;
            let receipt: i64 = db
                .query_one(
                    "INSERT INTO receipts(kind, requested_ms, received_ms, sha256, body)
                     VALUES (2, 0, 0, $1, $1) RETURNING id",
                    &[&vec![0u8; 32]],
                )?
                .get(0);
            // Ten weekdays from 2024-01-01; the open rises 1 rupee a day.
            db.execute(
                "INSERT INTO instruments(key) VALUES ('NSE_EQ|BENCH-FIXTURE')",
                &[],
            )?;
            let inserted = db.execute(
                "INSERT INTO daily_bars(instrument_id, day, o, h, l, c, volume, oi, receipt_id)
                 SELECT i.id, d::date, 10000 + n * 100, 10000 + n * 100 + 80,
                        10000 + n * 100 - 20, 10000 + n * 100 + 50, 1000, 0, $1
                 FROM generate_series(0, 9) n
                 CROSS JOIN LATERAL (SELECT DATE '2024-01-01' + n + 2 * (n / 5) AS d) days
                 CROSS JOIN instruments i",
                &[&receipt],
            )?;
            assert_eq!(inserted, 10);
            drop(db);

            let dir = tempfile::tempdir()?;
            let strategies = dir.path().join("strategies");
            fs::create_dir(&strategies)?;
            fs::write(strategies.join("fixture_round_trip.luau"), STRATEGY)?;
            fs::write(
                strategies.join("fixture_round_trip.params.json"),
                r#"{"abi":"archive_bars_luau_v1","unit":"day","params":{"units":10}}"#,
            )?;
            // An action strategy params file is not a bar strategy.
            fs::write(
                strategies.join("other.params.json"),
                r#"{"version":1,"params":{}}"#,
            )?;
            let password_file = dir.path().join("password");
            fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&password_file)
                .and_then(|mut f| std::io::Write::write_all(&mut f, password.as_bytes()))?;
            let costs = dir.path().join("costs.json");
            fs::write(
                &costs,
                r#"{"brokerage_per_order":"1","brokerage_bps":"0","exchange_bps":"0","sebi_bps":"0","stamp_duty_buy_bps":"0","gst_bps":"0","dp_charge_per_sell":"0","stt":{"equity":{"delivery_buy_bps":"0","delivery_sell_bps":"0","intraday_sell_bps":"0"}},"stt_rounding":"exact","slippage_bps":"0","rounding_increment":"0.01"}"#,
            )?;
            let output = dir.path().join("leaderboard.md");
            // This test binary is target/<profile>/deps/nivra_tools-<hash>.
            let deps = std::env::current_exe()?;
            let worker = deps.parent().and_then(std::path::Path::parent);
            let options = Options {
                worker: worker.ok_or("worker_path")?.join("nivra-tools"),
                archive_url: fixture_url.clone(),
                password_file,
                strategies,
                only: Vec::new(),
                unit: BarUnit::Day,
                from: "2024-01-01".parse()?,
                test_from: "2024-01-08".parse()?,
                to: "2024-01-12".parse()?,
                capital: Amount::from_integer(10_000),
                costs,
                release: None,
                sale_credit_bps: None,
                budget: Duration::from_secs(60),
                jobs: 2,
                output: output.clone(),
                json: None,
            };
            let entries = run(&options)?;
            assert_eq!(entries.len(), 1);
            let [train, test] = entries[0].result.clone()?;
            let usage = entries[0].usage.ok_or("usage")?;
            assert!(usage.strategy_time.as_secs_f64() < entries[0].seconds);
            assert!(usage.peak_rss_kib.is_some_and(|kib| kib > 0));
            // Test: the Jan 8 buy fills at the Jan 9 open, 106 plus the one
            // paise allowance; the Jan 10 sell fills at the Jan 11 open, 108
            // minus one paise. Ten units, one rupee per fill.
            assert_eq!(test.trades, 1);
            assert_eq!(test.fills, 2);
            assert!((test.realized - 17.8).abs() < 1e-9, "{test:?}");
            assert!((test.fees - 2.0).abs() < 1e-9, "{test:?}");
            assert!(
                (test.turnover - (1060.1 + 1079.9) / 10_000.0).abs() < 1e-9,
                "{test:?}"
            );
            assert!(test.return_pct > 0.0 && test.sharpe != 0.0, "{test:?}");
            assert_eq!(train.trades, 1);
            assert!(train.max_drawdown_pct >= 0.0);
            let table = fs::read_to_string(&output)?;
            assert!(
                table.contains("Training 2024-01-01 to 2024-01-07, test 2024-01-08 to 2024-01-12")
            );
            assert!(
                table.contains("| `fixture_round_trip` | +0.18% |"),
                "{table}"
            );
            Ok(())
        })();
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))?;
        outcome
    }
}
