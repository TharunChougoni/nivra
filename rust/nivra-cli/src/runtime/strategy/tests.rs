use super::*;
use nivra_core::{
    execution::{Portfolio, Quote},
    finance::CostStack,
    sleeve::Sleeve,
};
use nivra_sandbox::luau::action::ActionSide;

const SOURCE: &[u8] = include_bytes!("../../../../../fixtures/strategy/strategy.luau");
const MANIFEST: &[u8] = include_bytes!("../../../../../fixtures/strategy/manifest.json");
const EVENTS: &[u8] = include_bytes!("../../../../../fixtures/strategy/events.jsonl");
const PARAMETERS: &[u8] = include_bytes!("../../../../../fixtures/strategy/parameters.json");

/// Generous, so that a busy machine never stands in for a slow script.
fn worker_config() -> WorkerConfig {
    WorkerConfig {
        call_deadline_ms: 10_000,
        startup_timeout_ms: 10_000,
        ..WorkerConfig::default()
    }
}

#[test]
fn fixture_strategy_replays_with_hand_checked_fills_and_fees() {
    let c = worker_config();
    let parameters: replay::Parameters = serde_json::from_slice(PARAMETERS).unwrap();
    let report = replay::run(
        &c,
        SOURCE,
        &parameters,
        MANIFEST,
        replay::EventSource::journal(EVENTS),
        &|| None,
    )
    .unwrap()
    .unwrap();
    // Costs: 10 bps each side, fees rounded up to 0.01, no slippage. Sizing
    // risks 15 bps of sleeve equity to a stop 0.50 under the ask.
    // T0 budget 7.50: 10 A @ 100.00 risk 5.00 + fees 1.00 + 1.00 = 7.00, 11 would
    //    risk 7.70. Fee 1.00. B at max 49.95 under a 50.00 ask is refused.
    // T1 revise A's target 100.50 -> 100.40. T2 bid 100.45 hits it: sell 10 @ 100.45,
    //    fee 1.0045 -> 1.01, net 1004.50 - 1.01 - 1001.00 = 2.49.
    // T3 conviction 0.9 of 15 bps of 5002.49 is 6.75: 9 A @ 100.50 risk
    //    4.50 + 0.91 + 0.90 = 6.31, 10 would risk 7.01. Fee 0.91.
    // T4 bid 99.95 hits the 100.00 stop: sell 9 @ 99.95, fee 0.90, net -6.76.
    // T5 selling A again is refused by the planner check: nothing is held.
    let fills: Vec<_> = report["fills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["buy"].clone(),
                f["units"].clone(),
                f["price"].clone(),
                f["fee"].clone(),
            )
        })
        .collect();
    assert_eq!(
        fills,
        [
            (json!(true), json!(10), json!("100"), json!("1")),
            (json!(false), json!(10), json!("100.45"), json!("1.01")),
            (json!(true), json!(9), json!("100.5"), json!("0.91")),
            (json!(false), json!(9), json!("99.95"), json!("0.9")),
        ]
    );
    assert_eq!(
        report["trades"],
        json!([
            {"key":"NSE_EQ|TESTA","exit_at_ms":1795578602000_i64,"units":10,"entry_price":"100",
             "exit_price":"100.45","exit_reason":"target","net_pnl":"2.49"},
            {"key":"NSE_EQ|TESTA","exit_at_ms":1795578604000_i64,"units":9,"entry_price":"100.5",
             "exit_price":"99.95","exit_reason":"stop","net_pnl":"-6.76"}
        ])
    );
    assert_eq!(
        report["summary"],
        json!({"trades":2,"wins":1,"win_rate":"0.5","net_pnl":"-4.27","median_trade":"-2.135",
               "worst_drawdown":"6.76","fees":"3.82","turnover":"3808.55","ending_cash":"4995.73",
               "marked_equity":"4995.73","open_positions":0,"book_closed":false,"unmarked_positions":[]})
    );
    assert_eq!(
        report["refusals"],
        json!([
            {"at_ms":1795578600000_i64,"index":1,"key":"NSE_EQ|TESTB","side":"buy","reason":"price_above_max"},
            {"at_ms":1795578605000_i64,"index":0,"key":"NSE_EQ|TESTA","side":null,"reason":"action_sell_unheld"}
        ])
    );
    assert_eq!(report["action_outcomes"]["exit_revised"], 1);
    assert_eq!(report["tape"]["dates"], json!(["2026-11-25"]));
    assert_eq!(report["tape"]["strategy_calls"], 6);
    assert_eq!(report["strategy_failures"], json!({}));
    // Fills carry the strategy hash where model fills carry a decision id.
    assert_eq!(report["fills"][0]["decision_id"], report["source_sha256"]);
    // Stable and hashable: the same inputs give the same canonical bytes.
    let again = replay::run(
        &c,
        SOURCE,
        &parameters,
        MANIFEST,
        replay::EventSource::journal(EVENTS),
        &|| None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        nivra_cli::canonical_json::bytes(&report).unwrap(),
        nivra_cli::canonical_json::bytes(&again).unwrap()
    );
}

