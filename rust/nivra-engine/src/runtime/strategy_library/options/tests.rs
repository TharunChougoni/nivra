use super::*;
use chrono::NaiveDate;
use nivra_core::finance::Amount;
use nivra_research::option_backtest::{
    FillModel, PinnedRelease, SessionCounts, Spread, StrategyIdentity,
};
use std::collections::BTreeMap;

const SHA: &str = "ab0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";

fn metrics(spread: Spread, net_rupees: i64) -> Metrics {
    let capital = Amount::from_integer(100_000);
    let net = Amount::from_integer(net_rupees);
    Metrics {
        spread,
        spread_scale: None,
        observations: 50_000,
        unaffordable_observations: 0,
        empty_chain_observations: 0,
        strategy_failures: BTreeMap::new(),
        buy_signals: 40,
        entries: 40,
        trades: 40,
        wins: 22,
        losses: 18,
        exits: BTreeMap::from([("target", 22), ("stop", 18)]),
        affordability_rejections: 0,
        price_limit_rejections: 0,
        entry_rejections: BTreeMap::new(),
        ambiguous_bars: 0,
        starting_cash: capital,
        ending_cash: capital.checked_add(net).unwrap(),
        gross_pnl: net,
        fees: Amount::ZERO,
        net_pnl: net,
        return_bps: 0,
        max_drawdown: Amount::from_integer(9_000),
        max_drawdown_bps: 900,
        yearly: Vec::new(),
        worst_drawdown: None,
        trade_log: Vec::new(),
    }
}

/// A report that passes the options acceptance gate.
pub(crate) fn report() -> Report {
    let spread = Spread::Bps(10);
    Report {
        abi: nivra_research::option_backtest::ABI,
        research_only: true,
        release: PinnedRelease {
            name: "nifty_options_minute".into(),
            manifest_sha256: SHA.into(),
        },
        underlying: "NIFTY".into(),
        from: NaiveDate::from_ymd_opt(2021, 1, 1).unwrap(),
        to: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
        strategy: StrategyIdentity {
            abi: "strategy_actions_luau_v1",
            source_sha256: SHA.into(),
            params_sha256: SHA.into(),
        },
        capital: Amount::from_integer(100_000),
        sizing: nivra_core::sleeve::SizingPolicy {
            risk_per_trade_bps: 100,
            max_position_bps: 10_000,
            max_positions: 1,
            min_order_rupees: Amount::ZERO,
        },
        fees: serde_json::from_str(include_str!(
            "../../../../../../fixtures/paper-costs-zero.json"
        ))
        .unwrap(),
        fill_model: FillModel {
            spread_source: "flat",
            spread,
            double_spread: spread.doubled(),
            tick_paise: 5,
            entry: "",
            strategy_exit: "",
            time_exit: "",
            protective_exit: "",
            ambiguous_bar: "",
            session_end: "",
            quote: "",
            depth: "",
            fees: "",
        },
        spread_model_version: None,
        spread_model_sessions: None,
        spread_model_caveat: None,
        sessions: SessionCounts {
            run: 250,
            ..SessionCounts::default()
        },
        normal_spread: metrics(spread, 5_000),
        double_spread: metrics(spread.doubled(), 1_000),
        runtime_ms: 1,
    }
}

#[test]
fn option_acceptance_needs_every_rule_on_both_spreads() {
    assert_eq!(
        option_backtest_accepted(&report()),
        OptionAcceptance {
            passed: true,
            reasons: Vec::new()
        }
    );
    let mut failing = report();
    failing.sessions.run = 199;
    failing.double_spread.net_pnl = Amount::from_integer(-1);
    failing.normal_spread.trades = 19;
    failing
        .double_spread
        .strategy_failures
        .insert("strategy_timeout", 2);
    failing.normal_spread.max_drawdown_bps = 3_001;
    let acceptance = option_backtest_accepted(&failing);
    assert!(!acceptance.passed);
    assert_eq!(
        acceptance.reasons,
        [
            "sessions_run_below_200: 199",
            "normal_spread_trades_below_20: 19",
            "normal_spread_max_drawdown_bps_above_3000: 3001",
            "double_spread_net_pnl_not_positive: -1",
            "double_spread_strategy_failures: 2",
        ]
    );
    // The bounds themselves pass.
    let mut edge = report();
    edge.sessions.run = 200;
    edge.normal_spread.trades = 20;
    edge.double_spread.max_drawdown_bps = 3_000;
    assert!(option_backtest_accepted(&edge).passed);
}

pub(crate) fn author() -> Author {
    Author {
        lane: "research".into(),
        model: None,
        model_revision: None,
        turn_id: None,
        session: None,
    }
}
