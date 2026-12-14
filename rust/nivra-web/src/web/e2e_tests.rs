//! Vertical E2E tests for the read-only authenticated dashboard HTTP/SSE server,
//! v1 API projections, secret redaction, workspace jail, and React v2 bundle.

use super::*;
use crate::instrument_catalog::{Catalog, Settings as CatalogSettings, project};
use nivra_core::{
    execution::{ExitIntent, Instrument, Portfolio, Quote},
    feature_store::{FeatureStore, FeatureStoreSettings},
    finance::Price,
    risk::RiskPolicy,
    time::ExchangeDate,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};

fn req(line: &str, headers: &str) -> String {
    format!(
        "{line} HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nAuthorization: Bearer fixture\r\n{headers}\r\n"
    )
}

fn send_tcp(addr: std::net::SocketAddr, raw: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream.write_all(raw).unwrap();
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn spawn_test_server(ctx: Ctx) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let sender = worker_pool(Arc::new(ctx)).unwrap();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            enqueue(&sender, stream);
        }
    });
    addr
}

#[test]
fn e2e_assets_auth_host_origin_and_tcp_server() {
    let view = Arc::new(Mutex::new(json!({
        "mode": "paper",
        "paper_only": true,
        "live_enabled": false,
        "status": "scanning",
        "as_of_ms": millis(),
        "account": "fixture-account",
        "token": "secret-should-be-redacted"
    })));
    let public = DashboardPublicHost::try_from("dashboard.example.test".to_owned()).unwrap();
    let ctx = Ctx::new(
        "fixture".into(),
        Some(public),
        Arc::clone(&view),
        DashboardSettings {
            workers: 2,
            queue: 4,
            ..DashboardSettings::default()
        },
    );
    let addr = spawn_test_server(ctx.clone());

    // 1. Static v2 bundle serves with ETag/304, gzip, and matches SOURCES.md hashes.
    let page = ctx.respond(
        "GET / HTTP/1.1\r\nHost: dashboard.example.test\r\n\r\n",
        b"",
    );
    assert_eq!(page.code, "200 OK");
    let etag = page.etag.clone().expect("asset etag");
    let cached = ctx.respond(
        &format!("GET / HTTP/1.1\r\nHost: dashboard.example.test\r\nIf-None-Match: {etag}\r\n\r\n"),
        b"",
    );
    assert_eq!(cached.code, "304 Not Modified");
    assert!(cached.body.is_empty());

    let gz_js = ctx.respond(
        "GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nAccept-Encoding: gzip\r\n\r\n",
        b"",
    );
    assert_eq!(gz_js.code, "200 OK");
    assert_eq!(gz_js.encoding, Some("gzip"));
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(gz_js.body.as_slice())
        .read_to_end(&mut decoded)
        .unwrap();
    assert_eq!(
        decoded,
        V2.iter().find(|(name, _, _)| *name == "app.js").unwrap().2
    );

    let sources = std::str::from_utf8(
        V2.iter()
            .find(|(name, _, _)| *name == "SOURCES.md")
            .unwrap()
            .2,
    )
    .unwrap();
    for line in sources.lines() {
        let cols: Vec<_> = line.split('|').map(str::trim).collect();
        if cols.len() < 7
            || cols[1].is_empty()
            || cols[1] == "package"
            || cols[1].chars().all(|c| c == '-' || c == ':')
        {
            continue;
        }
        let bytes = V2
            .iter()
            .find(|(name, _, _)| *name == cols[3])
            .unwrap_or_else(|| panic!("missing {}", cols[3]))
            .2;
        assert_eq!(digest(bytes), cols[5], "{}", cols[3]);
    }
    for (name, _, bytes) in V2 {
        if !name.starts_with("vendor/") && name.ends_with(".js") {
            assert!(!std::str::from_utf8(bytes).unwrap().contains("eval("));
        }
    }

    // 2. Host/Origin/Bearer auth fail closed over real TCP.
    let bad_host = send_tcp(
        addr,
        b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\nAuthorization: Bearer fixture\r\n\r\n",
    );
    assert!(bad_host.starts_with("HTTP/1.1 403 Forbidden"));

    let bad_token = send_tcp(
        addr,
        b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nAuthorization: Bearer wrong\r\n\r\n",
    );
    assert!(bad_token.starts_with("HTTP/1.1 401 Unauthorized"));

    let bad_origin = send_tcp(
        addr,
        b"POST /api/v1/backtest HTTP/1.1\r\nHost: dashboard.example.test\r\nOrigin: https://evil.example\r\nAuthorization: Bearer fixture\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    );
    assert!(
        bad_origin.starts_with("HTTP/1.1 403 Forbidden")
            || bad_origin.starts_with("HTTP/1.1 409 Conflict")
    );

    let ambiguous = send_tcp(
        addr,
        b"POST /api/v1/backtest HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\nbody",
    );
    assert!(ambiguous.starts_with("HTTP/1.1 400 Bad Request"));

    // 3. Valid authenticated health check over real TCP returns v1 release + updater fields.
    let ok = send_tcp(
        addr,
        b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nAuthorization: Bearer fixture\r\n\r\n",
    );
    assert!(ok.starts_with("HTTP/1.1 200 OK"));
    let (_, body_str) = ok.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body_str).unwrap();
    assert_eq!(body["v"], 1);
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["live_enabled"], false);
    assert!(body.as_object().unwrap().contains_key("updater"));
}

