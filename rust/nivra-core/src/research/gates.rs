use super::*;
use crate::autoresearch::qualification::{
    DailyMoments, deflated_sharpe, moments_from_daily, paired, quantile,
};
use crate::finance::Amount;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpreadScenario {
    Normal,
    Double,
    HistoricalNormal,
    HistoricalDouble,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioScore {
    pub net_pnl: Amount,
    pub max_drawdown_bps: i64,
    pub trades: u64,
    pub active_sessions: u32,
    pub failures: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Evidence {
    pub daily: Vec<(NaiveDate, Amount)>,
    pub folds: Vec<Fold>,
    pub trades: u64,
    pub active_sessions: u32,
    pub max_drawdown_bps: i64,
    pub failures: u64,
    pub open_positions: usize,
    pub capital: Amount,
    pub scenarios: Vec<(SpreadScenario, ScenarioScore)>,
}
impl Evidence {
    fn moments(&self) -> Option<DailyMoments> {
        moments_from_daily(self.daily.iter().map(|r| r.1), self.capital)
    }
    /// The daily Sharpe ratio of the equity curve, when it is defined.
    pub fn sharpe(&self) -> Option<f64> {
        self.moments().map(|m| m.sharpe).filter(|s| s.is_finite())
    }
    /// Each listed date's P&L as a share of starting capital.
    pub fn daily_returns(&self) -> Vec<(NaiveDate, f64)> {
        let capital = self.capital.to_f64();
        self.daily
            .iter()
            .map(|(d, v)| {
                (
                    *d,
                    if capital > 0. {
                        v.to_f64() / capital
                    } else {
                        0.
                    },
                )
            })
            .collect()
    }
    /// Mean and sample standard deviation of daily net P&L, in rupees.
    pub fn daily_mean_sd(&self) -> (f64, f64) {
        let n = self.daily.len() as f64;
        if n < 2. {
            return (self.daily.first().map_or(0., |d| d.1.to_f64()), 0.);
        }
        let mean = self.daily.iter().map(|d| d.1.to_f64()).sum::<f64>() / n;
        let var = self
            .daily
            .iter()
            .map(|d| (d.1.to_f64() - mean).powi(2))
            .sum::<f64>()
            / (n - 1.);
        (mean, var.sqrt())
    }
    /// The named scenario's score.
    pub fn scenario(&self, s: SpreadScenario) -> Option<&ScenarioScore> {
        self.scenarios.iter().find(|r| r.0 == s).map(|r| &r.1)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    pub lifetime_trials: u32,
    pub effective_trials: f64,
    pub comparable_sharpes: Vec<f64>,
}
impl Ledger {
    pub fn clustered(
        lifetime_trials: u32,
        prior_effective_trials: f64,
        clusters: &[Vec<i64>],
        comparable_sharpes: Vec<f64>,
    ) -> Self {
        Self {
            lifetime_trials,
            effective_trials: prior_effective_trials + clusters.len() as f64,
            comparable_sharpes,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Gates {
    pub min_dsr: f64,
    pub min_dates: usize,
    pub max_drawdown_bps: i64,
    pub min_trades: u64,
    pub min_active_sessions: u32,
    pub validate_alpha: f64,
    pub min_validate_sharpe_ratio: f64,
    pub max_family_look_share: f64,
    pub require_flat: bool,
}
impl Default for Gates {
    fn default() -> Self {
        Self {
            min_dsr: 0.95,
            min_dates: 60,
            max_drawdown_bps: 300,
            min_trades: 10,
            min_active_sessions: 5,
            validate_alpha: 0.05,
            min_validate_sharpe_ratio: 0.5,
            max_family_look_share: 0.4,
            require_flat: true,
        }
    }
}
impl Gates {
    pub fn for_arena(arena: ArenaId) -> Self {
        Self {
            require_flat: arena != ArenaId::CashSwing,
            ..Self::default()
        }
    }
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(0.0..=1.).contains(&self.min_dsr)
            || self.min_dates < 60
            || self.min_trades == 0
            || self.min_active_sessions == 0
            || !(0..=10000).contains(&self.max_drawdown_bps)
            || !(self.validate_alpha > 0. && self.validate_alpha < 0.5)
            || !(self.max_family_look_share > 0. && self.max_family_look_share <= 1.)
            || !self.min_validate_sharpe_ratio.is_finite()
            || self.min_validate_sharpe_ratio < 0.
        {
            return Err("research_gates_invalid");
        }
        Ok(())
    }
    pub fn alpha(&self, look_budget: u32) -> Result<f64, &'static str> {
        self.validate()?;
        if look_budget == 0 {
            return Err("look_budget_zero");
        }
        Ok(self.validate_alpha / f64::from(look_budget))
    }
}
#[derive(Debug, Serialize)]
pub struct GateResult {
    pub passed: bool,
    pub reason: &'static str,
    pub diagnostics: Value,
}
fn reject(reason: &'static str) -> GateResult {
    GateResult {
        passed: false,
        reason,
        diagnostics: Value::Null,
    }
}
fn clean(e: &Evidence, g: &Gates) -> Result<(), &'static str> {
    g.validate()?;
    if e.failures > 0 {
        return Err("evaluation_failures");
    }
    if g.require_flat && e.open_positions > 0 {
        return Err("open_positions");
    }
    if e.trades < g.min_trades || e.active_sessions < g.min_active_sessions {
        return Err("insufficient_activity");
    }
    if !(0..=g.max_drawdown_bps).contains(&e.max_drawdown_bps) {
        return Err("drawdown_exceeded");
    }
    if e.capital <= Amount::ZERO
        || e.daily.is_empty()
        || e.daily.windows(2).any(|w| w[0].0 >= w[1].0)
    {
        return Err("daily_evidence_invalid");
    }
    use SpreadScenario::*;
    let has = |s| e.scenarios.iter().any(|r| r.0 == s);
    if !has(Normal) || !has(Double) || has(HistoricalNormal) != has(HistoricalDouble) {
        return Err("scenario_missing");
    }
    for (_, s) in &e.scenarios {
        if s.net_pnl <= Amount::ZERO
            || s.failures > 0
            || !(0..=g.max_drawdown_bps).contains(&s.max_drawdown_bps)
        {
            return Err("scenario_failed");
        }
    }
    Ok(())
}
pub fn explore_gate(
    e: &Evidence,
    parent: Option<&Evidence>,
    ledger: &Ledger,
    g: &Gates,
) -> GateResult {
    if let Err(reason) = clean(e, g) {
        return reject(reason);
    }
    let Ok(Some(pair)) = paired(&e.folds, parent.map(|p| p.folds.as_slice()), e.capital) else {
        return reject("paired_evidence_unavailable");
    };
    if pair.pooled_net <= Amount::ZERO
        || pair.wins <= e.folds.len() / 2
        || pair.median_delta <= Amount::ZERO
    {
        return reject("paired_folds_not_improved");
    }
    if !ledger.effective_trials.is_finite()
        || ledger.effective_trials < 0.
        || ledger.comparable_sharpes.iter().any(|x| !x.is_finite())
    {
        return reject("ledger_invalid");
    }
    let trials = if ledger.effective_trials > 0. {
        ledger.effective_trials.ceil() as u32
    } else {
        ledger.lifetime_trials
    };
    let dsr = deflated_sharpe(e.moments(), &ledger.comparable_sharpes, trials, false);
    let required = g.min_dsr > 0. && e.daily.len() >= g.min_dates;
    let reason = match dsr.probability {
        _ if !required => "passed",
        Some(p) if p.is_finite() && p >= g.min_dsr => "passed",
        Some(p) if p.is_finite() => "dsr_below_threshold",
        _ => "dsr_unavailable",
    };
    GateResult {
        passed: reason == "passed",
        reason,
        diagnostics: json!({"dsr":dsr,"required":required,"lifetime_trials":ledger.lifetime_trials,"wins":pair.wins}),
    }
}
pub fn validate_gate(
    e: &Evidence,
    explore: &Evidence,
    champion: Option<&Evidence>,
    alpha: f64,
    g: &Gates,
) -> GateResult {
    if let Err(reason) = clean(e, g) {
        return reject(reason);
    }
    if !(alpha > 0. && alpha <= g.validate_alpha) {
        return reject("validation_alpha_invalid");
    }
    let daily: Vec<_> = e.daily.iter().map(|(d, v)| (*d, v.to_f64())).collect();
    let Some(lower) = weekly_lower_bound(&daily, alpha) else {
        return reject("bootstrap_unavailable");
    };
    if lower <= 0. {
        return reject("bootstrap_not_positive");
    }
    let mut paired_lower = None;
    if let Some(c) = champion {
        if c.capital != e.capital || !c.daily.iter().map(|r| r.0).eq(e.daily.iter().map(|r| r.0)) {
            return reject("champion_dates_mismatch");
        }
        let deltas: Vec<_> = daily
            .iter()
            .zip(&c.daily)
            .map(|(&(d, v), r)| (d, v - r.1.to_f64()))
            .collect();
        paired_lower = weekly_lower_bound(&deltas, alpha);
        if !paired_lower.is_some_and(|v| v > 0.) {
            return reject("champion_not_improved");
        }
    }
    let (Some(v), Some(x)) = (e.moments(), explore.moments()) else {
        return reject("sharpe_unavailable");
    };
    let passed = v.sharpe >= g.min_validate_sharpe_ratio * x.sharpe;
    GateResult {
        passed,
        reason: if passed { "passed" } else { "sharpe_decay" },
        diagnostics: json!({"lower":lower,"paired_lower":paired_lower,"alpha":alpha,"validate_sharpe":v.sharpe,"explore_sharpe":x.sharpe}),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForwardSessionRow {
    pub session: NaiveDate,
    pub protocol_sha256: String,
    pub net_pnl: Amount,
    pub max_drawdown_bps: i64,
    pub trades: u64,
    pub failures: u64,
    pub refusals: u64,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Expectation {
    pub daily_mean: f64,
    pub daily_sd: f64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForwardPolicy {
    pub min_sessions: usize,
    pub min_check_sessions: usize,
    pub min_trades: u64,
    pub max_drawdown_bps: i64,
    pub reject_alpha: f64,
}
impl Default for ForwardPolicy {
    fn default() -> Self {
        Self {
            min_sessions: 20,
            min_check_sessions: 5,
            min_trades: 10,
            max_drawdown_bps: 300,
            reject_alpha: 0.05,
        }
    }
}
impl ForwardPolicy {
    pub fn for_arena(arena: ArenaId) -> Self {
        Self {
            min_sessions: if arena.slot().is_some() { 30 } else { 20 },
            ..Self::default()
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum ForwardVerdict {
    Continue,
    Graduate,
    Reject(&'static str),
}

/// Conservative Pocock spending. Bound each look by its increment of the
/// cumulative log spending curve, without assuming independent daily looks.
pub fn z_pocock(n: usize, horizon: usize, alpha: f64) -> f64 {
    if n == 0 || n > horizon || !(alpha > 0. && alpha < 0.5) {
        return f64::INFINITY;
    }
    let spend = |i: usize| alpha * ((std::f64::consts::E - 1.) * i as f64 / horizon as f64).ln_1p();
    quantile(1. - (spend(n) - spend(n.saturating_sub(1))))
}
pub fn forward_test(
    rows: &[ForwardSessionRow],
    expected: Expectation,
    p: &ForwardPolicy,
) -> ForwardVerdict {
    use ForwardVerdict::*;
    if rows.iter().any(|r| r.failures > 0 || r.refusals > 0) {
        return Reject("forward_failures");
    }
    if rows
        .iter()
        .any(|r| !(0..=p.max_drawdown_bps).contains(&r.max_drawdown_bps))
    {
        return Reject("forward_drawdown_exceeded");
    }
    if p.min_check_sessions == 0
        || p.min_check_sessions > p.min_sessions
        || !(p.reject_alpha > 0. && p.reject_alpha < 0.5)
        || !expected.daily_mean.is_finite()
        || !expected.daily_sd.is_finite()
        || expected.daily_sd < 0.
        || rows
            .windows(2)
            .any(|w| w[0].session >= w[1].session || w[0].protocol_sha256 != w[1].protocol_sha256)
    {
        return Reject("forward_protocol_invalid");
    }
    let mut sum = 0.;
    let mut trades = 0u64;
    for (i, r) in rows.iter().enumerate() {
        sum += r.net_pnl.to_f64();
        trades = trades.saturating_add(r.trades);
        let n = i + 1;
        // The spending curve reaches the full alpha at the horizon.
        // The failure and risk guards above still cover all later sessions.
        if (p.min_check_sessions..=p.min_sessions).contains(&n) {
            let se = expected.daily_sd / (n as f64).sqrt();
            if sum / (n as f64)
                < expected.daily_mean - z_pocock(n, p.min_sessions, p.reject_alpha) * se
            {
                return Reject("overfit_suspected");
            }
        }
    }
    if rows.len() >= p.min_sessions && trades >= p.min_trades {
        Graduate
    } else {
        Continue
    }
}
pub fn statistically_confirmed(rows: &[ForwardSessionRow]) -> bool {
    let n = rows.len() as f64;
    if n < 60. {
        return false;
    }
    let mean = rows.iter().map(|r| r.net_pnl.to_f64()).sum::<f64>() / n;
    let variance = rows
        .iter()
        .map(|r| (r.net_pnl.to_f64() - mean).powi(2))
        .sum::<f64>()
        / (n - 1.);
    mean - quantile(0.8) * (variance / n).sqrt() > 0.
}
