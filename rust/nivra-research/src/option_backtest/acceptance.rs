use super::*;
/// What an options backtest must show on both spreads before its strategy may
/// be selected.
pub const MIN_TRADES: u64 = 20;
pub const MIN_SESSIONS: usize = 200;
pub const MAX_DRAWDOWN_BPS: u64 = 3_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OptionAcceptance {
    pub passed: bool,
    /// Every failed rule, `<spread>_<rule>`; empty when it passed.
    pub reasons: Vec<String>,
}

/// The options acceptance gate: at least `MIN_SESSIONS` sessions run, and on
/// the normal and the doubled spread a positive net P&L, at least
/// `MIN_TRADES` trades, no strategy failures and a drawdown no deeper than
/// `MAX_DRAWDOWN_BPS`.
pub fn option_backtest_accepted(report: &Report) -> OptionAcceptance {
    let mut reasons = Vec::new();
    if report.sessions.run < MIN_SESSIONS {
        reasons.push(format!(
            "sessions_run_below_{MIN_SESSIONS}: {}",
            report.sessions.run
        ));
    }
    for (name, m) in [
        ("normal_spread", &report.normal_spread),
        ("double_spread", &report.double_spread),
    ] {
        reasons.extend(spread_reasons(m).into_iter().map(|r| format!("{name}_{r}")));
    }
    OptionAcceptance {
        passed: reasons.is_empty(),
        reasons,
    }
}

fn spread_reasons(m: &Metrics) -> Vec<String> {
    let mut reasons = Vec::new();
    if m.net_pnl <= nivra_core::finance::Amount::ZERO {
        reasons.push(format!("net_pnl_not_positive: {}", m.net_pnl));
    }
    if m.trades < MIN_TRADES {
        reasons.push(format!("trades_below_{MIN_TRADES}: {}", m.trades));
    }
    if !m.strategy_failures.is_empty() {
        let failures: u64 = m.strategy_failures.values().sum();
        reasons.push(format!("strategy_failures: {failures}"));
    }
    if m.max_drawdown_bps > MAX_DRAWDOWN_BPS {
        reasons.push(format!(
            "max_drawdown_bps_above_{MAX_DRAWDOWN_BPS}: {}",
            m.max_drawdown_bps
        ));
    }
    reasons
}
