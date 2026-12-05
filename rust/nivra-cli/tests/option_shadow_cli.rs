use chrono::{Days, NaiveDate};
use nivra_core::{
    execution::Quote,
    finance::Price,
    market::{InstrumentKind, OptionContract},
    time::{ExchangeDate, ist_midnight_ms},
};
use nivra_store::market_archive::{
    self, ArchiveClient,
    options::{
        ContractMaster, GateCandidate, GateObservation, OptionEvidence, OptionGap,
        OptionObservation, OptionPoll, OptionSpot, option_watermark, write_option_evidence,
    },
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn price(value: &str) -> Price {
    Price::parse(value).unwrap()
}

fn spot(value: &str, at: i64) -> OptionSpot {
    OptionSpot {
        key: "NSE_INDEX|Nifty 50".into(),
        price: price(value),
        source_ms: at - 100,
        receipt_ms: at - 50,
    }
}

fn contract(key: &str, strike: &str, expiry: &str) -> OptionContract {
    OptionContract {
        key: key.into(),
        symbol: format!("NIFTY {strike}"),
        underlying_key: "NSE_INDEX|Nifty 50".into(),
        underlying_symbol: "NIFTY".into(),
        option: InstrumentKind::Call,
        expiry: ExchangeDate::parse(expiry).unwrap(),
        strike: price(strike),
        tick: price("0.05"),
        lot_size: 65,
        freeze_quantity: Some(1800),
        weekly: true,
    }
}

fn quote(at: i64, bid: &str, ask: &str, units: u64) -> Quote {
    Quote {
        bid: price(bid),
        ask: price(ask),
        bid_units: units,
        deeper_bids: Vec::new(),
        ask_units: units,
        source: at - 100,
        receipt: at - 50,
    }
}

fn poll(at: i64, key: &str, quote: Option<Quote>, spot: Option<OptionSpot>) -> OptionPoll {
    OptionPoll {
        requested_ms: at - 200,
        spot,
        rows: vec![OptionObservation {
            instrument_key: key.into(),
            source_ms: quote.as_ref().map(|q| q.source),
            bid: quote.as_ref().map(|q| (q.bid, q.bid_units)),
            ask: quote.as_ref().map(|q| (q.ask, q.ask_units)),
            ltp: quote.as_ref().map(|q| q.bid),
            oi: Some(10_000),
            gap: quote.is_none().then(|| "no_quote_returned".into()),
            quote,
        }],
    }
}

fn seed(db: &mut ArchiveClient, first: NaiveDate, second: NaiveDate) -> Result<(i64, i64)> {
    let t = ist_midnight_ms(first) + 600 * 60_000;
    let close = ist_midnight_ms(second) + 930 * 60_000 + 1_000;
    let a = "NSE_FO|26000CE";
    let b = "NSE_FO|26300CE";
    let expiry = second.to_string();
    let master = |key, strike, at| {
        OptionEvidence::Master(ContractMaster {
            contracts: vec![contract(key, strike, &expiry)],
            spot: spot(strike, at),
            contract_sha256: "a".repeat(64),
            bod_sha256: "b".repeat(64),
        })
    };
    let gap = OptionEvidence::CaptureGap(OptionGap {
        reason: "option_capture_gap".into(),
    });
    let gate = OptionEvidence::Gate(GateObservation {
        spot: Some(spot("26000", t)),
        candidates: vec![GateCandidate {
            instrument_key: a.into(),
            quote: quote(t, "49.90", "50", 130),
            offset: 0,
            spread_ticks: 2,
            depth_lots: 2,
            round_trip_cost_bps: 60.0,
            tradable: true,
        }],
        input: json!({}),
        verdict: Some(json!({"escalate":true,"prospects":[{"instrument_key":a}]})),
    });
    for (at, row) in [
        (t - 1_000, master(a, "26000", t - 1_000)),
        (t, gate), // Written ahead of the poll at the same clock.
        (
            t,
            OptionEvidence::Poll(poll(
                t,
                a,
                Some(quote(t, "49.90", "50", 130)),
                Some(spot("26000", t)),
            )),
        ),
        (t + 1_000, master(b, "26300", t + 1_000)),
        (
            t + 1_500,
            OptionEvidence::Held(poll(
                t + 1_500,
                a,
                Some(quote(t - 1_000, "1", "1.10", 130)),
                None,
            )),
        ),
        (
            t + 2_000,
            OptionEvidence::Held(poll(
                t + 2_000,
                a,
                Some(quote(t + 2_000, "39", "39.10", 65)),
                None,
            )),
        ),
        (t + 3_000, gap),
        (
            t + 4_000,
            OptionEvidence::Poll(poll(t + 4_000, a, None, None)),
        ),
        (
            t + 5_000,
            OptionEvidence::Held(poll(
                t + 5_000,
                a,
                Some(quote(t + 5_000, "41", "41.10", 65)),
                None,
            )),
        ),
        (
            t + 70_000,
            OptionEvidence::Poll(poll(
                t + 70_000,
                b,
                Some(quote(t + 70_000, "49.90", "50", 65)),
                Some(spot("26300", t + 70_000)),
            )),
        ),
    ] {
        write_option_evidence(db, first, at, &row)?;
    }
    for at in [close - 31 * 60_000, close - 10 * 60_000] {
        write_option_evidence(
            db,
            second,
            at,
            &OptionEvidence::Held(poll(at, b, None, None)),
        )?;
    }
    write_option_evidence(
        db,
        second,
        close,
        &OptionEvidence::Poll(poll(close, b, None, Some(spot("26450", close)))),
    )?;
    Ok((option_watermark(db, first)?, option_watermark(db, second)?))
}

fn archive(config: &Path, command: &str, args: &[&str]) -> Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_nivra"))
        .args(["archive", command, "--config"])
        .arg(config)
        .args(args)
        .output()?)
}