#[test]
fn a_degraded_admission_refuses_new_buys_and_keeps_the_book_untouched() {
    use nivra_core::decision::{
        CurrentReceipt, Intent, ReceiptPolicy, SleeveDecision, SleeveMaster,
    };
    let instrument: Instrument = serde_json::from_value(
        json!({"key":"NSE_EQ|TESTA","symbol":"TESTA","series":"EQ","tick":"0.05"}),
    )
    .unwrap();
    let portfolio = crate::runtime::tests::test_portfolio();
    let quotes = BTreeMap::from([(
        instrument.key.clone(),
        serde_json::from_value::<Quote>(json!({"bid":"99.95","ask":"100","bid_units":5,
            "ask_units":5,"source":1_000,"receipt":1_000}))
        .unwrap(),
    )]);
    let buy = json!({"instrument_key":instrument.key,"side":"buy","max_price":"100",
        "rationale":"fixture","exit_intent":{"stop":"99"}});
    let outcome = SleeveDecision {
        book: portfolio.clone(),
        observed_quotes: quotes.clone(),
        master: SleeveMaster::at(Sleeve::Cash, 1_000, std::slice::from_ref(&instrument)).unwrap(),
        intents: vec![Intent::from(buy)],
        run: "strategy:fixture",
        buy_gate: Some("archive_unavailable"),
        decision_at_ms: 1_000,
        receipt_policy: ReceiptPolicy::paper(),
    }
    .evaluate(
        |key| {
            quotes.get(key).map(|quote| CurrentReceipt {
                quote,
                available_at_ms: quote.receipt,
            })
        },
        &|| 1_000,
    )
    .unwrap();
    assert_eq!(outcome.actions[0].outcome, "archive_unavailable");
    assert_eq!(outcome.book, portfolio);
    assert_eq!(outcome.quotes[&instrument.key].ask_units, 5);
}

