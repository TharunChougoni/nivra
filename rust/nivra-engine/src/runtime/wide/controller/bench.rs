//! Release `perf-bench` hook: a controller started on a temporary book with
//! the full universe and a seeded scanner, timed through its own dashboard
//! publish and scanner checkpoint.
use super::*;
use crate::runtime::perf_bench::percentiles_us;
use std::time::Instant;

/// What the bench seeds before it times anything.
pub(in crate::runtime) struct Seed {
    pub(in crate::runtime) instruments: Vec<Instrument>,
    pub(in crate::runtime) scan: Scanner,
}

/// Time `publish` and the scanner checkpoint on a started controller. `book`
/// opens positions and records fills on the controller's own portfolio.
pub(in crate::runtime) fn controller_passes(
    c: &Config,
    seed: Seed,
    book: impl FnOnce(&mut Portfolio) -> Result<()>,
) -> Result<serde_json::Value> {
    let mut ctl = Controller::start_with_dashboard(c, false)?;
    let universe: Universe = serde_json::from_value(serde_json::json!({
        "instruments": seed.instruments,
        "exclusions": {"suspended": 12, "not_eq": 40},
        "file_date": c.session,
        "session": c.session,
        "security_sha256": "bench",
        "broker_sha256": "bench",
        "suspended_sha256": "bench",
        "received_ms": millis(),
    }))?;
    let universe = Arc::new(universe);
    ctl.tradable = universe.instruments.clone();
    ctl.universe = Some(Arc::clone(&universe));
    ctl.scan = seed.scan;
    ctl.scan.settings = c.execution.clone();
    // Both executors report their status on every view; neither starts a
    // worker here.
    for (sleeve, fallback) in [
        (SleeveId::CashIntraday, "vwap_trend"),
        (SleeveId::Options, "nifty_option_orb_vwap"),
    ] {
        let run = super::super::strategy_run::StrategyRun::new(
            crate::runtime::strategy_library::Library::at(c.directory.join("strategy-library")),
            crate::runtime::strategy::WorkerConfig::default(),
            crate::runtime::strategy_library::choice::ChoicePolicy {
                sleeve,
                fallback: vec![fallback.into()],
                ..Default::default()
            },
            None,
        );
        ctl.runs.insert(sleeve, run);
    }
    book(&mut ctl.p)?;
    persist(&mut ctl.db, c, &ctl.p, millis(), None, None, "bench_seed")?;
    let settings = ctl
        .event_config
        .as_ref()
        .and_then(|cfg| cfg.discovery.clone())
        .ok_or("bench_discovery_required")?;
    let mut publish_us = Vec::new();
    for _ in 0..30 {
        // The rank worker refreshes this every `tick_ms`, off the controller.
        let projection = super::super::super::discovery::project(
            &ctl.scan,
            &universe.instruments,
            &settings,
            millis(),
        );
        ctl.discovery_projection = Some((millis(), projection));
        ctl.publish_throttle = view::PublishThrottle::default();
        let now = millis();
        let t = Now {
            now,
            day: local(now).date_naive(),
            m: minute(now),
        };
        let t0 = Instant::now();
        ctl.publish(t, "bench".into(), true, true, false)?;
        publish_us.push(t0.elapsed().as_micros());
        // The summary publisher encodes each view in its own thread; give it
        // the second a real pass leaves it.
        std::thread::sleep(Duration::from_millis(150));
    }
    let view = ctl
        .view
        .lock()
        .map_err(|_| Fail::new("dashboard_lock"))?
        .clone();
    let view_bytes = view.to_string().len();
    if let Ok(path) = std::env::var("NIVRA_BENCH_VIEW_DUMP") {
        fs::write(path, serde_json::to_string_pretty(&view)?)?;
    }
    let mut encode_us = Vec::new();
    for _ in 0..10 {
        let t0 = Instant::now();
        web::refresh_prepared_summary(&view, Some(&c.directory));
        encode_us.push(t0.elapsed().as_micros());
    }
    // The checkpoint the rank worker writes from its request's scanner copy;
    // the controller only marks a rank request as due.
    let mut checkpoint_us = Vec::new();
    for _ in 0..20 {
        let t0 = Instant::now();
        write_scanner(&c.directory, "rank", &ctl.scan)?;
        checkpoint_us.push(t0.elapsed().as_micros());
    }
    let scanner_bytes = fs::metadata(c.directory.join("scanner.json"))?.len();
    let restored = load_scanner(&c.directory, 900_000, millis(), &c.execution)?;
    if restored.samples.len() != ctl.scan.samples.len() {
        return Err("bench_scanner_restore_mismatch".into());
    }
    Ok(serde_json::json!({
        "instruments": universe.instruments.len(),
        "fills": ctl.p.fills.len(),
        "open_positions": ctl.p.positions.len(),
        "publish": {
            "view_bytes": view_bytes,
            "controller_thread": percentiles_us(publish_us),
            "summary_encode_publisher_thread": percentiles_us(encode_us),
        },
        "scanner_checkpoint": {
            "body_bytes": scanner_bytes,
            "controller_thread_us": 0,
            "rank_worker_thread": percentiles_us(checkpoint_us),
        },
    }))
}
