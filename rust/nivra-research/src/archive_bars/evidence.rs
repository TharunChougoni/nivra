use super::*;
use nivra_core::research::{Evidence, Fold, ScenarioScore, SpreadScenario};

#[derive(Deserialize)]
struct Interval {
    #[serde(flatten)]
    fold: Fold,
    active_sessions: u32,
}
#[derive(Deserialize)]
struct Stress {
    net_pnl: Amount,
    closed_trades: u64,
    max_drawdown_bps: i64,
    active_sessions: u32,
}
#[derive(Deserialize)]
struct Measured {
    capital: Amount,
    test: Interval,
    #[serde(default)]
    folds: Vec<Interval>,
    #[serde(default)]
    adverse_slippage_folds: Vec<Stress>,
    double_spread_test: Option<Stress>,
}

/// The test summary is fold zero. Each following fold already measures
/// changes from its carried opening equity, including open holdings.
pub fn report_evidence(report_json: &[u8]) -> Result<Evidence> {
    let r: Measured = serde_json::from_slice(report_json)?;
    let intervals = std::iter::once(r.test).chain(r.folds);
    let mut active_sessions = 0;
    let folds: Vec<_> = intervals
        .map(|i| {
            active_sessions += i.active_sessions;
            i.fold
        })
        .collect();
    let daily: Vec<_> = folds
        .iter()
        .flat_map(|f| f.daily_net_pnl.iter().copied())
        .collect();
    let net_pnl = daily
        .iter()
        .try_fold(Amount::ZERO, |sum, d| sum.checked_add(d.1))?;
    let pooled = nivra_core::autoresearch::qualification::pooled(&folds)?;
    if daily.is_empty()
        || daily.windows(2).any(|w| w[0].0 >= w[1].0)
        || pooled.net_pnl != net_pnl
        || folds.iter().any(|f| f.qualification_net_pnl.is_none())
    {
        return Err("archive_bars_evidence_invalid".into());
    }
    let trades = pooled.closed_trades;
    let max_drawdown_bps = pooled.max_drawdown_bps;
    // The worker aborts the whole run on a script failure. Book refusals
    // (including unaffordable orders) are not script failures.
    let mut scenarios = vec![(
        SpreadScenario::Normal,
        ScenarioScore {
            net_pnl,
            trades,
            active_sessions,
            max_drawdown_bps,
            failures: 0,
        },
    )];
    let stress = r
        .double_spread_test
        .map_or(r.adverse_slippage_folds, |s| vec![s]);
    if !stress.is_empty() {
        scenarios.push((
            SpreadScenario::Double,
            ScenarioScore {
                net_pnl: stress
                    .iter()
                    .try_fold(Amount::ZERO, |sum, s| sum.checked_add(s.net_pnl))?,
                max_drawdown_bps: stress
                    .iter()
                    .map(|s| s.max_drawdown_bps)
                    .max()
                    .unwrap_or_default(),
                trades: stress.iter().map(|s| s.closed_trades).sum(),
                active_sessions: stress.iter().map(|s| s.active_sessions).sum(),
                failures: 0,
            },
        ));
    }
    Ok(Evidence {
        daily,
        open_positions: usize::try_from(folds.last().unwrap().open_positions)?,
        folds,
        trades,
        active_sessions,
        max_drawdown_bps,
        failures: 0,
        capital: r.capital,
        scenarios,
        param_count: None,
    })
}