#[test]
fn invalid_strategy_output_fails_with_a_reason_and_no_actions() {
    let c = worker_config();
    let instrument: Instrument = serde_json::from_value(
        json!({"key":"NSE_EQ|TESTA","symbol":"TESTA","series":"EQ","tick":"0.05"}),
    )
    .unwrap();
    let universe = BTreeMap::from([(instrument.key.clone(), instrument)]);
    let quotes = BTreeMap::from([(
        "NSE_EQ|TESTA".to_owned(),
        serde_json::from_value::<Quote>(json!({"bid":"99.95","ask":"100","bid_units":5,
            "ask_units":5,"source":1_000,"receipt":1_000}))
        .unwrap(),
    )]);
    let costs: CostStack = serde_json::from_value(json!({
        "brokerage_per_order":"0","brokerage_bps":"0","exchange_bps":"0","sebi_bps":"0",
        "stamp_duty_buy_bps":"0","gst_bps":"0","dp_charge_per_sell":"0",
        "stt":{"equity":{"delivery_buy_bps":"0","delivery_sell_bps":"0",
            "intraday_sell_bps":"0"}},
        "stt_rounding":"exact","slippage_bps":"0","rounding_increment":"0.01"}))
    .unwrap();
    let mut portfolio = Portfolio::new();
    portfolio.sizing = Some(crate::runtime::tests::test_sleeves("5000", "0").policies());
    let observation = Observation::new(
        1_000,
        Market::Cash(&[]),
        &quotes,
        &portfolio,
        &universe,
        &costs,
    )
    .unwrap();
    let instruments = observation.instruments();
    let start = |source: &str, config: WorkerConfig| {
        Worker::start(source.into(), json!({}), config, 1_000, None)
    };
    let buy = "return { { instrument_key = 'NSE_EQ|TESTA', side = 'buy', max_price_paise = 10005,
        rationale = '', exit_intent = { stop_paise = 9900 } } }";
    let source = |body: &str| format!("function on_observation(obs) {body} end");
    let mut worker = start(&source(buy), c.clone());
    let reply = worker.call_sync(observation.frame(), 1_000);
    assert_eq!(
        reply.actions(&instruments).unwrap(),
        [
            json!({"instrument_key":"NSE_EQ|TESTA","side":"buy","units":null,"conviction":null,
            "max_price":"100.05","rationale":"",
            "exit_intent":{"target":null,"stop":"99","time":null}})
        ]
    );
    // The worker shares nothing with this process: no environment, files,
    // network or children.
    let pid = worker.pid().unwrap();
    let proc = |name| std::fs::read_to_string(format!("/proc/{pid}/{name}")).unwrap();
    let status = proc("status");
    for line in ["Seccomp:\t2", "NoNewPrivs:\t1", "Threads:\t1"] {
        assert!(status.contains(line), "{line}\n{status}");
    }
    assert_eq!(proc("environ"), "");
    let descriptors = std::fs::read_dir(format!("/proc/{pid}/fd")).unwrap();
    assert_eq!(descriptors.count(), 3);

    let hasty = WorkerConfig {
        call_deadline_ms: 100,
        ..c.clone()
    };
    for (script, config, code, message) in [
        (
            source("return { { instrument_key = 'NSE_EQ|UNKNOWN' } }"),
            &c,
            "strategy_output_invalid",
            "NSE_EQ|UNKNOWN is not in obs.instruments",
        ),
        (
            source("return { actions = {}, notes = 1 }"),
            &c,
            "strategy_output_invalid",
            "unknown field notes",
        ),
        (
            source("\nerror('no')"),
            &c,
            "strategy_exit",
            "runtime_error at line 2: no",
        ),
        (
            source("\nlocal q = obs.qoutes"),
            &c,
            "strategy_exit",
            "line 2: unknown field: qoutes",
        ),
        (
            source("\nwhile true do end"),
            &hasty,
            "strategy_wall_timeout",
            "at line 2",
        ),
        (
            "x = 1".into(),
            &c,
            "strategy_missing_on_observation",
            "must define function on_observation",
        ),
    ] {
        let mut worker = start(&script, config.clone());
        let reply = worker.call_sync(observation.frame(), 1_000);
        assert_eq!(reply.outcome, Err(code), "{script}");
        assert!(worker.error().contains(message), "{}", worker.error());
    }
    // A worker that skipped the VM's checks is still refused.
    let output = ActionOutput {
        instrument_key: "NSE_EQ|UNKNOWN".into(),
        side: ActionSide::Sell,
        limit_price_paise: Some(1),
        units: Some(1),
        conviction: None,
        rationale: String::new(),
        exit_intent: ActionExitIntent::default(),
    };
    assert_eq!(
        accept(vec![output.clone()], &instruments),
        Err("strategy_unknown_instrument")
    );
    assert_eq!(
        accept(vec![output; MAX_ACTIONS + 1], &instruments),
        Err("strategy_too_many_actions")
    );
}

