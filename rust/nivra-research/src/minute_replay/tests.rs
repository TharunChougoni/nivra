use super::*;
use crate::option_backtest::Strategy;
use chrono::NaiveDate;
use nivra_core::{
    execution::Instrument,
    finance::{Amount, CostStack},
    research::{InstrumentSplit, Tier},
    sleeve::{MisWindow, SizingPolicy},
    time::ist_midnight_ms,
};
use nivra_luau::luau::action::ActionBudget;
use serde_json::Value;
use std::time::Duration;

const DAY0: &str = "2026-11-24";
const DAY1: &str = "2026-11-25";
const DAY2: &str = "2026-11-26";

const INTRADAY: [(&str, &str); 6] = [
    (
        "absorption_reversal",
        include_str!("../../../../strategies/intraday_absorption_reversal.luau"),
    ),
    (
        "gap_hold_rvol",
        include_str!("../../../../strategies/intraday_gap_hold_rvol.luau"),
    ),
    (
        "liquidity_surge",
        include_str!("../../../../strategies/intraday_liquidity_surge.luau"),
    ),
    (
        "open_breakout",
        include_str!("../../../../strategies/intraday_open_breakout.luau"),
    ),
    (
        "pullback_rvol",
        include_str!("../../../../strategies/intraday_pullback_rvol.luau"),
    ),
    (
        "rs_rvol_leader",
        include_str!("../../../../strategies/intraday_rs_rvol_leader.luau"),
    ),
];

fn instrument(key: &str) -> Instrument {
    serde_json::from_value(serde_json::json!({
        "key": key,
        "symbol": &key["NSE_EQ|".len()..],
        "series": "EQ",
        "tick": "0.01",
    }))
    .unwrap()
}

fn request(source: &str, instruments: &[Instrument], from: NaiveDate, to: NaiveDate) -> Request {
    let costs: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../packaging/rust/paper-costs.fragment.json"
    )))
    .unwrap();
    let fees: CostStack = serde_json::from_value(costs["paper_costs"].clone()).unwrap();
    Request {
        strategy: Strategy {
            source: source.into(),
            params: serde_json::json!({}),
        },
        budget: ActionBudget {
            startup: Duration::from_secs(30),
            call: Duration::from_secs(30),
        },
        capital: Amount::from_integer(100_000),
        fees,
        sizing: SizingPolicy::shipped_cash(),
        mis: MisWindow::NSE,
        decision_latency_ms: 0,
        spread_bps: 2,
        universe_size: instruments.len(),
        instrument_split: None,
        instruments: instruments
            .iter()
            .map(|i| (i.key.clone(), i.clone()))
            .collect(),
        from,
        to,
    }
}

fn day(value: &str) -> NaiveDate {
    value.parse().unwrap()
}

fn at(day: NaiveDate, minute: i64) -> i64 {
    ist_midnight_ms(day) + minute * 60_000
}

fn flat_bar(instrument: usize, price: i64, volume: i64) -> Bar {
    Bar {
        instrument,
        open: price,
        high: price + 1,
        low: price - 1,
        close: price,
        volume,
    }
}

fn shaped_bar(instrument: usize, open: i64, close: i64, bull: bool, volume: i64) -> Bar {
    if bull {
        Bar {
            instrument,
            open,
            high: open.max(close),
            low: open.min(close) - 2,
            close,
            volume,
        }
    } else {
        Bar {
            instrument,
            open,
            high: open.max(close) + 2,
            low: open.min(close),
            close,
            volume,
        }
    }
}

fn lerp(a: i64, b: i64, step: usize, total: usize) -> i64 {
    a + (((b - a) as f64) * (step as f64 / total as f64)).round() as i64
}

fn pct(p: i64, bps: i64) -> i64 {
    (((p as f64) * (10_000 + bps) as f64) / 10_000.0).round() as i64
}

fn lead_path() -> Vec<i64> {
    let mut path: Vec<i64> = (0..25)
        .map(|i| lerp(19_850, 20_000, i.min(20), 20))
        .collect();
    for i in 25..31 {
        path.push(lerp(20_000, 19_940, i - 24, 6));
    }
    for i in 31..40 {
        path.push(lerp(19_940, 19_976, i - 30, 9));
    }
    while path.len() < 46 {
        path.push(*path.last().unwrap());
    }
    path
}

fn abs_path() -> Vec<i64> {
    let mut path: Vec<i64> = (0..=10).map(|i| lerp(20_000, 20_250, i, 10)).collect();
    let mut price = *path.last().unwrap();
    for k in 0..19 {
        price = if k % 2 == 0 {
            pct(price, -34)
        } else {
            pct(price, 5)
        };
        path.push(price);
    }
    price = pct(price, -80);
    path.push(price);
    price = pct(price, 80);
    path.push(price);
    while path.len() < 46 {
        path.push(price);
    }
    path
}

