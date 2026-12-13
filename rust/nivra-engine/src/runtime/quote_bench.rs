//! Multi-session offline quote-tape benchmark for `strategy_actions_luau_v1`
//! cash intraday strategies. Replays all candidates in a single pass per
//! session over the archived `public.quote_obs` + `public.session_universes`
//! tables using the production `archive_window_tape` and `replay::run_candidates`
//! engine. Research only; never opens a paper book or places orders.
use crate::runtime::{
    Config, Result,
    paper_replay::{
        ArchiveWindow, DEFAULT_TAPE_BYTES, MAX_TAPE_OBSERVATIONS, MAX_TAPE_RECEIPTS, TapeLimits,
        archive_window_tape,
    },
    strategy::{WorkerConfig, replay},
};
use chrono::NaiveDate;
use nivra_core::{book::SleeveId, corporate::PriceBasis, time::ist_midnight_ms};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, path::PathBuf, sync::Mutex, time::Instant};

#[derive(Clone, Debug, clap::Args)]
pub struct Args {
    /// Paper configuration with `market_archive`, `sleeves.cash_intraday`, and `paper_costs`.
    #[arg(long)]
    pub config: PathBuf,
    /// Directory containing `<name>.luau` and `<name>.params.json`.
    #[arg(long, default_value = "strategies")]
    pub strategies: PathBuf,
    /// Comma-separated strategy names; default is every cash_intraday action strategy.
    #[arg(long, value_delimiter = ',')]
    pub only: Vec<String>,
    /// Comma-separated session dates (`YYYY-MM-DD`).
    #[arg(long, value_delimiter = ',')]
    pub sessions: Vec<NaiveDate>,
    /// Ranked liquid universe cap per session (0 = full session universe).
    #[arg(long, default_value_t = 300)]
    pub universe_size: usize,
    /// Optional decision latency in milliseconds.
    #[arg(long)]
    pub decision_latency_ms: Option<i64>,
    /// Number of sessions to replay in parallel.
    #[arg(long, default_value_t = 4)]
    pub jobs: usize,
    /// Optional JSON output path for detailed per-session and aggregate results.
    #[arg(long)]
    pub output: Option<PathBuf>,
}

struct Discovered {
    name: String,
    source: Vec<u8>,
    params: Value,
}