#[test]
fn e2e_v1_projections_risk_catalog_and_redaction() {
    let _feed_guard = crate::event_feed::TEST_FEED_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    v1::reset_prepared_summary();

    // Build a real Portfolio with RiskPolicy and trigger a daily loss reducing latch.
    let fragment: Value = serde_json::from_str(include_str!(
        "../../../../packaging/rust/risk.fragment.json"
    ))
    .unwrap();
    let mut policy: RiskPolicy = serde_json::from_value(fragment["risk"].clone()).unwrap();
    policy.daily_loss_bps = 200;
    policy.drawdown_bps = 1000;

    let session = ExchangeDate::parse("2026-10-29").unwrap();
    let at = chrono::DateTime::parse_from_rfc3339("2026-10-29T09:15:00+05:30")
        .unwrap()
        .timestamp_millis();
    let mut p = Portfolio::new();
    p.costs = Some(
        serde_json::from_str(include_str!(
            "../../../../fixtures/test-legacy-paper-costs.json"
        ))
        .unwrap(),
    );
    let sizing = json!({
        "risk_per_trade_bps": 10000, "max_position_bps": 10000,
        "max_positions": 20, "min_order_rupees": "0"
    });
    let roomy = |capital: &str| json!({"capital": capital, "sizing": sizing, "loss_bps": 10000, "drawdown_bps": 10000});
    let sleeves: nivra_core::sleeve::SleeveConfigs = serde_json::from_value(json!({
        "options": roomy("0"),
        "cash_intraday": roomy("5000"),
        "cash_swing": {"capital": "0", "sizing": sizing, "drawdown_bps": 10000}
    }))
    .unwrap();
    p.sizing = Some(sleeves.policies());
    p.attach_risk(policy, session).unwrap();

    let eq_key = "NSE_EQ|INE000000001";
    let inst = Instrument {
        etf: false,
        key: eq_key.into(),
        symbol: "SYN".into(),
        series: "EQ".into(),
        tick: Price::parse("0.05").unwrap(),
    };
    assert!(
        p.execute_plan(
            at,
            &inst,
            &Quote {
                bid: Price::parse("100").unwrap(),
                ask: Price::parse("100").unwrap(),
                bid_units: 100,
                deeper_bids: Vec::new(),
                ask_units: 100,
                source: at,
                receipt: at,
            },
            nivra_core::execution::PlanOrder {
                sleeve: nivra_core::book::SleeveId::CashIntraday,
                buy: true,
                units: 10,
                max_price: Price::parse("101").unwrap(),
                exit: ExitIntent {
                    stop: Some(Price::parse("70").unwrap()),
                    target: None,
                    time: None,
                },
                decision: "risk-v1"
            }
        )
        .unwrap()
        .is_ok()
    );
    p.protect(
        at + 600,
        &std::collections::BTreeMap::from([(
            eq_key.into(),
            Quote {
                bid: Price::parse("70").unwrap(),
                ask: Price::parse("70").unwrap(),
                bid_units: 100,
                deeper_bids: Vec::new(),
                ask_units: 100,
                source: at + 600,
                receipt: at + 600,
            },
        )]),
    )
    .unwrap();
    let report = p.risk_snapshot(at + 700).unwrap().unwrap();
    let risk = json!({
        "enabled": true,
        "mode": report.mode.as_str(),
        "coverage": report.coverage.as_str(),
        "baseline": report.baseline,
        "high_water": report.high_water,
        "daily_loss": report.daily_loss,
        "drawdown": report.drawdown,
        "latches": report.latches,
    });
    assert_eq!(risk["mode"], "reducing");
    assert_eq!(risk["latches"][0]["reason"], "daily_loss");
    assert_eq!(risk["latches"][0]["scope"], "book");

    // Project a real gzipped BOD instrument catalog.
    let cash_catalog = json!({
        "session": "2026-10-29",
        "source_hashes": {"upstox_nse_bod_sha256": "abc"},
        "items": [{
            "instrument_key": eq_key, "symbol": "SYN", "tick": "0.05", "tick_unit": "INR"
        }]
    });
    let raw_bod = json!([
        {"instrument_key": eq_key, "segment": "NSE_EQ", "exchange": "NSE", "trading_symbol": "SYN", "instrument_type": "EQ", "lot_size": 1, "tick_size": 5},
        {"instrument_key": "NSE_FO|SYN26NOVFUT", "segment": "NSE_FO", "exchange": "NSE", "trading_symbol": "SYN26NOVFUT", "instrument_type": "FUT", "lot_size": 50, "tick_size": 5}
    ]);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&serde_json::to_vec(&raw_bod).unwrap())
        .unwrap();
    let gz_bytes = gz.finish().unwrap();
    let bod_hash = digest(&gz_bytes);
    let display = project(
        &gz_bytes,
        &CatalogSettings::default(),
        &cash_catalog,
        at,
        &bod_hash,
        "fixture_bod",
    )
    .unwrap();
    let mut catalog = Catalog::new(cash_catalog);
    catalog.display = Some(Ok(display));

    let view = Arc::new(Mutex::new(json!({
        "paper_only": true,
        "live_enabled": false,
        "account": "Bearer leak-should-redact",
        "authorized_session": "2026-10-29",
        "status": "scanning",
        "as_of_ms": at + 700,
        "controller_heartbeat": crate::operational_health::heartbeat(at + 700, 500, 1),
        "controller_latency": {
            "unit": "log2_us_bucket_upper_bound",
            "stages": {"fast_trade": {"samples": 3, "p50_us": 63, "p95_us": 1023, "p99_us": 1023, "max_us": 1023}},
            "db_size_bytes": 4096
        },
        "options_authority": {
            "authority": {"state": "active", "slot": "open", "generation": 1, "since_ms": null},
            "slots": {"open": {"entry_from": 560, "entry_until": 630, "flatten_at": 645, "accepted_count": 0}}
        },
        "swing_plan": {
            "plan_date": "2026-10-29",
            "present": true,
            "filled": 2,
            "pending": 0
        },
        "capital": p.allocation().unwrap(),
        "sleeves": p.sleeve_views().unwrap(),
        "portfolio": p,
        "risk": risk,
        "discovery": {
            "fresh_count": 1, "stale_count": 0, "unseen_count": 0,
            "eligible_count": 1, "presented_count": 1,
            "prospects": [{"instrument_key": eq_key, "symbol": "SYN"}],
            "unavailable": [], "screen_reasons": {}
        },
        "universe_size": 1
    })));
    let ctx = Ctx::new(
        "fixture".into(),
        None,
        Arc::clone(&view),
        DashboardSettings::default(),
    )
    .with_series(
        Arc::new(Mutex::new(
            FeatureStore::new(FeatureStoreSettings::default()).unwrap(),
        )),
        Arc::new(Mutex::new(EquitySeries::new(15_000, 16))),
        Arc::new(Mutex::new(Some(catalog))),
    );

    // Check every core v1 route & secret redaction.
    for (route, expected_key) in [
        ("/api/v1/meta", "capabilities"),
        ("/api/v1/summary", "risk"),
        ("/api/v1/portfolio", "risk"),
        ("/api/v1/fills", "items"),
        ("/api/v1/scanner?segment=prospects", "items"),
        ("/api/v1/instruments?scope=all&kind=future", "items"),
        ("/api/v1/sessions", "items"),
        ("/api/v1/alerts", "items"),
    ] {
        let reply = ctx.respond(&req(&format!("GET {route}"), ""), b"");
        assert_eq!(reply.code, "200 OK", "route {route}");
        let text = String::from_utf8(reply.body).unwrap();
        assert!(
            !text.contains("leak-should-redact"),
            "secret leaked on {route}"
        );
        let body: Value = serde_json::from_str(&text).unwrap();
        assert!(
            body.get(expected_key).is_some(),
            "missing {expected_key} on {route}"
        );
    }

    // The summary carries the controller's latency readout verbatim.
    let reply = ctx.respond(&req("GET /api/v1/summary", ""), b"");
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(
        body["controller_latency"],
        view.lock().unwrap()["controller_latency"]
    );
    assert_eq!(
        body["options_authority"],
        view.lock().unwrap()["options_authority"]
    );
    assert_eq!(body["swing_plan"], view.lock().unwrap()["swing_plan"]);

    // Verify summary publisher + event_feed notification.
    let cursor = crate::event_feed::snapshot(0)["next"].as_u64().unwrap();
    publish_summary(view.lock().unwrap().clone(), None);
    let mut seen_event = false;
    for _ in 0..40 {
        let snap = crate::event_feed::snapshot(cursor);
        if !snap["events"].as_array().unwrap().is_empty() {
            seen_event = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        seen_event,
        "publish_summary should announce summary_changed"
    );
    v1::reset_prepared_summary();
}