fn fixture_keys() -> Vec<String> {
    ["LEAD", "ABS", "FLAT1", "FLAT2", "FLAT3"]
        .into_iter()
        .map(|s| format!("NSE_EQ|{s}"))
        .collect()
}

fn fixture_tape(day2_tail: Option<(usize, i64)>) -> Vec<(i64, Vec<Bar>)> {
    let keys = fixture_keys();
    let day1_volumes = [20_000, 15_000, 5_000, 5_000, 5_000];
    let mut tape = Vec::new();
    // Prior session warms up next-session liquidity ranking only.
    tape.push((
        at(day(DAY0), 900),
        keys.iter()
            .enumerate()
            .map(|(i, _)| flat_bar(i, 20_000, 10_000))
            .collect(),
    ));
    // First scored session: establishes trailing volume baselines only.
    for m in 0..40 {
        tape.push((
            at(day(DAY1), 555 + m as i64),
            (0..keys.len())
                .map(|i| flat_bar(i, 20_000, day1_volumes[i]))
                .collect(),
        ));
    }
    let lead = lead_path();
    let abs = abs_path();
    let paths: Vec<Vec<i64>> = vec![
        lead,
        abs,
        vec![20_000; 46],
        vec![20_000; 46],
        vec![20_000; 46],
    ];
    for m in 0..46 {
        let bars = paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let close = path[m];
                let open = if m == 0 { close } else { path[m - 1] };
                let close = day2_tail
                    .filter(|&(from, _)| m >= from)
                    .map_or(close, |(_, delta)| close + delta);
                let open = day2_tail
                    .filter(|&(from, _)| m > from)
                    .map_or(open, |(_, delta)| open + delta);
                let volume = if i < 2 { 30_000 } else { 5_000 };
                if i >= 2 {
                    flat_bar(i, close, volume)
                } else {
                    let bull = if i == 1 && m == 30 {
                        false
                    } else if i == 1 && m == 31 {
                        true
                    } else {
                        close >= open
                    };
                    shaped_bar(i, open, close, bull, volume)
                }
            })
            .collect();
        tape.push((at(day(DAY2), 555 + m as i64), bars));
    }
    // MIS forced square-off supplies opening receipts and depth.
    let tail: Vec<Bar> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| flat_bar(i, *path.last().unwrap(), 5_000))
        .collect();
    tape.push((at(day(DAY2), 915), tail));
    tape
}

fn replay_with(source: &str, tape: &[(i64, Vec<Bar>)]) -> Report {
    let instruments: Vec<_> = fixture_keys().into_iter().map(|k| instrument(&k)).collect();
    let keys: Vec<String> = instruments.iter().map(|i| i.key.clone()).collect();
    let r = request(source, &instruments, day(DAY1), day(DAY2));
    replay(&r, &keys, tape, &|| false).unwrap()
}

#[test]
fn causal_split_filters_before_top_n_and_tiers_never_overlap() -> crate::minute_replay::Result<()> {
    let keys: Vec<String> = (0..100).map(|i| format!("NSE_EQ|S{i:03}")).collect();
    let instruments: Vec<_> = keys.iter().map(|k| instrument(k)).collect();
    let from = day(DAY2);
    let source = "function on_observation(obs) return {} end";
    let warmup = day(DAY1);
    let mut tape = vec![(
        at(warmup, 900),
        keys.iter()
            .enumerate()
            .map(|(i, _)| flat_bar(i, 10_000, (100 - i as i64) * 100))
            .collect(),
    )];
    tape.push((at(from, 900), Vec::new()));
    let split = InstrumentSplit {
        salt: "causal-split".into(),
        explore_mod: 7,
    };
    let mut universes = Vec::new();
    for tier in [Tier::Explore, Tier::Validate] {
        let mut r = request(source, &instruments, from, from);
        r.universe_size = 50;
        r.instrument_split = Some((split.clone(), tier));
        let report = replay(&r, &keys, &tape, &|| false)?;
        let expected: Vec<String> = keys
            .iter()
            .filter(|key| split.admits(tier, key))
            .take(50)
            .cloned()
            .collect();
        let selected = &report.universes[&from];
        assert_eq!(selected, &expected, "{tier:?}");
        let admitted = keys.iter().filter(|key| split.admits(tier, key)).count();
        assert_eq!(selected.len(), admitted.min(50), "{tier:?} full capacity");
        universes.push(selected.clone());
    }
    assert!(
        universes[0].iter().all(|key| !universes[1].contains(key)),
        "split tiers overlap"
    );
    assert!(universes[0].len() == 50);
    assert!(universes[1].len() > 15);
    Ok(())
}

