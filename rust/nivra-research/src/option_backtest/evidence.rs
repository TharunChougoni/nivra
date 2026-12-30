use super::*;
use nivra_core::research::{Evidence, ScenarioScore, SpreadScenario};

/// Bump the simulation revision with any change to fills, fees or sizing.
pub fn evaluator_sha256() -> String {
    sha256(format!("{ABI}\n{ACTION_ABI}\nsimulation=5\nnext-open,stop-first,gap-open,last-close,outward-tick={TICK_PAISE},spread=1x/2x,loss-latch=optional,expiry=strict-future,regime=v2,signal-limit-parity,model={}\n{}",
        nivra_core::spread::SPREAD_MODEL_VERSION,nivra_luau::luau::action::action_runner_sha256()).as_bytes())
}

pub fn report_evidence(report: &Report) -> Result<Evidence> {
    let evidence = |m: &Metrics| {
        if m.entries != m.trades || report.sessions.run != report.sessions.run_dates.len() {
            return Err("option_backtest_incomplete".into());
        }
        crate::evidence::intraday(
            report.capital,
            &report.sessions.run_dates,
            m.trade_log.iter().map(|t| (t.session, t.net_pnl)),
            ScenarioScore {
                net_pnl: m.net_pnl,
                trades: m.trades,
                active_sessions: 0,
                max_drawdown_bps: i64::try_from(m.max_drawdown_bps)?,
                failures: m.strategy_failures.values().sum(),
            },
            0,
        )
    };
    let mut normal = evidence(&report.normal_spread)?;
    let double = evidence(&report.double_spread)?;
    normal
        .scenarios
        .push((SpreadScenario::Double, double.scenarios[0].1.clone()));
    Ok(normal)
}

#[derive(Debug, Serialize)]
pub struct Block {
    pub report: Report,
    pub acceptance: OptionAcceptance,
}
#[derive(Debug, Serialize)]
pub struct MultiBlockReport {
    pub blocks: Vec<Block>,
    pub evidence: Evidence,
}

/// First block is primary, optional second is an independent historical
/// challenge. Each gets fresh cash and script state. Never pool away a
/// negative challenge by adding its P&L to the primary scenario.
pub fn run_blocks(
    db: &mut Client,
    requests: &[Request],
    preempted: &dyn Fn() -> bool,
) -> Result<MultiBlockReport> {
    if !(1..=2).contains(&requests.len()) {
        return Err("option_blocks_invalid".into());
    }
    if let [a, b] = requests
        && (a.identity()? != b.identity()?
            || a.underlying != b.underlying
            || a.settings.policy != b.settings.policy
            || a.settings.spread != b.settings.spread
            || a.settings.spread_model != b.settings.spread_model
            || a.settings.budget != b.settings.budget)
    {
        return Err("option_blocks_incompatible".into());
    }
    combine(
        requests
            .iter()
            .map(|r| run_stoppable(db, r, preempted))
            .collect::<Result<_>>()?,
    )
}
pub(super) fn combine(reports: Vec<Report>) -> Result<MultiBlockReport> {
    let mut evidence = report_evidence(&reports[0])?;
    if let Some(history) = reports.get(1) {
        let mut old = report_evidence(history)?;
        if old.daily.last().map(|d| d.0) >= evidence.daily.first().map(|d| d.0) {
            return Err("option_blocks_overlap".into());
        }
        old.daily.append(&mut evidence.daily);
        evidence.daily = old.daily;
        old.folds.append(&mut evidence.folds);
        evidence.folds = old.folds;
        evidence.trades += old.trades;
        evidence.active_sessions += old.active_sessions;
        evidence.failures += old.failures;
        evidence.max_drawdown_bps = evidence.max_drawdown_bps.max(old.max_drawdown_bps);
        evidence.scenarios.extend(
            [
                SpreadScenario::HistoricalNormal,
                SpreadScenario::HistoricalDouble,
            ]
            .into_iter()
            .zip(old.scenarios.into_iter().map(|(_, score)| score)),
        );
    }
    let blocks = reports
        .into_iter()
        .map(|report| Block {
            acceptance: option_backtest_accepted(&report),
            report,
        })
        .collect();
    Ok(MultiBlockReport { blocks, evidence })
}