#[test]
fn tape_dates_count_only_sessions_the_strategy_ran_on() {
    let c = worker_config();
    let mut parameters: replay::Parameters = serde_json::from_slice(PARAMETERS).unwrap();
    // The window opens after the last receipt, so the strategy never runs.
    parameters.from_ms = Some(1_795_578_700_000);
    parameters.to_ms = Some(1_795_578_800_000);
    let report = replay::run(
        &c,
        SOURCE,
        &parameters,
        MANIFEST,
        replay::EventSource::journal(EVENTS),
        &|| None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(report["tape"]["strategy_calls"], 0);
    assert_eq!(report["tape"]["dates"], json!([]));
}

// ---------------------------------------------------------------------------
// Replay/live parity (#71). Each tape below is an archived receipt stream in
// the paper capture format: original source and receipt clocks, a circuit band
// and volume, and one observation per key per receipt.
// ---------------------------------------------------------------------------

/// The fixture manifest with `edit` applied and no events digest, so the
/// journal source hashes the events this test wrote.
fn tape_manifest(edit: impl FnOnce(&mut Value)) -> Vec<u8> {
    let mut manifest: Value = serde_json::from_slice(MANIFEST).unwrap();
    manifest.as_object_mut().unwrap().remove("events_sha256");
    edit(&mut manifest);
    serde_json::to_vec(&manifest).unwrap()
}

fn tape_events(lines: &[Value]) -> Vec<u8> {
    lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .into_bytes()
}

/// One observed receipt key. `deeper` are the further bids the tape recorded.
fn row(
    key: &str,
    bid: &str,
    ask: &str,
    units: u64,
    deeper: &[(&str, u64)],
    source: i64,
    receipt: i64,
) -> Value {
    json!({
        "key": key,
        "quote": {
            "bid": bid,
            "ask": ask,
            "bid_units": units,
            "deeper_bids": deeper
                .iter()
                .map(|(price, units)| json!({"price": price, "units": units}))
                .collect::<Vec<_>>(),
            "ask_units": units,
            "source": source,
            "receipt": receipt,
        },
        "lower_circuit_limit": "10",
        "upper_circuit_limit": "1000",
        "volume": 100_000,
    })
}

fn event(at: i64, kind: &str, observations: Vec<Value>) -> Value {
    json!({"at": at, "available_at": at, "kind": kind, "observations": observations})
}

/// The fixture's sizing policy and an empty strategy parameter object.
fn parameters(edit: impl FnOnce(&mut Value)) -> Value {
    let mut parameters: Value = serde_json::from_slice(PARAMETERS).unwrap();
    parameters["params"] = json!({});
    edit(&mut parameters);
    parameters
}

fn replay_tape(source: &str, parameters: &Value, manifest: &[u8], events: &[u8]) -> Value {
    let parameters: replay::Parameters = serde_json::from_value(parameters.clone()).unwrap();
    replay::run(
        &worker_config(),
        source.as_bytes(),
        &parameters,
        manifest,
        replay::EventSource::journal(events),
        &|| None,
    )
    .unwrap()
    .unwrap()
}

/// Hold TESTA once, then report nothing: the exits under test are held exits.
const HOLD_TESTA: &str = r#"function on_observation(obs)
    local key = "NSE_EQ|TESTA"
    if obs.positions[key] then return {} end
    return { {
        instrument_key = key, side = "buy", max_price_paise = obs.quotes[key].ask_paise,
        rationale = "fixture entry",
        exit_intent = { stop_paise = 9950, target_paise = 10100, time_ms = obs.at_ms + 600000 },
    } }
end"#;

const AT: i64 = 1_795_578_600_000;

#[test]
fn a_held_exit_fills_only_on_a_receipt_that_carries_its_quote() {
    // The paper controller protects the keys of the receipt it committed: a
    // scan receipt for another name cannot price a held exit from an older
    // quote. The exit intent here expires one receipt early.
    let source = HOLD_TESTA.replace("600000", "500");
    let events = tape_events(&[
        event(
            AT,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.95",
                "100.00",
                500,
                &[],
                AT - 100,
                AT - 50,
            )],
        ),
        // Only TESTB is in this receipt; TESTA's quote is still inside 2 s.
        event(
            AT + 1_000,
            "protection",
            vec![row(
                "NSE_EQ|TESTB",
                "49.95",
                "50.00",
                500,
                &[],
                AT + 900,
                AT + 950,
            )],
        ),
        event(
            AT + 2_000,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.90",
                "99.95",
                500,
                &[],
                AT + 1_900,
                AT + 1_950,
            )],
        ),
    ]);
    let report = replay_tape(
        &source,
        &parameters(|_| {}),
        &tape_manifest(|_| {}),
        &events,
    );
    let trades: Vec<_> = report["trades"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["exit_at_ms"].clone(), t["exit_price"].clone()))
        .collect();
    assert_eq!(trades, [(json!(AT + 2_000), json!("99.9"))], "{trades:?}");
    assert_eq!(report["summary"]["open_positions"], json!(0));
}

