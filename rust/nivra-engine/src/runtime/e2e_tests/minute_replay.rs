use crate::runtime::strategy::{WorkerConfig, replay};
use nivra_core::{
    execution::{ExitReason, Fill, Instrument},
    finance::{Amount, CostStack, Money},
    research::{InstrumentSplit, Tier},
    sleeve::{MisWindow, SizingPolicy},
    time::ist_midnight_ms,
};
use nivra_research::{
    minute_replay::{self, Request},
    option_backtest::Strategy,
    quote_replay,
};
use nivra_store::market_archive::Bar;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const SOURCE: &str = r#"
function on_observation(obs)
    if nivra.ist_minute(obs.at_ms) ~= 902 then return {} end
    for _,key in nivra.sorted_keys(obs.quotes) do
        return {{instrument_key=key,side="buy",max_price_paise=obs.quotes[key].ask_paise,
            rationale="parity",exit_intent={stop_paise=9500,target_paise=11000}}}
    end
    return {}
end
"#;
fn request() -> Request {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../../fixtures/strategy/manifest.json"
    ))
    .unwrap();
    let instruments: Vec<Instrument> = serde_json::from_value(fixture["universe"].clone()).unwrap();
    let costs: Value = serde_json::from_str(include_str!(
        "../../../../../packaging/rust/paper-costs.fragment.json"
    ))
    .unwrap();
    let mut fees: CostStack = serde_json::from_value(costs["paper_costs"].clone()).unwrap();
    fees.slippage_bps = Money::ZERO;
    let day = "2026-11-25".parse().unwrap();
    Request {
        capital: Amount::from_integer(100_000),
        fees,
        sizing: SizingPolicy::shipped_cash(),
        mis: MisWindow::NSE,
        decision_latency_ms: 0,
        spread_bps: 5,
        universe_size: 1,
        instrument_split: None,
        instruments: instruments
            .into_iter()
            .map(|i| (i.key.clone(), i))
            .collect(),
        strategy: Strategy {
            source: SOURCE.into(),
            params: json!({}),
        },
        budget: WorkerConfig::default().budget(),
        from: day,
        to: day,
    }
}
fn bar(instrument: usize, p: i64, volume: i64) -> Bar {
    Bar {
        instrument,
        open: p,
        low: p,
        high: p,
        close: p,
        volume,
    }
}

