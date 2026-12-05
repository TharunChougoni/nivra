use super::*;
use crate::runtime::agent::Lane;

fn registration(root: &Path, runtime: &Path) -> Registration {
    let code = root.join("analysis.py");
    let input = root.join("input.json");
    std::fs::write(&code, b"print('fixture')\n").unwrap();
    std::fs::write(&input, b"{\"fixture\":true}\n").unwrap();
    Registration {
        analysis_id: "shared_core_backtest".into(),
        dataset_id: "synthetic_no_quotes_fixture".into(),
        code_file: code,
        runtime_file: runtime.to_path_buf(),
        input_file: input,
        code_sha256: digest(b"print('fixture')\n"),
        runtime_sha256: digest(b"nivra-analysis-fixture"),
        input_sha256: digest(b"{\"fixture\":true}\n"),
        memory_bytes: 64 * 1024 * 1024,
        wall_millis: 5_000,
        limits: ResourceLimits {
            cpu_millis: 1_000,
            tasks: 2,
            workspace_bytes: 1024 * 1024,
            file_bytes: 65536,
        },
    }
}

fn settings(root: &Path, runtime: &Path) -> ResearchSettings {
    ResearchSettings {
        queue: root.join("research.sqlite"),
        stage_root: root.join("stage"),
        task_ttl_ms: default_task_ttl_ms(),
        termination_grace_ms: default_termination_grace_ms(),
        admission_limits: None,
        library_max_candidates: None,
        library_max_bytes: None,
        candidate_compute: None,
        quote_capture: None,
        registrations: vec![registration(root, runtime)],
    }
}

fn owner_fixture(root: &Path, source: &ResearchSettings) -> (Config, PlannerConfig) {
    let c = super::super::super::tests::config(root);
    let mut research = source.clone();
    research.queue = root.join("research.sqlite");
    research.stage_root = root.join("research-stage");
    let cfg = super::super::super::planner::PlannerConfig {
        research_tools: Some(research),
        ..Default::default()
    };
    (c, cfg)
}

/// A strategy replay runs in the background: wait for it and read its result.
/// Any other answer, a refusal or a queued bar job, comes back unchanged.
fn finished(c: &Config, cfg: &PlannerConfig, submitted: Value) -> Value {
    let Some(task) = submitted["task_id"].as_str().filter(|t| is_replay_job(t)) else {
        return submitted;
    };
    assert_eq!(submitted["status"], "pending", "{submitted}");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        let status = backtest_status(c, cfg, task, 1).unwrap();
        if !matches!(status["status"].as_str(), Some("queued" | "running")) {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "replay did not finish: {status}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    backtest_result(c, cfg, task, 1).unwrap()
}

fn candidate_at_on(day: &str, hour: u32, minute: u32) -> i64 {
    chrono::DateTime::parse_from_rfc3339(&format!("{day}T{hour:02}:{minute:02}:00+05:30"))
        .unwrap()
        .timestamp_millis()
}

fn candidate_at(hour: u32, minute: u32) -> i64 {
    candidate_at_on("2026-10-16", hour, minute)
}

/// A real synthetic verified universe: the three raw archives are written and
/// their exact hashes/mapping are recorded in the complete frozen manifest, so
/// the production `wide::universe::cached` reader accepts it. This is a
/// synthetic fixture, never a genuine market-instrument claim.
fn write_verified_universe(c: &Config, session: &str, file_date: &str) {
    use std::io::Write;
    let zip = |text: &str| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(text.as_bytes()).unwrap();
        encoder.finish().unwrap()
    };
    let security = zip(
        "TckrSymb,SctySrs,ISIN,NewBrdLotQty,ElgbltyNrmlMkt\nAAA,EQ,INE000000001,1,1\nBBB,EQ,INF000000002,1,1\n",
    );
    let broker = zip(
        &json!([
            {"segment":"NSE_EQ","exchange":"NSE","trading_symbol":"AAA","instrument_type":"EQ","isin":"INE000000001","instrument_key":"NSE_EQ|INE000000001","lot_size":1,"tick_size":5,"security_type":"NORMAL"},
            {"segment":"NSE_EQ","exchange":"NSE","trading_symbol":"BBB","instrument_type":"EQ","isin":"INF000000002","instrument_key":"NSE_EQ|INF000000002","lot_size":1,"tick_size":5,"security_type":"NORMAL"}
        ])
        .to_string(),
    );
    let suspended = zip("[]");
    let day: chrono::NaiveDate = file_date.parse().unwrap();
    fs::write(
        c.directory
            .join(format!("NSE_CM_security_{}.csv.gz", day.format("%d%m%Y"))),
        &security,
    )
    .unwrap();
    fs::write(c.directory.join("upstox-NSE.json.gz"), &broker).unwrap();
    fs::write(c.directory.join("upstox-suspended.json.gz"), &suspended).unwrap();
    let manifest = json!({
        "instruments":[
            {"key":"NSE_EQ|INE000000001","symbol":"AAA","series":"EQ","tick":"0.05"},
            {"key":"NSE_EQ|INF000000002","symbol":"BBB","series":"EQ","tick":"0.05"}
        ],
        "exclusions":{},
        "file_date":file_date,
        "session":session,
        "security_sha256":digest(&security),
        "broker_sha256":digest(&broker),
        "suspended_sha256":digest(&suspended),
        "received_ms":0
    });
    fs::write(
        c.directory.join("wide-universe.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
}

fn candidate_settings(root: &Path, base: &ResearchSettings) -> ResearchSettings {
    let mut settings = base.clone();
    settings.queue = root.join("candidate-research.sqlite");
    settings.stage_root = root.join("candidate-stage");
    settings.admission_limits = Some(jobs::AdmissionLimits {
        max_trials_per_input: 40,
        max_session_trials: 100,
    });
    settings.candidate_compute = Some(CandidateComputeSettings {
        enabled: true,
        sandbox: nivra_sandbox::SandboxConfig {
            wall_ms: 2_000,
            ..Default::default()
        },
        max_source_bytes: 262_144,
        max_params_bytes: 65_536,
        wall_millis: 120_000,
        unit_tasks: 16,
        unit_memory_bytes: 512 * 1024 * 1024,
        unit_cpu_millis: 0,
        unit_wall_millis: 0,
        datasets: vec![CandidateDataset {
            dataset_id: "current_session_features_v1".into(),
            kind: CandidateDatasetKind::CurrentSessionFeatures,
        }],
        strategy: None,
    });
    settings
}

fn candidate_config(
    root: &Path,
    base: &PlannerConfig,
    settings: ResearchSettings,
) -> (Config, PlannerConfig) {
    let c = super::super::super::tests::config(root);
    let mut cfg = base.clone();
    cfg.research_tools = Some(settings);
    (c, cfg)
}

fn candidate_submit_args(task_key: &str, source: &str) -> BacktestArgs {
    BacktestArgs {
        task_key: task_key.into(),
        strategy: None,
        hypothesis: "AAA should trade after costs on the frozen session tape".into(),
        source: source.into(),
        params: json!({}),
        dataset_id: "current_session_features_v1".into(),
        training_from_ms: candidate_at(9, 20),
        training_to_ms: candidate_at(9, 20),
        selection_from_ms: candidate_at(9, 21),
        selection_to_ms: candidate_at(9, 22),
        archive_daily_window: None,
        as_of_receipt_id: None,
        archive_bars: None,
    }
}

fn candidate_execution_book(c: &Config) {
    write_verified_universe(c, "2026-10-16", "2026-10-15");
    let db = super::super::super::open_book(c).unwrap();
    let body = |at: i64, bid: f64, ask: f64| {
        json!({
            "status":"success",
            "data":{
                "NSE_EQ:INE000000001":{"instrument_token":"NSE_EQ|INE000000001","symbol":"AAA","timestamp":at,
                    "depth":{"buy":[{"price":bid,"quantity":100}],"sell":[{"price":ask,"quantity":100}]},
                    "lower_circuit_limit":80,"upper_circuit_limit":120,"volume":987654321012u64},
                "NSE_EQ:INF000000002":{"instrument_token":"NSE_EQ|INF000000002","symbol":"BBB","timestamp":at,
                    "depth":{"buy":[{"price":200,"quantity":100}],"sell":[{"price":200.05,"quantity":100}]},
                    "lower_circuit_limit":160,"upper_circuit_limit":240,"volume":1_000_000}
            }
        })
    };
    for (at, purpose, bid, ask) in [
        (candidate_at(9, 20), "scanner_metadata", 99.0, 100.05),
        (
            candidate_at(9, 20) + 59_500,
            "execution_or_protection",
            99.0,
            100.05,
        ),
        (candidate_at(9, 21), "scanner_metadata", 99.0, 100.05),
        (
            candidate_at(9, 21) + 59_500,
            "execution_or_protection",
            110.0,
            110.05,
        ),
        (candidate_at(9, 22), "scanner_metadata", 110.0, 110.05),
        (
            candidate_at(9, 22) + 500,
            "execution_or_protection",
            110.0,
            110.05,
        ),
    ] {
        let archive = json!({
            "source":"upstox-readonly-v1",
            "purpose":purpose,
            "requested_ms":at,
            "received_ms":at,
            "body":body(at, bid, ask).to_string()
        });
        db.execute(
            "INSERT INTO ticks(at,receipt,body,event) VALUES(?1,?2,?3,'wide_quotes')",
            rusqlite::params![at, at, archive.to_string()],
        )
        .unwrap();
    }
    drop(db);
}

/// `backtest` on a quote dataset replays a strategy_actions_luau_v1 strategy
/// over the session tape now and keeps the report by its content hash.
fn candidate_strategy_contract(
    root: &Path,
    base_settings: &ResearchSettings,
    base_policy: &PlannerConfig,
) {
    let dir = root.join("candidate-strategy-contract");
    fs::create_dir_all(&dir).unwrap();
    let mut settings = candidate_settings(&dir, base_settings);
    let (c, cfg) = candidate_config(&dir, base_policy, settings.clone());
    candidate_execution_book(&c);
    let source = r#"function on_observation(obs)
        local actions = {}
        for _, key in nivra.sorted_keys(obs.quotes) do
            if string.find(key, "INE000000001$") and not obs.positions[key] then
                table.insert(actions, { instrument_key = key, side = "buy", max_price_paise = 12000,
                    rationale = "", conviction = 0.02,
                    exit_intent = { stop_paise = 9000, time_ms = obs.at_ms + 500 } })
            end
        end
        return actions
    end"#;
    let submit = |cfg: &PlannerConfig| {
        let args = candidate_submit_args("candidate-strategy", source);
        let submitted = backtest_submit(
            &c,
            cfg,
            Lane::Research,
            "grok-4.7",
            "turn-candidate",
            args,
            candidate_at(9, 23),
        )
        .unwrap();
        finished(&c, cfg, submitted)
    };
    assert_eq!(submit(&cfg)["reason"], "candidate_strategy_disabled");
    settings.candidate_compute.as_mut().unwrap().strategy = Some(CandidateStrategySettings {
        max_archive_window_days: default_archive_window_days(),
        recent_archive_sessions: 3,
        replay_universe_size: 100,
        enabled: true,
        abi: "strategy_actions_luau_v1".into(),
        max_quote_events: 100,
        max_observations: 1_000,
        max_tape_bytes: 1_048_576,
        max_wall_ms: 20_000,
        decision_latency_ms: None,
    });
    let (_, cfg) = candidate_config(&dir, base_policy, settings);
    // The tool answers at once with a task ID; the replay runs in the background.
    let args = candidate_submit_args("candidate-strategy", source);
    let pending = backtest_submit(
        &c,
        &cfg,
        Lane::Research,
        "grok-4.7",
        "turn-candidate",
        args,
        candidate_at(9, 23),
    )
    .unwrap();
    assert_eq!(pending["status"], "pending", "{pending}");
    let first = finished(&c, &cfg, pending);
    assert_eq!(first["status"], "completed", "{first}");
    let done = submit(&cfg);
    assert_eq!(done["status"], "completed", "{done}");
    // Three reads update a prospect or a holding. A timed exit removes
    // the held quote from the next call until the ranker selects it again.
    assert_eq!(done["tape"]["strategy_calls"], 3, "{done}");
    assert_eq!(done["action_outcomes"]["filled"], 1, "{done}");
    assert_eq!(done["summary"]["trades"], 1, "{done}");
    assert_eq!(done["trades"][0]["exit_reason"], "time");
    let sha = done["report_sha256"].as_str().unwrap();
    // The result names its report in the strategy's workspace folder.
    let report = done["workspace"]["path"].as_str().unwrap_or_default();
    assert_eq!(
        report,
        format!("strategies/candidate-strategy/replays/{}.json", &sha[..12]),
        "{done}"
    );
    let workspace = crate::runtime::workspace::WorkspaceRoot::research(&c, &cfg).unwrap();
    assert!(workspace.path().join(report).is_file());
    let kept = fs::read(
        c.directory
            .join(format!("model/strategy-replays/{sha}.json")),
    )
    .unwrap();
    assert_eq!(digest(&kept), sha);
    // One session has no held-out part, so nothing can register from it, and
    // the losing tape misses the default acceptance thresholds as well.
    assert_eq!(done["holdout"], json!(null), "{done}");
    assert_eq!(done["acceptance"]["verdict"], "rejected", "{done}");
    assert_eq!(
        done["acceptance"]["reasons"],
        json!([
            "holdout_not_available",
            "too_few_trades",
            "net_pnl_too_low",
            "too_few_tape_dates"
        ])
    );
    assert_eq!(done["acceptance"]["figures"]["trades"], json!(1), "{done}");
    assert_eq!(
        done["acceptance"]["figures"]["active_dates"],
        json!(["2026-10-16"]),
        "{done}"
    );
    assert!(
        !c.sessions_root
            .as_ref()
            .unwrap()
            .join("strategy-library")
            .exists()
    );
    assert_eq!(submit(&cfg)["report_sha256"], sha);
}

// #231: the contracts below used to run as one chain inside
// `registered_file_failures_name_the_exact_artifact`, so the first failed
// assert hid every later scenario. Each group is its own test, every case gets
// a fresh fixture, and a failure names each scenario that broke.
type Contract = fn(&Path, &ResearchSettings, &PlannerConfig);

fn run_contracts(cases: &[(&str, Contract)]) {
    let mut failed = Vec::new();
    for (name, case) in cases {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("nivra-analysis");
        fs::write(&runtime, b"nivra-analysis-fixture").unwrap();
        let current = settings(root.path(), &runtime);
        let owner_dir = tempfile::tempdir().unwrap();
        let (_owner_config, owner_policy) = owner_fixture(owner_dir.path(), &current);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case(root.path(), &current, &owner_policy)
        }));
        if outcome.is_err() {
            failed.push(*name);
        }
    }
    assert!(failed.is_empty(), "failed research contracts: {failed:?}");
}

