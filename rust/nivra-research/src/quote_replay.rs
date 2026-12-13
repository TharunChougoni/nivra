//! Convert a full stored quote report (the held-out leg for split reports).
//! Only a separately executed stress run may contribute Double evidence.
use chrono::NaiveDate;
use nivra_core::{
    finance::Amount,
    research::{Evidence, ScenarioScore},
    time::ist_date,
};
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Tape {
    dates: Vec<NaiveDate>,
}
#[derive(Deserialize)]
struct Summary {
    net_pnl: Amount,
    trades: u64,
    open_positions: usize,
    worst_drawdown: Amount,
}
#[derive(Deserialize)]
struct Trade {
    exit_at_ms: i64,
    net_pnl: Amount,
}
#[derive(Deserialize)]
struct Report {
    capital: Amount,
    tape: Tape,
    summary: Summary,
    trades: Vec<Trade>,
    strategy_failures: BTreeMap<String, u64>,
}

pub fn report_evidence(report_json: &[u8]) -> Result<Evidence, Box<dyn std::error::Error>> {
    let r: Report = serde_json::from_slice(report_json)?;
    let s = r.summary;
    let drawdown = s
        .worst_drawdown
        .checked_mul(Amount::from_integer(10_000))?
        .checked_floor_ratio(r.capital)?;
    crate::evidence::intraday(
        r.capital,
        &r.tape.dates,
        r.trades.iter().map(|t| (ist_date(t.exit_at_ms), t.net_pnl)),
        ScenarioScore {
            net_pnl: s.net_pnl,
            trades: s.trades,
            active_sessions: 0,
            max_drawdown_bps: i64::try_from(drawdown)?,
            failures: r.strategy_failures.values().sum(),
        },
        s.open_positions,
    )
}