#[test]
fn an_action_whose_quote_moved_while_the_strategy_ran_does_not_fill() {
    // The paper controller applies a strategy's actions only while each key's
    // executable quote is still the one it observed; a receipt that replaced
    // it makes the action `quote_unavailable`. `decision_latency_ms` is the
    // time between freezing the observation and applying its actions.
    let source = r#"function on_observation(obs)
        local key = "NSE_EQ|TESTA"
        if obs.positions[key] or obs.quotes[key].ask_paise ~= 10000 then return {} end
        return { {
            instrument_key = key, side = "buy", max_price_paise = 10000,
            rationale = "fixture entry",
            exit_intent = { stop_paise = 9950, target_paise = 10100 },
        } }
    end"#;
    let events = tape_events(&[
        event(
            AT,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.95",
                "100.00",
                500,
                &[],
                AT - 100,
                AT - 50,
            )],
        ),
        event(
            AT + 400,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "100.00",
                "100.05",
                500,
                &[],
                AT + 300,
                AT + 350,
            )],
        ),
    ]);
    let manifest = tape_manifest(|_| {});
    let latency = |ms: i64| parameters(|p| p["decision_latency_ms"] = json!(ms));
    // The receipt at +400 replaced the observed quote before the call returned.
    let moved = replay_tape(source, &latency(600), &manifest, &events);
    assert_eq!(moved["fills"], json!([]), "{moved}");
    assert_eq!(moved["summary"]["open_positions"], json!(0));
    assert_eq!(moved["action_outcomes"], json!({"quote_unavailable": 1}));
    // A call that returns first fills at the observed quote, stamped with the
    // gate's clock, exactly as the paper book stamps an execution.
    let quick = replay_tape(source, &latency(100), &manifest, &events);
    assert_eq!(quick["fills"][0]["at"], json!(AT + 100));
    assert_eq!(quick["fills"][0]["price"], json!("100"));
    assert_eq!(quick["fills"][0]["units"], json!(10));
    // An absent latency keeps the report byte-for-byte what it was.
    let default = replay_tape(source, &parameters(|_| {}), &manifest, &events);
    assert_eq!(default["fills"][0]["at"], json!(AT));
    assert_eq!(default["fills"][0]["price"], json!("100"));
    // A gate past the freshness bound refuses the quote it would have used:
    // the same executable-quote rule the paper book applies when it locks.
    let aged = tape_events(&[event(
        AT,
        "protection",
        vec![row(
            "NSE_EQ|TESTA",
            "99.95",
            "100.00",
            500,
            &[],
            AT - 100,
            AT - 50,
        )],
    )]);
    let late = replay_tape(source, &latency(2_500), &manifest, &aged);
    assert_eq!(late["fills"], json!([]), "{late}");
    assert_eq!(late["action_outcomes"], json!({"quote_unavailable": 1}));
    // Latency is a bounded input.
    let bounded: replay::Parameters = serde_json::from_value(latency(600)).expect("parameters");
    assert!(bounded.validate().is_ok());
    for invalid in [-1, 60_001] {
        let parameters: replay::Parameters =
            serde_json::from_value(latency(invalid)).expect("parameters");
        assert_eq!(
            parameters.validate(),
            Err("strategy_replay_parameters_invalid")
        );
    }
}