#[test]
fn strategy_replay_contracts() {
    run_contracts(&[("strategy", candidate_strategy_contract)]);
}

/// Session fixtures for the replay queue: the strategy settings on, nothing
/// else. A replay over an empty book never reaches the worker, so these tests
/// only need a book and a compute slot.
fn queue_fixture(root: &Path, source: &ResearchSettings) -> (Config, PlannerConfig) {
    let mut settings = candidate_settings(root, source);
    settings.candidate_compute.as_mut().unwrap().strategy = Some(CandidateStrategySettings {
        max_archive_window_days: default_archive_window_days(),
        recent_archive_sessions: 3,
        replay_universe_size: 100,
        enabled: true,
        abi: "strategy_actions_luau_v1".into(),
        max_quote_events: 100,
        max_observations: 1_000,
        max_tape_bytes: 1_048_576,
        max_wall_ms: 20_000,
        decision_latency_ms: None,
    });
    let owner_dir = root.join("owner");
    fs::create_dir_all(&owner_dir).unwrap();
    let (_owner, policy) = owner_fixture(&owner_dir, source);
    candidate_config(root, &policy, settings)
}

const EMPTY_SOURCE: &str = "function on_observation(obs) return {} end";

#[test]
fn a_replay_queues_behind_the_compute_slot_and_starts_when_it_frees() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("nivra-analysis");
    fs::write(&runtime, b"nivra-analysis-fixture").unwrap();
    let (c, cfg) = queue_fixture(root.path(), &settings(root.path(), &runtime));

    // The research loop holds the only compute slot.
    let held = crate::runtime::harness::research::compute_slot(&c)
        .unwrap()
        .expect("the slot is free");
    let submitted = backtest_submit(
        &c,
        &cfg,
        Lane::Desk,
        "fixture-model",
        "desk-health",
        candidate_submit_args("queued-strategy", EMPTY_SOURCE),
        candidate_at(9, 23),
    )
    .unwrap();
    assert_eq!(submitted["status"], "pending", "{submitted}");
    let task = submitted["task_id"].as_str().unwrap().to_owned();
    // The request waits for the slot instead of ending `research_compute_busy`.
    assert_eq!(
        backtest_status(&c, &cfg, &task, 1).unwrap()["status"],
        "queued"
    );
    // Its lane owns it as an unfinished comparison; another lane's jobs are
    // not that lane's work.
    assert_eq!(
        pending(&c, c.session, "desk").unwrap(),
        std::slice::from_ref(&task)
    );
    assert!(pending(&c, c.session, "research").unwrap().is_empty());

    drop(held);
    let result = finished(&c, &cfg, submitted);
    assert_ne!(result["status"], "queued", "{result}");
    assert_eq!(
        backtest_status(&c, &cfg, &task, 1).unwrap()["status"],
        "finished"
    );
    assert!(pending(&c, c.session, "desk").unwrap().is_empty());
}