#[test]
fn e2e_series_equity_and_archive_bounds() {
    let at = 1_761_729_300_000_i64;
    let mut equity = EquitySeries::new(15_000, 16);
    assert!(equity.observe(EquityCheckpoint {
        at,
        sleeves: None,
        cash: "10000",
        equity: "10050",
        stale_marks: Some(0),
    }));
    assert!(!equity.observe(EquityCheckpoint {
        at: at + 5_000,
        sleeves: None,
        cash: "10000",
        equity: "10060",
        stale_marks: Some(0),
    }));
    assert!(equity.observe(EquityCheckpoint {
        at: at + 20_000,
        sleeves: Some(&std::collections::BTreeMap::from([(
            nivra_core::book::SleeveId::Options,
            SleeveCheckpoint {
                equity: nivra_core::finance::Amount::parse("812.25").unwrap(),
                stale_marks: 1
            }
        )])),
        cash: "10000",
        equity: "10120",
        stale_marks: Some(1),
    }));

    let mut store = FeatureStore::new(FeatureStoreSettings::default()).unwrap();
    store.reset_for_session(chrono::NaiveDate::from_ymd_opt(2025, 10, 29).unwrap());
    store.observe("NSE_EQ|INE000000001", 100.0, at).unwrap();
    store
        .observe("NSE_EQ|INE000000001", 102.5, at + 60_000)
        .unwrap();

    let view = Arc::new(Mutex::new(json!({
        "paper_only": true, "live_enabled": false, "as_of_ms": at + 60_000
    })));
    let unreachable: ArchiveConnector = Arc::new(|| Err("archive_password_file_invalid".into()));
    let ctx = Ctx::new("fixture".into(), None, view, DashboardSettings::default())
        .with_series(
            Arc::new(Mutex::new(store)),
            Arc::new(Mutex::new(equity)),
            Arc::new(Mutex::new(None)),
        )
        .with_archive(Some(unreachable));

    let mut indices = FeatureStore::new(FeatureStoreSettings::default()).unwrap();
    indices.reset_for_session(chrono::NaiveDate::from_ymd_opt(2025, 10, 29).unwrap());
    indices.observe("NSE_INDEX|Nifty 50", 100.0, at).unwrap();
    let ctx = ctx.with_index_series(Arc::new(Mutex::new(indices)));
    let received = ctx.respond(
        &req(
            "GET /api/v1/series?kind=receipt-minute-bar&instrument=NSE_INDEX%7CNifty%2050",
            "",
        ),
        b"",
    );
    let data: Value = serde_json::from_slice(&received.body).unwrap();
    assert_eq!(data["points"].as_array().map(Vec::len), Some(1));
    let index=ctx.respond(&req("GET /api/v1/series?kind=archive-minute-bar&instrument=NSE_INDEX%7CNifty%2050&from=1761729300000&to=1761729360000",""),b"");
    assert_eq!(index.code, "200 OK");
    let eq_reply = ctx.respond(
        &req(
            &format!(
                "GET /api/v1/series?kind=account-equity&from={at}&to={}",
                at + 60_000
            ),
            "",
        ),
        b"",
    );
    assert_eq!(eq_reply.code, "200 OK");
    let eq_body: Value = serde_json::from_slice(&eq_reply.body).unwrap();
    assert_eq!(eq_body["points"].as_array().unwrap().len(), 2);
    assert!(eq_body["points"][0]["sleeves"].is_null());
    assert_eq!(
        eq_body["points"][1]["sleeves"]["options"],
        json!({"equity":"812.25","stale_marks":1})
    );

    let holding = json!({"instrument":{"key":"NSE_EQ|INE000000001"},"sleeve":"cash_swing"});
    let fill = |buy, units, price| {
        let mut row = holding.clone();
        row["buy"] = json!(buy);
        row["units"] = json!(units);
        row["price"] = json!(price);
        row["fee"] = json!("0");
        row["at"] = json!(at);
        row
    };
    let opening = |units, adjustments| {
        let mut lot = holding.clone();
        lot["units"] = json!(units);
        ctx.view.lock().unwrap()["portfolio"] = json!({"positions":{"NSE_EQ|INE000000001":lot},
            "fills":[fill(true,4,"100"),fill(true,3,"102"),fill(false,1,"103")],
            "corporate_adjustments":adjustments});
        let portfolio = ctx.respond(&req("GET /api/v1/portfolio", ""), b"");
        let body: Value = serde_json::from_slice(&portfolio.body).unwrap();
        body["positions"][0]["opening_fill"].clone()
    };
    assert_eq!(opening(6, json!([])), json!({"at":at,"price":"100"}));
    // A 1:2 split doubles the held units without a fill. The trace still
    // finds the opening fill, and its price is halved to read against the
    // post-split marks.
    let split = json!([{"at":at + 1,"action_id":"split","instrument_key":"NSE_EQ|INE000000001",
        "sleeve":"cash_swing","product":"cnc","units_before":6,"units_after":12,
        "entry_after":"50.5","cash_delta":"0","note":"split"}]);
    assert_eq!(opening(12, split.clone()), json!({"at":at,"price":"50"}));
    // A ledger that does not account for the held units names no opening.
    assert_eq!(opening(13, split), Value::Null);

    let bar_reply = ctx.respond(
        &req(
            &format!(
                "GET /api/v1/series?kind=receipt-minute-bar&instrument=NSE_EQ%7CINE000000001&from={at}&to={}",
                at + 120_000
            ),
            "",
        ),
        b"",
    );
    assert_eq!(bar_reply.code, "200 OK");
    let bar_body: Value = serde_json::from_slice(&bar_reply.body).unwrap();
    assert_eq!(bar_body["points"].as_array().unwrap().len(), 2);

    // Unreachable archive returns honest unavailable payload (never 500 or fabricated points).
    let arc_reply = ctx.respond(
        &req(
            "GET /api/v1/series?kind=archive-minute-bar&instrument=NSE_EQ%7CINE000000001&from=1000&to=86400000",
            "",
        ),
        b"",
    );
    assert_eq!(arc_reply.code, "200 OK");
    let arc_body: Value = serde_json::from_slice(&arc_reply.body).unwrap();
    assert_eq!(arc_body["unavailable"], true);
    assert_eq!(arc_body["reason"], "archive_unavailable");
    assert_eq!(arc_body["points"], json!([]));
}