#[test]
fn the_tape_records_the_session_window_the_controller_traded() {
    // The paper book keeps its session window in `execution`, so a replay with
    // the default 09:15 open would call a strategy and fill outside the window
    // the controller actually traded.
    let events = tape_events(&[event(
        AT,
        "protection",
        vec![row(
            "NSE_EQ|TESTA",
            "99.95",
            "100.00",
            500,
            &[],
            AT - 100,
            AT - 50,
        )],
    )]);
    let open = tape_manifest(|_| {});
    let traded = replay_tape(HOLD_TESTA, &parameters(|_| {}), &open, &events);
    assert_eq!(traded["tape"]["strategy_calls"], json!(1), "{traded}");
    assert_eq!(traded["fills"].as_array().unwrap().len(), 1, "{traded}");
    // 09:20 is outside a window that opens at 09:30.
    let windowed = tape_manifest(|manifest| {
        manifest["execution"] = json!({"session_start_minute": 570, "session_end_minute": 930});
    });
    let late = replay_tape(HOLD_TESTA, &parameters(|_| {}), &windowed, &events);
    assert_eq!(late["tape"]["strategy_calls"], json!(0), "{late}");
    assert_eq!(late["fills"], json!([]), "{late}");

    let close_minute = nivra_core::time::Timestamp::from_epoch_millis(AT)
        .unwrap()
        .ist_time()
        .minute_of_day()
        + 1;
    let closing = tape_manifest(|manifest| {
        manifest["execution"] =
            json!({"session_start_minute": 555, "session_end_minute": close_minute});
    });
    let before_close = AT - AT.rem_euclid(60_000) + 59_000;
    let events = tape_events(&[event(
        before_close,
        "protection",
        vec![row(
            "NSE_EQ|TESTA",
            "99.95",
            "100.00",
            500,
            &[],
            before_close - 100,
            before_close - 50,
        )],
    )]);
    let revoked = replay_tape(
        HOLD_TESTA,
        &parameters(|p| p["decision_latency_ms"] = json!(1_500)),
        &closing,
        &events,
    );
    assert_eq!(revoked["tape"]["strategy_calls"], 1);
    assert_eq!(revoked["summary"]["book_closed"], true);
    assert_eq!(revoked["action_trace"], json!([]));
    assert_eq!(revoked["fills"], json!([]));
}

#[test]
fn a_delayed_quote_never_moves_a_held_mark_or_prices_its_stop() {
    // A REST read delayed behind a pushed price can be inside the two-second
    // window and still be older than the mark. It may neither move the mark
    // nor trigger the stop.
    let events = tape_events(&[
        event(
            AT,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.95",
                "100.00",
                500,
                &[],
                AT - 100,
                AT - 50,
            )],
        ),
        event(
            AT + 1_000,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "100.90",
                "100.95",
                500,
                &[],
                AT + 900,
                AT + 950,
            )],
        ),
        // Source time older than the mark, receipt time inside two seconds.
        event(
            AT + 1_500,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "98.00",
                "98.05",
                500,
                &[],
                AT - 300,
                AT + 1_450,
            )],
        ),
    ]);
    let report = replay_tape(
        HOLD_TESTA,
        &parameters(|_| {}),
        &tape_manifest(|_| {}),
        &events,
    );
    assert_eq!(report["trades"], json!([]), "{report}");
    assert_eq!(report["summary"]["open_positions"], json!(1));
    assert_eq!(
        report["open_positions"]["NSE_EQ|TESTA"]["mark"],
        json!("100.9")
    );
    assert_eq!(
        report["open_positions"]["NSE_EQ|TESTA"]["marked_at"],
        json!(AT + 900)
    );
}