fn discover(args: &Args) -> Result<Vec<Discovered>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(&args.strategies)? {
        let path = entry?.path();
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".params.json"))
        else {
            continue;
        };
        if !args.only.is_empty() && !args.only.iter().any(|o| o == name) {
            continue;
        }
        let declared: Value = serde_json::from_slice(&fs::read(&path)?)?;
        if declared["version"] != 1 || !declared["params"].is_object() {
            continue;
        }
        let sleeve = match declared.get("sleeve") {
            None => SleeveId::CashIntraday,
            Some(v) => match serde_json::from_value::<SleeveId>(v.clone()) {
                Ok(s) => s,
                Err(_) => continue,
            },
        };
        if sleeve != SleeveId::CashIntraday {
            continue;
        }
        let source = fs::read(path.with_file_name(format!("{name}.luau")))?;
        out.push(Discovered {
            name: name.to_owned(),
            source,
            params: declared["params"].clone(),
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn dec(v: &Value) -> f64 {
    match v {
        Value::String(s) => s.parse().unwrap_or(0.0),
        other => other.as_f64().unwrap_or(0.0),
    }
}

#[derive(Default)]
struct Agg {
    sessions: u64,
    pos_sessions: u64,
    neg_sessions: u64,
    trades: u64,
    wins: u64,
    net_pnl: f64,
    fees: f64,
    worst_dd_rupees: f64,
    calls: u64,
    failures: u64,
    open_end: u64,
    per_session: BTreeMap<String, Value>,
}

pub fn run(args: &Args) -> Result<()> {
    let started = Instant::now();
    let cfg_bytes = fs::read(&args.config)?;
    let cfg: Config = serde_json::from_slice(&cfg_bytes)?;
    let costs = cfg.paper_costs.clone().ok_or("paper_costs_required")?;
    let capital = cfg.sleeves.cash_intraday.capital;
    let capital_f64: f64 = capital.to_string().parse().unwrap_or(20_000.0);
    let sizing = cfg.sleeves.cash_intraday.sizing.clone();
    let strategies = discover(args)?;
    if strategies.is_empty() {
        return Err("quote_bench_no_strategies".into());
    }
    if args.sessions.is_empty() {
        return Err("quote_bench_no_sessions".into());
    }
    let limits = TapeLimits {
        max_quote_events: MAX_TAPE_RECEIPTS,
        max_observations: MAX_TAPE_OBSERVATIONS,
        max_tape_bytes: DEFAULT_TAPE_BYTES,
    };
    let worker_cfg = WorkerConfig::default();
    let aggs: Mutex<BTreeMap<String, Agg>> = Mutex::new(
        strategies
            .iter()
            .map(|s| (s.name.clone(), Agg::default()))
            .collect(),
    );
    let session_queue = Mutex::new(args.sessions.clone());
    let errors: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let n_threads = args.jobs.clamp(1, args.sessions.len());

    std::thread::scope(|scope| {
        for _ in 0..n_threads {
            scope.spawn(|| {
                loop {
                    let day = {
                        let mut q = session_queue.lock().unwrap();
                        if q.is_empty() {
                            break;
                        }
                        q.remove(0)
                    };
                    let mut c = cfg.clone();
                    c.session = day;
                    let from_ms = ist_midnight_ms(day);
                    let to_ms = from_ms + 86_400_000 - 1;
                    let window = ArchiveWindow {
                        validation_split: None,
                        max_days: 60,
                        from_session: day,
                        to_session: day,
                        from_ms,
                        to_ms,
                        daily: None,
                        receipt_id: None,
                        price_basis: PriceBasis::default(),
                    };
                    let tape_res =
                        archive_window_tape(&c, &window, capital, limits, args.universe_size);
                    let (Some(tape), _win_report) = (match tape_res {
                        Ok(v) => v,
                        Err(e) => {
                            errors.lock().unwrap().push(format!("{day}: {}", e.code()));
                            continue;
                        }
                    }) else {
                        errors.lock().unwrap().push(format!("{day}: empty_tape"));
                        continue;
                    };
                    let events_iter = match tape.events() {
                        Ok(ev) => ev,
                        Err(e) => {
                            errors.lock().unwrap().push(format!("{day}: {e}"));
                            continue;
                        }
                    };
                    let mut candidates: Vec<replay::Candidate<'_>> = strategies
                        .iter()
                        .map(|s| replay::Candidate {
                            source: &s.source,
                            parameters: replay::Parameters {
                                version: 1,
                                capital: Some(capital),
                                costs: Some(costs.clone()),
                                sizing: Some(sizing.clone()),
                                exit_policy: None,
                                risk_policy: None,
                                params: s.params.clone(),
                                top_n: 20,
                                decision_latency_ms: args.decision_latency_ms,
                                from_ms: None,
                                to_ms: None,
                            },
                        })
                        .collect();
                    let compared = match replay::run_candidates(
                        &worker_cfg,
                        &mut candidates,
                        &tape.manifest,
                        replay::EventSource::archive(events_iter),
                        &|| None,
                    ) {
                        Ok(c) => c,
                        Err(e) => {
                            errors.lock().unwrap().push(format!("{day}: {e}"));
                            continue;
                        }
                    };
                    let mut map = aggs.lock().unwrap();
                    for (s, outcome) in strategies.iter().zip(compared.outcomes) {
                        let agg = map.get_mut(&s.name).unwrap();
                        match outcome {
                            replay::CandidateOutcome::Report(report) => {
                                let sum = &report["summary"];
                                let trades = sum["trades"].as_u64().unwrap_or(0);
                                let wins = sum["wins"].as_u64().unwrap_or(0);
                                let net = dec(&sum["net_pnl"]);
                                let fees = dec(&sum["fees"]);
                                let dd = dec(&sum["worst_drawdown"]);
                                let open = sum["open_positions"].as_u64().unwrap_or(0);
                                let calls = report["tape"]["strategy_calls"].as_u64().unwrap_or(0);
                                let fails: u64 = report["strategy_failures"]
                                    .as_object()
                                    .map_or(0, |m| m.values().filter_map(Value::as_u64).sum());
                                agg.sessions += 1;
                                if net > 0.0 {
                                    agg.pos_sessions += 1;
                                } else if net < 0.0 {
                                    agg.neg_sessions += 1;
                                }
                                agg.trades += trades;
                                agg.wins += wins;
                                agg.net_pnl += net;
                                agg.fees += fees;
                                if dd > agg.worst_dd_rupees {
                                    agg.worst_dd_rupees = dd;
                                }
                                agg.calls += calls;
                                agg.failures += fails;
                                agg.open_end += open;
                                agg.per_session.insert(
                                    day.to_string(),
                                    json!({
                                        "net_pnl": (net * 100.0).round() / 100.0,
                                        "trades": trades,
                                        "wins": wins,
                                        "fees": (fees * 100.0).round() / 100.0,
                                        "worst_dd": (dd * 100.0).round() / 100.0,
                                        "open_end": open,
                                        "failures": fails,
                                    }),
                                );
                            }
                            replay::CandidateOutcome::Failed(code) => {
                                agg.failures += 1;
                                agg.per_session
                                    .insert(day.to_string(), json!({"error": code}));
                            }
                        }
                    }
                }
            });
        }
    });

    let errs = errors.into_inner().unwrap();
    for e in &errs {
        eprintln!("session_error: {e}");
    }
    let map = aggs.into_inner().unwrap();
    let mut rows: Vec<_> = map.into_iter().collect();
    rows.sort_by(|a, b| {
        b.1.net_pnl
            .partial_cmp(&a.1.net_pnl)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    println!(
        "| Strategy | Net P&L ₹ | Ret bps | Trades | Win% | MaxDD bps | Fees ₹ | S+/S- | Open | Fail |"
    );
    println!("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
    let mut json_rows = Vec::new();
    for (name, a) in &rows {
        let ret_bps = (a.net_pnl / capital_f64 * 10_000.0).round() as i64;
        let dd_bps = (a.worst_dd_rupees / capital_f64 * 10_000.0).round() as i64;
        let win_pct = if a.trades > 0 {
            a.wins as f64 / a.trades as f64 * 100.0
        } else {
            0.0
        };
        println!(
            "| `{name}` | {:+.2} | {:+} | {} | {:.1}% | {} | {:.2} | {}/{} | {} | {} |",
            a.net_pnl,
            ret_bps,
            a.trades,
            win_pct,
            dd_bps,
            a.fees,
            a.pos_sessions,
            a.neg_sessions,
            a.open_end,
            a.failures
        );
        json_rows.push(json!({
            "strategy": name,
            "sessions": a.sessions,
            "pos_sessions": a.pos_sessions,
            "neg_sessions": a.neg_sessions,
            "net_pnl": (a.net_pnl * 100.0).round() / 100.0,
            "return_bps": ret_bps,
            "trades": a.trades,
            "wins": a.wins,
            "win_pct": (win_pct * 10.0).round() / 10.0,
            "worst_dd_bps": dd_bps,
            "fees": (a.fees * 100.0).round() / 100.0,
            "calls": a.calls,
            "failures": a.failures,
            "open_end": a.open_end,
            "per_session": a.per_session,
        }));
    }
    eprintln!(
        "quote_bench_done strategies={} sessions={} elapsed={:.1}s",
        rows.len(),
        args.sessions.len(),
        started.elapsed().as_secs_f64()
    );
    if let Some(out) = &args.output {
        if let Some(parent) = out.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(
            out,
            serde_json::to_vec_pretty(&json!({
                "capital": capital,
                "universe_size": args.universe_size,
                "decision_latency_ms": args.decision_latency_ms,
                "sessions": args.sessions,
                "errors": errs,
                "results": json_rows,
            }))?,
        )?;
    }
    Ok(())
}