#[test]
fn e2e_agent_selection_research_workspace_jail_and_rollover() {
    let tmp = tempfile::tempdir().unwrap();
    let sessions = tmp.path();
    let day1 = sessions.join("2026-10-29");
    let day2 = sessions.join("2026-10-30");
    let agent_dir = day1.join("model/agent");
    fs::create_dir_all(&agent_dir).unwrap();
    fs::create_dir_all(day2.join("model/agent")).unwrap();

    // Write agent turns + triggers + selection record.
    fs::write(
        agent_dir.join("turns.ndjson"),
        format!(
            "{}\n",
            json!({
                "turn_id": "t-1", "lane": "desk", "trigger": "open", "status": "ok",
                "started_ms": 1000, "finished_ms": 2000, "token": "sk-secret-token-value-1234567890"
            })
        ),
    )
    .unwrap();
    fs::write(
        agent_dir.join("triggers.ndjson"),
        format!(
            "{}\n{}\n{}\n",
            json!({"event":"desk_decision","sleeve":"options","at_ms":900,"choice":"earlier","state":"applied"}),
            json!({"event":"desk_decision","sleeve":"options","at_ms":1000,"choice":null,"state":"refused","rationale":"not-for-display"}),
            json!({"event": "selection", "at_ms": 1500, "record": {"sleeve": "cash_intraday", "session": "2026-10-29", "decision": "keep"}})
        ),
    )
    .unwrap();
    let sel_dir = sessions.join("strategy-rotation/selection");
    fs::create_dir_all(&sel_dir).unwrap();
    fs::write(
        sel_dir.join("cash_intraday.json"),
        serde_json::to_vec(&json!({
            "sleeve": "cash_intraday", "session": "2026-10-29", "decision": "keep", "authority": "host"
        }))
        .unwrap(),
    )
    .unwrap();

    // Populate research workspace + an external symlink escape attempt.
    let ws = sessions.join("research/workspace");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("notes.md"), "# Research Notes\n").unwrap();
    let outside = sessions.join("outside-secret.txt");
    fs::write(&outside, "top-secret").unwrap();
    std::os::unix::fs::symlink(&outside, ws.join("escape.txt")).unwrap();

    let session_root = SessionRoot::new(day1.clone());
    let view = Arc::new(Mutex::new(json!({
        "paper_only": true, "live_enabled": false, "as_of_ms": millis()
    })));
    let ctx = Ctx::new("fixture".into(), None, view, DashboardSettings::default())
        .with_session_root(session_root.clone());

    let agent = ctx.respond(&req("GET /api/v1/agent", ""), b"");
    assert_eq!(agent.code, "200 OK");
    let agent_text = String::from_utf8(agent.body).unwrap();
    assert!(!agent_text.contains("sk-secret-token-value-1234567890"));
    assert_eq!(
        serde_json::from_str::<Value>(&agent_text).unwrap()["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let sel = ctx.respond(&req("GET /api/v1/selection", ""), b"");
    assert_eq!(sel.code, "200 OK");
    let sel_body: Value = serde_json::from_slice(&sel.body).unwrap();
    assert_eq!(sel_body["latest"].as_array().unwrap().len(), 1);
    assert_eq!(sel_body["total"], 1);
    assert_eq!(
        sel_body["desk"],
        json!([{"sleeve":"options","at_ms":1000,"state":"refused","choice":null,"refusal":null}])
    );

    let note = ctx.respond(&req("GET /api/v1/research/files?path=notes.md", ""), b"");
    assert_eq!(note.code, "200 OK");
    assert!(String::from_utf8_lossy(&note.body).contains("Research Notes"));

    // Symlink escape and parent traversal must fail closed.
    let escape = ctx.respond(&req("GET /api/v1/research/files?path=escape.txt", ""), b"");
    assert_ne!(escape.code, "200 OK");
    let traversal = ctx.respond(
        &req("GET /api/v1/research/files?path=../outside-secret.txt", ""),
        b"",
    );
    assert_ne!(traversal.code, "200 OK");

    // The research lane's chat shows the night planner's sessions next to the
    // goal turns' and book after-close turns, sorted by actual exchange time
    // even when a reused plan file has an older creation filename.
    let write_session = |dir: PathBuf, file: &str, id: &str, model: &str, ts: &str, tool: &str| {
        fs::create_dir_all(&dir).unwrap();
        let lines = [
            json!({"type":"session","version":3,"id":id,"timestamp":ts}),
            json!({"type":"model_change","provider":"openai-codex","modelId":model}),
            json!({"type":"message","timestamp":ts,"message":{"role":"user","content":[{"type":"text","text":format!("Brief: {id}")}]}}),
            json!({"type":"message","timestamp":ts,"message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":format!("{id}-call"),"name":tool,"arguments":{"path":"ideas/2026-10-29/01.md"}}]}}),
        ];
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(dir.join(file), body).unwrap();
    };
    // Book after-close turn at 10:01Z (15:31 IST).
    write_session(
        day1.join("model/agent/pi/research"),
        "2026-10-29T10-01-00-000Z_book.jsonl",
        "book",
        "deepseek",
        "2026-10-29T10:01:00.000Z",
        "read",
    );
    // Plan file created on an earlier UTC date (2026-10-28T19-10Z) but carrying
    // tonight's 17:00Z Astra plan turn.
    write_session(
        sessions.join("research/pi/plan/2026-10-29"),
        "2026-10-28T19-10-00-000Z_plan.jsonl",
        "plan",
        "gpt-6.3-astra",
        "2026-10-29T17:00:00.000Z",
        "write",
    );
    // Goal turn at 17:05Z.
    write_session(
        sessions.join("research/pi/research/2026-10-29"),
        "2026-10-29T17-05-00-000Z_goal.jsonl",
        "goal",
        "deepseek",
        "2026-10-29T17:05:00.000Z",
        "read",
    );
    let chat = ctx.respond(&req("GET /api/v1/agent/transcript?lane=research", ""), b"");
    assert_eq!(chat.code, "200 OK");
    let chat: Value = serde_json::from_slice(&chat.body).unwrap();
    let order: Vec<&str> = chat["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["session"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["goal", "plan", "book"], "{chat}");
    assert!(chat.to_string().contains("plan-call"), "{chat}");
    // A turn still running moves the lane chat's revision as its pi session
    // grows, so an open chat refetches before the turn is journaled.
    let turns_revision =
        || crate::web::v1::revisions(&json!({}), Some(day1.as_path()))["agent_turns"].clone();
    let before = turns_revision();
    let goal = sessions.join("research/pi/research/2026-10-29/2026-10-29T17-05-00-000Z_goal.jsonl");
    let mut body = fs::read_to_string(&goal).unwrap();
    body.push_str(&format!("{}\n", json!({"type":"message","timestamp":"2026-10-29T17:06:00.000Z","message":{"role":"assistant","stopReason":"toolUse","content":[]}})));
    fs::write(&goal, body).unwrap();
    assert_ne!(turns_revision(), before);

    // Moving SessionRoot follows rollover to day2 without server restart.
    session_root.set(day2);
    let after_roll = ctx.respond(&req("GET /api/v1/agent", ""), b"");
    assert_eq!(after_roll.code, "200 OK");
    let after_body: Value = serde_json::from_slice(&after_roll.body).unwrap();
    assert!(after_body["turns"].as_array().unwrap().is_empty());
}