#[test]
fn a_protective_sweep_walks_the_receipt_bids_and_keeps_its_latched_stop() {
    // 3 bps of slippage on a 100.00 ask rounds adversely to the 0.05 tick, the
    // stop walks two displayed bids as one order with one charge, and the
    // trigger stays latched for the units the receipt could not fill.
    let source = r#"function on_observation(obs)
        local key = "NSE_EQ|TESTA"
        if obs.positions[key] then return {} end
        return { {
            instrument_key = key, side = "buy", max_price_paise = 10005,
            rationale = "fixture entry",
            exit_intent = { stop_paise = 9950, target_paise = 10100 },
        } }
    end"#;
    let events = tape_events(&[
        event(
            AT,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.95",
                "100.00",
                500,
                &[],
                AT - 100,
                AT - 50,
            )],
        ),
        event(
            AT + 1_000,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.45",
                "99.50",
                4,
                &[("99.40", 2)],
                AT + 900,
                AT + 950,
            )],
        ),
        event(
            AT + 2_000,
            "protection",
            vec![row(
                "NSE_EQ|TESTA",
                "99.30",
                "99.35",
                500,
                &[],
                AT + 1_900,
                AT + 1_950,
            )],
        ),
    ]);
    let report = replay_tape(
        source,
        &parameters(|_| {}),
        &tape_manifest(|manifest| manifest["paper_costs"]["slippage_bps"] = json!("3")),
        &events,
    );
    let fills = report["fills"].as_array().unwrap();
    // 3 bps over the 100.00 ask is 100.03, rounded adversely to 100.05; the
    // sells round the same way, so each level fills a tick lower.
    assert_eq!(
        fills
            .iter()
            .map(|f| (f["buy"].clone(), f["units"].clone(), f["price"].clone()))
            .collect::<Vec<_>>(),
        [
            (json!(true), json!(9), json!("100.05")),
            (json!(false), json!(4), json!("99.4")),
            (json!(false), json!(2), json!("99.35")),
            (json!(false), json!(3), json!("99.25")),
        ]
    );
    // One order across two levels: one charge, shared by its fills.
    assert_eq!(fills[1]["sweep"]["levels"], json!(2));
    assert_eq!(fills[1]["sweep"]["level"], json!(0));
    assert_eq!(fills[1]["sweep"]["turnover"], json!("596.3"));
    assert_eq!(fills[1]["sweep"]["fee"], json!("0.6"));
    assert_eq!(fills[1]["sweep"]["fee"], fills[2]["sweep"]["fee"]);
    assert_eq!(fills[1]["sweep"]["turnover"], fills[2]["sweep"]["turnover"]);
    let fees: Vec<Amount> = fills[1..3]
        .iter()
        .map(|f| serde_json::from_value(f["fee"].clone()).unwrap())
        .collect();
    assert_eq!(
        fees[0].checked_add(fees[1]).unwrap(),
        Amount::parse("0.6").unwrap()
    );
    // The stop latched over both receipts: the units the first could not fill
    // leave the same trigger to the next.
    let trades: Vec<_> = report["trades"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            (
                t["exit_at_ms"].clone(),
                t["units"].clone(),
                t["exit_reason"].clone(),
            )
        })
        .collect();
    assert_eq!(
        trades,
        [
            (json!(AT + 1_000), json!(4), json!("stop")),
            (json!(AT + 1_000), json!(2), json!("stop")),
            (json!(AT + 2_000), json!(3), json!("stop")),
        ]
    );
    assert_eq!(report["summary"]["open_positions"], json!(0));
}

/// The fixture tape's events, decoded the way a journal source decodes them.
fn fixture_events() -> Vec<nivra_core::historical::Event> {
    EVENTS
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| nivra_cli::strategy_actions::parse_event_line(line).unwrap())
        .collect()
}

/// The fixture manifest without the events digest: a caller that streams its
/// own decoded events binds the tape by its universe and dates alone.
fn streamed_manifest() -> Vec<u8> {
    let mut value: serde_json::Value = serde_json::from_slice(MANIFEST).unwrap();
    value["events_sha256"] = serde_json::Value::Null;
    serde_json::to_vec(&value).unwrap()
}

/// A fixture parameter set. `conviction` sizes the second entry, so two values
/// give two strategies over the same tape.
fn params_with(conviction: &str, revised_target: &str) -> replay::Parameters {
    let mut parameters: replay::Parameters = serde_json::from_slice(PARAMETERS).unwrap();
    parameters.params = json!({
        "start_ms": 1795578600000_i64,
        "conviction": conviction,
        "target": "0.50",
        "stop": "0.50",
        "revised_target": revised_target,
        "hold_ms": 600000
    });
    parameters
}

