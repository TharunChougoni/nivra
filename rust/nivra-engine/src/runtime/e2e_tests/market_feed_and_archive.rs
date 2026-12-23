use super::*;
use crate::runtime::{
    market_archive::capture::Writer as ArchiveWriter,
    market_feed::{Cache, Settings, wire},
};
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn e2e_feed_wire_decode_filters_unsubscribed_keys_and_preserves_receipt_time() {
    let base_ms = 1_761_729_300_000_i64;
    let key_full = "NSE_EQ|INE000000001".to_owned();
    let key_dropped = "NSE_EQ|INE000000002".to_owned();

    let mut feeds = BTreeMap::new();
    feeds.insert(
        key_full.clone(),
        wire::Feed {
            kind: Some(wire::FeedKind::Full(wire::FullFeed {
                market: Some(wire::MarketFullFeed {
                    ltpc: Some(wire::Ltpc {
                        ltp: 100.5,
                        ltt: base_ms,
                        ltq: 25,
                        cp: 99.0,
                    }),
                    levels: Some(wire::MarketLevel {
                        levels: vec![wire::BookLevel {
                            bid_units: 200,
                            bid: 100.45,
                            ask_units: 150,
                            ask: 100.55,
                        }],
                    }),
                    atp: 100.5,
                    vtt: 1000,
                    oi: 0.0,
                    tbq: 200.0,
                    tsq: 150.0,
                }),
            })),
        },
    );
    feeds.insert(
        key_dropped.clone(),
        wire::Feed {
            kind: Some(wire::FeedKind::Ltpc(wire::Ltpc {
                ltp: 250.0,
                ltt: base_ms,
                ltq: 10,
                cp: 248.0,
            })),
        },
    );
    let frame = wire::Response {
        kind: 1,
        feeds,
        current_ts: base_ms,
        market_info: None,
    }
    .encode_to_vec();

    // Wire decode keeps ONLY explicitly allowed keys (prevents ghost Full quotes after unsubscribe/reconnect).
    let allowed = BTreeSet::from([key_full.clone()]);
    let decoded = wire::decode(&frame, base_ms + 100, 10_000, &allowed).unwrap();
    assert_eq!(decoded.points.len(), 1);
    assert!(!decoded.points.contains_key(&key_dropped));

    let point = decoded.points.get(&key_full).expect("allowed full quote");
    let depth = point.depth.as_ref().expect("executable depth");
    let exec = depth
        .touch
        .as_ref()
        .expect("executable quote from full depth");
    assert_eq!(point.receipt, base_ms + 100);
    assert_eq!(
        exec.bid,
        nivra_core::finance::Price::parse("100.45").unwrap()
    );
    assert_eq!(
        exec.ask,
        nivra_core::finance::Price::parse("100.55").unwrap()
    );
    assert!(exec.fresh(base_ms + 500, nivra_core::market::MAX_FINANCIAL_AGE_MS));
    assert!(!exec.fresh(base_ms + 3_000, nivra_core::market::MAX_FINANCIAL_AGE_MS));

    // Queueing depth into Cache routes held keys to held depth updates and records health.
    let mut cache = Cache::default();
    cache.held.insert(key_full.clone());
    assert!(cache.queue_depth(&key_full, point).is_some());
    let health = cache.health(base_ms + 500, &Settings::default());
    assert!(health.is_object());
}

#[test]
fn e2e_archive_spool_stages_quotes_durably_when_archive_offline() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("2026-10-16");
    std::fs::create_dir_all(&session_dir).unwrap();
    let password_file = dir.path().join("archive-password");
    std::fs::write(&password_file, "fixture-pass\n").unwrap();
    let settings = MarketArchiveSettings {
        url: "postgresql://nivra@127.0.0.1:1/nivra_market".into(),
        password_file,
        retention: Default::default(),
    };

    let writer = ArchiveWriter::start(&session_dir, dir.path(), settings).unwrap();
    assert!(session_dir.join("archive-spool.sqlite").is_file());
    drop(writer);
}

