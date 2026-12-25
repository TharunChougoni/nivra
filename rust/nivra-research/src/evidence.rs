//! Session-based runs retain every observed date, even on idle days.
use chrono::NaiveDate;
use nivra_core::{
    finance::Amount,
    research::{Evidence, Fold, ScenarioScore, SpreadScenario},
};
use std::collections::BTreeMap;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub(crate) fn intraday(
    capital: Amount,
    dates: &[NaiveDate],
    trades: impl IntoIterator<Item = (NaiveDate, Amount)>,
    mut normal: ScenarioScore,
    open_positions: usize,
) -> Result<Evidence> {
    if capital <= Amount::ZERO || dates.is_empty() || dates.windows(2).any(|w| w[0] >= w[1]) {
        return Err("daily_evidence_invalid".into());
    }
    let mut days: BTreeMap<_, _> = dates.iter().map(|&d| (d, (Amount::ZERO, false))).collect();
    let mut count = 0;
    let mut net = Amount::ZERO;
    for (date, pnl) in trades {
        let day = days.get_mut(&date).ok_or("trade_session_missing")?;
        day.0 = day.0.checked_add(pnl)?;
        day.1 = true;
        net = net.checked_add(pnl)?;
        count += 1;
    }
    if count != normal.trades || net != normal.net_pnl {
        return Err("trade_evidence_mismatch".into());
    }
    normal.active_sessions = u32::try_from(days.values().filter(|d| d.1).count())?;
    let daily: Vec<_> = days
        .into_iter()
        .map(|(date, (pnl, _))| (date, pnl))
        .collect();
    let fold = Fold {
        qualification_net_pnl: Some(net),
        closed_trades: count,
        max_drawdown_bps: normal.max_drawdown_bps,
        open_positions: open_positions as u64,
        daily_net_pnl: daily.clone(),
    };
    Ok(Evidence {
        daily,
        folds: vec![fold],
        capital,
        open_positions,
        trades: count,
        active_sessions: normal.active_sessions,
        failures: normal.failures,
        max_drawdown_bps: normal.max_drawdown_bps,
        scenarios: vec![(SpreadScenario::Normal, normal)],
        param_count: None,
    })
}