#[test]
fn the_replay_queue_is_bounded_and_refuses_past_it() {
    let root = tempfile::tempdir().unwrap();
    let runtime = root.path().join("nivra-analysis");
    fs::write(&runtime, b"nivra-analysis-fixture").unwrap();
    let (c, cfg) = queue_fixture(root.path(), &settings(root.path(), &runtime));
    let held = crate::runtime::harness::research::compute_slot(&c)
        .unwrap()
        .expect("the slot is free");
    let submit = |key: &str| {
        backtest_submit(
            &c,
            &cfg,
            Lane::Research,
            "fixture-model",
            "turn-queue",
            candidate_submit_args(key, EMPTY_SOURCE),
            candidate_at(9, 23),
        )
        .unwrap()
    };
    for index in 0..8 {
        let submitted = submit(&format!("queued-{index}"));
        assert_eq!(submitted["status"], "pending", "{submitted}");
    }
    // The queue holds the running replay and its waiting depth, no more.
    let refused = submit("queued-overflow");
    assert_eq!(refused["status"], "not_dispatched", "{refused}");
    assert_eq!(refused["reason"], "strategy_replay_queue_full");

    // Once the slot frees the queue drains and accepts new work again.
    drop(held);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while !pending(&c, c.session, "research").unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the queue did not drain"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(submit("queued-again")["status"], "pending");
}