/// The universe rank on its worker: the same projection, shortlist and
/// ranking as an inline rank over 2,774 names; stale requests coalesce and
/// the newest wins, keeping a due scanner checkpoint; each result signals the
/// controller; a drop mid-rank joins the thread; a restart resumes from the
/// checkpoint the worker wrote.
#[test]
fn e2e_universe_rank_worker_matches_inline_rank_coalesces_and_stops() {
    use crate::runtime::controller_events::{Event, Inbox};
    use crate::runtime::discovery;
    use crate::runtime::wide::controller::rank_worker::{RankRequest, RankWorker};
    use nivra_core::execution::{Instrument, MarketFields, Sample, Scanner};
    use nivra_core::finance::{Amount, Price};
    use std::sync::Arc;
    use std::time::Duration;

    let now = 1_761_729_300_000_i64;
    let instruments = (0..2774)
        .map(|n| Instrument {
            key: format!("NSE_EQ|INE{n:09}"),
            symbol: format!("SYN{n}"),
            series: "EQ".into(),
            tick: Price::parse("0.05").unwrap(),
            etf: false,
        })
        .collect::<Vec<_>>();
    let mut scan = Scanner::default();
    for (n, instrument) in instruments.iter().enumerate() {
        let price = |rupees: usize| Price::parse(&format!("{rupees}.05")).unwrap();
        let current = price(100 + n % 97);
        scan.samples.insert(
            instrument.key.clone(),
            Sample {
                seen: now - 500,
                last: now - 500,
                source: Some(now - 500),
                current: Some(current),
                history: vec![price(100 + n % 89), current],
                reason: "eligible_no_signal".into(),
                // Only the first name's metadata is recent enough to preload.
                market_fields_receipt: (n == 0).then_some(now - 1_000),
                market_fields: Some(MarketFields {
                    session_vwap: None,
                    best_bid: None,
                    best_bid_qty: None,
                    best_ask: None,
                    best_ask_qty: None,
                    total_buy_quantity: None,
                    total_sell_quantity: None,
                    lower_circuit_limit: Amount::parse("50").unwrap(),
                    upper_circuit_limit: Amount::parse("400").unwrap(),
                    volume: 1_000_000,
                }),
                ..Sample::default()
            },
        );
    }
    let universe = Arc::new(
        serde_json::from_value::<crate::runtime::wide::universe::Universe>(serde_json::json!({
            "instruments": instruments, "exclusions": {}, "file_date": "2026-10-16",
            "session": "2026-10-16", "security_sha256": "", "broker_sha256": "",
            "suspended_sha256": "", "received_ms": 0
        }))
        .unwrap(),
    );
    let settings: discovery::Settings =
        serde_json::from_value(serde_json::json!({"max_scan_age_ms": 60_000, "max_prospects": 20}))
            .unwrap();
    let inline = discovery::project(&scan, &universe.instruments, &settings, now);
    assert_eq!(discovery::candidates(&inline).len(), 20, "a full shortlist");

    let book = tempfile::tempdir().unwrap();
    let inbox = Inbox::new();
    let worker = RankWorker::start(inbox.notify()).unwrap();
    // Snapshots are taken first, so the three requests land back to back
    // while the first rank still runs.
    let requests = (1..=3)
        .map(|epoch| RankRequest {
            epoch,
            scan: std::sync::Arc::new(scan.clone()),
            universe: Arc::clone(&universe),
            settings: settings.clone(),
            now,
            // Only the first is due: a replaced request hands it on.
            checkpoint: (epoch == 1).then(|| book.path().to_owned()),
        })
        .collect::<Vec<_>>();
    for request in requests {
        worker.request(request);
    }
    assert!(worker.busy(), "a request never waits for the rank");
    loop {
        let events = inbox.wait(Duration::from_secs(60));
        assert!(
            events.contains(Event::Rank),
            "each rank signals the controller"
        );
        if !worker.busy() {
            break;
        }
    }
    assert!(
        worker.coalesced() >= 1,
        "a request not yet started is replaced"
    );
    let result = worker.take().expect("the newest rank");
    assert_eq!(result.epoch, 3, "the newest request wins");
    assert!(worker.take().is_none(), "a result is read once");
    assert_eq!(result.projection, inline);
    assert_eq!(result.candidates, discovery::candidates(&inline));
    let keys = |ranking: &[crate::runtime::agent::Ranked]| {
        ranking
            .iter()
            .map(|row| row.instrument_key.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        keys(&result.ranking),
        keys(&crate::runtime::agent::service::ranking(&inline))
    );
    assert_eq!(result.instruments_scanned, 2774);

    // Dropped mid-rank: the thread finishes that rank, exits and is joined.
    worker.request(RankRequest {
        epoch: 4,
        scan: std::sync::Arc::new(scan),
        universe,
        settings,
        now,
        checkpoint: None,
    });
    drop(worker);
    let rank_threads = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .filter(|name| name.trim() == "universe-rank")
        .count();
    assert_eq!(rank_threads, 0, "no rank thread outlives its worker");

    let restored = crate::runtime::wide::load_scanner(
        book.path(),
        900_000,
        now,
        &nivra_core::execution::ExecutionSettings::default(),
    )
    .unwrap();
    assert_eq!(restored.samples.len(), 2774, "the checkpoint was written");
    let first = &restored.samples[&instruments[0].key];
    assert!(first.metadata_preloaded && first.market_fields.is_some());
    let second = &restored.samples[&instruments[1].key];
    assert!(!second.metadata_preloaded && second.market_fields.is_none());
    assert!(
        std::fs::read_dir(book.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".tmp")),
        "no temporary file is left behind"
    );
}