#[test]
fn minute_proxy_matches_quote_replay_mis_fills_and_forced_exit() -> crate::runtime::Result<()> {
    let mut r = request();
    let keys: Vec<_> = r.instruments.keys().cloned().collect();
    let at = |minute: i64| ist_midnight_ms(r.from) + minute * 60_000;
    let mut batches = vec![(at(900 - 1440), vec![bar(0, 10_000, 100_000)])];
    for minute in 899..=903 {
        batches.push((at(minute), vec![bar(0, 10_000, 100_000)]));
    }
    batches.push((at(915), vec![bar(0, 10_100, 100_000)]));
    let report = minute_replay::replay(&r, &keys, &batches, &|| false)?;
    assert!(report.proxy);
    assert_eq!(report.evidence.open_positions, 0);
    assert_eq!(report.fills.len(), 2, "{:?}", report.evidence);
    assert_eq!(report.fills[0].at, at(902));
    assert_eq!(report.fills[1].exit_reason, Some(ExitReason::MisSquareOff));
    assert_eq!(report.fills[1].at, at(915));
    assert!(
        report
            .fills
            .iter()
            .all(|f| f.intraday_units == f.units && f.fee > Amount::ZERO)
    );
    assert!(report.evidence.scenarios[1].1.net_pnl < report.evidence.scenarios[0].1.net_pnl);
    // Independently price the equivalent receipts on the five-paise grid.
    let manifest = serde_json::to_vec(&json!({
        "schema":1, "session":r.from, "previous_session":r.from.pred_opt(),
        "capital":r.capital, "universe":[r.instruments[&keys[0]]],
        "paper_costs":r.fees, "synthetic":true, "max_observation_gap_ms":60000,
        "provenance":{}
    }))?;
    let events = [900, 901, 902, 903, 904, 915].into_iter().map(|minute| {
        let (bid, ask) = if minute == 915 {
            ("100.90", "101.10")
        } else {
            ("99.95", "100.05")
        };
        let t = at(minute);
        Ok(serde_json::from_value(json!({
            "at":t, "available_at":t, "kind":"protection",
            "observations":[{
                "key":keys[0],
                "quote":{"bid":bid, "ask":ask, "bid_units":100000,
                    "ask_units":100000, "source":t, "receipt":t},
                "lower_circuit_limit":"10","upper_circuit_limit":"1000","volume":100000
            }]
        }))?)
    });
    let params = serde_json::from_value(json!({"version":1,"decision_latency_ms":0}))?;
    let ticks = replay::run(
        &WorkerConfig::default(),
        SOURCE.as_bytes(),
        &params,
        &manifest,
        replay::EventSource::archive(events),
        &|| None,
    )?
    .unwrap();
    let fills: Vec<Fill> = serde_json::from_value(ticks["fills"].clone())?;
    assert_eq!(fills, report.fills, "{}", ticks["action_outcomes"]);
    let evidence = quote_replay::report_evidence(&serde_json::to_vec(&ticks)?)?;
    assert_eq!(evidence.open_positions, 0);
    assert_eq!(evidence.daily, report.evidence.daily);
    // The buy still fills before the next minute's extremes are known.
    // Protection then takes the low before the high, even on an up close.
    let mut ambiguous = batches.clone();
    let entry = &mut ambiguous[4].1[0];
    (entry.low, entry.high, entry.close) = (9400, 11100, 11000);
    let stopped = minute_replay::replay(&r, &keys, &ambiguous, &|| false)?;
    assert_eq!(stopped.fills[0], report.fills[0]);
    assert_eq!(stopped.fills[1].at, at(902) + 20_000);
    assert!(stopped.evidence.scenarios[0].1.net_pnl < Amount::ZERO);
    r.decision_latency_ms = 1;
    let delayed = minute_replay::replay(&r, &keys, &batches, &|| false)?;
    assert_eq!(delayed.fills[0].at, at(903));
    batches.pop();
    assert_eq!(
        minute_replay::replay(&r, &keys, &batches, &|| false)
            .err()
            .unwrap()
            .to_string(),
        "minute_replay_square_off_missing"
    );
    Ok(())
}

#[test]
fn minute_liquidity_is_lagged_and_tiers_never_overlap() -> crate::runtime::Result<()> {
    let mut r = request();
    let keys: Vec<_> = r.instruments.keys().cloned().collect();
    let day = r.from;
    r.to = day.succ_opt().unwrap();
    let t = ist_midnight_ms(day) + 900 * 60_000;
    let tape = vec![
        (t - 86_400_000, vec![bar(0, 10000, 100), bar(1, 10000, 1)]),
        (t, vec![bar(0, 10000, 1), bar(1, 10000, 500)]),
        (t + 86_400_000, vec![bar(0, 10000, 1000000)]),
    ];
    let baseline = minute_replay::replay(&r, &keys, &tape, &|| false)?;
    assert_eq!(
        baseline.universes,
        BTreeMap::from([(day, vec![keys[0].clone()]), (r.to, vec![keys[1].clone()])])
    );
    r.universe_size = 2;
    let split = InstrumentSplit {
        salt: "parity".into(),
        ..Default::default()
    };
    assert_ne!(
        split.admits(Tier::Explore, &keys[0]),
        split.admits(Tier::Explore, &keys[1])
    );
    for tier in [Tier::Explore, Tier::Validate] {
        r.instrument_split = Some((split.clone(), tier));
        let result = minute_replay::replay(&r, &keys, &tape, &|| false)?;
        assert_eq!(
            result.universes[&day],
            keys.iter()
                .filter(|key| split.admits(tier, key))
                .cloned()
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        minute_replay::replay(&r, &keys, &tape, &|| true)
            .err()
            .unwrap()
            .to_string(),
        "decision_preempted"
    );
    Ok(())
}
