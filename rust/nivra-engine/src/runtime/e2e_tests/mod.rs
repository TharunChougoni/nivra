//! Vertical end-to-end tests for `nivra-engine`.
//!
//! Pure unit rules stay in `nivra-core` and `nivra-luau`; multi-step state
//! machine invariants stay in `.agents/skills/*/model/*.tla`. Here we verify
//! real runtime flows end-to-end across SQLite books, hardened Luau workers,
//! strategy libraries, market feeds, sleeve rotation, autoresearch, and agent
//! lanes.

use super::*;
use std::path::Path;

pub(super) mod agent_lanes;
pub(super) mod autoresearch_goal;
pub(super) mod book_and_rollover;
mod fake_pi;
pub(super) mod lane_jobs;
pub(super) mod market_feed_and_archive;
mod minute_replay;
pub(super) mod option_qualification;
mod qualification;
pub(super) mod sleeve_rotation;
pub(super) mod strategy_execution;

pub(super) fn test_costs() -> nivra_core::finance::CostStack {
    serde_json::from_str(include_str!(
        "../../../../../fixtures/test-legacy-paper-costs.json"
    ))
    .unwrap()
}

pub(super) fn test_sleeves(cash: &str, options: &str) -> nivra_core::sleeve::SleeveConfigs {
    let sizing = serde_json::json!({
        "risk_per_trade_bps": 10000,
        "max_position_bps": 10000,
        "max_positions": 20,
        "min_order_rupees": "0"
    });
    let roomy = |capital: &str| {
        serde_json::json!({
            "capital": capital, "sizing": sizing, "loss_bps": 10000, "drawdown_bps": 10000
        })
    };
    serde_json::from_value(serde_json::json!({
        "options": roomy(options),
        "cash_intraday": roomy(cash),
        "cash_swing": {"capital": "0", "sizing": sizing, "drawdown_bps": 10000}
    }))
    .unwrap()
}

pub(super) fn test_portfolio() -> nivra_core::execution::Portfolio {
    let mut p = nivra_core::execution::Portfolio::new();
    p.costs = Some(test_costs());
    p.sizing = Some(test_sleeves("5000", "0").policies());
    p
}

pub(super) fn config(dir: &Path) -> Config {
    Config {
        exit_backtest: exit_backtest::Settings::default(),
        history_download: HistoryDownloadSettings::default(),
        universe_prepare_retry_ms: default_universe_prepare_retry_ms(),
        idle_poll_interval_ms: default_idle_poll_interval_ms(),
        market_data_transport: MarketDataTransportSettings::default(),
        market_archive: None,
        storage: StorageSettings::default(),
        dashboard: DashboardSettings::default(),
        paper_costs: Some(test_costs()),
        paper_costs_by_segment: std::collections::BTreeMap::new(),
        quote_keys: QuoteKeySettings::default(),
        index_feeds: IndexFeedSettings::default(),
        nifty_options: NiftyOptionSettings::default(),
        paper_cost_transition: None,
        alert_webhook_file: None,
        alert_stale_minutes: 5,
        alert_low_disk_free_percent: 10,
        alert_low_disk_free_mb: 2048,
        account: "tharun-upstox".into(),
        session: "2026-10-16".parse().unwrap(),
        previous_session: "2026-10-15".parse().unwrap(),
        calendar_source: "NSE/CMTR/71775".into(),
        calendar_file: None,
        directory: dir.to_owned(),
        sessions_root: Some(dir.join("sessions")),
        daily_history_sessions: 21,
        execution: Default::default(),
        history_preparation_start_minute: 480,
        history_preparation_cutoff_minute: 550,
        history_preparation_enabled: false,
        history_skip_unavailable: false,
        history_preparation_max_fetch_failures: 25,
        history_preparation_max_attempts: 3,
        history_avg_daily_volume_min_sessions: 10,
        history_preparation_retry_ms: 60_000,
        history_preparation_failed_retry_ms: 60_000,
        history_preparation_check_interval_ms: 60_000,
        model_readiness_check_interval_ms: default_model_readiness_check_interval_ms(),
        planner: None,
        source: None,
        closed_book: None,
        token_file: dir.join("not-read"),
        dashboard_token_file: dir.join("not-read-dashboard"),
        dashboard_public_host: None,
        read_journal: dir.join("not-read-journal"),
        read_scope: "upstox-market-tharun-upstox".into(),
        read_journal_device: 0,
        read_journal_inode: 0,
        strategy: "model_planner_v1".into(),
        sleeves: test_sleeves("5000", "0"),
    }
}