#[test]
fn proxy_features_match_live_units_without_lookahead_and_fire_shipped_strategies()
-> crate::minute_replay::Result<()> {
    const PROBE: &str = r#"
--!nonstrict
function on_observation(obs)
    if nivra.ist_minute(obs.at_ms) ~= 581 then return {} end
    for _, row in obs.prospects do
        if row.key == "NSE_EQ|LEAD" then
            local f = row.features
            local vwap = f["session_vwap"]
            local traded = f["traded_value"]
            local rvol = f["rel_volume_tod"]
            local imb = f["book_imbalance"]
            local circ = f["circuit_distance_bps"]
            if type(vwap) == "number" and vwap >= 195 and vwap <= 205
                and type(traded) == "number" and traded >= 100000000
                and type(rvol) == "number" and rvol >= 1
                and type(imb) == "number" and imb >= 0 and imb <= 1
                and type(circ) == "number" and circ >= 300 then
                local q = obs.quotes[row.key]
                if q ~= nil and q.bid_paise ~= nil then
                    return {{
                        instrument_key = row.key,
                        side = "buy",
                        max_price_paise = nivra.adjust_tick_paise(q.ask_paise, 20, 1, "up"),
                        rationale = "proxy_ok",
                        exit_intent = {stop_paise = 10000, target_paise = 30000},
                    }}
                end
            end
        end
    end
    return {}
end
"#;
    let tape = fixture_tape(None);
    let broken = replay_with("function on_observation(obs) return false end", &tape);
    let diagnostics = serde_json::to_value(&broken)?;
    assert!(broken.evidence.failures > 0);
    assert_eq!(
        diagnostics["normal"]["strategy_failures"]["output_invalid"],
        broken.evidence.failures
    );
    assert_eq!(
        diagnostics["double"]["strategy_failures"],
        diagnostics["normal"]["strategy_failures"]
    );
    let gap_exit = r#"
function on_observation(obs)
    local minute = nivra.ist_minute(obs.at_ms)
    local key = "NSE_EQ|LEAD"
    if minute == 581 and obs.at_ms == ENTRY then
        return {{instrument_key=key, side="buy", max_price_paise=20100,
            rationale="enter", exit_intent={stop_paise=19500,target_paise=21000}}}
    elseif minute == 582 and obs.positions[key] then
        return {{instrument_key=key,side="sell",units=obs.positions[key].units,
            min_price_paise=19000,rationale="exit"}}
    end
    return {}
end
"#;
    let mut gap = tape.clone();
    let (_, bars) = gap
        .iter_mut()
        .find(|(time, _)| *time == at(day(DAY2), 582))
        .unwrap();
    bars[0] = flat_bar(0, 19400, 30_000);
    let gap_exit = gap_exit.replace("ENTRY", &at(day(DAY2), 581).to_string());
    let stopped = replay_with(&gap_exit, &gap);
    assert_eq!(stopped.fills.len(), 2);
    assert_eq!(stopped.evidence.failures, 0, "{:?}", stopped.normal);
    assert_eq!(stopped.normal.superseded_exits, 1);
    let invalid = replay_with(
        &gap_exit
            .replace("minute == 581", "minute == 0")
            .replace("and obs.positions[key] then", "then")
            .replace("obs.positions[key].units", "1"),
        &gap,
    );
    assert!(invalid.normal.strategy_failures["action_sell_unheld"] > 0);
    let probe = replay_with(PROBE, &tape);
    assert!(
        probe
            .fills
            .iter()
            .any(|fill| fill.buy && fill.at == at(day(DAY2), 581)),
        "proxy probe did not fire (failures={}): {:?}",
        probe.evidence.failures,
        probe.fills
    );
    // Changing every bar after the entry minute must not alter earlier fills.
    let mutated = fixture_tape(Some((27, 2_000)));
    let probe_mutated = replay_with(PROBE, &mutated);
    let prefix = at(day(DAY2), 582);
    let original: Vec<_> = probe.fills.iter().filter(|f| f.at < prefix).collect();
    let changed: Vec<_> = probe_mutated
        .fills
        .iter()
        .filter(|f| f.at < prefix)
        .collect();
    assert_eq!(original, changed, "future bars changed earlier features");

    // A zero-headroom buy (max_price == observed ask) cannot clear live
    // slippage_bps and must be refused at signal time even when the next bar
    // opens far lower.
    let zero_headroom = PROBE.replace(
        r#"nivra.adjust_tick_paise(q.ask_paise, 20, 1, "up")"#,
        "q.ask_paise",
    );
    let refused = replay_with(&zero_headroom, &gap);
    assert!(
        refused.fills.is_empty(),
        "zero-headroom buy must not fill on next-bar dip: {:?}",
        refused.fills
    );
    assert!(
        refused
            .normal
            .entry_rejections
            .get("price_above_max")
            .copied()
            .unwrap_or(0)
            >= 1,
        "expected signal-time price_above_max rejection: {:?}",
        refused.normal.entry_rejections
    );

    for (name, source) in INTRADAY {
        let report = replay_with(source, &tape);
        assert!(
            report.fills.iter().any(|fill| fill.buy) && report.fills.len() >= 2,
            "shipped intraday strategy {name} produced no round trip: {:?}",
            report.evidence
        );
    }
    Ok(())
}
