use super::*;
use chrono::{Datelike, NaiveDate};
use nivra_core::time::{ist_date, ist_midnight_ms};
use nivra_luau::luau::{
    BAR_MEMORY_LIMIT,
    bar::{BarVm, BarWorkerInit},
};
use nivra_store::market_archive::BarUnit;

const DAYS: usize = 90;

/// A deterministic walk of eight instruments over weekdays from 2024-01-01,
/// with gaps. Instruments are in key order, as the archive returns them.
fn fixture_bars() -> (Vec<String>, Vec<(i64, Vec<Bar>)>) {
    let keys: Vec<String> = (0..8).map(|n| format!("NSE_EQ|PARITY-{n}")).collect();
    let mut seed = 12_345_u64;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((seed >> 33) % bound) as i64
    };
    let mut closes: Vec<i64> = (0..8).map(|n| 10_000 + n * 7_300).collect();
    let mut batches = Vec::new();
    let first: NaiveDate = "2024-01-01".parse().unwrap();
    let weekdays = first
        .iter_days()
        .filter(|day| day.weekday().num_days_from_monday() < 5);
    for day in weekdays.take(DAYS) {
        let mut bars = Vec::new();
        for (instrument, close) in closes.iter_mut().enumerate() {
            let open = *close + *close * (next(201) - 100) / 10_000;
            *close += *close * (next(701) - 350) / 10_000;
            let high = open.max(*close) + next(300);
            let low = open.min(*close) - next(300);
            let volume = 1_000 + next(50_000);
            if next(11) != 0 {
                bars.push(Bar {
                    instrument,
                    open,
                    high,
                    low,
                    close: *close,
                    volume,
                });
            }
        }
        batches.push((ist_midnight_ms(day), bars));
    }
    (keys, batches)
}

fn fixture_request(batches: &[(i64, Vec<Bar>)], keys: &[String]) -> Request {
    let at = |index: usize| batches[index].0;
    let day = |index| ist_date(at(index));
    let mut snapshot = BarSnapshotBuilder::default();
    for (at, bars) in batches {
        snapshot.push(*at, keys, bars);
    }
    Request {
        window: BarWindow {
            unit: BarUnit::Day,
            from: day(0),
            to: day(DAYS - 1),
            instruments: None,
            price_basis: Default::default(),
        },
        splits: BacktestWindows {
            training_from_ms: at(0),
            training_to_ms: at(40) - 1,
            selection_from_ms: at(40),
            selection_to_ms: at(DAYS - 1),
        },
        qualification: Some(Qualification {
            snapshot: snapshot.finish(),
            fold_boundaries_ms: Some([at(57), at(74)]),
            embargo_sessions: 2,
        }),
        capital: Amount::from_integer(100_000),
        costs: serde_json::from_value(json!({
            "brokerage_per_order": "20", "brokerage_bps": "0", "exchange_bps": "0.307",
            "sebi_bps": "0.01", "stamp_duty_buy_bps": "0.3", "gst_bps": "1800",
            "dp_charge_per_sell": "15.93",
            "stt": {"equity": {"delivery_buy_bps": "10", "delivery_sell_bps": "10",
                "intraday_sell_bps": "2.5"}},
            "stt_rounding": "nearest_rupee", "slippage_bps": "5", "rounding_increment": "0.01",
        }))
        .unwrap(),
        params: json!({"lookback": 8, "entry_z": 0.8, "exit_z": 0.4, "stop": 0.04,
            "cooldown": 3, "min_value": 20_000_000, "slots": 3, "slice": 0.3}),
        sandbox: SandboxConfig::default(),
        release: None,
        spread_model: None,
        instrument_split: None,
        sale_credit_bps: Some(10_000),
        archive_url: "postgresql://unused@127.0.0.1/unused".into(),
        archive_password_file: "/unused".into(),
    }
}