fn report(result: Output) -> Value {
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn refused(result: Output, code: &str) {
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert_eq!(String::from_utf8(result.stderr).unwrap().trim(), code);
}

#[test]
#[ignore = "requires a disposable TimescaleDB named by NIVRA_ARCHIVE_TEST_URL"]
fn archive_option_shadow_restarts_and_verifies_its_sealed_tapes() -> Result<()> {
    let url = std::env::var("NIVRA_ARCHIVE_TEST_URL")?;
    let (scheme, rest) = url.split_once("://").ok_or("fixture_url")?;
    let (auth, location) = rest.rsplit_once('@').ok_or("fixture_url")?;
    let (user, password) = auth.split_once(':').ok_or("fixture_url")?;
    let host = location.split_once('/').ok_or("fixture_url")?.0;
    let dir = tempfile::tempdir()?;
    let database = format!("nivra_shadow_{}", std::process::id());
    let mut admin =
        market_archive::connect(&format!("{scheme}://{user}@{host}/postgres"), password)?;
    admin.batch_execute("SET statement_timeout = 0")?;
    admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
    let archive_url = format!("{scheme}://{user}@{host}/{database}");
    let mut db = market_archive::connect(&archive_url, password)?;
    market_archive::init(&mut db)?;
    let first = "2026-10-19".parse()?;
    let second = "2026-10-20".parse()?;
    let (w1, w2) = seed(&mut db, first, second)?;
    let password_file = dir.path().join("archive.password");
    fs::write(&password_file, password)?;
    fs::set_permissions(&password_file, fs::Permissions::from_mode(0o600))?;
    let costs: Value =
        serde_json::from_str(include_str!("../../../fixtures/paper-costs-zero.json"))?;
    let mut config = json!({
        "account": "options-shadow-fixture",
        "session": first,
        "previous_session": first - Days::new(1),
        "calendar_source": "fixture",
        "directory": dir.path().join("paper"),
        "sessions_root": dir.path().join("paper-sessions"),
        "token_file": dir.path().join("absent"),
        "dashboard_token_file": dir.path().join("absent"),
        "read_journal": dir.path().join("absent"),
        "read_scope": "options-shadow-fixture",
        "read_journal_device": 0,
        "read_journal_inode": 0,
        "strategy": "model_planner_v1",
        "capital": "25000",
        "sleeves": {
            "cash": {"capital":"5000","risk_per_trade_bps":50,"max_position_bps":4000,"max_positions":3,"min_order_rupees":"200"},
            "options": {"capital":"20000","risk_per_trade_bps":5000,"max_position_bps":10000,"max_positions":1,"min_order_rupees":"200"}
        },
        "paper_costs_by_segment": {"NSE_FO": costs},
        "market_archive": {"url": archive_url, "password_file": password_file},
    });
    config["paper_costs_by_segment"]["NSE_FO"]["brokerage_per_order"] = json!("20");
    let config_path = dir.path().join("paper.json");
    fs::write(&config_path, serde_json::to_vec(&config)?)?;
    let state = dir.path().join("forward.json");
    let shadow = |date: &str, watermark: Option<i64>| {
        let mut args = vec!["--state", state.to_str().unwrap(), "--session", date];
        let watermark = watermark.map(|id| id.to_string());
        if let Some(id) = watermark.as_deref() {
            args.extend(["--watermark", id]);
        }
        archive(&config_path, "option-shadow", &args)
    };

    refused(
        shadow("2026-10-19", Some(w2))?,
        "option_shadow_watermark_missing",
    );
    assert!(!state.exists());
    let one = report(shadow("2026-10-19", Some(w1))?);
    assert_eq!(one["watermarks"]["2026-10-19"], w1);
    assert_eq!(one["pinned_rule"]["partial_exit_fills"], 1);
    assert_eq!(one["pinned_rule"]["unresolved_exits"][0]["units"], 65);
    assert!(one["pinned_rule"]["net_pnl"].is_null());
    assert_eq!(one["sessions"][0]["master_rebuilds"], 2);
    assert_eq!(one["sessions"][0]["missing_spot_polls"], 1);
    assert_eq!(one["sessions"][0]["capture_gaps"], 1);
    assert_eq!(one["pinned_rule"]["gaps_while_holding"], 1);
    assert!(one["pinned_rule"]["silent_held_polls"].as_u64().unwrap() > 0);
    let fills = one["pinned_rule"]["fills"].as_array().unwrap();
    assert_eq!(fills[1]["units"], 65);
    assert_eq!(fills[1]["partial_remaining_units"], 65);
    assert_eq!(fills[1]["price"], "39");
    assert_eq!(
        one["pinned_rule"]["fills"][0]["quote_receipt_ms"],
        ist_midnight_ms(first) + 600 * 60_000 - 50
    );
    let frozen = fs::read(&state)?;
    let mut checkpoint: Value = serde_json::from_slice(&frozen)?;
    checkpoint["policy"]["replay"]["capital"] = json!("1000");
    fs::write(&state, serde_json::to_vec(&checkpoint)?)?;
    refused(
        shadow("2026-10-20", Some(w2))?,
        "option_shadow_policy_changed",
    );
    fs::write(&state, &frozen)?;

    let later = ist_midnight_ms(first) + 610 * 60_000;
    write_option_evidence(
        &mut db,
        first,
        later,
        &OptionEvidence::Gap(OptionGap {
            reason: "after_seal".into(),
        }),
    )?;
    let late_id = option_watermark(&mut db, first)?;
    refused(
        shadow("2026-10-19", Some(late_id))?,
        "option_shadow_watermark_conflict",
    );
    assert_eq!(one, report(shadow("2026-10-19", None)?));
    assert_eq!(frozen, fs::read(&state)?);

    // Change a body under the same ID without changing any counts or clocks.
    db.batch_execute("ALTER TABLE option_evidence DISABLE TRIGGER append_only")?;
    let original = "option_capture_gap";
    let update_gap = |db: &mut ArchiveClient, reason: &str| {
        db.execute(
            "UPDATE option_evidence SET body = $2 WHERE session = $1 AND kind = 'capture_gap'",
            &[&first, &json!({"reason": reason})],
        )
    };
    assert_eq!(update_gap(&mut db, "substituted_gap")?, 1);
    refused(
        shadow("2026-10-20", Some(w2))?,
        "option_shadow_tape_changed",
    );
    assert_eq!(frozen, fs::read(&state)?);
    assert_eq!(update_gap(&mut db, original)?, 1);

    // An invalid final row must leave the open session uncommitted.
    db.execute(
        "UPDATE option_evidence SET missing_quotes = 2 WHERE session = $1 AND id = $2",
        &[&second, &w2],
    )?;
    refused(
        shadow("2026-10-20", Some(w2))?,
        "option_tape_summary_mismatch",
    );
    assert_eq!(frozen, fs::read(&state)?);
    db.execute(
        "UPDATE option_evidence SET missing_quotes = 1 WHERE session = $1 AND id = $2",
        &[&second, &w2],
    )?;
    db.batch_execute("ALTER TABLE option_evidence ENABLE TRIGGER append_only")?;

    let replay = report(archive(
        &config_path,
        "option-replay",
        &[
            "--session",
            "2026-10-19",
            "--session",
            "2026-10-20",
            "--watermark",
            &format!("2026-10-19={w1}"),
            "--watermark",
            &format!("2026-10-20={w2}"),
        ],
    )?);
    config["sleeves"]["options"]["capital"] = json!("3000");
    fs::write(&config_path, serde_json::to_vec(&config)?)?;
    let two = report(shadow("2026-10-20", None)?);
    assert_eq!(two, replay);
    assert_eq!(two["pinned_rule"]["settlements"], 1);
    assert_eq!(two["pinned_rule"]["net_pnl"], "5100");
    assert_eq!(two["pinned_rule"]["total_fees"], "100");
    assert_eq!(two["frozen_gate"]["buy_fills"], 1);
    assert_eq!(two["cash"]["net_pnl"], "0");
    assert_eq!(two["execution_authorized"], false);
    assert_eq!(two, report(shadow("2026-10-20", None)?));
    refused(
        shadow("2026-10-19", None)?,
        "option_shadow_sessions_unordered",
    );
    refused(shadow("2099-01-01", None)?, "option_shadow_session_open");
    assert!(!dir.path().join("paper").exists());
    assert!(!dir.path().join("paper-sessions").exists());
    Ok(())
}