#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn archive_strategy_replay_pins_quotes_across_sessions() -> Result<()> {
    use crate::runtime::{
        market_archive,
        paper_replay::{ArchiveWindow, DailyWindow, TapeLimits, archive_window_tape},
    };
    use nivra_store::market_archive::{
        CandleBar, CandleBatch, CandleUnit, Receipt, backfill_quotes, init, write_candles,
        write_quotes, write_session_universe,
    };
    use std::time::{Duration, Instant};

    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let archive = crate::runtime::market_archive::test_settings(tmp.path())?;
    let mut writer = market_archive::connect(&archive)?;
    init(&mut writer)?;

    const MANIFEST: &str = include_str!("../../../../../../fixtures/strategy/manifest.json");
    const EVENTS: &str = include_str!("../../../../../../fixtures/strategy/events.jsonl");
    const SOURCE: &str = include_str!("../../../../../../fixtures/strategy/strategy.luau");
    const PARAMETERS: &str = include_str!("../../../../../../fixtures/strategy/parameters.json");
    // The reviewed calendar excludes November 24 and the intervening weekend.
    let days = [
        "2026-11-23",
        "2026-11-25",
        "2026-11-26",
        "2026-11-27",
        "2026-11-30",
    ];
    let manifest: Value = serde_json::from_str(MANIFEST)?;
    let events = EVENTS
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<Vec<Value>, _>>()?;
    let mut research = settings(dir, &dir.join("unused-runtime"));
    let (_, base) = owner_fixture(dir, &research);
    research = candidate_settings(dir, &research);
    let candidate = research.candidate_compute.as_mut().unwrap();
    candidate.datasets.push(CandidateDataset {
        dataset_id: "archive-test".into(),
        kind: CandidateDatasetKind::ArchiveWindow {
            from_session: days[0].parse()?,
            to_session: days[3].parse()?,
        },
    });
    let limits = TapeLimits {
        max_quote_events: 10_000,
        max_observations: 100_000,
        max_tape_bytes: 16 * 1024 * 1024,
    };
    let max_wall_ms = 20_000;
    candidate.strategy = Some(CandidateStrategySettings {
        max_archive_window_days: default_archive_window_days(),
        recent_archive_sessions: 3,
        enabled: true,
        abi: "strategy_actions_luau_v1".into(),
        max_wall_ms,
        max_quote_events: limits.max_quote_events,
        max_observations: limits.max_observations,
        max_tape_bytes: limits.max_tape_bytes,
        decision_latency_ms: None,
        replay_universe_size: 100,
    });
    let (mut c, cfg) = candidate_config(dir, &base, research);
    c.session = days[3].parse()?;
    c.paper_costs = Some(serde_json::from_value(manifest["paper_costs"].clone())?);
    c.market_archive = Some(archive);
    let universe: Vec<nivra_core::execution::Instrument> =
        serde_json::from_value(manifest["universe"].clone())?;
    let write = |writer: &mut _, event: &Value, at: i64| -> Result<()> {
        let data: serde_json::Map<String, Value> = event["observations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| {
                let key = o["key"].as_str().unwrap();
                let price = |side: &str| {
                    o["quote"][side]
                        .as_str()
                        .unwrap()
                        .parse::<serde_json::Number>()
                        .unwrap()
                };
                let row = json!({
                    "instrument_token":key,"timestamp":at-100,"last_price":price("bid"),
                    "volume":o["volume"],"lower_circuit_limit":10,"upper_circuit_limit":1000,
                    "average_price":99.2345,"total_buy_quantity":501.0,"total_sell_quantity":0,
                    "depth":{
                        "buy":[{"price":price("bid"),"quantity":o["quote"]["bid_units"]}],
                        "sell":[{"price":price("ask"),"quantity":o["quote"]["ask_units"]}]
                    }
                });
                (key.to_owned(), row)
            })
            .collect();
        let raw = json!({
            "source":"upstox-readonly-v1","purpose":"execution_or_protection",
            "requested_ms":at-200,"received_ms":at,
            "body":json!({"status":"success","data":data}).to_string()
        })
        .to_string();
        let batch = market_archive::normalize::capture_quotes(&raw)?;
        write_quotes(writer, &batch)?;
        Ok(())
    };
    for day in &days[..3] {
        let start = candidate_at_on(day, 9, 20);
        for (step, event) in events.iter().enumerate() {
            write(&mut writer, event, start + 1_000 * step as i64)?;
        }
    }
    let start = candidate_at_on(days[0], 9, 20);
    let end = candidate_at_on(days[3], 9, 21);
    let check_window = ArchiveWindow {
        max_days: default_archive_window_days(),
        from_session: days[0].parse()?,
        to_session: days[2].parse()?,
        from_ms: start,
        to_ms: end,
        daily: None,
        receipt_id: None,
        price_basis: Default::default(),
    };
    assert_eq!(
        archive_window_tape(&c, &check_window, c.allocation()?, limits, 100)
            .err()
            .map(|error| error.code().to_owned()),
        Some("candidate_archive_universe_unavailable".into())
    );
    // Replays must not require dated book directories or wide-universe.json on disk.
    for day in &days[..4] {
        assert!(!c.sessions_root.as_ref().unwrap().join(day).exists());
        write_session_universe(&mut writer, day.parse()?, &universe)?;
    }
    // The tape ranks names by their prepared daily bars, so every fixture
    // name needs ten sessions before the window's first date.
    let first: chrono::NaiveDate = days[0].parse()?;
    for (index, instrument) in universe.iter().enumerate() {
        let bars = (1..=10)
            .map(|back| CandleBar {
                day: first - chrono::Days::new(back),
                bar_ms: 0,
                o: 10_000,
                h: 10_200,
                l: 9_900,
                c: 10_000,
                volume: 1_000 + index as i64,
                oi: 0,
            })
            .collect();
        let body = format!("fixture ranking bars {}", instrument.key);
        write_candles(
            &mut writer,
            &CandleBatch {
                receipt: Receipt::new(0, index as i64 + 1, body.as_bytes()),
                instrument_key: instrument.key.clone(),
                unit: CandleUnit::Daily,
                start: first - chrono::Days::new(10),
                end: first,
                bars,
            },
        )?;
    }
    market_archive::restore_legacy_schema(&mut writer, 3)?;
    writer.query("SELECT compress_chunk(show_chunks('quote_obs'))", &[])?;
    init(&mut writer)?;
    assert_eq!(
        archive_window_tape(&c, &check_window, c.allocation()?, limits, 100)
            .err()
            .map(|error| error.code().to_owned()),
        Some("archive_quote_backfill_required".into())
    );
    let mut decoded = 0;
    let interrupted = backfill_quotes(&mut writer, usize::MAX, |raw| {
        decoded += 1;
        if decoded > events.len() {
            return Err("fixture_backfill_interrupted".into());
        }
        market_archive::normalize::backfill_fields(raw)
    });
    assert_eq!(
        interrupted.unwrap_err().to_string(),
        "archive_quote_backfill_receipt_invalid"
    );
    assert_eq!(
        backfill_quotes(
            &mut writer,
            usize::MAX,
            market_archive::normalize::backfill_fields
        )?
        .completed_chunks,
        2
    );
    assert_eq!(
        backfill_quotes(
            &mut writer,
            usize::MAX,
            market_archive::normalize::backfill_fields
        )?
        .completed_chunks,
        0
    );
    let compressed: i64 = writer
        .query_one(
            "SELECT count(*) FROM timescaledb_information.chunks
         WHERE hypertable_name = 'quote_obs' AND is_compressed",
            &[],
        )?
        .get(0);
    assert_eq!(compressed, 3);

    let (tape, _) = archive_window_tape(&c, &check_window, c.allocation()?, limits, 100)?;
    let tape = tape.unwrap();
    // A tape within its memory bound replays the events its measuring pass
    // read; one past it streams the archive again, event for event the same.
    let tight = TapeLimits {
        max_tape_bytes: 1,
        ..limits
    };
    let (streamed, _) = archive_window_tape(&c, &check_window, c.allocation()?, tight, 100)?;
    let streamed = streamed.unwrap();
    assert!(tape.held() && !streamed.held());
    assert_eq!(streamed.manifest, tape.manifest);
    let debug = |tape: &crate::runtime::paper_replay::ArchiveTape| -> Result<Vec<String>> {
        tape.events()?
            .map(|event| event.map(|event| format!("{event:?}")))
            .collect()
    };
    assert_eq!(debug(&streamed)?, debug(&tape)?);
    let mut typed = tape.events()?;
    let first_event = typed.next().unwrap()?;
    assert_eq!((first_event.at, first_event.available_at), (start, start));
    assert_eq!(
        first_event.observations.len(),
        events[0]["observations"].as_array().unwrap().len()
    );
    assert!(
        first_event
            .observations
            .windows(2)
            .all(|pair| pair[0].key < pair[1].key)
    );
    for quote in first_event.observations {
        assert_eq!(
            (quote.quote.source, quote.quote.receipt),
            (start - 100, start)
        );
        // The replay carries archive prices at paise precision, exactly.
        assert_eq!(
            quote.session_vwap.map(|vwap| vwap.amount()),
            Some(nivra_core::finance::Amount::from_paise(9_923))
        );
        assert_eq!(quote.total_buy_quantity, Some(501));
        assert_eq!(quote.total_sell_quantity, Some(0));
        assert_eq!(quote.archive_sha256.as_deref().map(str::len), Some(64));
    }
    assert_eq!(typed.next().unwrap()?.at, start + 1_000);
    drop(typed);

    let submit = |receipt_id| {
        let mut args = candidate_submit_args("archive-strategy", SOURCE);
        args.params = serde_json::from_str::<Value>(PARAMETERS).unwrap()["params"].clone();
        args.params["start_ms"] = json!(start);
        args.dataset_id = "archive-test".into();
        args.training_from_ms = start - 1;
        args.training_to_ms = start - 1;
        args.selection_from_ms = start;
        args.selection_to_ms = end;
        args.as_of_receipt_id = receipt_id;
        backtest_submit(
            &c,
            &cfg,
            Lane::Research,
            "fixture-model",
            "turn-archive",
            args,
            end,
        )
        .map(|submitted| finished(&c, &cfg, submitted))
    };
    let mut rolling = candidate_submit_args("rolling-strategy", SOURCE);
    rolling.params = serde_json::from_str::<Value>(PARAMETERS)?["params"].clone();
    rolling.params["start_ms"] = json!(start);
    rolling.dataset_id = "recent_archive".into();
    rolling.training_from_ms = start - 1;
    rolling.training_to_ms = start - 1;
    rolling.selection_from_ms = start;
    rolling.selection_to_ms = candidate_at_on(days[2], 15, 30) - 1;
    let run_rolling = || {
        backtest_submit(
            &c,
            &cfg,
            Lane::Research,
            "fixture-model",
            "turn-archive",
            rolling.clone(),
            end,
        )
        .map(|submitted| finished(&c, &cfg, submitted))
    };
    let recent = run_rolling()?;
    assert_eq!(recent["status"], "completed", "{recent}");
    assert_eq!(
        recent["tape"]["archive_window"]["sessions"],
        json!(&days[..3])
    );
    assert_eq!(
        recent["tape"]["archive_window"]["missing_sessions"],
        json!([])
    );
    assert_eq!(recent["acceptance"]["verdict"], "rejected");
    let first = submit(None)?;
    assert_eq!(first["status"], "completed", "{first}");
    // Three covered sessions split one held-out day off a two-session in-sample
    // part, and each part is its own pass with the sleeve's capital.
    assert_eq!(first["holdout"]["sessions"], json!([days[2]]), "{first}");
    assert_eq!(first["in_sample"]["sessions"], json!(&days[..2]), "{first}");
    assert_eq!(first["tape"]["dates"], json!([days[2]]), "{first}");
    assert_eq!(
        first["in_sample"]["tape"]["dates"],
        json!(&days[..2]),
        "{first}"
    );
    assert_eq!(
        first["tape"]["strategy_calls"].as_u64().unwrap()
            + first["in_sample"]["tape"]["strategy_calls"]
                .as_u64()
                .unwrap(),
        18
    );
    assert_eq!(
        first["summary"]["trades"].as_u64().unwrap()
            + first["in_sample"]["summary"]["trades"].as_u64().unwrap(),
        2,
        "{first}"
    );
    assert_eq!(
        first["tape"]["archive_window"]["sessions"],
        json!(&days[..4])
    );
    assert_eq!(
        first["tape"]["archive_window"]["missing_sessions"],
        json!([days[3]])
    );
    assert!(
        !first["acceptance"]["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("too_few_tape_dates"))
    );
    let watermark = first["tape"]["archive_window"]["as_of_receipt_id"]
        .as_i64()
        .unwrap();

    // The append's receipt clock falls inside the original window.
    write(&mut writer, &events[0], end - 1_000)?;
    let repeated = submit(Some(watermark))?;
    assert_eq!(repeated["tape"], first["tape"]);
    assert_eq!(repeated["report_sha256"], first["report_sha256"]);
    let fresh = submit(None)?;
    assert_ne!(
        fresh["tape"]["events_sha256"],
        first["tape"]["events_sha256"]
    );
    assert_eq!(
        fresh["tape"]["archive_window"]["missing_sessions"],
        json!([])
    );

    if std::env::var_os("NIVRA_ARCHIVE_WINDOW_PERF").is_some() {
        // NIVRA_ARCHIVE_WINDOW_PERF_BATCHES seeds that many receipts per
        // session across the whole trading day and times the tape's setup
        // apart from one replay pass over it.
        let large = std::env::var("NIVRA_ARCHIVE_WINDOW_PERF_BATCHES")
            .ok()
            .map(|batches| batches.parse::<i64>())
            .transpose()?;
        let (batches, spacing, to_minute, limits) = match large {
            Some(batches) => (
                batches,
                (6 * 3_600_000 / batches.max(1)).min(5_000),
                930,
                TapeLimits {
                    max_quote_events: crate::runtime::paper_replay::MAX_TAPE_RECEIPTS,
                    max_observations: crate::runtime::paper_replay::MAX_TAPE_OBSERVATIONS,
                    max_tape_bytes: crate::runtime::paper_replay::DEFAULT_TAPE_BYTES,
                },
            ),
            None => (4_400, 5_000, 630, limits),
        };
        write_session_universe(&mut writer, days[4].parse()?, &universe)?;
        // Seeding speed only: the tape reads committed rows either way.
        writer.batch_execute("SET synchronous_commit = off")?;
        let seeding = Instant::now();
        for day in days {
            let open = candidate_at_on(day, 9, 30);
            for batch in 0..batches {
                write(&mut writer, &events[0], open + batch * spacing)?;
            }
        }
        let seed_ms = seeding.elapsed().as_millis();
        let window = ArchiveWindow {
            max_days: default_archive_window_days(),
            from_session: days[0].parse()?,
            to_session: days[4].parse()?,
            from_ms: candidate_at_on(days[0], 9, 30),
            to_ms: candidate_at_on(days[4], to_minute / 60, to_minute % 60),
            daily: Some(DailyWindow {
                from_minute: 570,
                to_minute,
            }),
            receipt_id: None,
            price_basis: Default::default(),
        };
        let rounds = if large.is_some() { 3 } else { 1 };
        let cpu_ns = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/schedstat")
                .ok()
                .and_then(|stat| stat.split_whitespace().next()?.parse().ok())
                .unwrap_or(0)
        };
        for round in 0..rounds {
            let cpu = cpu_ns();
            let started = Instant::now();
            let budget = Duration::from_millis(max_wall_ms);
            let (tape, coverage) = archive_window_tape(&c, &window, c.allocation()?, limits, 100)?;
            let tape = tape.expect("five sessions of quote tape");
            let setup = started.elapsed();
            let setup_cpu = cpu_ns() - cpu;
            let (events, observations) = tape.events()?.try_fold((0, 0), |(n, o), event| {
                event.map(|event| (n + 1, o + event.observations.len()))
            })?;
            let elapsed = started.elapsed();
            let replay_cpu = cpu_ns() - cpu - setup_cpu;
            assert_eq!(coverage.sessions.len(), 5);
            assert!(coverage.missing_sessions.is_empty());
            assert_eq!(
                (events, observations),
                (coverage.receipts, coverage.observations)
            );
            if large.is_none() {
                assert!(elapsed < budget);
            }
            eprintln!(
                "archive_window_stream_ms={:.1} setup_ms={:.1} replay_ms={:.1} setup_cpu_ms={:.1} replay_cpu_ms={:.1} held={} round={round} seed_ms={seed_ms} max_wall_ms={max_wall_ms} stored_batches={} events={events} observations={observations}",
                elapsed.as_secs_f64() * 1_000.0,
                setup.as_secs_f64() * 1_000.0,
                (elapsed - setup).as_secs_f64() * 1_000.0,
                setup_cpu as f64 / 1e6,
                replay_cpu as f64 / 1e6,
                tape.held(),
                batches * 5,
            );
        }
    } else {
        // Changing an instrument's metadata across sessions still refuses the tape.
        let next_day: chrono::NaiveDate = days[4].parse()?;
        let mut altered = universe;
        altered[0].tick = nivra_core::finance::Price::parse("0.01")?;
        write_session_universe(&mut writer, next_day, &altered)?;
        write(&mut writer, &events[0], candidate_at_on(days[4], 9, 20))?;
        let changed_window = ArchiveWindow {
            max_days: default_archive_window_days(),
            from_session: days[0].parse()?,
            to_session: next_day,
            from_ms: start,
            to_ms: candidate_at_on(days[4], 10, 0),
            daily: None,
            receipt_id: None,
            price_basis: Default::default(),
        };
        assert_eq!(
            archive_window_tape(&c, &changed_window, c.allocation()?, limits, 100)
                .err()
                .map(|error| error.code().to_owned()),
            Some("candidate_archive_instrument_changed".into())
        );
    }
    Ok(())
}