#[test]
fn e2e_events_longpoll_and_sse_stream() {
    let _feed_guard = crate::event_feed::TEST_FEED_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let view = Arc::new(Mutex::new(json!({
        "paper_only": true, "live_enabled": false, "as_of_ms": millis()
    })));
    let ctx = Ctx::new(
        "fixture".into(),
        None,
        view,
        DashboardSettings {
            sse_max_streams: 2,
            sse_heartbeat_ms: 1_000,
            longpoll_hold_ms: 1_000,
            ..DashboardSettings::default()
        },
    );
    let addr = spawn_test_server(ctx);

    let before = crate::event_feed::snapshot(0)["next"].as_u64().unwrap();
    let poll_thread = thread::spawn(move || {
        send_tcp(
            addr,
            format!(
                "GET /api/v1/events?after={before} HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nAuthorization: Bearer fixture\r\n\r\n"
            )
            .as_bytes(),
        )
    });
    thread::sleep(Duration::from_millis(30));
    crate::event_feed::summary_changed(
        "\"0123456789abcdef\"",
        &json!({"fills": "0011223344556677"}),
    );
    crate::event_feed::summary_changed("not-an-etag", &json!({}));

    let raw = poll_thread.join().unwrap();
    assert!(raw.starts_with("HTTP/1.1 200 OK"));
    let (_, body_str) = raw.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body_str).unwrap();
    let events = body["events"].as_array().unwrap();
    assert!(events.iter().any(|e| {
        e["kind"] == "summary_changed" && e["revisions"]["fills"] == "0011223344556677"
    }));
    assert!(events.iter().all(|e| e["etag"] != "not-an-etag"));

    // Verify SSE endpoint upgrades with text/event-stream and streams an event.
    let mut sse = TcpStream::connect(addr).unwrap();
    sse.set_read_timeout(Some(Duration::from_millis(1500)))
        .unwrap();
    sse.write_all(
        format!(
            "GET /api/v1/events?after={before} HTTP/1.1\r\nHost: 127.0.0.1:8771\r\nAccept: text/event-stream\r\nAuthorization: Bearer fixture\r\n\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    let mut chunk = String::new();
    let mut buf = [0u8; 2048];
    for _ in 0..4 {
        let n = sse.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        chunk.push_str(&String::from_utf8_lossy(&buf[..n]));
        if chunk.contains("event: summary_changed") {
            break;
        }
    }
    assert!(chunk.contains("text/event-stream"), "{chunk}");
    assert!(chunk.contains("event: summary_changed"), "{chunk}");
}

#[test]
fn e2e_stateless_offline_backtest_route() {
    let example = nivra_core::replay::example();
    let body = serde_json::to_vec(&json!({
        "manifest": serde_json::to_string(&example["manifest"]).unwrap(),
        "events": example["events"].as_str().unwrap()
    }))
    .unwrap();
    let post_headers = format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );

    // Paper mode refuses research compute with 409 Conflict.
    let paper_view = Arc::new(Mutex::new(json!({"mode": "paper", "as_of_ms": millis()})));
    let denied = dispatch(
        &req(
            "POST /api/v1/backtest",
            &format!("Origin: http://127.0.0.1:8771\r\n{post_headers}"),
        ),
        &body,
        "fixture",
        &paper_view,
        None,
    );
    assert_eq!(denied.code, "409 Conflict");

    // Research mode runs nivra_core::replay::evaluate and refuses cross-origin.
    let research_view = Arc::new(Mutex::new(
        json!({"mode": "research", "as_of_ms": millis()}),
    ));
    let cross = dispatch(
        &req(
            "POST /api/v1/backtest",
            &format!("Origin: https://evil.example\r\n{post_headers}"),
        ),
        &body,
        "fixture",
        &research_view,
        None,
    );
    assert_eq!(cross.code, "403 Forbidden");

    let ok = dispatch(
        &req(
            "POST /api/v1/backtest",
            &format!("Origin: http://127.0.0.1:8771\r\n{post_headers}"),
        ),
        &body,
        "fixture",
        &research_view,
        None,
    );
    assert_eq!(ok.code, "200 OK");
    let report: Value = serde_json::from_slice(&ok.body).unwrap();
    assert!(report.get("manifest_hash").is_some(), "{report}");
    assert_eq!(report["report"]["promotion_authorized"], false, "{report}");
}

