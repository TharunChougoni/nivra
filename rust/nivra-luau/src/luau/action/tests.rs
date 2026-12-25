use super::super::wire::{read_frame, serve_worker};
use super::*;

const BUDGET: ActionBudget = ActionBudget {
    startup: Duration::from_secs(30),
    call: Duration::from_secs(30),
};

fn load(source: &str) -> Result<ActionVm, LuauError> {
    ActionVm::load(source, r#"{"edge": "1.5", "steps": [1, 2]}"#, BUDGET)
}

fn cash() -> ActionObservation<'static> {
    ActionObservation {
        at_ms: 1_795_578_600_000,
        prospects: vec![ActionProspect {
            key: "NSE_EQ|A",
            rank: 1,
            score: 2.5,
            features: vec![("price", 100.05), ("move_bps", f64::NAN)],
        }],
        quotes: vec![(
            "NSE_EQ|A",
            ActionQuote {
                bid_paise: Some(10_000),
                ask_paise: Some(10_005),
                last_paise: None,
                bid_units: 7,
                ask_units: 9,
                at_ms: 1_795_578_599_900,
            },
        )],
        positions: vec![(
            "NSE_EQ|B",
            ActionHeld {
                units: 3,
                entry_paise: 5_000,
                mark_paise: 5_100,
                marked_at_ms: 1_795_578_599_000,
                exit_intent: ActionExitIntent {
                    stop_paise: Some(4_900),
                    ..ActionExitIntent::default()
                },
            },
        )],
        instruments: ["NSE_EQ|A", "NSE_EQ|B"]
            .map(|key| ActionInstrument {
                key,
                tick_paise: 5,
                lot_size: 1,
            })
            .to_vec(),
        book: ActionBook {
            sleeve: SleeveId::CashIntraday,
            equity_paise: 500_000,
            cash_paise: 485_000,
            open_positions: 1,
            max_positions: 3,
            realised_today_paise: -120,
            drawdown_bps: 4,
        },
        options: None,
        sizing: ActionSizing {
            risk_per_trade_bps: 50,
            max_position_bps: 4_000,
            max_positions: 3,
        },
        costs: ActionCosts {
            slippage_bps: 0.5,
            ..ActionCosts::default()
        },
    }
}

fn options() -> ActionObservation<'static> {
    let mut obs = cash();
    obs.prospects.clear();
    obs.book.sleeve = SleeveId::Options;
    obs.options = Some(ActionOptionView {
        underlying_key: "NSE_INDEX|Nifty 50",
        spot_paise: 2_600_510,
        spot_age_ms: 200,
        expiry: "2026-12-08".into(),
        days_to_expiry: 3,
        expiry_day: false,
        atm_strike_paise: 2_600_000,
        open_minute: 555,
        entries_today: 0,
        last_exit_at_ms: None,
        regime: nivra_core::quant::OptionChainRegime {
            atm_iv: Some(0.145),
            iv_skew: Some(0.018),
            rv_20d: Some(0.12),
            iv_rv_ratio: Some(0.145 / 0.12),
            pcr_oi: Some(1.15),
            pcr_depth: Some(0.92),
            prior_close_paise: Some(2_595_000),
            prior_high_paise: Some(2_605_000),
            prior_low_paise: Some(2_588_000),
            overnight_gap_bps: Some(19.2678),
        },
        spot_bars: std::borrow::Cow::Owned(vec![ActionSpotBar {
            minute: 555,
            open_paise: 2_600_000,
            high_paise: 2_600_900,
            low_paise: 2_599_500,
            close_paise: 2_600_500,
        }]),
        rows: vec![ActionChainRow {
            instrument_key: "NSE_EQ|A",
            option: OptionKind::Put,
            strike_paise: 2_595_000,
            offset: -1,
            lot_size: 65,
            bid_paise: 10_000,
            ask_paise: 10_020,
            spread_ticks: 4,
            depth_lots: 12,
            quote_age_ms: 100,
            open_interest: Some(42),
            lot_cash_paise: 651_900,
            affordable_lots: 2,
            round_trip_cost_bps: 45.5,
        }],
    });
    obs
}