/// #57: a replay tape is scoped to the liquid names a strategy can be handed,
/// so the full streamed universe no longer decides its size. A scoped tape
/// over the configured bounds refuses with the measured size and the bound.
#[test]
#[ignore = "requires TimescaleDB at NIVRA_ARCHIVE_TEST_URL"]
fn archive_replay_scopes_the_tape_to_the_ranked_universe() -> Result<()> {
    use crate::runtime::market_archive;
    use crate::runtime::paper_replay::{
        ArchiveTapeError, ArchiveWindow, TapeLimits, archive_window_tape,
    };
    use nivra_core::execution::Instrument;
    use nivra_store::market_archive::{
        CandleBar, CandleBatch, CandleUnit, Receipt, init, write_candles, write_quotes,
        write_session_universe,
    };

    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let archive = crate::runtime::market_archive::test_settings(dir)?;
    let mut writer = market_archive::connect(&archive)?;
    init(&mut writer)?;

    let session: chrono::NaiveDate = "2026-11-25".parse()?;
    let mut names = Vec::with_capacity(20);
    for index in 0..20 {
        names.push(Instrument {
            etf: false,
            key: format!("NSE_EQ|FIX{index:02}"),
            symbol: format!("FIX{index:02}"),
            series: "EQ".into(),
            tick: nivra_core::finance::Price::parse("0.05")?,
        });
    }
    write_session_universe(&mut writer, session, &names)?;
    // Ten prepared sessions rank the names by archived traded value; FIX19
    // trades the most and FIX00 the least.
    for (index, instrument) in names.iter().enumerate() {
        let bars = (1..=10)
            .map(|back| CandleBar {
                day: session - chrono::Days::new(back),
                bar_ms: 0,
                o: 10_000,
                h: 10_200,
                l: 9_900,
                c: 10_000 + index as i64 * 10,
                volume: 1_000,
                oi: 0,
            })
            .collect();
        let body = format!("ranking bars {index}");
        write_candles(
            &mut writer,
            &CandleBatch {
                receipt: Receipt::new(0, index as i64 + 1, body.as_bytes()),
                instrument_key: instrument.key.clone(),
                unit: CandleUnit::Daily,
                start: session - chrono::Days::new(10),
                end: session,
                bars,
            },
        )?;
    }
    // Twenty receipts carry all twenty names: 400 archived observations in
    // the window, twice the observation bound below.
    let start = candidate_at_on("2026-11-25", 9, 20);
    for step in 0..20_i64 {
        let at = start + step * 1_000;
        let data: serde_json::Map<String, Value> = names
            .iter()
            .map(|instrument| {
                (
                    instrument.key.clone(),
                    json!({
                        "instrument_token":instrument.key,"timestamp":at-100,"last_price":100.0,
                        "volume":1_000,"lower_circuit_limit":10,"upper_circuit_limit":1_000,
                        "average_price":99.2345,"total_buy_quantity":501.0,"total_sell_quantity":0,
                        "depth":{
                            "buy":[{"price":100.0,"quantity":100}],
                            "sell":[{"price":100.05,"quantity":100}]
                        }
                    }),
                )
            })
            .collect();
        let raw = json!({
            "source":"upstox-readonly-v1","purpose":"execution_or_protection",
            "requested_ms":at-200,"received_ms":at,
            "body":json!({"status":"success","data":data}).to_string()
        })
        .to_string();
        let batch = market_archive::normalize::capture_quotes(&raw)?;
        write_quotes(&mut writer, &batch)?;
    }

    let limits = TapeLimits {
        max_quote_events: 1_000,
        max_observations: 200,
        max_tape_bytes: 16 * 1024 * 1024,
    };
    let mut research = settings(dir, &dir.join("unused-runtime"));
    let (_, base) = owner_fixture(dir, &research);
    research = candidate_settings(dir, &research);
    {
        let candidate = research.candidate_compute.as_mut().unwrap();
        candidate.strategy = Some(CandidateStrategySettings {
            max_archive_window_days: default_archive_window_days(),
            recent_archive_sessions: 3,
            replay_universe_size: 20,
            enabled: true,
            abi: "strategy_actions_luau_v1".into(),
            max_wall_ms: 20_000,
            max_quote_events: limits.max_quote_events,
            max_observations: limits.max_observations,
            max_tape_bytes: limits.max_tape_bytes,
            decision_latency_ms: None,
        });
        candidate.datasets.push(CandidateDataset {
            dataset_id: "scoped-archive".into(),
            kind: CandidateDatasetKind::ArchiveWindow {
                from_session: session,
                to_session: session,
            },
        });
    }
    let (mut c, cfg) = candidate_config(dir, &base, research);
    c.session = session;
    c.market_archive = Some(archive);
    let window = ArchiveWindow {
        max_days: default_archive_window_days(),
        from_session: session,
        to_session: session,
        from_ms: start,
        to_ms: start + 20_000,
        daily: None,
        receipt_id: None,
        price_basis: Default::default(),
    };

    // The whole archived universe is four times the observation bound, so it
    // refuses with the exact size instead of running.
    let Err(error) = archive_window_tape(&c, &window, c.allocation()?, limits, 20) else {
        panic!("a full-universe tape must refuse");
    };
    let ArchiveTapeError::OverLimit(refusal) = error else {
        panic!(
            "a full-universe tape must report its size: {}",
            error.code()
        );
    };
    assert_eq!(refusal.code, "strategy_replay_tape_observation_limit");
    assert_eq!(refusal.archive_window.universe.names, 20);
    assert_eq!(refusal.archive_window.receipts, 20);
    assert_eq!(refusal.archive_window.observations, 400);
    assert_eq!(refusal.limits.max_observations, 200);
    assert_eq!(
        refusal
            .archive_window
            .universe
            .ranking
            .as_ref()
            .unwrap()
            .rule,
        "most_liquid_archived_cash_names_before_window"
    );

    // The same window scoped to the five most liquid names is a fifth the
    // observations and runs.
    let (tape, report) = archive_window_tape(&c, &window, c.allocation()?, limits, 5)?;
    let tape = tape.expect("scoped tape");
    assert_eq!(report.universe.names, 5);
    assert_eq!(report.universe.ranking.as_ref().unwrap().limit, 5);
    assert_eq!((report.receipts, report.observations), (20, 100));
    let identity = nivra_cli::strategy_archive::manifest_identity(&tape.manifest)?;
    let keys: Vec<&str> = identity.universe.iter().map(|i| i.key.as_str()).collect();
    assert_eq!(
        keys,
        [
            "NSE_EQ|FIX15",
            "NSE_EQ|FIX16",
            "NSE_EQ|FIX17",
            "NSE_EQ|FIX18",
            "NSE_EQ|FIX19"
        ]
    );
    let scoped = tape.events()?.collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(scoped.len(), 20);
    assert_eq!(
        scoped
            .iter()
            .map(|event| event.observations.len())
            .sum::<usize>(),
        100
    );
    // The manifest, not just the report, binds the scoped tape.
    assert!(
        identity
            .universe
            .iter()
            .all(|instrument| instrument.key.starts_with("NSE_EQ|FIX1"))
    );
    drop(tape);

    // The production path runs the scoped tape and reports its universe.
    let mut scoped_cfg = cfg.clone();
    scoped_cfg
        .research_tools
        .as_mut()
        .unwrap()
        .candidate_compute
        .as_mut()
        .unwrap()
        .strategy
        .as_mut()
        .unwrap()
        .replay_universe_size = 5;
    const SOURCE: &str = include_str!("../../../../../../fixtures/strategy/strategy.luau");
    const PARAMETERS: &str = include_str!("../../../../../../fixtures/strategy/parameters.json");
    let mut args = candidate_submit_args("scoped-archive", SOURCE);
    args.params = serde_json::from_str::<Value>(PARAMETERS)?["params"].clone();
    args.params["start_ms"] = json!(start);
    args.dataset_id = "scoped-archive".into();
    args.training_from_ms = start - 1;
    args.training_to_ms = start - 1;
    args.selection_from_ms = start;
    args.selection_to_ms = start + 20_000 - 1;
    let submitted = backtest_submit(
        &c,
        &scoped_cfg,
        Lane::Research,
        "fixture-model",
        "turn-scoped",
        args,
        start + 20_000,
    )?;
    let result = finished(&c, &scoped_cfg, submitted);
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["tape"]["archive_window"]["universe"]["names"], 5);
    assert_eq!(result["tape"]["archive_window"]["observations"], 100);
    Ok(())
}