#[test]
fn comparing_strategies_in_one_pass_matches_their_reports_run_alone() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let c = worker_config();
    let manifest = streamed_manifest();
    let events = fixture_events();
    let parameters = [
        params_with("0.9", "100.40"),
        params_with("0.5", "100.30"),
        params_with("1.0", "100.45"),
    ];
    // Each candidate alone, on its own decoded tape.
    let alone: Vec<Value> = parameters
        .iter()
        .map(|parameters| {
            replay::run(
                &c,
                SOURCE,
                parameters,
                &manifest,
                replay::EventSource::archive(events.clone().into_iter().map(Ok)),
                &|| None,
            )
            .unwrap()
            .unwrap()
        })
        .collect();
    assert_ne!(
        alone[0]["summary"], alone[1]["summary"],
        "the fixture must tell two parameter sets apart"
    );
    // The three comparisons in one pass over a source that counts its reads.
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let mut decoded = events.clone().into_iter();
    let source = std::iter::from_fn(move || {
        let event = decoded.next()?;
        counter.fetch_add(1, Ordering::Relaxed);
        Some(Ok(event))
    });
    let mut candidates: Vec<replay::Candidate<'_>> = parameters
        .iter()
        .map(|parameters| replay::Candidate {
            source: SOURCE,
            parameters: parameters.clone(),
            parity: None,
        })
        .collect();
    let compared = replay::run_candidates(
        &c,
        &mut candidates,
        &manifest,
        replay::EventSource::archive(source),
        &|| None,
    )
    .unwrap();
    assert!(compared.stopped.is_none());
    assert_eq!(compared.outcomes.len(), parameters.len());
    for (index, expected) in alone.iter().enumerate() {
        match &compared.outcomes[index] {
            replay::CandidateOutcome::Report(actual) => assert_eq!(
                nivra_cli::canonical_json::bytes(actual).unwrap(),
                nivra_cli::canonical_json::bytes(expected).unwrap(),
                "candidate {index} differs from its own replay"
            ),
            replay::CandidateOutcome::Failed(reason) => {
                panic!("candidate {index} produced no report: {reason}")
            }
        }
    }
    // Three strategies read the tape once between them, not three times.
    assert_eq!(reads.load(Ordering::Relaxed), events.len());
}

#[test]
fn a_refused_candidate_never_spoils_a_sibling_and_a_stopped_pass_reports_nothing() {
    let c = worker_config();
    let manifest = streamed_manifest();
    let parameters = params_with("0.9", "100.40");
    let expected = replay::run(
        &c,
        SOURCE,
        &parameters,
        &manifest,
        replay::EventSource::archive(fixture_events().into_iter().map(Ok)),
        &|| None,
    )
    .unwrap()
    .unwrap();
    let mut candidates = [
        replay::Candidate {
            source: b"local socket = require('socket')\nfunction on_observation(obs) return {} end",
            parameters: parameters.clone(),
            parity: None,
        },
        replay::Candidate {
            source: SOURCE,
            parameters: parameters.clone(),
            parity: None,
        },
    ];
    let compared = replay::run_candidates(
        &c,
        &mut candidates,
        &manifest,
        replay::EventSource::archive(fixture_events().into_iter().map(Ok)),
        &|| None,
    )
    .unwrap();
    assert!(compared.stopped.is_none());
    match &compared.outcomes[0] {
        replay::CandidateOutcome::Failed(reason) => {
            assert!(reason.starts_with("strategy_review_unsafe"), "{reason}")
        }
        replay::CandidateOutcome::Report(_) => panic!("an unsafe source produced a report"),
    }
    let replay::CandidateOutcome::Report(actual) = &compared.outcomes[1] else {
        panic!("the safe candidate lost its report to its sibling's refusal")
    };
    assert_eq!(
        nivra_cli::canonical_json::bytes(actual).unwrap(),
        nivra_cli::canonical_json::bytes(&expected).unwrap()
    );
    // A pass the caller stops reports nothing: a comparison never decides on
    // partial evidence.
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let stop = || {
        (asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 8)
            .then_some("strategy_replay_wall_budget")
    };
    let mut candidates = [
        replay::Candidate {
            source: SOURCE,
            parameters: parameters.clone(),
            parity: None,
        },
        replay::Candidate {
            source: SOURCE,
            parameters: params_with("0.5", "100.30"),
            parity: None,
        },
    ];
    let compared = replay::run_candidates(
        &c,
        &mut candidates,
        &manifest,
        replay::EventSource::archive(fixture_events().into_iter().map(Ok)),
        &stop,
    )
    .unwrap();
    let stopped = compared.stopped.expect("the budget ended the pass");
    assert_eq!(stopped.reason, "strategy_replay_wall_budget");
    assert!(
        stopped.strategy_calls > 0,
        "the pass ran calls before it stopped"
    );
    assert_eq!(compared.outcomes.len(), 2);
    for outcome in &compared.outcomes {
        assert!(
            matches!(outcome, replay::CandidateOutcome::Failed(_)),
            "a partial comparison must not report"
        );
    }
}