#[test]
fn an_action_script_sees_the_observation_exactly_and_cannot_change_it() {
    let mut vm = load(
        r#"
        local started
        function on_start(params) started = tonumber(params.edge) end
        calls = 0

        local function fails(f, text)
            local ok, message = pcall(f)
            assert(not ok and string.find(message, text), tostring(message))
        end

        function on_observation(obs)
            calls += 1
            assert(started == 1.5 and obs.params.edge == "1.5" and obs.params.steps[2] == 2)
            assert(obs.abi == "strategy_actions_luau_v1" and obs.at_ms == 1795578600000)
            fails(function() return obs.qoutes end, "unknown field: qoutes")
            fails(function() return obs.params.egde end, "unknown field")
            fails(function() return obs.book.equity end, "unknown field")
            fails(function() obs.at_ms = 1 end, "readonly")
            fails(function() obs.quotes["NSE_EQ|A"] = nil end, "readonly")
            fails(function() obs.instruments["NSE_EQ|A"].tick_paise = 1 end, "readonly")

            -- A key that is not there reads nil, so a script can test for it.
            assert(obs.quotes["NSE_EQ|B"] == nil and obs.positions["NSE_EQ|A"] == nil)
            local q = obs.quotes["NSE_EQ|A"]
            assert(q.bid_paise == 10000 and q.ask_paise == 10005 and q.last_paise == false)
            assert(q.bid_units == 7 and q.ask_units == 9 and q.at_ms == 1795578599900)
            local held = obs.positions["NSE_EQ|B"]
            assert(held.units == 3 and held.entry_paise == 5000 and held.mark_paise == 5100)
            assert(held.marked_at_ms == 1795578599000 and held.exit_intent.stop_paise == 4900)
            assert(held.exit_intent.target_paise == false and held.exit_intent.time_ms == false)
            assert(obs.instruments["NSE_EQ|B"].key == "NSE_EQ|B")
            assert(obs.instruments["NSE_EQ|B"].tick_paise == 5)
            assert(obs.book.equity_paise == 500000 and obs.book.realised_today_paise == -120)
            assert(obs.sizing.max_position_bps == 4000)
            assert(obs.costs.slippage_bps == 0.5 and obs.costs.buy_bps == 0)

            if calls == 1 then
                assert(obs.book.sleeve == "cash_intraday" and obs.options == false)
                assert(#obs.prospects == 1 and obs.prospects[2] == nil)
                local p = obs.prospects[1]
                assert(p.key == "NSE_EQ|A" and p.rank == 1 and p.score == 2.5)
                -- A feature that is missing or not finite reads nil.
                assert(p.features.price == 100.05)
                assert(p.features.move_bps == nil and p.features.session_vwap == nil)
                return {}
            end
            assert(obs.book.sleeve == "options" and #obs.prospects == 0)
            local view = obs.options
            assert(view.underlying_key == "NSE_INDEX|Nifty 50" and view.spot_paise == 2600510)
            assert(view.expiry == "2026-12-08" and view.days_to_expiry == 3 and not view.expiry_day)
            assert(view.atm_strike_paise == 2600000 and view.open_minute == 555)
            assert(view.entries_today == 0 and view.last_exit_at_ms == false)
            assert(math.abs(view.atm_iv - 0.145) < 1e-9 and math.abs(view.iv_skew - 0.018) < 1e-9)
            assert(math.abs(view.rv_20d - 0.12) < 1e-9 and view.iv_rv_ratio > 1.2)
            assert(math.abs(view.pcr_oi - 1.15) < 1e-9 and math.abs(view.pcr_depth - 0.92) < 1e-9)
            assert(view.prior_close_paise == 2595000 and view.prior_high_paise == 2605000)
            assert(view.prior_low_paise == 2588000 and view.overnight_gap_bps > 19.0)
            assert(view.spot_age_ms == 200 and #view.spot_bars == 1)
            local bar = view.spot_bars[1]
            assert(bar.minute == 555 and bar.open_paise == 2600000 and bar.high_paise == 2600900)
            assert(bar.low_paise == 2599500 and bar.close_paise == 2600500)
            local row = view.rows[1]
            assert(row.option == "PE" and row.strike_paise == 2595000 and row.offset == -1)
            assert(row.lot_size == 65 and row.bid_paise == 10000 and row.ask_paise == 10020)
            assert(row.spread_ticks == 4 and row.depth_lots == 12 and row.quote_age_ms == 100)
            assert(row.open_interest == 42 and row.lot_cash_paise == 651900)
            assert(row.affordable_lots == 2 and row.round_trip_cost_bps == 45.5)
            fails(function() return row.strike end, "unknown field")
            return { actions = {} }
        end
        "#,
    )
    .unwrap();
    assert_eq!(vm.on_observation(&cash()), Ok(vec![]));
    assert_eq!(vm.on_observation(&options()), Ok(vec![]));

    let mut inexact = options();
    inexact.options.as_mut().unwrap().spot_bars.to_mut()[0].close_paise = (1 << 53) + 2;
    let error = vm.on_observation(&inexact).unwrap_err();
    assert_eq!(error.code, LuauErrorCode::InputInvalid, "{error}");
    // A failed input leaves no part of itself behind.
    assert_eq!(vm.on_observation(&options()), Ok(vec![]));
    reused_tables_show_each_call_as_new_ones_would();

    // Worked guide examples must compile and produce valid actions in the real VM.
    let guide = include_str!("../../../../../agent/skills/strategy-abi/SKILL.md");
    let blocks: Vec<&str> = guide
        .split("```luau\n")
        .skip(1)
        .filter_map(|rest| rest.split("\n```").next())
        .collect();
    assert_eq!(blocks.len(), 3, "guide must have 3 worked luau examples");
    let cash_source = blocks
        .iter()
        .copied()
        .find(|block| block.contains("fnum(row.features"))
        .expect("cash action example");
    let options_source = blocks
        .iter()
        .copied()
        .find(|block| block.contains("local view, p = obs.options"))
        .expect("options action example");

    let mut doc_cash_vm = ActionVm::load(cash_source, "{}", BUDGET).unwrap();
    let mut doc_cash_obs = cash();
    doc_cash_obs.prospects[0].features = vec![
        ("price", 101.0),
        ("move_bps", 80.0),
        ("session_vwap", 100.0),
    ];
    let cash_actions = doc_cash_vm.on_observation(&doc_cash_obs).unwrap();
    assert_eq!(cash_actions.len(), 1);
    let buy = &cash_actions[0];
    assert_eq!(buy.side, ActionSide::Buy);
    assert_eq!(buy.instrument_key, "NSE_EQ|A");
    assert!(buy.units.is_none());
    assert!(buy.limit_price_paise.unwrap() > 0);
    assert!(buy.exit_intent.stop_paise.unwrap() < 10_000);
    assert!(buy.exit_intent.target_paise.unwrap() > buy.limit_price_paise.unwrap());
    assert!(buy.exit_intent.time_ms.unwrap() > doc_cash_obs.at_ms);

    let mut doc_options_vm = ActionVm::load(options_source, "{}", BUDGET).unwrap();
    let mut doc_options_obs = options();
    doc_options_obs.positions.clear();
    doc_options_obs.instruments[0].lot_size = 65;
    doc_options_obs.quotes[0].1.ask_paise = Some(10_020);
    doc_options_obs.quotes[0].1.bid_paise = Some(10_000);
    let view = doc_options_obs.options.as_mut().unwrap();
    view.spot_paise = 2_608_000;
    view.days_to_expiry = 3;
    view.expiry_day = false;
    view.entries_today = 0;
    view.spot_bars = std::borrow::Cow::Owned(vec![
        ActionSpotBar {
            minute: 557,
            open_paise: 2_598_000,
            high_paise: 2_600_200,
            low_paise: 2_597_900,
            close_paise: 2_600_000,
        },
        ActionSpotBar {
            minute: 558,
            open_paise: 2_600_000,
            high_paise: 2_602_200,
            low_paise: 2_599_900,
            close_paise: 2_602_000,
        },
        ActionSpotBar {
            minute: 559,
            open_paise: 2_602_000,
            high_paise: 2_604_200,
            low_paise: 2_601_900,
            close_paise: 2_604_000,
        },
        ActionSpotBar {
            minute: 560,
            open_paise: 2_604_000,
            high_paise: 2_608_200,
            low_paise: 2_603_900,
            close_paise: 2_608_000,
        },
    ]);
    let row = &mut view.rows[0];
    row.option = OptionKind::Call;
    row.offset = 0;
    row.quote_age_ms = 0;
    row.depth_lots = 12;
    row.affordable_lots = 2;
    row.round_trip_cost_bps = 45.5;
    let option_actions = doc_options_vm.on_observation(&doc_options_obs).unwrap();
    assert_eq!(option_actions.len(), 1);
    let option_buy = &option_actions[0];
    assert_eq!(option_buy.side, ActionSide::Buy);
    assert_eq!(option_buy.instrument_key, "NSE_EQ|A");
    assert!(option_buy.units.is_none());
    assert!(option_buy.exit_intent.stop_paise.unwrap() > 0);
    assert!(option_buy.exit_intent.target_paise.unwrap() > option_buy.limit_price_paise.unwrap());
}

/// Every table reachable from `value` with its keys sorted, after checking
/// that each one is read-only. `!` marks a record, where a missing key errors.
fn shown(value: &Value) -> String {
    match value {
        Value::Table(table) => {
            assert!(table.is_readonly());
            let mut fields: Vec<String> = table
                .pairs::<Value, Value>()
                .map(|field| {
                    let (key, value) = field.unwrap();
                    format!("{}={}", shown(&key), shown(&value))
                })
                .collect();
            fields.sort();
            let strict = if table.metatable().is_some() { "!" } else { "" };
            format!("{strict}{{{}}}", fields.join(","))
        }
        Value::String(text) => format!("{:?}", text.to_str().unwrap()),
        other => format!("{other:?}"),
    }
}

/// Reused tables show each call exactly as new ones would, through bars that
/// grow and restart, rows and keys that go away, and options that come back.
fn reused_tables_show_each_call_as_new_ones_would() {
    let bar = |minute: i64, close_paise: i64| ActionSpotBar {
        minute,
        open_paise: close_paise - 5,
        high_paise: close_paise + 10,
        low_paise: close_paise - 10,
        close_paise,
    };
    let session = |bars: Vec<ActionSpotBar>, rows: usize| {
        let mut obs = options();
        let view = obs.options.as_mut().unwrap();
        view.rows = std::iter::repeat_n(view.rows[0], rows).collect();
        view.spot_bars = std::borrow::Cow::Owned(bars);
        obs
    };
    let grown = (0..5)
        .map(|i| bar(555 + i, 2_600_000 + i * 100))
        .collect::<Vec<_>>();
    let mut moved = session(vec![bar(555, 2_500_000), bar(556, 2_500_300)], 1);
    moved.quotes.clear();
    moved.positions.clear();
    moved.instruments[1].tick_paise = 10;
    moved.options.as_mut().unwrap().last_exit_at_ms = Some(1_795_578_000_000);
    let mut features = cash();
    features.prospects[0].features = vec![("move_bps", 3.5)];
    let sequence = [
        session(grown[..3].to_vec(), 2),
        session(grown.clone(), 3),
        moved,
        cash(),
        session(grown[..1].to_vec(), 1),
        features,
        cash(),
    ];

    let vm = load("function on_observation(obs) return {} end").unwrap();
    vm.vm
        .run(|lua| {
            let mut reused = Input::new(lua, &vm.strict, &vm.params)?;
            for obs in &sequence {
                let fresh = Input::new(lua, &vm.strict, &vm.params)?.fill(lua, obs)?;
                let again = reused.fill(lua, obs)?;
                assert_eq!(
                    shown(&Value::Table(again)),
                    shown(&Value::Table(fresh)),
                    "{obs:?}"
                );
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn returned_actions_are_read_exactly_or_refused_with_the_reason() {
    let run = |body: &str| {
        load(&format!("function on_observation(obs) {body} end"))
            .unwrap()
            .on_observation(&cash())
    };
    let actions = run(r#"
        local buy = nivra.buy {
            instrument_key = "NSE_EQ|A", reference_paise = 10005, bps = 5, tick_paise = 5,
            rationale = "up", conviction = 0.4,
            exit_intent = { stop_paise = 9900, target_paise = false, time_ms = obs.at_ms + 1 },
        }
        return {
            buy,
            nivra.sell { instrument_key = "NSE_EQ|B", limit_price_paise = 5095, units = 3, rationale = "" },
            { instrument_key = "NSE_EQ|A", side = "buy", max_price_paise = 10005, rationale = "",
              exit_intent = {} },
            { instrument_key = "NSE_EQ|B", side = "sell", min_price_paise = 5095, units = 1,
              rationale = "", exit_intent = false },
            { instrument_key = "NSE_EQ|B", side = "revise_exit", rationale = "",
              exit_intent = { stop_paise = 5000 } },
        }
    "#)
    .unwrap();
    let action = |key: &str, side, price, units, stop| ActionOutput {
        instrument_key: key.into(),
        side,
        limit_price_paise: price,
        units,
        conviction: None,
        rationale: String::new(),
        exit_intent: ActionExitIntent {
            stop_paise: stop,
            ..ActionExitIntent::default()
        },
    };
    let mut buy = action("NSE_EQ|A", ActionSide::Buy, Some(10_015), None, Some(9_900));
    buy.conviction = Some(0.4);
    buy.rationale = "up".into();
    buy.exit_intent.time_ms = Some(1_795_578_600_001);
    assert_eq!(
        actions,
        [
            buy,
            action("NSE_EQ|B", ActionSide::Sell, Some(5_095), Some(3), None),
            action("NSE_EQ|A", ActionSide::Buy, Some(10_005), None, None),
            action("NSE_EQ|B", ActionSide::Sell, Some(5_095), Some(1), None),
            action("NSE_EQ|B", ActionSide::ReviseExit, None, None, Some(5_000)),
        ]
    );

    let one = "instrument_key = 'NSE_EQ|A', side = 'buy', rationale = ''";
    let full = format!("{one}, max_price_paise = 5, exit_intent = {{}}");
    let many = format!("local t = {{}} for i = 1, 33 do t[i] = {{ {full} }} end return t");
    for (body, reason) in [
        ("return nil", "must return an array of actions, got nil"),
        ("return { actions = 1 }", "actions must be an array"),
        (
            "return { actions = {}, notes = 1 }",
            "unknown field notes beside actions",
        ),
        ("return { 1 }", "action 1: must be a table"),
        (many.as_str(), "more than 32 actions"),
        (&format!("return {{ [2] = {{ {full} }} }}"), "without gaps"),
        (
            &format!("return {{ {{ {full}, limit = 1 }} }}"),
            "action 1: unknown field limit",
        ),
        (
            &format!("return {{ {{ {one}, max_price_paise = 5, exit_intent = {{ stop = 1 }} }} }}"),
            "unknown field exit_intent.stop",
        ),
        (
            &format!("return {{ {{ {one}, max_price_paise = 5 }} }}"),
            "exit_intent is missing",
        ),
        (
            &format!("return {{ {{ {one}, exit_intent = {{}} }} }}"),
            "max_price_paise is missing",
        ),
        (
            &format!("return {{ {{ {one}, min_price_paise = 5, exit_intent = {{}} }} }}"),
            "price a buy with max_price_paise",
        ),
        (
            &format!("return {{ {{ {full}, limit_price_paise = 5 }} }}"),
            "not both",
        ),
        (
            &format!("return {{ {{ {one}, max_price_paise = 10.5, exit_intent = {{}} }} }}"),
            "max_price_paise must be a whole number, got 10.5",
        ),
        (
            &format!("return {{ {{ {one}, max_price_paise = 0/0, exit_intent = {{}} }} }}"),
            "max_price_paise must be finite",
        ),
        (
            &format!("return {{ {{ {one}, max_price_paise = -5, exit_intent = {{}} }} }}"),
            "max_price_paise must be positive",
        ),
        (
            &format!("return {{ {{ {one}, max_price_paise = '5', exit_intent = {{}} }} }}"),
            "max_price_paise must be a number, got string",
        ),
        (
            &format!("return {{ {{ {full}, conviction = math.huge }} }}"),
            "conviction must be finite",
        ),
        (
            "return { { instrument_key = 'NSE_EQ|C', side = 'buy' } }",
            "NSE_EQ|C is not in obs.instruments",
        ),
        (
            "return { { instrument_key = 'NSE_EQ|A', side = 'short' } }",
            "side must be buy, sell or revise_exit",
        ),
        (
            "return { { instrument_key = 'NSE_EQ|A', side = 'sell', limit_price_paise = 5,
               units = 1, rationale = string.rep('x', 2049) } }",
            "rationale is longer than 2048 bytes",
        ),
    ] {
        let error = run(body).unwrap_err();
        assert_eq!(error.code, LuauErrorCode::OutputInvalid, "{body}");
        assert!(error.message.contains(reason), "{body}: {error}");
    }
}

#[test]
fn an_action_script_is_bounded_while_it_loads_and_on_every_call() {
    let failure = |source: &str| {
        let budget = ActionBudget {
            startup: Duration::from_secs(30),
            call: Duration::from_millis(20),
        };
        let error = ActionVm::load(source, "{}", budget)
            .and_then(|mut vm| vm.on_observation(&cash()))
            .unwrap_err();
        (error.code, error.line)
    };
    let empty = "function on_observation() return {} end\n";
    for (source, code, line) in [
        ("x = 1".into(), LuauErrorCode::EntrypointMissing, None),
        (
            "\nfunction on_observation(".into(),
            LuauErrorCode::Syntax,
            Some(2),
        ),
        (
            format!("{empty}function on_start(p)\nerror('no') end"),
            LuauErrorCode::Runtime,
            Some(3),
        ),
        (
            format!("{empty}while true do end"),
            LuauErrorCode::InstructionLimit,
            Some(2),
        ),
        (
            "function on_observation()\nwhile true do end end".into(),
            LuauErrorCode::WallDeadline,
            Some(2),
        ),
        (
            "function on_observation()\nlocal t = table.create(2000000, 0) return t end".into(),
            LuauErrorCode::MemoryLimit,
            None,
        ),
    ] {
        assert_eq!(failure(&source), (code, line), "{source}");
    }
}

#[test]
fn the_action_worker_answers_each_frame_and_refuses_a_malformed_one() {
    let source = r#"
        local calls = 0
        function on_observation(obs)
            calls += 1
            if calls == 3 then error("no more") end
            return {
                nivra.buy { instrument_key = "NSE_EQ|A", limit_price_paise = calls, rationale = "é",
                            conviction = 0.5, exit_intent = { stop_paise = 1, time_ms = 2 } },
                { instrument_key = "NSE_EQ|B", side = "revise_exit", rationale = "",
                  exit_intent = { target_paise = obs.options and obs.options.spot_paise or 9 } },
            }
        end
    "#;
    let mut frames = Vec::new();
    let init = |source: &str| ActionWorkerInit {
        source: source.into(),
        params_json: "{}".into(),
        budget: BUDGET,
    };
    init(source).encode(&mut frames);
    for obs in [cash(), options(), cash(), cash()] {
        obs.encode(&mut frames);
    }
    let mut output = Vec::new();
    serve_worker::<ActionVm>(frames.as_slice(), &mut output).unwrap();
    let (mut rest, mut body) = (output.as_slice(), Vec::new());
    assert!(read_frame(&mut rest, &mut body).unwrap());
    assert_eq!(decode_ready(&body), Ok((action_runner_sha256(), Ok(()))));
    let mut replies = Vec::new();
    while read_frame(&mut rest, &mut body).unwrap() {
        assert!(body.len() <= max_reply_bytes());
        replies.push(decode_reply(&body).unwrap().outcome);
    }
    // Two answers, the ones the same VM gives in process, then the failure
    // that ends the worker.
    let mut vm = ActionVm::load(source, "{}", BUDGET).unwrap();
    let expected = [cash(), options(), cash()].map(|obs| vm.on_observation(&obs));
    assert_eq!(replies, expected);
    assert_eq!(replies[0].as_ref().unwrap().len(), 2);
    assert_eq!(replies[2].as_ref().unwrap_err().line, Some(5));

    let mut output = Vec::new();
    let mut broken = Vec::new();
    init("function on_observation(").encode(&mut broken);
    serve_worker::<ActionVm>(broken.as_slice(), &mut output).unwrap();
    let (_, loaded) = decode_ready(&output[4..]).unwrap();
    assert_eq!(loaded.unwrap_err().code, LuauErrorCode::Syntax);

    for end in (1..frames.len()).step_by(7) {
        // A cut anywhere is an error or, between frames, a clean end.
        let _ = serve_worker::<ActionVm>(&frames[..end], std::io::sink());
    }
    for obs in [cash(), options()] {
        let mut frame = Vec::new();
        obs.encode(&mut frame);
        // NaN is not equal to itself, so compare what the bytes say.
        let mut again = Vec::new();
        ActionObservation::decode(&frame[4..])
            .unwrap()
            .encode(&mut again);
        assert_eq!(frame, again);
        assert!(ActionObservation::decode(&frame[4..frame.len() - 1]).is_err());
    }
    // A count with no bytes behind it allocates nothing.
    let mut count = vec![1];
    count.extend([0; 8]);
    count.extend(u32::MAX.to_le_bytes());
    for hostile in [
        &count[..],
        &[2],
        &[],
        &[0; 9],
        &[0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, b'A'],
    ] {
        assert!(decode_reply(hostile).is_err());
        assert!(decode_ready(hostile).is_err());
    }
}