#[test]
#[ignore = "requires NIVRA_ARCHIVE_TEST_URL, a systemd user bus and a built nivra-analysis"]
fn archive_bar_job_replays_closed_splits() -> Result<()> {
    use nivra_core::finance::Amount;
    use nivra_core::time::ist_midnight_ms;
    use nivra_store::market_archive::{BarUnit, BarWindow, init};
    use std::time::Instant;

    // A fresh database per run: concurrent archive schema work must never
    // change the version this replay is built against.
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let archive = crate::runtime::market_archive::test_settings(dir)?;
    let perf = std::env::var_os("NIVRA_ARCHIVE_BAR_PERF");
    let (unit, counts, from, to, split) = match perf.as_deref().and_then(|v| v.to_str()) {
        Some("day") => (BarUnit::Day, 2760, "2020-01-01", "2024-12-31", "2024-01-01"),
        Some("minute") => (
            BarUnit::Minute,
            50,
            "2024-01-01",
            "2024-12-31",
            "2024-10-01",
        ),
        _ => (BarUnit::Day, 12, "2024-01-01", "2024-02-29", "2024-02-01"),
    };
    let window = BarWindow {
        unit,
        from: from.parse()?,
        to: to.parse()?,
        instruments: None,
        price_basis: Default::default(),
    };
    let split = ist_midnight_ms(split.parse()?);
    let now = millis();
    let prefix = format!("NSE_EQ|BAR-FIXTURE-{now}-");
    let keys: Vec<_> = (0..counts).map(|i| format!("{prefix}{i:04}")).collect();
    let mut db = crate::runtime::market_archive::connect(&archive)?;
    init(&mut db)?;
    {
        let mut tx = db.transaction()?;
        tx.batch_execute("SET LOCAL statement_timeout = '120s'")?;
        let receipt: i64 = tx
            .query_one(
                "INSERT INTO receipts(kind, requested_ms, received_ms, sha256, body)
             VALUES (2, $1, $1, $2, $2) RETURNING id",
                &[&now, &Sha256::digest(prefix.as_bytes()).as_slice()],
            )?
            .get(0);
        let ids: Vec<i32> = tx
            .query(
                "INSERT INTO instruments(key) SELECT unnest($1::text[]) RETURNING id",
                &[&keys],
            )?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let span = "SELECT $1::date + n AS day, (10000 + (n % 20) * 25)::bigint AS o
             FROM generate_series(0, $2::date - $1::date) n
             WHERE extract(isodow FROM $1::date + n) < 6";
        let insert = match unit {
            BarUnit::Day => format!(
                "INSERT INTO daily_bars(instrument_id, day, o, h, l, c, volume, oi, receipt_id)
                 SELECT i, day, o, o+50, o-10, o+25, 500000, 0, $4
                 FROM ({span}) dates CROSS JOIN unnest($3::int[]) i"
            ),
            BarUnit::Minute => format!(
                "INSERT INTO minute_bars(instrument_id, day, bar_ms, o, h, l, c, volume, oi, receipt_id)
                 SELECT i, day, (extract(epoch FROM day::timestamp AT TIME ZONE 'Asia/Kolkata')::bigint
                     + 33300 + m * 60) * 1000, o+m, o+m+50, o+m-10, o+m+25, 10000, 0, $4
                 FROM ({span}) dates CROSS JOIN generate_series(0, 374) m CROSS JOIN unnest($3::int[]) i"
            ),
        };
        let inserted = tx.execute(&insert, &[&window.from, &window.to, &ids, &receipt])?;
        tx.commit()?;
        assert_eq!(inserted, expected_bar_fixture_rows(&window, counts));
    }
    // The research loop's tape check reads the archive's daily-bar watermark.
    if unit == BarUnit::Day {
        let last = nivra_store::market_archive::last_daily_bar_day(&mut db)?;
        assert!(last.is_some_and(|last| last >= window.to), "{last:?}");
    }
    let key_count = keys.len();
    let mut window = window;
    window.instruments = Some(keys);
    let base = settings(dir, &dir.join("unused-runtime"));
    let research = candidate_settings(dir, &base);
    let (mut c, mut cfg) = owner_fixture(dir, &research);
    c.market_archive = Some(archive);
    let research = cfg.research_tools.as_mut().unwrap();
    let candidate = research.candidate_compute.as_mut().unwrap();
    candidate.strategy = Some(CandidateStrategySettings {
        enabled: true,
        abi: crate::runtime::strategy::ABI.into(),
        max_quote_events: 10_000,
        max_observations: 100_000,
        max_tape_bytes: 16 * 1024 * 1024,
        max_wall_ms: 20_000,
        max_archive_window_days: default_archive_window_days(),
        recent_archive_sessions: 3,
        decision_latency_ms: None,
        replay_universe_size: 100,
    });
    candidate.wall_millis = 360_000;
    if perf.is_none() {
        candidate.datasets.push(serde_json::from_value(json!({
            "dataset_id":"named-bars", "kind":{"archive_bars":&window},
        }))?);
    }
    // One small round trip per split after the strategy has inspected a full batch.
    let source = r#"function on_bars(_, split, bars, _, params, state)
    local n = state[split] or 0
    state[split] = n + 1
    if n == 0 and nivra.stats.mean(bars.close_paise) > params.minimum then
        return { { id = bars.id[1], units = 1 } }
    end
    if n == 1 then return { { id = bars.id[1], units = 0 } } end
    return {}
end"#;
    let mut args = candidate_submit_args("archive-bars-integration", source);
    args.params = json!({"minimum":0});
    args.dataset_id = ARCHIVE_BARS_DATASET_ID.into();
    args.archive_bars = Some(Box::new(window.clone()));
    args.training_from_ms = ist_midnight_ms(window.from);
    args.training_to_ms = split - 1;
    args.selection_from_ms = split;
    args.selection_to_ms = ist_midnight_ms(window.to.succ_opt().unwrap()) - 1;
    let run = |args: BacktestArgs| -> Result<Value> {
        let start = Instant::now();
        let queued = backtest_submit(
            &c,
            &cfg,
            Lane::Research,
            "fixture-model",
            "bar-test-turn",
            args,
            millis(),
        )?;
        assert_eq!(queued["status"], "pending", "{queued}");
        let task = queued["task_id"].as_str().unwrap();
        let revision = queued["revision"].as_u64().unwrap() as u32;
        assert_eq!(
            backtest_status(&c, &cfg, task, revision)?["status"],
            "pending"
        );
        drive_task(
            cfg.research_tools.clone().unwrap(),
            queue_authority(&c)?,
            task.into(),
            revision,
            &|| false,
        )?;
        let result = backtest_result(&c, &cfg, task, revision)?;
        assert_eq!(result["result_status"], "verified", "{result}");
        assert_eq!(result["report"]["evidence"], "bar_level");
        assert_eq!(result["acceptance"]["verdict"], "research_only");
        let report = &result["report"];
        // The loop scores this exact report: daily net P&L and drawdown ride along.
        let fold: nivra_core::autoresearch::qualification::Fold =
            serde_json::from_value(report["test"].clone())?;
        assert_eq!(fold.closed_trades, 1);
        assert!(fold.max_drawdown_bps >= 0);
        assert!(
            report["test"]["daily_net_pnl"]
                .as_array()
                .is_some_and(|days| !days.is_empty()),
            "{report}"
        );
        let total =
            report["training"]["bars"].as_u64().unwrap() + report["test"]["bars"].as_u64().unwrap();
        assert_eq!(total, expected_bar_fixture_rows(&window, counts));
        let coverage = &report["coverage"];
        assert_eq!(coverage["complete"], true, "{report}");
        let bars_per_session = match unit {
            nivra_store::market_archive::BarUnit::Day => 1,
            nivra_store::market_archive::BarUnit::Minute => 375,
        };
        assert_eq!(
            coverage["observed_days"].as_u64().unwrap(),
            total / (counts * bars_per_session),
            "{report}"
        );
        assert_eq!(coverage["bars"].as_u64().unwrap(), total, "{report}");
        assert_eq!(coverage["rejected"], json!({}), "{report}");
        assert_eq!(coverage["requested_instruments"], json!(key_count));
        assert_eq!(
            report["book_resets"].as_array().unwrap().len(),
            2,
            "{report}"
        );
        for part in ["training", "test"] {
            assert_eq!(report[part]["closed_trades"], 1, "{report}");
            assert_eq!(
                report[part]["reconciliation"]["unmatched_fills"],
                json!(0),
                "{report}"
            );
            assert_eq!(
                report[part]["holdings_total"].as_u64().unwrap() as u64,
                report[part]["open_positions"].as_u64().unwrap(),
                "{report}"
            );
            let fills = report[part]["fill_sample"].as_array().unwrap();
            assert_eq!(fills.len(), 2);
            for fill in fills {
                assert!(
                    fill["fill_bar_ms"].as_i64().unwrap() > fill["signal_bar_ms"].as_i64().unwrap()
                );
                assert!(Amount::parse(fill["fee"].as_str().unwrap())? > Amount::ZERO);
            }
        }
        eprintln!(
            "archive_bar_job unit={unit:?} instruments={counts} rows={total} elapsed_s={:.3}",
            start.elapsed().as_secs_f64()
        );
        Ok(result)
    };
    let first = run(args.clone())?;
    if perf.is_none() {
        args.dataset_id = "named-bars".into();
        args.archive_bars = None;
        let second = run(args)?;
        assert_eq!(first["report_sha256"], second["report_sha256"]);
        assert_eq!(first["report"], second["report"]);
    }
    Ok(())
}