#[test]
fn e2e_history_coverage_reaches_ready_with_verified_empty_gaps_and_blocks_conflicts() {
    use crate::runtime::history_download::Pass;
    use crate::runtime::preparation::{
        CoverageStatus, apply_coverage, apply_run_outcome, base_report,
    };
    use chrono::NaiveDate;
    use nivra_store::market_archive::DailyCoverage;

    let d1 = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
    let d2 = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    let d3 = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
    let target = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();

    // 1. Recent IPO / thinly traded stock with verified covered_empty bars reaches READY
    //    while keeping missing_bars and missing_sessions explicit.
    let report = apply_coverage(
        base_report(target, d3, 2, 6),
        vec![
            DailyCoverage {
                key: "NSE_EQ|ESTABLISHED".into(),
                observed: 3,
                average_volume: Some(1_000_000.0),
                covered_empty: 0,
                excluded: 0,
                missing: vec![],
            },
            DailyCoverage {
                key: "NSE_EQ|RECENTIPO".into(),
                observed: 1,
                average_volume: Some(50_000.0),
                covered_empty: 2,
                excluded: 0,
                missing: vec![d1, d2],
            },
        ],
    );
    assert_eq!(report.status, CoverageStatus::Ready);
    assert_eq!(report.ready_instruments, 2);
    assert_eq!(report.observed_bars, 4);
    assert_eq!(report.missing_bars, 2);
    assert_eq!(report.covered_empty_bars, 2);
    assert_eq!(report.retryable_missing_bars, 0);
    assert_eq!(
        report.missing_sessions.get("NSE_EQ|RECENTIPO"),
        Some(&vec![d1, d2])
    );

    // 2. An archive with zero genuine observed bars never claims Ready.
    let empty = apply_coverage(
        base_report(target, d3, 1, 3),
        vec![DailyCoverage {
            key: "NSE_EQ|NO_BARS".into(),
            observed: 0,
            average_volume: None,
            covered_empty: 3,
            excluded: 0,
            missing: vec![d1, d2, d3],
        }],
    );
    assert_eq!(empty.status, CoverageStatus::Partial);

    // 3. A single retryable missing bar keeps the pass PARTIAL.
    let partial = apply_coverage(
        base_report(target, d3, 2, 6),
        vec![
            DailyCoverage {
                key: "NSE_EQ|ESTABLISHED".into(),
                observed: 3,
                average_volume: Some(1_000_000.0),
                covered_empty: 0,
                excluded: 0,
                missing: vec![],
            },
            DailyCoverage {
                key: "NSE_EQ|CHOICEIN".into(),
                observed: 1,
                average_volume: Some(500_000.0),
                covered_empty: 0,
                excluded: 0,
                missing: vec![d2, d3],
            },
        ],
    );
    assert_eq!(partial.status, CoverageStatus::Partial);
    assert_eq!(partial.ready_instruments, 1);
    assert_eq!(partial.retryable_missing_bars, 2);

    // 4. A pass reporting a conflict/skipped failure is downgraded from Ready to Partial.
    let mut pass = Pass::default();
    pass.scale_conflicts.insert("NSE_EQ|CHOICEIN".into());
    pass.conflicts.insert("NSE_EQ|CHOICEIN".into());
    let conflicted = apply_run_outcome(report, Ok(pass));
    assert_eq!(conflicted.status, CoverageStatus::Partial);
    assert_eq!(
        conflicted.failure.as_deref(),
        Some("archive_candle_scale_conflicts:1")
    );
}