#[test]
fn e2e_dashboard_research_projections() {
    let tmp = tempfile::tempdir().unwrap();
    let day = tmp.path().join("2026-10-29");
    fs::create_dir(&day).unwrap();
    let view = Arc::new(Mutex::new(json!({})));
    let ctx = Ctx::new(
        "fixture".into(),
        None,
        view.clone(),
        DashboardSettings::default(),
    )
    .with_session_root(SessionRoot::new(day));
    let read = |path: &str| {
        let reply = ctx.respond(&req(&format!("GET /api/v1/{path}"), ""), b"");
        assert_eq!(reply.code, "200 OK");
        let text = String::from_utf8(reply.body).unwrap();
        assert!(!text.contains("private-marker"));
        serde_json::from_str::<Value>(&text).unwrap()
    };
    for path in [
        "qualification",
        "scoreboard",
        "research/progress",
        "desk-decisions",
        "sleeves/performance",
    ] {
        assert_eq!(read(path)["rows"], json!([]));
    }
    let fill = |buy: bool, units: i64, price: &str| json!({"instrument":{"key":"fixture","extra":"private-marker"},"sleeve":"cash_swing","buy":buy,"units":units,"price":price,"at":1,"fee":"1"});
    *view.lock().unwrap() = json!({"authorized_session":"2026-10-29","sleeves":[{"sleeve":"cash_swing","opening_equity":"109","capital":"100","equity":"112","pnl":"12"}],"portfolio":{"fills":[fill(true,3,"10"),fill(false,1,"15")]}});
    assert_eq!(read("sleeves/performance")["rows"][0]["trades"], 0);
    view.lock().unwrap()["portfolio"]["fills"]
        .as_array_mut()
        .unwrap()
        .push(fill(false, 2, "15"));
    let stats = read("sleeves/performance");
    assert_eq!(stats["rows"][0]["trades"], 1);
    assert_eq!(stats["rows"][0]["avg_win"], 12.0);
    assert_eq!(stats["rows"][0]["today"], 3.0);
    assert_eq!(stats["rows"][0]["return_pct"]["today"], 3.0);
    let previous = tmp.path().join("2026-10-28");
    fs::create_dir(&previous).unwrap();
    let history = rusqlite::Connection::open(previous.join("equity.sqlite")).unwrap();
    history.execute_batch(r#"CREATE TABLE sleeve_day(session TEXT,opening TEXT,marks TEXT,transfers TEXT,close TEXT);
    INSERT INTO sleeve_day VALUES('2026-10-28','{"cash_swing":"100"}','{"cash_swing":{"equity":"106"}}','{}',NULL);"#).unwrap();
    let daily = read("sleeves/performance");
    assert_eq!(daily["rows"][0]["daily"][0]["net"], 6.0);
    assert_eq!(daily["rows"][0]["five"], Value::Null);
    let root = tmp.path().join("research");
    let rev_before = crate::web::v1::revisions(
        &json!({}),
        Some(tmp.path().join("2026-10-29").as_path()),
    )["research"]
        .clone();
    let store = nivra_store::research_memory::Store::open(&root).unwrap();
    let mut arena_store =
        nivra_store::research_v3::ArenaStore::new(store.into_connection()).unwrap();
    let swing_spec = nivra_core::research::PartitionSpec {
        arena: nivra_core::research::ArenaId::CashSwing,
        explore: nivra_core::research::DateRange {
            from: chrono::NaiveDate::from_ymd_opt(2020, 1, 1).unwrap(),
            to: chrono::NaiveDate::from_ymd_opt(2025, 12, 31).unwrap(),
        },
        validate: vec![nivra_core::research::DateRange {
            from: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            to: chrono::NaiveDate::from_ymd_opt(2026, 6, 30).unwrap(),
        }],
        instrument_split: None,
        look_budget: 20,
        release_refs: vec![],
        costs_sha256: "a".repeat(64),
        gate_version: 1,
    };
    let part_id = arena_store
        .roll_partition(&swing_spec, "initial", 10)
        .unwrap();
    let db = arena_store.into_connection();
    db.execute_batch("INSERT INTO candidate VALUES(1,'cash_swing','/private-marker/host/workspace/strategies/swing_a.luau','source','params',NULL,NULL,1,'momentum',1);
    INSERT INTO candidate VALUES(2,'cash_swing','strategies/swing_b.luau','source2','params2',1,NULL,1,'momentum',2);
    INSERT INTO evaluation(id,candidate_id,partition_id,tier,engine_sha256,lease_generation,state,net_pnl,sharpe,max_drawdown_bps,trades,evidence_blob,verdict,reason,created_ms,updated_ms)
    VALUES(1,1,1,'explore','eng1',1,'scored','1200.50',1.42,140,42,'{\"secret\":\"private-marker\"}','pass','passed',10,20);
    INSERT INTO evaluation(id,candidate_id,partition_id,tier,engine_sha256,lease_generation,state,net_pnl,sharpe,max_drawdown_bps,trades,evidence_blob,verdict,reason,created_ms,updated_ms)
    VALUES(2,2,1,'explore','eng1',1,'scored','-250.00',0.35,280,18,'{\"secret\":\"private-marker\"}','reject','paired_folds_not_improved',21,30);
    INSERT INTO evaluation(id,candidate_id,partition_id,tier,engine_sha256,lease_generation,state,net_pnl,sharpe,max_drawdown_bps,trades,evidence_blob,verdict,reason,created_ms,updated_ms)
    VALUES(3,1,1,'validate','eng1',1,'scored','99999.99',9.87,12,99,'{\"secret\":\"private-marker\"}','pass','passed',31,40);
    INSERT INTO evaluation(id,candidate_id,partition_id,tier,engine_sha256,lease_generation,state,created_ms,updated_ms)
    VALUES(4,2,1,'validate','eng1',1,'reserved',41,42);
    INSERT INTO look(partition_id,candidate_id,family,alpha,passed,reason,at_ms) VALUES(1,1,1,0.05,1,'passed',40);
    UPDATE partition SET looks_used=1 WHERE id=1;
    INSERT INTO promotion VALUES(1,'cash_swing','v1','forward','validated','1','1',1,1,2);
    INSERT INTO scoreboard VALUES('v1','cash_swing',NULL,'2026-10-29','swing_dry_run','10',1,20,2,0,2,0,'[]',NULL,'private-marker',1);").unwrap();
    let plan_blob = json!({
        "ideas": [1],
        "refused": [{"arena": "options:open", "idea_path": "private-marker.md", "reason": "arena_quota_spent"}],
        "text": "raw planner private-marker prose"
    });
    db.execute(
        "INSERT INTO research_day(night_id,kind,window_open_ms,window_close_ms,quotas,plan_state,plan_blob,replans,counters,updated_ms) VALUES('2026-10-29','after_session',1,2,?1,'written',?2,1,?3,2)",
        rusqlite::params![
            serde_json::to_string(&[nivra_core::research::ArenaQuota { explore: 6, compute_ms: 30_000 }; 5]).unwrap(),
            plan_blob.to_string(),
            json!({"goal_turns":3,"explore":{"cash_swing":2},"blocked":{"options:afternoon":"validate_looks_spent"}}).to_string()
        ],
    )
    .unwrap();
    db.execute_batch("INSERT INTO arena_idea(id,night_id,arena,path,family_hint,move_kind,hypothesis,falsifier,parent_candidate,grid_json,max_variants,status,note,created_ms,updated_ms)
    VALUES(1,'2026-10-29','cash_swing','ideas/2026-10-29/01-swing.md','momentum','new_family','Breakout holds','Fails if sharpe < 0.5',NULL,NULL,3,'testing','running',10,20);
    INSERT INTO research_event(night_id,arena,entity_kind,entity_id,event_kind,reason,body,at_ms)
    VALUES('2026-10-29','cash_swing','candidate','1','explore_scored','passed','{\"secret\":\"private-marker\"}',20),
          ('2026-10-29','cash_swing','candidate','1','validation_queued',NULL,NULL,31),
          ('2026-10-29','cash_swing','candidate','1','validation_looked','passed','{\"secret\":\"private-marker\"}',40),
          ('2026-10-29','cash_swing','candidate','1','promoted_forward',NULL,NULL,45);").unwrap();
    let _ = part_id;
    db.execute_batch("INSERT INTO desk_decision(id,session,sleeve,turn_id,trigger,rationale,generation,valid_until_ms,state,created_ms,settled_ms)
    VALUES(1,'2026-10-29','cash_swing','private-marker','loss','private-marker',1,100,'applied',2,3);
    INSERT INTO desk_basis VALUES(1,NULL,2,X'707269766174652D6D61726B6572');
    INSERT INTO desk_grade VALUES(1,'2026-10-29','better','{\"action\":\"stand_down\",\"advantage\":\"3\",\"extra\":\"private-marker\"}');").unwrap();
    let rev_after = crate::web::v1::revisions(
        &json!({}),
        Some(tmp.path().join("2026-10-29").as_path()),
    )["research"]
        .clone();
    assert_ne!(
        rev_before, rev_after,
        "research revision tracks sqlite creation"
    );
    assert_eq!(read("desk-decisions")["rows"][0]["advantage"], "3");
    let lib = tmp.path().join("strategy-library");
    fs::create_dir(&lib).unwrap();
    fs::write(lib.join("controls.json"),r#"{"version":1,"controls":[{"at_ms":1,"control":{"action":"pin","sleeve":"cash_swing","strategy_id":"v1"}},{"at_ms":2,"control":{"action":"lane_select","sleeve":"cash_swing","strategy_id":"v1","reason":"private-marker","turn_id":"private-marker"}}]}"#).unwrap();
    assert_eq!(read("qualification")["rows"][0]["pinned"], true);
    assert_eq!(
        read("qualification")["rows"][0]["first_session"],
        "2026-10-29"
    );
    assert_eq!(
        read("scoreboard?stage=candidate&sessions=20")["rows"][0]["scores"][0]["trades"],
        1
    );
    assert_eq!(read("scoreboard?sleeve=options")["rows"], json!([]));
    let prog = read("research/progress");
    assert!(prog.get("jobs").is_none());
    assert_eq!(prog["nights"][0]["goal_turns"], 3);
    assert_eq!(prog["nights"][0]["plan"]["idea_ids"], json!([1]));
    assert_eq!(
        prog["nights"][0]["plan"]["refused"],
        json!([{"arena":"options:open","reason":"arena_quota_spent"}])
    );
    assert_eq!(prog["nights"][0]["arenas"].as_array().unwrap().len(), 5);
    assert_eq!(prog["nights"][0]["arenas"][0]["explore_scored"], 1);
    assert_eq!(prog["nights"][0]["arenas"][0]["explore_passed"], 1);
    assert_eq!(prog["nights"][0]["arenas"][0]["validation_looked"], 1);
    assert_eq!(prog["nights"][0]["arenas"][0]["promoted_forward"], 1);
    assert_eq!(prog["trajectories"].as_array().unwrap().len(), 5);
    assert_eq!(prog["forward_tests"].as_array().unwrap().len(), 1);
    let res = read("research");
    assert_eq!(res["arenas"].as_array().unwrap().len(), 5);
    let swing = &res["arenas"][0];
    assert_eq!(swing["arena"], "cash_swing");
    assert_eq!(swing["partition"]["looks_used"], 1);
    assert_eq!(swing["partition"]["looks_reserved"], 1);
    assert_eq!(swing["explore"]["scored"], 2);
    assert_eq!(swing["explore"]["passed"], 1);
    assert_eq!(swing["explore"]["best_passing"]["candidate_id"], 1);
    assert_eq!(swing["candidates"][0]["id"], 1);
    assert_eq!(
        swing["candidates"][0]["source_path"],
        "strategies/swing_a.luau"
    );
    assert_eq!(swing["candidates"][0]["validate"]["passed"], true);
    assert!(swing["candidates"][0]["validate"].get("sharpe").is_none());
    assert!(!res.to_string().contains("99999.99"));
    assert_eq!(swing["families"][0]["looks_used"], 1);
    assert_eq!(swing["ideas"][0]["id"], 1);
    assert_eq!(res["plan"]["idea_ids"], json!([1]));
}

/// Daily results come from each session's fixed opening less its transfers
/// and end at the sealed close; one sleeve's trade record never takes the
/// route down. A split leaves more units to sell than were bought, and a
/// worthless expiry closes its lot as a loss.
#[test]
fn e2e_sleeve_performance_survives_transfers_splits_and_expiries() {
    let tmp = tempfile::tempdir().unwrap();
    let day = tmp.path().join("2026-10-29");
    fs::create_dir(&day).unwrap();
    let view = Arc::new(Mutex::new(json!({})));
    let ctx = Ctx::new(
        "fixture".into(),
        None,
        view.clone(),
        DashboardSettings::default(),
    )
    .with_session_root(SessionRoot::new(day));
    let read = || {
        let reply = ctx.respond(&req("GET /api/v1/sleeves/performance", ""), b"");
        assert_eq!(
            reply.code,
            "200 OK",
            "{}",
            String::from_utf8_lossy(&reply.body)
        );
        serde_json::from_slice::<Value>(&reply.body).unwrap()
    };
    // 10-28: opened at 1000, ₹50,000 moved in at 11:00, a reviewed reset at
    // 13:00, sealed at 51,010. 10-29 opened at the sealed close.
    for (date, sql) in [
        (
            "2026-10-27",
            r#"INSERT INTO sleeve_day VALUES('2026-10-27','{"cash_swing":"1100"}','{"cash_swing":{"equity":"1000"}}','{}','{"cash_swing":"1000"}')"#,
        ),
        (
            "2026-10-28",
            r#"INSERT INTO sleeve_day VALUES('2026-10-28','{"cash_swing":"1000"}','{"cash_swing":{"equity":"51008"}}','{"cash_swing":"50000"}','{"cash_swing":"51010"}')"#,
        ),
    ] {
        let dir = tmp.path().join(date);
        fs::create_dir(&dir).unwrap();
        let db = rusqlite::Connection::open(dir.join("equity.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE sleeve_day(session TEXT PRIMARY KEY,opening TEXT NOT NULL,marks TEXT NOT NULL,transfers TEXT NOT NULL,close TEXT)").unwrap();
        db.execute_batch(sql).unwrap();
    }
    let fill = |sleeve: &str, key: &str, buy: bool, units: i64, price: &str, at: i64| json!({"instrument":{"key":key},"sleeve":sleeve,"buy":buy,"units":units,"price":price,"at":at,"fee":"1"});
    *view.lock().unwrap() = json!({"authorized_session":"2026-10-29",
        "sleeves":[
            {"sleeve":"cash_swing","opening_equity":"51010","day_transfers":"0","capital":"51000","equity":"51015","pnl":"15"},
            {"sleeve":"options","opening_equity":"500","day_transfers":"0","capital":"500","equity":"480","pnl":"-20"}],
        "portfolio":{
            // A 1:2 split doubled 3 held units to 6; the book sells all 6.
            "fills":[fill("cash_swing","S",true,3,"10",1),fill("cash_swing","S",false,6,"6",4),
                     fill("options","O",true,2,"10",1)],
            "corporate_adjustments":[{"at":2,"action_id":"split","instrument_key":"S","sleeve":"cash_swing","product":"cnc","units_before":3,"units_after":6,"entry_after":"5","cash_delta":"0","note":"split"}],
            "settlements":[{"at":3,"instrument":{"key":"O"},"units":2,"fee":"0","cash":"0"}]}});
    let rows = read()["rows"].clone();
    let swing = &rows[0];
    let net = |i: usize| swing["daily"][i]["net"].clone();
    assert_eq!(
        (net(0), net(1), net(2)),
        (json!(-100.0), json!(10.0), json!(5.0))
    );
    assert_eq!(swing["today"], 5.0);
    assert_eq!(
        swing["drawdown"], 100.0,
        "measured from the first opening; the transfer is not a rise"
    );
    assert_eq!(
        (swing["trades"].clone(), swing["avg_win"].clone()),
        (json!(1), json!(4.0))
    );
    let options = &rows[1];
    assert_eq!(
        (
            options["trades"].clone(),
            options["win_rate"].clone(),
            options["avg_loss"].clone()
        ),
        (json!(1), json!(0.0), json!(-21.0))
    );

    // A split the book does not show leaves a sale larger than the lot: that
    // lot is dropped, the route and the other sleeve stay up.
    view.lock().unwrap()["portfolio"]["corporate_adjustments"] = json!([]);
    let rows = read()["rows"].clone();
    assert_eq!(rows[0]["trades"], 0);
    assert_eq!(rows[1]["trades"], 1);
}