fn expected_bar_fixture_rows(
    window: &nivra_store::market_archive::BarWindow,
    instruments: u64,
) -> u64 {
    use chrono::Datelike;
    let sessions = window
        .from
        .iter_days()
        .take_while(|date| *date <= window.to)
        .filter(|date| date.weekday().number_from_monday() <= 5)
        .count() as u64;
    let bars_per_session = match window.unit {
        nivra_store::market_archive::BarUnit::Day => 1,
        nivra_store::market_archive::BarUnit::Minute => 375,
    };
    sessions * instruments * bars_per_session
}

#[test]
fn research_queue_keeps_working_in_the_next_session() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let runtime = root.join("nivra-analysis");
    std::fs::write(&runtime, b"nivra-analysis-fixture")?;
    let (mut c, cfg) = owner_fixture(root, &settings(root, &runtime));
    let enqueue = |c: &Config, key: &str| {
        task_enqueue_with_evidence(
            c,
            &cfg,
            "fixture-model",
            1,
            "research-1",
            key,
            "fixture goal",
            "shared_core_backtest",
            "synthetic_no_quotes_fixture",
            millis(),
            None,
        )
    };
    c.directory = root.join("sessions/2026-10-16");
    std::fs::create_dir_all(&c.directory)?;
    assert_eq!(enqueue(&c, "first-day")?["status"], "pending");
    // The controller adopts the next dated session; the queue is the same.
    c.previous_session = c.session;
    c.session = "2026-10-19".parse()?;
    c.directory = root.join("sessions/2026-10-19");
    std::fs::create_dir_all(&c.directory)?;
    assert_eq!(enqueue(&c, "next-day")?["status"], "pending");
    Ok(())
}

#[test]
fn a_replay_left_running_by_a_stopped_controller_reads_as_abandoned() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (c, cfg) = owner_fixture(root, &settings(root, &root.join("nivra-analysis")));
    let task = "replay-0123456789abcdef";
    let jobs = crate::runtime::rollover::root(&c)?.join("strategy-replay-jobs");
    fs::create_dir_all(&jobs)?;
    // What a controller that stopped mid-replay leaves on disk.
    fs::write(
        jobs.join("0123456789abcdef.json"),
        json!({"task_id":task,"revision":1,"status":"running","pid":1}).to_string(),
    )?;
    let status = backtest_status(&c, &cfg, task, 1)?;
    assert_eq!(status["status"], "abandoned", "{status}");
    assert_eq!(status["reason"], "strategy_replay_process_stopped");
    assert_eq!(backtest_result(&c, &cfg, task, 1)?["status"], "abandoned");
    // A replay the stopped controller queued but never started reads the same,
    // and never counts as a lane's pending comparison.
    let queued = "replay-fedcba9876543210";
    fs::write(
        jobs.join("fedcba9876543210.json"),
        json!({"task_id":queued,"revision":1,"status":"queued","pid":1,
            "requested_by":{"lane":"desk","session":c.session.to_string()}})
        .to_string(),
    )?;
    let status = backtest_status(&c, &cfg, queued, 1)?;
    assert_eq!(status["status"], "abandoned", "{status}");
    assert_eq!(status["reason"], "strategy_replay_process_stopped");
    assert!(pending(&c, c.session, "desk")?.is_empty());
    Ok(())
}

/// #70: a split replay keeps the held-out run as the report and carries the
/// in-sample run beside it, so a reviewer reads both parts and their hashes.
#[test]
fn a_split_replay_report_carries_both_parts_of_the_window() -> Result<()> {
    let day = |text: &str| -> chrono::NaiveDate { text.parse().unwrap() };
    let at = nivra_core::time::ist_midnight_ms;
    let sessions = [day("2026-11-23"), day("2026-11-25"), day("2026-11-26")];
    let split = crate::runtime::strategy_library::acceptance::split(
        &sessions,
        at(sessions[0]),
        at(sessions[2]) + 23 * 3_600_000,
    )
    .unwrap();
    let held = at(sessions[2]);
    let fill = |at: i64, buy: bool| {
        json!({"at":at,"instrument":{"key":"NSE_EQ|INE000000001"},"units":10,"buy":buy,
            "price":"100","fee":"0.01"})
    };
    let holdout_run = json!({
        "summary":{"trades":1,"net_pnl":"2.50","worst_drawdown":"1","open_positions":0},
        "tape":{"dates":["2026-11-26"],"strategy_calls":20},
        "strategy_failures":{},
        "fills":[fill(held + 34_200_000, true), fill(held + 34_201_000, false)],
    });
    let in_sample_run = json!({
        "summary":{"trades":3,"net_pnl":"9.25","worst_drawdown":"4","open_positions":0},
        "tape":{"dates":["2026-11-23","2026-11-25"],"strategy_calls":40},
        "strategy_failures":{"strategy_wall_timeout":1},
    });
    let sha = "ab".repeat(32);
    let report = split_report(holdout_run, &in_sample_run, &split, &sha)?;
    // The top level is the held-out run.
    assert_eq!(report["summary"]["net_pnl"], json!("2.50"));
    assert_eq!(
        report["holdout"],
        json!({"rule":"most_recent_third_v1","sessions":["2026-11-26"],
            "from_ms":held,"to_ms":held+23*3_600_000,"round_trips":1,
            "active_dates":["2026-11-26"]})
    );
    assert_eq!(
        report["in_sample"],
        json!({"sessions":["2026-11-23","2026-11-25"],"from_ms":at(sessions[0]),
            "to_ms":held-1,"report_sha256":sha,
            "summary":in_sample_run["summary"],"tape":in_sample_run["tape"],
            "strategy_failures":{"strategy_wall_timeout":1}})
    );
    Ok(())
}

