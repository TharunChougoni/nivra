//! Reproducible local live-bot simulation and tick-to-order latency harness.
//! Drives the real `market_feed::Cache`, `Link::ingest`, `Worker::snapshot_at`,
//! `Observation` encoding, hardened `nivra strategy-worker` IPC (`vwap_trend`
//! and `nifty_option_orb_vwap`), and SQLite paper book validation & commit
//! (`Portfolio` + `strategy_action` + `strategy_call_timing`), the durable
//! market-archive spool every pushed receipt is staged in before the book can
//! act on it, and the dashboard summary publisher, with no network or broker
//! access. Paper only. Run it with `TMPDIR` on the paper host's disk class:
//! on tmpfs every `fsync` is free and the staging numbers mean nothing.
use super::{
    Config, MarketArchiveSettings, Result,
    controller_events::{Event, Inbox},
    market_archive::capture::Writer as ArchiveWriter,
    market_feed::{
        self, Demand, Mode, Settings,
        sim::{SimFeedSetup, SimFeeder},
    },
    open_book,
    options::{SpotQuote, strategy_view::OptionView},
    strategy::{
        WorkerConfig,
        selection::{Selection, executable},
    },
    strategy_library::{Library, choice::ChoicePolicy},
    wide::{
        IndexContext, observe_feature, persist,
        strategy_run::{Frozen, StrategyRun},
    },
};
use clap::Args as ClapArgs;
use nivra_core::{
    decision::{ProtectionReceipt, apply_protection_receipt},
    execution::{Instrument, Portfolio, Quote, Scanner},
    feature_store::FeatureStore,
    finance::{Amount, Price},
    market::{InstrumentKind, MAX_FINANCIAL_AGE_MS, OptionCatalog, OptionContract},
    sleeve::{Allocation, Sleeve},
    time::ExchangeDate,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const NIFTY_SPOT_KEY: &str = "NSE_INDEX|Nifty 50";
const NIFTY_CALL_ATM: &str = "NSE_FO|26000CE";
const MINUTE_MS: i64 = 60_000;

#[derive(ClapArgs, Clone, Debug)]
pub(crate) struct Args {
    /// Duration of the paced market-feed burst, in seconds.
    #[arg(long, default_value_t = 6)]
    pub duration_secs: u64,
    /// Synthetic market feed rate across LTPC and Full sockets, in ticks/s.
    #[arg(long, default_value_t = 540)]
    pub rate: usize,
    /// Number of cash equities streamed on the LTPC socket.
    #[arg(long, default_value_t = 2_000)]
    pub names: usize,
    /// Number of shortlist cash equities streamed in Full depth mode.
    #[arg(long, default_value_t = 20)]
    pub full: usize,
    /// Optional path to write the full JSON metrics report.
    #[arg(long)]
    pub json: Option<PathBuf>,
}

struct Stats {
    samples: Vec<u64>,
}

impl Stats {
    fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }

    fn push(&mut self, value: u64) {
        self.samples.push(value);
    }

    fn summary_ms(&self) -> Value {
        if self.samples.is_empty() {
            return json!({"n": 0, "p50_ms": null, "p95_ms": null, "p99_ms": null, "max_ms": null});
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let pct = |p: usize| -> f64 {
            let idx = (sorted.len().saturating_mul(p).div_ceil(100)).saturating_sub(1);
            sorted[idx] as f64 / 1000.0
        };
        let max_ms = *sorted.last().unwrap_or(&0) as f64 / 1000.0;
        json!({
            "n": sorted.len(),
            "p50_ms": round3(pct(50)),
            "p95_ms": round3(pct(95)),
            "p99_ms": round3(pct(99)),
            "max_ms": round3(max_ms),
        })
    }

    fn format_ms(&self) -> String {
        if self.samples.is_empty() {
            return "n=0".into();
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let pct = |p: usize| -> f64 {
            let idx = (sorted.len().saturating_mul(p).div_ceil(100)).saturating_sub(1);
            sorted[idx] as f64 / 1000.0
        };
        let max_ms = *sorted.last().unwrap_or(&0) as f64 / 1000.0;
        format!(
            "n={:<4} p50={:>7.3}ms  p95={:>7.3}ms  p99={:>7.3}ms  max={:>7.3}ms",
            sorted.len(),
            pct(50),
            pct(95),
            pct(99),
            max_ms,
        )
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn thread_cpu_ns() -> u64 {
    fs::read_to_string("/proc/thread-self/schedstat")
        .ok()
        .and_then(|s| s.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn self_peak_rss_kib() -> u64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|line| line.strip_prefix("VmHWM:"))?
                .trim()
                .strip_suffix(" kB")?
                .trim()
                .parse()
                .ok()
        })
        .unwrap_or(0)
}

fn process_cpu_us() -> u64 {
    let Ok(stat) = fs::read_to_string("/proc/self/stat") else {
        return 0;
    };
    let Some(after_comm) = stat.rfind(')').map(|i| &stat[i + 1..]) else {
        return 0;
    };
    let mut fields = after_comm.split_whitespace();
    // After ')': field 0 is state (3rd overall), utime is 11 (14th), stime is 12 (15th).
    let utime: u64 = fields.nth(11).and_then(|s| s.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    // Linux USER_HZ is 100 ticks/sec (10_000 us/tick).
    utime.saturating_add(stime).saturating_mul(10_000)
}

/// Build a self-contained paper `Config` in `dir` from the shipped example.
fn sim_config(dir: &Path) -> Result<Config> {
    let mut raw: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/paper-current.example.json"
    ))?;
    let obj = raw.as_object_mut().ok_or("live_sim_config_invalid")?;
    obj.insert("session".into(), json!("2026-10-16"));
    obj.insert("previous_session".into(), json!("2026-10-15"));
    obj.insert("directory".into(), json!(dir));
    obj.insert("sessions_root".into(), json!(dir.join("sessions")));
    obj.remove("market_archive");
    obj.remove("planner_config");
    obj.insert("token_file".into(), json!(dir.join("unused-token")));
    obj.insert(
        "dashboard_token_file".into(),
        json!(dir.join("unused-dashboard-token")),
    );
    obj.insert("read_journal".into(), json!(dir.join("unused-journal")));
    obj.insert("read_journal_device".into(), json!(1));
    obj.insert("read_journal_inode".into(), json!(1));
    obj.insert("capital".into(), json!("600000"));
    obj.insert(
        "sleeves".into(),
        json!({
            "cash": {
                "capital": "500000",
                "risk_per_trade_bps": 50,
                "max_position_bps": 4000,
                "max_positions": 3,
                "min_order_rupees": "200"
            },
            "options": {
                "capital": "100000",
                "risk_per_trade_bps": 3000,
                "max_position_bps": 10000,
                "max_positions": 1,
                "min_order_rupees": "200"
            }
        }),
    );
    obj.insert("history_preparation_enabled".into(), json!(false));
    obj.insert(
        "index_feeds".into(),
        json!({ "enabled": true, "keys": [NIFTY_SPOT_KEY] }),
    );
    obj.insert(
        "nifty_options".into(),
        json!({ "enabled": true, "underlying_key": NIFTY_SPOT_KEY }),
    );
    Ok(serde_json::from_value(raw)?)
}

fn option_catalog() -> OptionCatalog {
    let contract = |strike: u64, option: InstrumentKind| OptionContract {
        key: format!(
            "NSE_FO|{strike}{}",
            if option == InstrumentKind::Call {
                "CE"
            } else {
                "PE"
            }
        ),
        symbol: format!("NIFTY {strike}"),
        underlying_key: NIFTY_SPOT_KEY.into(),
        underlying_symbol: "NIFTY".into(),
        expiry: ExchangeDate::parse("2026-10-20").expect("expiry"),
        strike: Price::parse(&strike.to_string()).expect("strike"),
        option,
        lot_size: 65,
        tick: Price::parse("0.05").expect("tick"),
        freeze_quantity: Some(1800),
        weekly: true,
    };
    OptionCatalog::try_new(
        ExchangeDate::parse("2026-10-16").expect("session"),
        NIFTY_SPOT_KEY,
        "NIFTY",
        ExchangeDate::parse("2026-10-20").expect("expiry"),
        Price::parse("26000").expect("spot"),
        [25_800, 25_900, 26_000, 26_100, 26_200]
            .into_iter()
            .flat_map(|strike| {
                [
                    contract(strike, InstrumentKind::Call),
                    contract(strike, InstrumentKind::Put),
                ]
            }),
    )
    .expect("option catalog")
}

/// 1-minute Nifty spot close offsets (in bps from 26,000) that form a clean
/// 15-minute opening range followed by an upside breakout for `nifty_option_orb_vwap`.
fn nifty_orb_closes() -> Vec<f64> {
    let mut path = Vec::with_capacity(45);
    path.extend([0., 3., 6., 8., 9., 10., 8., 6., 4., 2., 0., -2., 0., 2., 4.]);
    path.extend([4.; 24]);
    path.extend([5., 6., 8., 10., 12., 15.]);
    path
}

fn session_open_ms() -> i64 {
    chrono::NaiveDate::from_ymd_opt(2026, 10, 16)
        .expect("date")
        .and_hms_opt(9, 15, 0)
        .expect("time")
        .and_local_timezone(nivra_core::time::ist_offset())
        .single()
        .expect("ist")
        .timestamp_millis()
}

struct SleeveMetrics {
    ipc_us: Stats,
    commit_action_us: Stats,
    commit_noop_us: Stats,
    obs_prep_us: Stats,
    tick_to_order_us: Stats,
    vm_call_us: Stats,
    calls: u64,
    action_cycles: u64,
    noop_cycles: u64,
}

impl SleeveMetrics {
    fn new() -> Self {
        Self {
            ipc_us: Stats::new(),
            commit_action_us: Stats::new(),
            commit_noop_us: Stats::new(),
            obs_prep_us: Stats::new(),
            tick_to_order_us: Stats::new(),
            vm_call_us: Stats::new(),
            calls: 0,
            action_cycles: 0,
            noop_cycles: 0,
        }
    }
}

struct SleeveTracker {
    pending_tick_at: Option<Instant>,
    call_tick_at: Option<Instant>,
    call_submitted_at: Option<Instant>,
    metrics: SleeveMetrics,
}

impl SleeveTracker {
    fn new() -> Self {
        Self {
            pending_tick_at: None,
            call_tick_at: None,
            call_submitted_at: None,
            metrics: SleeveMetrics::new(),
        }
    }
}

pub(crate) fn run(args: &Args) -> ExitCode {
    match execute(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("live_sim_failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(args: &Args) -> Result<()> {
    if args.duration_secs == 0 || args.duration_secs > 120 {
        return Err("duration_secs must be between 1 and 120".into());
    }
    if args.rate == 0 || args.names < args.full || args.full == 0 {
        return Err("invalid simulation dimensions (need rate>0, names>=full>0)".into());
    }

    let dir = tempfile::tempdir()?;
    let c = sim_config(dir.path())?;
    let mut db = open_book(&c)?;
    // The durable spool the controller stages pushed receipts in. Its archive
    // has no password file, so the replay worker stays offline and every
    // staged receipt is still in the spool when the run ends.
    let spool_dir = dir.path().join("archive-spool");
    fs::create_dir_all(&spool_dir)?;
    let mut archive = ArchiveWriter::start(
        &spool_dir,
        &dir.path().join("sessions"),
        MarketArchiveSettings {
            url: "postgresql://nivra@127.0.0.1:1/nivra".into(),
            password_file: dir.path().join("archive-password-absent"),
            retention: Default::default(),
        },
    )?;

    // Build cash instruments (2,000) and Nifty option chain (10).
    let cash_instruments: Vec<Instrument> = (0..args.names)
        .map(|n| Instrument {
            key: format!("NSE_EQ|SIM{n:04}"),
            symbol: format!("SIM{n:04}"),
            series: "EQ".into(),
            tick: Price::parse("0.05").expect("tick"),
            etf: false,
        })
        .collect();
    let cash_keys: Vec<String> = cash_instruments.iter().map(|i| i.key.clone()).collect();
    let shortlist_keys: BTreeSet<String> = cash_keys.iter().take(args.full).cloned().collect();
    let catalog = option_catalog();
    let option_instruments: Vec<Instrument> = catalog
        .contracts
        .values()
        .map(|contract| Instrument {
            key: contract.key.clone(),
            symbol: contract.symbol.clone(),
            series: match contract.option {
                InstrumentKind::Call => "CE".into(),
                _ => "PE".into(),
            },
            tick: contract.tick,
            etf: false,
        })
        .collect();
    let option_keys: BTreeSet<String> = option_instruments.iter().map(|i| i.key.clone()).collect();

    let mut instrument_index: BTreeMap<String, Instrument> = BTreeMap::new();
    for inst in cash_instruments.iter().chain(&option_instruments) {
        instrument_index.insert(inst.key.clone(), inst.clone());
    }

    // Seed funded paper Portfolio with production fee schedules.
    let open_ms = session_open_ms();
    let closes = nifty_orb_closes();
    let base_now = open_ms + closes.len() as i64 * MINUTE_MS + 5_000;
    let mut p = Portfolio::with_allocations(vec![
        Allocation {
            at_ms: open_ms,
            sleeve: Sleeve::Cash,
            amount: Amount::parse("500000")?,
            reason: "live_sim_initial".into(),
        },
        Allocation {
            at_ms: open_ms,
            sleeve: Sleeve::Options,
            amount: Amount::parse("100000")?,
            reason: "live_sim_initial".into(),
        },
    ]);
    p.model_led = true;
    p.settings = c.execution.clone();
    p.sizing = Some(c.sleeves.policies());
    p.costs = c.paper_costs.clone();
    p.fee_schedule = Some(c.fee_schedule()?);
    p.options = Some(catalog.clone());
    persist(&mut db, &c, &p, base_now, None, None, "live_sim_init")?;

    // Seed Scanner and FeatureStores with realistic intraday history.
    let mut scan = Scanner {
        settings: c.execution.clone(),
        ..Scanner::default()
    };
    let settings = Settings {
        mode: Mode::Ltpc,
        depth_mode: "full".into(),
        max_connections: 2,
        shortlist_size: args.full,
        ..Settings::default()
    };
    let mut cash_features = FeatureStore::new(Default::default())?;
    cash_features.reset_for_session_at(c.session, Some(base_now), Some(open_ms));
    let mut index_features = FeatureStore::new(Default::default())?;
    index_features.reset_for_session_at(c.session, Some(base_now), Some(open_ms));

    // Seed Nifty 50 1-minute bars up to base_now for `nifty_option_orb_vwap`.
    let spot_at_bps = |bps: f64| ((26_000.0 * (1.0 + bps / 1e4)) * 20.0).round() / 20.0;
    let mut open_spot = spot_at_bps(closes[0]);
    for (minute, close_bps) in closes.iter().enumerate() {
        let at = open_ms + minute as i64 * MINUTE_MS;
        index_features.observe(NIFTY_SPOT_KEY, open_spot, at + 1_000)?;
        open_spot = spot_at_bps(*close_bps);
        index_features.observe(NIFTY_SPOT_KEY, open_spot, at + 59_000)?;
    }
    let last_spot = spot_at_bps(*closes.last().unwrap_or(&15.0) + 1.5);
    index_features.observe(NIFTY_SPOT_KEY, last_spot, base_now - 200)?;
    let mut index_context = IndexContext::default();
    index_context.refresh(
        NIFTY_SPOT_KEY,
        &market_feed::Point {
            price: Price::parse(&format!("{last_spot:.2}"))?,
            source: base_now - 200,
            receipt: base_now - 200,
            sequence: 0,
            last_trade: base_now - 200,
            prior_close: Some(Price::parse("26000")?),
            depth: None,
            open_interest: None,
            buy_quantity: None,
            sell_quantity: None,
        },
    );

    // Seed cash equity lookback samples spaced by `history_sample_interval_ms`:
    // shortlist rising above VWAP 100.00 with realistic volatility (~18 bps)
    // and upper range position; rest flat at 100.
    let hist_step = c.execution.history_sample_interval_ms.max(60_000);
    let rising_path = [
        "99.40", "99.65", "99.55", "99.85", "99.80", "100.10", "100.05", "100.35",
    ];
    let flat_price = Price::parse("100.00")?;
    for (idx, inst) in cash_instruments.iter().enumerate() {
        if idx < args.full {
            for (step, raw_price) in rising_path.iter().enumerate() {
                let ts = base_now - (rising_path.len() - step) as i64 * hist_step;
                scan.observe_price(
                    ts,
                    &inst.key,
                    Price::parse(raw_price)?,
                    ts - 5,
                    ts,
                    i64::MAX,
                    None,
                )?;
            }
        } else {
            for step in 0..4 {
                let ts = base_now - (4 - step) as i64 * hist_step;
                scan.observe_price(ts, &inst.key, flat_price, ts - 5, ts, i64::MAX, None)?;
            }
        }
        if let Some(sample) = scan.samples.get_mut(&inst.key) {
            sample.price_kind = Some("ltpc".into());
            sample.scan_activity = Some(base_now);
            sample.fresh_for_ms = Some(settings.scan_activity_timeout_ms);
        }
    }
    // Seed initial fresh option depth so `OptionView::capture` is immediately valid.
    for inst in &option_instruments {
        let sample = scan.samples.entry(inst.key.clone()).or_default();
        sample.executable = Some(Quote {
            bid: Price::parse("100.00")?,
            ask: Price::parse("100.20")?,
            bid_units: 650,
            deeper_bids: Vec::new(),
            ask_units: 260,
            source: base_now - 100,
            receipt: base_now - 100,
        });
        sample.open_interest = Some(4_250_000);
    }

    // Build shared Inbox, synthetic local market_feed Worker + SimFeeder, and
    // real hardened StrategyRun executors (`vwap_trend` and `nifty_option_orb_vwap`).
    let inbox = Inbox::new();
    let (worker, mut feeder) = SimFeeder::new(SimFeedSetup {
        cash_keys: cash_keys.clone(),
        shortlist_keys: shortlist_keys.clone(),
        option_keys: option_keys.clone(),
        index_key: NIFTY_SPOT_KEY.into(),
        now_ms: base_now,
        settings: settings.clone(),
        notify: inbox.notify(),
    });

    let library_dir = c.directory.join("strategy-library");
    let mut cash_run = StrategyRun::new(
        Library::at(library_dir.clone()),
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: Sleeve::Cash,
            fallback: vec!["vwap_trend".into()],
            ..Default::default()
        },
        Some(inbox.notify()),
    );
    let mut option_run = StrategyRun::new(
        Library::at(library_dir),
        WorkerConfig::default(),
        ChoicePolicy {
            sleeve: Sleeve::Options,
            fallback: vec!["nifty_option_orb_vwap".into()],
            ..Default::default()
        },
        Some(inbox.notify()),
    );

    // Warm-start both hardened `nivra strategy-worker` child processes before
    // timing begins.
    let startup_begin = Instant::now();
    let mut cash_ready = false;
    let mut option_ready = false;
    while !(cash_ready && option_ready) {
        if startup_begin.elapsed() > Duration::from_secs(10) {
            return Err("live_sim_worker_startup_timeout".into());
        }
        if !cash_ready {
            cash_ready = cash_run.ready(&db, &c, base_now)?.is_some();
        }
        if !option_ready {
            option_ready = option_run.ready(&db, &c, base_now)?.is_some();
        }
        if !(cash_ready && option_ready) {
            let _ = inbox.wait(Duration::from_millis(5));
        }
    }
    let startup_ms = startup_begin.elapsed().as_secs_f64() * 1000.0;

    // Initial selection refresh before starting the feed burst.
    let mut selection = Selection::default();
    selection.refresh(
        &scan,
        base_now,
        cash_run.screen(),
        &BTreeSet::new(),
        cash_keys.iter().take(args.full).map(String::as_str),
        args.full,
    );

    // Shared coordination between feed reader and controller threads.
    let sim_start = Instant::now();
    let sim_now = || base_now + sim_start.elapsed().as_millis() as i64;
    let duration = Duration::from_secs(args.duration_secs);
    let sim_end = sim_start + duration;
    let total_ticks = args.rate.saturating_mul(args.duration_secs as usize);

    // Exact arrival timestamps for Full depth ticks (key, receipt_ms) -> Instant.
    let tick_arrivals: Arc<Mutex<BTreeMap<(String, i64), Instant>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let held_shared: Arc<Mutex<BTreeSet<String>>> = Arc::new(Mutex::new(BTreeSet::new()));

    let reader_arrivals = Arc::clone(&tick_arrivals);
    let reader_held = Arc::clone(&held_shared);
    let reader_cash_keys = cash_keys.clone();
    let reader_option_keys: Vec<String> = option_keys.iter().cloned().collect();
    let reader_full_count = args.full;
    let reader_names = args.names;
    let reader_rate = args.rate;

    // Spawn the 540 ticks/s synthetic feed reader thread.
    let reader = thread::Builder::new()
        .name("live-sim-feed".into())
        .spawn(move || {
            let thread_cpu_start = thread_cpu_ns();
            let mut ingest_us = Stats::new();
            let mut encode_cpu_ns: u64 = 0;
            let mut ingest_cpu_ns: u64 = 0;
            let mut ltpc_sent: u64 = 0;
            let mut full_cash_sent: u64 = 0;
            let mut full_option_sent: u64 = 0;
            let mut spot_sent: u64 = 0;
            let mut held_ticks_seen: BTreeMap<String, u32> = BTreeMap::new();
            let mut late_ticks: u64 = 0;

            for n in 0..total_ticks {
                let deadline = sim_start + Duration::from_secs_f64(n as f64 / reader_rate as f64);
                let now_inst = Instant::now();
                if let Some(wait) = deadline.checked_duration_since(now_inst) {
                    thread::sleep(wait);
                } else if now_inst.saturating_duration_since(deadline) > Duration::from_millis(5) {
                    late_ticks += 1;
                }

                let receipt = base_now + sim_start.elapsed().as_millis() as i64;
                let source = receipt - 1;

                // Mix at 540 ticks/s:
                // - every 15th tick (~36/s): Full depth cash equity (shortlist/held)
                // - every 30th tick offset 7 (~18/s): Full depth Nifty option chain
                // - every 90th tick offset 3 (~6/s): LTPC Nifty 50 spot
                // - remaining (~480/s): LTPC cash universe across all 2,000 names
                let enc_cpu0 = thread_cpu_ns();
                let (is_full, key_for_arrival, payload) = if n % 15 == 0 {
                    let idx = (n / 15) % reader_full_count;
                    let key = &reader_cash_keys[idx];
                    let is_held = reader_held.lock().map(|h| h.contains(key)).unwrap_or(false);
                    let (ltp, bid, ask) = if is_held {
                        let count = held_ticks_seen.entry(key.clone()).or_insert(0);
                        *count += 1;
                        if *count >= 2 {
                            // Hit target exit so protection closes the position and frees a slot.
                            *count = 0;
                            (102.55, 102.50, 102.55)
                        } else {
                            (100.40, 100.35, 100.40)
                        }
                    } else {
                        held_ticks_seen.remove(key);
                        // Gentle deterministic wiggle within vwap_trend band (+25..+45 bps).
                        let bump = ((n / 15) % 4) as f64 * 0.05;
                        let bid = 100.25 + bump;
                        let ask = 100.30 + bump;
                        (ask, bid, ask)
                    };
                    full_cash_sent += 1;
                    let bytes = SimFeeder::encode_full(
                        key,
                        ltp,
                        100.00,
                        bid,
                        ask,
                        2_000,
                        2_000,
                        100.00,
                        1_500_000 + n as i64 * 10,
                        0.0,
                        source,
                    );
                    (true, Some(key.clone()), bytes)
                } else if n % 30 == 7 {
                    let idx = (n / 30) % reader_option_keys.len();
                    let key = &reader_option_keys[idx];
                    let is_held = reader_held.lock().map(|h| h.contains(key)).unwrap_or(false);
                    let (ltp, bid, ask) = if is_held && n > total_ticks / 2 {
                        // Trigger protective stop exit halfway through the run.
                        (80.00, 79.90, 80.10)
                    } else {
                        let bump = ((n / 30) % 3) as f64 * 0.05;
                        (100.10 + bump, 100.00 + bump, 100.20 + bump)
                    };
                    full_option_sent += 1;
                    let bytes = SimFeeder::encode_full(
                        key,
                        ltp,
                        100.0,
                        bid,
                        ask,
                        650,
                        260,
                        99.0,
                        500_000 + n as i64 * 5,
                        4_250_000.0,
                        source,
                    );
                    (true, Some(key.clone()), bytes)
                } else if n % 90 == 3 {
                    let wiggle = ((n / 90) % 3) as f64 * 0.15;
                    spot_sent += 1;
                    let bytes = SimFeeder::encode_ltpc(
                        NIFTY_SPOT_KEY,
                        last_spot + wiggle,
                        26_000.0,
                        source,
                    );
                    (false, None, bytes)
                } else {
                    let idx = reader_full_count
                        + (n % reader_names.saturating_sub(reader_full_count).max(1));
                    let key = &reader_cash_keys[idx.min(reader_names - 1)];
                    let ltp = 99.95 + (n % 3) as f64 * 0.05;
                    ltpc_sent += 1;
                    let bytes = SimFeeder::encode_ltpc(key, ltp, 100.00, source);
                    (false, None, bytes)
                };
                encode_cpu_ns += thread_cpu_ns().saturating_sub(enc_cpu0);

                let arrival = Instant::now();
                if let Some(key) = key_for_arrival
                    && let Ok(mut map) = reader_arrivals.lock()
                {
                    if map.len() > 512 {
                        let cutoff = receipt - 5_000;
                        map.retain(|(_, ts), _| *ts >= cutoff);
                    }
                    map.insert((key, receipt), arrival);
                }

                let ing_cpu0 = thread_cpu_ns();
                let ing_wall0 = Instant::now();
                if is_full {
                    feeder.ingest_full(&payload, receipt);
                } else {
                    feeder.ingest_ltpc(&payload, receipt);
                }
                ingest_us.push(ing_wall0.elapsed().as_micros() as u64);
                ingest_cpu_ns += thread_cpu_ns().saturating_sub(ing_cpu0);
            }

            let reader_cpu_ns = thread_cpu_ns().saturating_sub(thread_cpu_start);
            let (ticks_ingested, ticks_invalid) = feeder.counts();
            (
                reader_cpu_ns,
                encode_cpu_ns,
                ingest_cpu_ns,
                ingest_us,
                ticks_ingested,
                ticks_invalid,
                ltpc_sent,
                full_cash_sent,
                full_option_sent,
                spot_sent,
                late_ticks,
            )
        })?;

    // Controller hot loop.
    let proc_cpu_start = process_cpu_us();
    let controller_cpu_start = thread_cpu_ns();
    let mut snapshot_total_us = Stats::new();
    let mut snapshot_only_us = Stats::new();
    let mut observe_cache_us = Stats::new();
    let mut selection_refresh_us = Stats::new();
    let mut protection_commit_us = Stats::new();
    let mut archive_stage_us = Stats::new();
    let mut quote_age_at_apply_us = Stats::new();
    let mut dashboard_publish_us = Stats::new();
    let mut archive_envelopes: u64 = 0;
    let mut archive_stage_failures: u64 = 0;
    let mut archive_feed_dropped: u64 = 0;
    let mut cash_tracker = SleeveTracker::new();
    let mut option_tracker = SleeveTracker::new();
    let mut cash_pushed_clocks: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    let mut protection_exits: u64 = 0;
    let mut refreshes: u64 = 0;
    let mut feed_events: u64 = 0;
    let mut strategy_events: u64 = 0;
    let mut last_held_keys: BTreeSet<String> = BTreeSet::new();
    let mut last_action_rows: u64 = 0;

    let mut next_refresh = sim_start + Duration::from_secs(1);
    let drain_deadline = sim_end + Duration::from_millis(500);

    loop {
        let now_inst = Instant::now();
        let active_burst = now_inst < sim_end;
        if !active_burst
            && !cash_run.has_call()
            && !option_run.has_call()
            && now_inst >= sim_end + Duration::from_millis(50)
        {
            break;
        }
        if now_inst >= drain_deadline {
            break;
        }

        // 1 Hz periodic feed snapshot, universe scan update, and selection refresh.
        if active_burst && now_inst >= next_refresh {
            let t0 = Instant::now();
            let now_ms = sim_now();
            let snapshot = worker.snapshot_at(now_ms)?;
            let t_snap = t0.elapsed().as_micros() as u64;

            let t1 = Instant::now();
            market_feed::observe_cache(
                &mut scan,
                &cash_instruments,
                &snapshot.points,
                &settings,
                snapshot.now,
                snapshot.activity,
                Some(&mut cash_features),
            )?;
            let t_obs = t1.elapsed().as_micros() as u64;

            let t2 = Instant::now();
            let held_set: BTreeSet<String> = p.positions.keys().cloned().collect();
            selection.refresh(
                &scan,
                snapshot.now,
                cash_run.screen(),
                &held_set,
                cash_keys.iter().take(args.full).map(String::as_str),
                args.full.saturating_sub(held_set.len()),
            );
            let t_sel = t2.elapsed().as_micros() as u64;

            snapshot_only_us.push(t_snap);
            observe_cache_us.push(t_obs);
            selection_refresh_us.push(t_sel);
            snapshot_total_us.push(t0.elapsed().as_micros() as u64);
            refreshes += 1;

            // The maintenance pass publishes the dashboard summary from the
            // controller thread; only the hand-off is timed, not the view.
            let view = json!({
                "paper_only": true,
                "live_enabled": false,
                "as_of_ms": snapshot.now,
                "status": "strategy_execution_active",
                "portfolio": &p,
                "ranking": scan.ranking.iter().take(10).collect::<Vec<_>>(),
                "discovery": {
                    "prospects": selection.keys().iter().map(|key| json!({
                        "instrument_key": key,
                        "sample": scan.samples.get(key.as_str()),
                    })).collect::<Vec<_>>(),
                },
            });
            let publish_start = Instant::now();
            super::web::publish_summary(view, None);
            dashboard_publish_us.push(publish_start.elapsed().as_micros() as u64);
            next_refresh += Duration::from_secs(1);
        }

        let wait_until = if active_burst {
            next_refresh.min(sim_end)
        } else {
            drain_deadline
        };
        let timeout = wait_until
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(10));
        let events = inbox.wait(timeout);

        let strategy_event_at = Instant::now();
        if events.contains(Event::Feed) {
            feed_events += 1;
            let updates = worker.drain_depth()?;
            // Stage every accepted pushed receipt durably before the book can
            // act on it, exactly as `commit_pushed_depth` does.
            let (envelopes, dropped) = worker.drain_archive()?;
            archive_feed_dropped += dropped;
            if !envelopes.is_empty() {
                let stage_start = Instant::now();
                let staged = archive.stage_batch(&envelopes).unwrap_or(0);
                archive_stage_failures += (envelopes.len() - staged) as u64;
                archive_stage_us.push(stage_start.elapsed().as_micros() as u64);
                archive_envelopes += envelopes.len() as u64;
            }

            // 1) Held protection depth -> apply_protection_receipt + SQLite commit.
            if !updates.held.is_empty() {
                let prot_start = Instant::now();
                let mut next_p = p.clone();
                let mut newest_held = None;
                let fills_before = next_p.fills.len();
                for (key, point) in updates.held {
                    let Some(inst) = next_p.positions.get(&key).map(|pos| pos.instrument.clone())
                    else {
                        continue;
                    };
                    let now_ms = sim_now();
                    let sample = scan.samples.entry(key.clone()).or_default();
                    if !market_feed::observe_depth(sample, &inst, &point)? {
                        continue;
                    }
                    let Some(quote) = sample
                        .executable
                        .as_ref()
                        .filter(|q| q.fresh(now_ms, MAX_FINANCIAL_AGE_MS))
                        .cloned()
                    else {
                        continue;
                    };
                    let remaining = apply_protection_receipt(
                        &mut next_p,
                        ProtectionReceipt {
                            session: c.session,
                            at_ms: now_ms,
                            expiry_cutoff_minute: None,
                        },
                        BTreeMap::from([(key.clone(), quote)]),
                    )?
                    .remaining_quotes;
                    sample.executable = remaining.into_values().next();
                    newest_held = Some(point.receipt);
                }
                if let Some(receipt) = newest_held {
                    persist(
                        &mut db,
                        &c,
                        &next_p,
                        sim_now(),
                        Some(receipt),
                        None,
                        "pushed_protection",
                    )?;
                    protection_commit_us.push(prot_start.elapsed().as_micros() as u64);
                    protection_exits += (next_p.fills.len() - fills_before) as u64;
                    p = next_p;
                }
            }

            // 2) Shortlist cash prospects depth.
            let mut cash_moved = false;
            let mut cash_latest_arrival: Option<Instant> = None;
            for (key, point) in updates.prospects {
                let Some(inst) = instrument_index.get(&key) else {
                    continue;
                };
                let now_ms = sim_now();
                if market_feed::observe_point(
                    &mut scan,
                    inst,
                    &point,
                    &settings,
                    now_ms,
                    Some(point.receipt),
                )? && let Some(quote) = executable(&scan, &key, now_ms)
                {
                    cash_pushed_clocks.insert(key.clone(), (quote.source, quote.receipt));
                    if let Some(q) = scan
                        .samples
                        .get_mut(&key)
                        .and_then(|s| s.executable.as_mut())
                    {
                        p.restore_quote_depth(&key, q);
                    }
                    cash_moved = true;
                    if let Ok(map) = tick_arrivals.lock()
                        && let Some(&ts) = map.get(&(key, point.receipt))
                    {
                        cash_latest_arrival = Some(cash_latest_arrival.map_or(ts, |a| a.max(ts)));
                    }
                }
            }
            if cash_moved && active_burst {
                if let Some(ts) = cash_latest_arrival {
                    cash_tracker.pending_tick_at = Some(ts);
                }
                cash_run.request_observation();
            }

            // 3) Option chain depth.
            let mut option_moved = false;
            let mut option_latest_arrival: Option<Instant> = None;
            for (key, point) in updates.chain {
                let Some(inst) = instrument_index.get(&key) else {
                    continue;
                };
                let sample = scan.samples.entry(key.clone()).or_default();
                if market_feed::observe_depth(sample, inst, &point)? {
                    if let Some(q) = sample.executable.as_mut() {
                        p.restore_quote_depth(&key, q);
                    }
                    option_moved = true;
                    if let Ok(map) = tick_arrivals.lock()
                        && let Some(&ts) = map.get(&(key, point.receipt))
                    {
                        option_latest_arrival =
                            Some(option_latest_arrival.map_or(ts, |a| a.max(ts)));
                    }
                }
            }
            if option_moved && active_burst {
                if let Some(ts) = option_latest_arrival {
                    option_tracker.pending_tick_at = Some(ts);
                }
                option_run.request_observation();
            }
        }

        if events.contains(Event::Strategy) {
            strategy_events += 1;
        }

        // Poll both strategy executors (validates returned actions and commits to SQLite).
        for (run, tracker) in [
            (&mut cash_run, &mut cash_tracker),
            (&mut option_run, &mut option_tracker),
        ] {
            if !run.has_call() {
                continue;
            }
            let poll_start = Instant::now();
            let fills_before = p.fills.len();
            run.poll(&mut db, &c, &mut p, &mut scan, &sim_now, None)?;
            for fill in &p.fills[fills_before..] {
                if let Some(clock) = &fill.quote_clock {
                    let age_ms = fill.at.saturating_sub(clock.receipt).max(0);
                    quote_age_at_apply_us.push(age_ms as u64 * 1000);
                }
            }
            if !run.has_call() {
                let commit_us = poll_start.elapsed().as_micros() as u64;
                let finished_at = Instant::now();
                let actions_after = count_rows(&db, "strategy_action");
                let had_actions = actions_after > last_action_rows;
                last_action_rows = actions_after;
                tracker.metrics.calls += 1;
                if let Some(vm_us) = run.last_call_us() {
                    tracker.metrics.vm_call_us.push(vm_us);
                }
                if let Some(submitted) = tracker.call_submitted_at.take() {
                    let ipc_end = if events.contains(Event::Strategy) {
                        strategy_event_at
                    } else {
                        poll_start
                    };
                    tracker
                        .metrics
                        .ipc_us
                        .push(ipc_end.saturating_duration_since(submitted).as_micros() as u64);
                }
                if had_actions {
                    tracker.metrics.action_cycles += 1;
                    tracker.metrics.commit_action_us.push(commit_us);
                    if let Some(tick_at) = tracker.call_tick_at.take() {
                        tracker
                            .metrics
                            .tick_to_order_us
                            .push(finished_at.saturating_duration_since(tick_at).as_micros() as u64);
                    }
                } else {
                    tracker.metrics.noop_cycles += 1;
                    tracker.metrics.commit_noop_us.push(commit_us);
                    tracker.call_tick_at = None;
                }
            }
        }

        // Reconcile pinned held positions with market_feed::Worker & reader thread.
        let current_held: BTreeSet<String> = p.positions.keys().cloned().collect();
        if current_held != last_held_keys {
            let held_instruments: Vec<Instrument> = p
                .positions
                .values()
                .map(|pos| pos.instrument.clone())
                .collect();
            worker.set_full_demand(Demand {
                held: &held_instruments,
                extra_shadow_slots: 0,
                chain: &option_instruments,
                ranked: cash_keys.iter().take(args.full).cloned().collect(),
                tape: Vec::new(),
                notify_strategy: true,
                notify_chain: option_keys.iter().cloned().collect(),
            })?;
            if let Ok(mut shared) = held_shared.lock() {
                *shared = current_held.clone();
            }
            last_held_keys = current_held;
        }

        // Submit next cash observation when ready.
        if active_burst {
            let now_ms = sim_now();
            if let Some(top_n) = cash_run.take_observation(&db, &c, now_ms)? {
                let prep_start = Instant::now();
                let frozen = Frozen::capture(
                    &scan,
                    now_ms,
                    top_n,
                    &p,
                    &selection,
                    |key| instrument_index.get(key),
                    |key| {
                        executable(&scan, key, now_ms).is_some_and(|q| {
                            cash_pushed_clocks.get(key) == Some(&(q.source, q.receipt))
                        })
                    },
                );
                if !frozen.quotes.is_empty() {
                    cash_tracker
                        .metrics
                        .obs_prep_us
                        .push(prep_start.elapsed().as_micros() as u64);
                    cash_tracker.call_tick_at = cash_tracker.pending_tick_at.take();
                    cash_tracker.call_submitted_at = Some(Instant::now());
                    cash_run.start(frozen, &p, &sim_now);
                }
            }

            // Submit next options observation when ready.
            let now_ms = sim_now();
            if option_run.take_observation(&db, &c, now_ms)?.is_some() {
                let prep_start = Instant::now();
                if let Some(point) = worker.price(NIFTY_SPOT_KEY)? {
                    observe_feature(
                        &mut index_features,
                        NIFTY_SPOT_KEY,
                        point.price,
                        point.receipt,
                    );
                    index_context.refresh(NIFTY_SPOT_KEY, &point);
                }
                if let Some((spot_price, source_at, received_at)) =
                    index_context.point(NIFTY_SPOT_KEY)
                {
                    let spot_quote = SpotQuote {
                        key: NIFTY_SPOT_KEY.into(),
                        price: spot_price,
                        source_at,
                        received_at,
                    };
                    if let Ok(view) = OptionView::capture(
                        &catalog,
                        &scan,
                        &p,
                        &spot_quote,
                        &index_features,
                        now_ms,
                    ) {
                        let frozen = Frozen::options(&scan, now_ms, &p, view, |key| {
                            instrument_index.get(key)
                        });
                        if !frozen.quotes.is_empty() {
                            option_tracker
                                .metrics
                                .obs_prep_us
                                .push(prep_start.elapsed().as_micros() as u64);
                            option_tracker.call_tick_at = option_tracker.pending_tick_at.take();
                            option_tracker.call_submitted_at = Some(Instant::now());
                            option_run.start(frozen, &p, &sim_now);
                        }
                    }
                }
            }
        }
    }

    let wall_secs = sim_start.elapsed().as_secs_f64();
    let controller_cpu_ns = thread_cpu_ns().saturating_sub(controller_cpu_start);
    let proc_cpu_us = process_cpu_us().saturating_sub(proc_cpu_start);
    let (
        reader_cpu_ns,
        encode_cpu_ns,
        ingest_cpu_ns,
        ingest_us,
        ticks_ingested,
        ticks_invalid,
        ltpc_sent,
        full_cash_sent,
        full_option_sent,
        spot_sent,
        late_ticks,
    ) = reader.join().map_err(|_| "live_sim_reader_panicked")?;

    // Every staged receipt must be durable in the spool: the offline replay
    // worker never removed one.
    archive.stop();
    let spool_rows = rusqlite::Connection::open_with_flags(
        spool_dir.join("archive-spool.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map(|spool| count_rows(&spool, "batches"))
    .unwrap_or(0);
    let spool_journal: String = rusqlite::Connection::open_with_flags(
        spool_dir.join("archive-spool.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .and_then(|spool| spool.pragma_query_value(None, "journal_mode", |r| r.get(0)))
    .unwrap_or_default();
    let archive_staged = archive_envelopes.saturating_sub(archive_stage_failures);

    // Sample worker RSS before retiring/dropping worker processes.
    let controller_rss_kib = self_peak_rss_kib();
    let worker_rss_kib = cash_run.host_peak_rss_kib() + option_run.host_peak_rss_kib();
    let cash_status = cash_run.status(&db, &p);
    let option_status = option_run.status(&db, &p);
    let _ = cash_run.retire_call(&db, sim_now());
    let _ = option_run.retire_call(&db, sim_now());

    // Combine tick-to-order, strategy IPC, and SQLite commit distributions across both sleeves.
    let mut combined_t2o = Stats::new();
    combined_t2o
        .samples
        .extend(&cash_tracker.metrics.tick_to_order_us.samples);
    combined_t2o
        .samples
        .extend(&option_tracker.metrics.tick_to_order_us.samples);
    let mut combined_ipc = Stats::new();
    combined_ipc
        .samples
        .extend(&cash_tracker.metrics.ipc_us.samples);
    combined_ipc
        .samples
        .extend(&option_tracker.metrics.ipc_us.samples);
    let mut combined_commit = Stats::new();
    combined_commit
        .samples
        .extend(&cash_tracker.metrics.commit_action_us.samples);
    combined_commit
        .samples
        .extend(&cash_tracker.metrics.commit_noop_us.samples);
    combined_commit
        .samples
        .extend(&option_tracker.metrics.commit_action_us.samples);
    combined_commit
        .samples
        .extend(&option_tracker.metrics.commit_noop_us.samples);
    combined_commit
        .samples
        .extend(&protection_commit_us.samples);

    // Query SQLite book to prove every row really landed on disk.
    let sqlite_action_rows = count_rows(&db, "strategy_action");
    let sqlite_tick_rows = count_rows(&db, "ticks");
    let sqlite_cash_timing_rows = count_rows(&db, "strategy_call_timing");
    let sqlite_opt_timing_rows = count_rows(&db, "option_strategy_call_timing");
    let sqlite_refusal_rows = count_rows(&db, "execution_refusal");
    let action_outcomes = query_action_outcomes(&db);
    let journal_mode: String = db
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .unwrap_or_default();
    let sync_mode: i64 = db
        .pragma_query_value(None, "synchronous", |r| r.get(0))
        .unwrap_or(-1);

    let cash_fills = p
        .fills
        .iter()
        .filter(|f| Sleeve::of_key(&f.instrument.key) == Sleeve::Cash)
        .count();
    let option_fills = p
        .fills
        .iter()
        .filter(|f| Sleeve::of_key(&f.instrument.key) == Sleeve::Options)
        .count();
    let cash_failures = cash_status["failures"].as_u64().unwrap_or(0);
    let option_failures = option_status["failures"].as_u64().unwrap_or(0);
    let stale_refusals = *action_outcomes.get("stale_quote").unwrap_or(&0);
    let max_t2o_ms = combined_t2o.samples.iter().copied().max().unwrap_or(0) as f64 / 1000.0;
    let within_age_budget = max_t2o_ms < MAX_FINANCIAL_AGE_MS as f64;
    let proc_cpu_pct = (proc_cpu_us as f64 / 1e6) / wall_secs.max(1e-6) * 100.0;

    // Print concise, structured report.
    println!(
        "=== nivra-tools live-sim (paper-only, local) ===\n\
         config: duration={:.2}s rate={}/s names={} full={} options={} sqlite={}(sync={}) startup={:.1}ms\n\
         ticks:  sent={} (ltpc={} full_cash={} full_opt={} spot={}) ingested={} invalid={} late={}\n\
         events: refreshes={} feed_notifies={} strategy_notifies={}\n\
         work:   cash_calls={} (act={} noop={}) opt_calls={} (act={} noop={}) fills={} (cash={} opt={} prot_exits={})\n\
         errors: strategy_failures={} (cash={} opt={}) stale_quote_refusals={} outcomes={:?}\n\
         sqlite: strategy_action={} ticks={} timing_cash={} timing_opt={} refusals={}\n\
         archive: envelopes={} staged={} spool_rows={} stage_failures={} feed_dropped={} spool_journal={}\n\
         --- latencies (MAX_FINANCIAL_AGE={}ms, within_budget={}) ---\n\
         tick_to_order (all):     {}\n\
         quote_age_at_apply:      {}\n\
         archive_stage (drain):   {}\n\
         dashboard_publish:       {}\n\
           cash (vwap_trend):     {}\n\
           opt  (orb_vwap):       {}\n\
         strategy_ipc (all):      {}\n\
           cash IPC:              {}\n\
           cash VM only:          {}\n\
           opt  IPC:              {}\n\
           opt  VM only:          {}\n\
         sqlite_commit (all):     {}\n\
           cash action tx:        {}\n\
           cash noop timing:      {}\n\
           opt  action tx:        {}\n\
           opt  noop timing:      {}\n\
           protection tx:         {}\n\
         obs_prep cash:           {}\n\
         obs_prep opt:            {}\n\
         feed_snapshot 1Hz total: {}\n\
           snapshot_at (lock):    {}\n\
           observe_cache (2k):    {}\n\
           selection_refresh:     {}\n\
         feed_ingest (per tick):  {}\n\
         --- resources ---\n\
         cpu: controller={:.2}ms ({:.2}%) reader={:.2}ms (encode={:.2}ms ingest={:.2}ms) process={:.2}%\n\
         rss: controller_peak={:.1}MiB workers_peak={:.1}MiB total_peak={:.1}MiB",
        wall_secs,
        args.rate,
        args.names,
        args.full,
        option_instruments.len(),
        journal_mode,
        sync_mode,
        startup_ms,
        total_ticks,
        ltpc_sent,
        full_cash_sent,
        full_option_sent,
        spot_sent,
        ticks_ingested,
        ticks_invalid,
        late_ticks,
        refreshes,
        feed_events,
        strategy_events,
        cash_tracker.metrics.calls,
        cash_tracker.metrics.action_cycles,
        cash_tracker.metrics.noop_cycles,
        option_tracker.metrics.calls,
        option_tracker.metrics.action_cycles,
        option_tracker.metrics.noop_cycles,
        p.fills.len(),
        cash_fills,
        option_fills,
        protection_exits,
        cash_failures + option_failures,
        cash_failures,
        option_failures,
        stale_refusals,
        action_outcomes,
        sqlite_action_rows,
        sqlite_tick_rows,
        sqlite_cash_timing_rows,
        sqlite_opt_timing_rows,
        sqlite_refusal_rows,
        archive_envelopes,
        archive_staged,
        spool_rows,
        archive_stage_failures,
        archive_feed_dropped,
        spool_journal,
        MAX_FINANCIAL_AGE_MS,
        within_age_budget,
        combined_t2o.format_ms(),
        quote_age_at_apply_us.format_ms(),
        archive_stage_us.format_ms(),
        dashboard_publish_us.format_ms(),
        cash_tracker.metrics.tick_to_order_us.format_ms(),
        option_tracker.metrics.tick_to_order_us.format_ms(),
        combined_ipc.format_ms(),
        cash_tracker.metrics.ipc_us.format_ms(),
        cash_tracker.metrics.vm_call_us.format_ms(),
        option_tracker.metrics.ipc_us.format_ms(),
        option_tracker.metrics.vm_call_us.format_ms(),
        combined_commit.format_ms(),
        cash_tracker.metrics.commit_action_us.format_ms(),
        cash_tracker.metrics.commit_noop_us.format_ms(),
        option_tracker.metrics.commit_action_us.format_ms(),
        option_tracker.metrics.commit_noop_us.format_ms(),
        protection_commit_us.format_ms(),
        cash_tracker.metrics.obs_prep_us.format_ms(),
        option_tracker.metrics.obs_prep_us.format_ms(),
        snapshot_total_us.format_ms(),
        snapshot_only_us.format_ms(),
        observe_cache_us.format_ms(),
        selection_refresh_us.format_ms(),
        ingest_us.format_ms(),
        controller_cpu_ns as f64 / 1e6,
        (controller_cpu_ns as f64 / 1e9) / wall_secs.max(1e-6) * 100.0,
        reader_cpu_ns as f64 / 1e6,
        encode_cpu_ns as f64 / 1e6,
        ingest_cpu_ns as f64 / 1e6,
        proc_cpu_pct,
        controller_rss_kib as f64 / 1024.0,
        worker_rss_kib as f64 / 1024.0,
        (controller_rss_kib + worker_rss_kib) as f64 / 1024.0,
    );

    if let Some(path) = &args.json {
        let report = json!({
            "paper_only": true,
            "config": {
                "duration_secs": args.duration_secs,
                "rate": args.rate,
                "names": args.names,
                "full": args.full,
                "options": option_instruments.len(),
                "max_financial_age_ms": MAX_FINANCIAL_AGE_MS,
                "sqlite_journal_mode": journal_mode,
                "sqlite_synchronous": sync_mode,
                "startup_ms": round3(startup_ms),
            },
            "ticks": {
                "sent": total_ticks,
                "ltpc": ltpc_sent,
                "full_cash": full_cash_sent,
                "full_option": full_option_sent,
                "spot": spot_sent,
                "ingested": ticks_ingested,
                "invalid": ticks_invalid,
                "late": late_ticks,
            },
            "work": {
                "refreshes": refreshes,
                "feed_events": feed_events,
                "strategy_events": strategy_events,
                "cash_calls": cash_tracker.metrics.calls,
                "cash_action_cycles": cash_tracker.metrics.action_cycles,
                "cash_noop_cycles": cash_tracker.metrics.noop_cycles,
                "option_calls": option_tracker.metrics.calls,
                "option_action_cycles": option_tracker.metrics.action_cycles,
                "option_noop_cycles": option_tracker.metrics.noop_cycles,
                "fills_total": p.fills.len(),
                "cash_fills": cash_fills,
                "option_fills": option_fills,
                "protection_exits": protection_exits,
                "action_outcomes": action_outcomes,
                "strategy_failures": cash_failures + option_failures,
                "stale_quote_refusals": stale_refusals,
                "within_age_budget": within_age_budget,
                "archive": {
                    "envelopes": archive_envelopes,
                    "staged": archive_staged,
                    "spool_rows": spool_rows,
                    "stage_failures": archive_stage_failures,
                    "feed_dropped": archive_feed_dropped,
                    "spool_journal_mode": spool_journal,
                },
                "sqlite_rows": {
                    "strategy_action": sqlite_action_rows,
                    "ticks": sqlite_tick_rows,
                    "strategy_call_timing": sqlite_cash_timing_rows,
                    "option_strategy_call_timing": sqlite_opt_timing_rows,
                    "execution_refusal": sqlite_refusal_rows,
                },
            },
            "latencies": {
                "tick_to_order_all": combined_t2o.summary_ms(),
                "tick_to_order_cash": cash_tracker.metrics.tick_to_order_us.summary_ms(),
                "tick_to_order_option": option_tracker.metrics.tick_to_order_us.summary_ms(),
                "quote_age_at_apply": quote_age_at_apply_us.summary_ms(),
                "archive_stage": archive_stage_us.summary_ms(),
                "dashboard_publish": dashboard_publish_us.summary_ms(),
                "strategy_ipc_all": combined_ipc.summary_ms(),
                "strategy_ipc_cash": cash_tracker.metrics.ipc_us.summary_ms(),
                "strategy_vm_cash": cash_tracker.metrics.vm_call_us.summary_ms(),
                "strategy_ipc_option": option_tracker.metrics.ipc_us.summary_ms(),
                "strategy_vm_option": option_tracker.metrics.vm_call_us.summary_ms(),
                "sqlite_commit_all": combined_commit.summary_ms(),
                "sqlite_commit_cash_action": cash_tracker.metrics.commit_action_us.summary_ms(),
                "sqlite_commit_cash_noop": cash_tracker.metrics.commit_noop_us.summary_ms(),
                "sqlite_commit_option_action": option_tracker.metrics.commit_action_us.summary_ms(),
                "sqlite_commit_option_noop": option_tracker.metrics.commit_noop_us.summary_ms(),
                "sqlite_commit_protection": protection_commit_us.summary_ms(),
                "obs_prep_cash": cash_tracker.metrics.obs_prep_us.summary_ms(),
                "obs_prep_option": option_tracker.metrics.obs_prep_us.summary_ms(),
                "feed_snapshot_total": snapshot_total_us.summary_ms(),
                "feed_snapshot_lock": snapshot_only_us.summary_ms(),
                "feed_observe_cache": observe_cache_us.summary_ms(),
                "feed_selection_refresh": selection_refresh_us.summary_ms(),
                "feed_ingest": ingest_us.summary_ms(),
            },
            "resources": {
                "wall_secs": round3(wall_secs),
                "controller_cpu_ms": round3(controller_cpu_ns as f64 / 1e6),
                "reader_cpu_ms": round3(reader_cpu_ns as f64 / 1e6),
                "reader_encode_cpu_ms": round3(encode_cpu_ns as f64 / 1e6),
                "reader_ingest_cpu_ms": round3(ingest_cpu_ns as f64 / 1e6),
                "process_cpu_pct": round3(proc_cpu_pct),
                "controller_peak_rss_mib": round3(controller_rss_kib as f64 / 1024.0),
                "workers_peak_rss_mib": round3(worker_rss_kib as f64 / 1024.0),
                "total_peak_rss_mib": round3((controller_rss_kib + worker_rss_kib) as f64 / 1024.0),
            },
            "sample_option_key": NIFTY_CALL_ATM,
        });
        fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    }

    if ticks_invalid > 0
        || cash_failures > 0
        || option_failures > 0
        || archive_stage_failures > 0
        || spool_rows != archive_staged
    {
        return Err(format!(
            "live_sim_errors invalid_ticks={ticks_invalid} cash_failures={cash_failures} option_failures={option_failures} archive_stage_failures={archive_stage_failures} spool_rows={spool_rows} staged={archive_staged}"
        )
        .into());
    }
    Ok(())
}

fn count_rows(db: &rusqlite::Connection, table: &str) -> u64 {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
            [table],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return 0;
    }
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| {
        r.get::<_, i64>(0)
    })
    .ok()
    .and_then(|n| u64::try_from(n).ok())
    .unwrap_or(0)
}

fn query_action_outcomes(db: &rusqlite::Connection) -> BTreeMap<String, u64> {
    let exists: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='strategy_action')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return BTreeMap::new();
    }
    let Ok(mut stmt) = db.prepare("SELECT outcome, COUNT(*) FROM strategy_action GROUP BY outcome")
    else {
        return BTreeMap::new();
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))) else {
        return BTreeMap::new();
    };
    rows.flatten()
        .filter_map(|(k, v)| u64::try_from(v).ok().map(|n| (k, n)))
        .collect()
}