/// The strategy in `python_parity.json`, ported line by line. It keeps its
/// price history across the splits, drops its cooldowns with the book, and
/// sizes and exits from the trusted cash and entry prices.
const PARITY: &str = r#"
function on_bars(at_ms, split, bars, execution, params, state)
    if execution.reset then state.cool = {} end
    state.hist = state.hist or {}
    local hist, cool, held = state.hist, state.cool, execution.held
    local cash = execution.cash_paise
    local out, picks, held_count = {}, {}, 0
    for _ in held do held_count += 1 end
    for i = 1, bars.len do
        local id, close = bars.id[i], bars.close_paise[i]
        local closes = hist[id]
        if not closes then
            closes = {}
            hist[id] = closes
        end
        table.insert(closes, close)
        if #closes > params.lookback then table.remove(closes, 1) end
        if (cool[id] or 0) > 0 then cool[id] -= 1 end
        if #closes < params.lookback then continue end
        local sum, squares = 0, 0
        for _, x in closes do sum += x end
        local mean = sum / #closes
        for _, x in closes do squares += (x - mean) ^ 2 end
        local sd = (squares / (#closes - 1)) ^ 0.5
        local z = if sd > 0 then (close - mean) / sd else 0
        if held[id] then
            if z > params.exit_z or close < execution.entry_paise[id] * (1 - params.stop) then
                table.insert(out, { id = id, units = 0 })
                cool[id] = params.cooldown
            end
        elseif z < -params.entry_z and (cool[id] or 0) == 0
            and bars.volume[i] * close > params.min_value
            and bars.high_paise[i] - bars.low_paise[i] >= math.abs(close - bars.open_paise[i]) then
            table.insert(picks, { z = z, id = id, close = close })
        end
    end
    table.sort(picks, function(a, b)
        return if a.z ~= b.z then a.z < b.z else a.id < b.id
    end)
    for n = 1, math.min(#picks, math.max(params.slots - held_count, 0)) do
        local pick = picks[n]
        local units = cash * params.slice // pick.close
        if units > 0 then
            table.insert(out, { id = pick.id, units = units })
            cash -= units * pick.close
        end
    end
    return out
end
"#;

#[test]
fn a_luau_port_repeats_every_fill_holding_and_mark_of_its_python_original() -> Result<()> {
    let (keys, batches) = fixture_bars();
    let request = fixture_request(&batches, &keys);
    let mut vm = BarVm::new(&BarWorkerInit {
        source: PARITY.into(),
        params_json: request.params.to_string(),
        memory_limit: BAR_MEMORY_LIMIT as u64,
        wall_ms: 30_000,
    })?;
    let adverse = adverse(&request.costs)?;
    let mut simulation = Simulation::new(&request, &adverse);
    for (at, bars) in &batches {
        simulation.on_batch(*at, &keys, bars, &mut |batch| Ok(vm.on_bars(batch)?))?;
    }
    let mut outcome = serde_json::to_value(simulation.finish()?)?;
    // The historical fixture predates activity counts. Check those separately
    // and still compare every original field against the frozen Python run.
    for field in ["training", "test"] {
        assert!(
            outcome[field]
                .as_object_mut()
                .unwrap()
                .remove("active_sessions")
                .unwrap()
                .as_u64()
                .unwrap()
                > 0
        );
    }
    for (index, (active, closed)) in [(10, 7), (9, 5), (10, 8)].into_iter().enumerate() {
        let stress = outcome["adverse_slippage_folds"][index]
            .as_object_mut()
            .unwrap();
        assert_eq!(stress.remove("active_sessions"), Some(json!(active)));
        assert_eq!(stress.remove("closed_trades"), Some(json!(closed)));
        if index > 0 {
            let fold = outcome["folds"][index - 1].as_object_mut().unwrap();
            assert_eq!(fold.remove("active_sessions"), Some(json!(active)));
        }
    }
    let golden: Value = serde_json::from_str(include_str!("python_parity.json"))?;
    let golden = golden["report"].as_object().unwrap();
    for (part, expected) in golden {
        assert_eq!(&outcome[part], expected, "{part}");
    }
    assert_eq!(outcome.as_object().unwrap().len(), golden.len());
    Ok(())
}

#[test]
fn recorded_spread_model_prices_cash_bars_at_1x_and_2x_and_records_provenance() -> Result<()> {
    use nivra_core::spread::{CashQuoteSample, SPREAD_MODEL_VERSION};

    let (keys, batches) = fixture_bars();
    let recorded_day: NaiveDate = "2026-11-25".parse().unwrap();
    // Wide spread on PARITY-0 (200 bps full -> 100 bps half at 1x, 200 bps half at 2x)
    // and tight spread on PARITY-1 (20 bps full -> 10 bps half at 1x, 20 bps half at 2x).
    let model = SpreadModel::estimate(
        &[
            CashQuoteSample {
                session: recorded_day,
                instrument_key: keys[0].clone(),
                ist_minute: 560, // Open (matches daily-bar open fills)
                bid_paise: 9_900,
                ask_paise: 10_100, // 200 bps
                traded_value_paise: Some(50_000_000),
            },
            CashQuoteSample {
                session: recorded_day,
                instrument_key: keys[1].clone(),
                ist_minute: 560,
                bid_paise: 9_990,
                ask_paise: 10_010, // 20 bps
                traded_value_paise: Some(20_000_000_000),
            },
        ],
        &[],
    );

    let mut request = fixture_request(&batches, &keys);
    let split = InstrumentSplit::default();
    for tier in [Tier::Explore, Tier::Validate] {
        request.instrument_split = Some((split.clone(), tier));
        let costs = adverse(&request.costs)?;
        let mut simulation = Simulation::new(&request, &costs);
        for (at, bars) in &batches {
            simulation.on_batch(*at, &keys, bars, &mut |batch| {
                assert!(
                    batch
                        .ids
                        .iter()
                        .all(|id| split.admits(tier, &keys[*id as usize - 1]))
                );
                Ok(vec![])
            })?;
        }
        simulation.finish()?;
    }
    request.instrument_split = None;
    request.spread_model = Some(model.clone());
    assert!(request.valid());

    let mut vm = BarVm::new(&BarWorkerInit {
        source: PARITY.into(),
        params_json: request.params.to_string(),
        memory_limit: BAR_MEMORY_LIMIT as u64,
        wall_ms: 30_000,
    })?;
    let stress_costs = adverse(&request.costs)?;
    let mut simulation = Simulation::new(&request, &stress_costs);
    for (at, bars) in &batches {
        simulation.on_batch(*at, &keys, bars, &mut |batch| Ok(vm.on_bars(batch)?))?;
    }
    let outcome = simulation.finish()?;
    let snapshot = request.qualification.as_ref().unwrap().snapshot.clone();
    let coverage = market_archive::BarCoverage {
        unit: request.window.unit,
        from: request.window.from,
        to: request.window.to,
        requested_instruments: None,
        observed_days: DAYS,
        bars: batches.iter().map(|(_, b)| b.len()).sum(),
        first_day: Some(request.window.from),
        last_day: Some(request.window.to),
        market_days: DAYS,
        closed_weekdays: 0,
        missing_days: Vec::new(),
        missing_days_total: 0,
        partial_days: Vec::new(),
        partial_days_total: 0,
        rejected: BTreeMap::new(),
        price_basis: Default::default(),
        corporate_actions: Default::default(),
        source_sha256: snapshot.ordered_sha256.clone(),
        complete: true,
    };
    let report_bytes = build_report(
        &request,
        PARITY,
        snapshot,
        coverage,
        &stress_costs,
        &outcome,
    )?;
    let evidence = report_evidence(&report_bytes)?;
    assert_eq!(evidence.folds.len(), 3);
    assert_eq!(evidence.scenarios.len(), 2);
    assert_eq!(evidence.daily.len(), outcome.traces[1].daily_equity.len());
    assert_eq!(
        evidence.scenarios[0].1.net_pnl,
        outcome.traces[1]
            .daily_equity
            .last()
            .unwrap()
            .1
            .checked_sub(request.capital)?
    );
    let report: Value = serde_json::from_slice(&report_bytes)?;

    assert_eq!(report["spread_model_version"], SPREAD_MODEL_VERSION);
    assert_eq!(
        report["spread_model_sessions"],
        json!([recorded_day.to_string()])
    );
    assert!(
        report["spread_model_caveat"]
            .as_str()
            .is_some_and(|c| c.contains("few volatile days"))
    );
    assert!(report["adverse_slippage_bps"].is_null());
    assert_eq!(
        report["adverse_slippage_folds"].as_array().unwrap().len(),
        3
    );
    assert!(report["double_spread_test"].is_object());

    // Normal 1x test net P&L across the 3 folds vs 2x double_spread_test net P&L.
    let normal_total: Amount = [
        report["test"]["qualification_net_pnl"].as_str().unwrap(),
        report["folds"][0]["qualification_net_pnl"]
            .as_str()
            .unwrap(),
        report["folds"][1]["qualification_net_pnl"]
            .as_str()
            .unwrap(),
    ]
    .into_iter()
    .try_fold(Amount::ZERO, |sum, text| {
        sum.checked_add(Amount::parse(text)?)
    })?;
    let double_total = Amount::parse(report["double_spread_test"]["net_pnl"].as_str().unwrap())?;
    assert!(
        double_total < normal_total,
        "2x spread stress ({double_total}) should reduce net P&L below 1x ({normal_total})"
    );

    // Single-fold Validate qualification (`fold_boundaries_ms: None`, `spread_model: None`)
    // must still run the adverse-slippage stress book and emit SpreadScenario::Double.
    let mut validate_req = fixture_request(&batches, &keys);
    validate_req
        .qualification
        .as_mut()
        .unwrap()
        .fold_boundaries_ms = None;
    let adverse_costs = adverse(&validate_req.costs)?;
    let mut vm = BarVm::new(&BarWorkerInit {
        source: PARITY.into(),
        params_json: validate_req.params.to_string(),
        memory_limit: BAR_MEMORY_LIMIT as u64,
        wall_ms: 30_000,
    })?;
    let mut sim = Simulation::new(&validate_req, &adverse_costs);
    for (at, bars) in &batches {
        sim.on_batch(*at, &keys, bars, &mut |batch| Ok(vm.on_bars(batch)?))?;
    }
    let outcome = sim.finish()?;
    let val_snapshot = validate_req
        .qualification
        .as_ref()
        .unwrap()
        .snapshot
        .clone();
    let val_coverage = market_archive::BarCoverage {
        unit: validate_req.window.unit,
        from: validate_req.window.from,
        to: validate_req.window.to,
        requested_instruments: None,
        observed_days: DAYS,
        bars: batches.iter().map(|(_, b)| b.len()).sum(),
        first_day: Some(validate_req.window.from),
        last_day: Some(validate_req.window.to),
        market_days: DAYS,
        closed_weekdays: 0,
        missing_days: Vec::new(),
        missing_days_total: 0,
        partial_days: Vec::new(),
        partial_days_total: 0,
        rejected: BTreeMap::new(),
        price_basis: Default::default(),
        corporate_actions: Default::default(),
        source_sha256: val_snapshot.ordered_sha256.clone(),
        complete: true,
    };
    let bytes = build_report(
        &validate_req,
        PARITY,
        val_snapshot,
        val_coverage,
        &adverse_costs,
        &outcome,
    )?;
    let ev = report_evidence(&bytes)?;
    assert!(
        ev.scenario(nivra_core::research::SpreadScenario::Double)
            .is_some(),
        "single-fold qualification must emit SpreadScenario::Double"
    );
    Ok(())
}

#[test]
fn diagnostics_split_pnl_by_year_and_find_the_deepest_episode() -> Result<()> {
    let day = |text: &str| text.parse::<NaiveDate>().unwrap();
    let inr = Amount::from_integer;
    // A gain to a peak in 2023, a fall across the year end, then recovery.
    let pnl = [
        (day("2024-01-02"), inr(-300)),
        (day("2023-12-28"), inr(500)),
        (day("2023-12-29"), inr(-200)),
        (day("2024-01-03"), inr(900)),
    ];
    let report = json!({"capital":"10000","training":{"daily_net_pnl":[pnl[1],pnl[2]]},
        "test":{"daily_net_pnl":[pnl[0]]},"folds":[{"daily_net_pnl":[pnl[3]]}]});
    let found = report_diagnostics(&serde_json::to_vec(&report)?)?;
    assert_eq!(found, diagnostics(&pnl, inr(10_000))?);
    assert_eq!(
        found.yearly,
        [
            Year {
                year: 2023,
                net_pnl: inr(300),
                max_drawdown_bps: 200
            },
            Year {
                year: 2024,
                net_pnl: inr(600),
                max_drawdown_bps: 300
            },
        ]
    );
    assert_eq!(
        found.worst_drawdown,
        Some(Drawdown {
            peak_date: day("2023-12-28"),
            trough_date: day("2024-01-02"),
            drawdown_bps: 500,
        })
    );
    Ok(())
}