/// #77: a comparison publishes one batch. A task a stopped process left behind
/// has no batch and keeps the incumbent; a finished one answers with its legs.
#[test]
fn a_comparison_publishes_one_batch_or_none() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let (c, _cfg) = owner_fixture(root, &settings(root, &root.join("nivra-analysis")));
    let jobs = crate::runtime::rollover::root(&c)?.join("strategy-comparison-jobs");
    fs::create_dir_all(&jobs)?;
    // What a controller that stopped inside the pass leaves on disk: no legs,
    // no result, and the status the restart rule has to read.
    fs::write(
        jobs.join("0123456789abcdef.json"),
        json!({"task_id":"compare-0123456789abcdef","revision":1,"job":"comparison",
            "status":"running","pid":1,"incumbent":"fallback:first"})
        .to_string(),
    )?;
    let stopped = comparison_result(&c, "compare-0123456789abcdef")?;
    assert_eq!(stopped["status"], "abandoned", "{stopped}");
    assert_eq!(stopped["retention"]["keep"], "fallback:first");
    assert_eq!(
        stopped["retention"]["reason"],
        "strategy_replay_process_stopped"
    );
    assert!(
        stopped["legs"].is_null(),
        "a partial batch must not publish"
    );
    // A graded replay's task is not a comparison, so this reader refuses it
    // instead of answering with someone else's record.
    assert!(comparison_result(&c, "replay-0123456789abcdef").is_err());
    // A finished comparison answers with the batch it recorded, leg by leg,
    // and records no acceptance or registration of its own.
    let batch = json!({"status":"completed","evidence":"forward_session_tape","graded":false,
        "registered":false,"incumbent":"fallback:second",
        "data":{"session":c.session,"previous_session":c.previous_session,"cutoff_ms":1,"max_tick_id":10},
        "legs":[{"run_id":"fallback:second","status":"reported","summary":{"net_pnl":"2.49"}},
            {"run_id":"fallback:first","status":"refused","reason":"strategy_review_unsafe"}],
        "retention":{"keep":"fallback:second","reason":"comparison_incomplete"}});
    fs::write(
        jobs.join("fedcba9876543210.json"),
        json!({"task_id":"compare-fedcba9876543210","revision":1,"job":"comparison",
            "status":"finished","pid":1,"incumbent":"fallback:second","result":batch})
        .to_string(),
    )?;
    let answer = comparison_result(&c, "compare-fedcba9876543210")?;
    assert_eq!(answer, batch);
    assert_eq!(answer["legs"][1]["reason"], "strategy_review_unsafe");
    assert_eq!(answer["graded"], false);
    let at = nivra_core::time::ist_midnight_ms(c.previous_session);
    let library =
        crate::runtime::strategy_library::Library::at(crate::runtime::strategy_library::root(&c)?);
    library.record_holdout(crate::runtime::strategy_library::HoldoutUse {
        strategy_id: "a".repeat(64),
        source_sha256: "b".repeat(64),
        report_sha256: "c".repeat(64),
        sessions: vec![c.previous_session],
        from_ms: at,
        to_ms: at + 86_399_999,
        verdict: "accepted".into(),
        at_ms: 1,
    })?;
    let protected = comparison_result(&c, "compare-fedcba9876543210")?;
    assert_eq!(protected["reason"], "comparison_window_protected");
    assert!(protected["legs"].is_null(), "{protected}");
    Ok(())
}

/// #77: a holdout the library already graded seals its dates for a diagnostic.
/// The check is by date, so a second caller with its own arguments is refused
/// too, and nothing is spent by asking.
#[test]
fn a_spent_holdout_date_seals_a_comparison_window() -> Result<()> {
    use crate::runtime::harness::research::backtest::comparison::{Protection, Window};
    use crate::runtime::planner::StrategyExecution;
    use crate::runtime::strategy_library::{HoldoutUse, Library};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let base = settings(root, &root.join("nivra-analysis"));
    let (c, mut cfg) = owner_fixture(root, &base);
    let mut research = candidate_settings(root, &base);
    research.candidate_compute.as_mut().unwrap().strategy = Some(serde_json::from_value(json!({
        "enabled":true,"abi":"strategy_actions_luau_v1","max_quote_events":100,
        "max_observations":1000,"max_tape_bytes":1048576
    }))?);
    cfg.research_tools = Some(research);
    cfg.strategy_execution = Some(StrategyExecution {
        enabled: true,
        fallback: vec!["vwap_trend".into(), "vwap_reversion".into()],
        ..Default::default()
    });
    candidate_execution_book(&c);
    let library = Library::at(crate::runtime::strategy_library::root(&c)?);
    let sealed: chrono::NaiveDate = "2026-10-14".parse()?;
    let at = nivra_core::time::ist_midnight_ms;
    library.record_holdout(HoldoutUse {
        strategy_id: "a".repeat(64),
        source_sha256: "b".repeat(64),
        report_sha256: "c".repeat(64),
        sessions: vec![sealed],
        from_ms: at(sealed),
        to_ms: at(sealed) + 23 * 3_600_000,
        verdict: "accepted".into(),
        at_ms: 1,
    })?;
    let protection = Protection::load(&c)?;
    let window = |day: chrono::NaiveDate| Window {
        from_day: day,
        to_day: day,
        from_ms: at(day),
        to_ms: at(day) + 23 * 3_600_000,
    };
    assert_eq!(
        protection.refuses_cover(&window(sealed)),
        Some("comparison_window_protected")
    );
    // A second caller over a clear tape, naming the spent date itself, is
    // refused the same way.
    let clear: chrono::NaiveDate = "2026-11-24".parse()?;
    assert_eq!(protection.refuses_cover(&window(clear)), None);
    assert_eq!(
        protection.refuses_named(Some(at(sealed)), Some(at(clear))),
        Some("comparison_window_protected")
    );
    let earlier: chrono::NaiveDate = "2026-10-13".parse()?;
    assert_eq!(
        protection.refuses_named(Some(at(earlier)), Some(at(sealed))),
        Some("comparison_window_protected")
    );
    let compare = |from_ms, to_ms| -> Result<Value> {
        let submitted = comparison_submit(
            &c,
            &cfg,
            Lane::Desk,
            "fixture",
            ComparisonArgs { from_ms, to_ms },
            candidate_at(9, 23),
        )?;
        let task_id = submitted["task_id"].as_str().expect("queued comparison");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let answer = comparison_result(&c, task_id)?;
            if !matches!(answer["status"].as_str(), Some("queued" | "running")) {
                return Ok(answer);
            }
            assert!(
                std::time::Instant::now() < deadline,
                "comparison did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    };
    let refused = compare(Some(at(earlier)), Some(at(c.session)))?;
    assert_eq!(
        refused["reason"], "comparison_window_protected",
        "{refused}"
    );
    assert!(refused["legs"].is_null());

    let allowed = compare(None, None)?;
    assert_eq!(allowed["status"], "completed", "{allowed}");
    assert_eq!(allowed["legs"].as_array().unwrap().len(), 2);
    assert_eq!(allowed["legs"][0]["status"], "reported", "{allowed}");
    assert_eq!(allowed["legs"][1]["status"], "reported", "{allowed}");
    assert_eq!(allowed["window"]["from_ms"], candidate_at(9, 20));
    assert_eq!(allowed["window"]["to_ms"], candidate_at(9, 22) + 500);
    assert_eq!(allowed["graded"], false);
    assert_eq!(allowed["registered"], false);
    // Asking spent nothing: the library still holds exactly the one grade.
    assert_eq!(library.spent_holdout_dates()?, vec![sealed]);
    Ok(())
}
