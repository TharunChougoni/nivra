use super::*;
use crate::autoresearch::qualification::{
    Comparison, DailyMoments, deflated_sharpe, moments_from_daily, paired, pooled, quantile,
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
    #[serde(default)]
    pub param_count: Option<u32>,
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
    /// Annualized closed-trade rate (252 trading sessions per year).
    pub fn trades_per_year(&self) -> Option<f64> {
        (!self.daily.is_empty()).then(|| self.trades as f64 * 252.0 / self.daily.len() as f64)
    }
    /// Longest consecutive run of zero-P&L sessions in `daily`.
    pub fn max_zero_trade_streak(&self) -> u32 {
        let mut longest = 0u32;
        let mut current = 0u32;
        for (_, pnl) in &self.daily {
            if *pnl == Amount::ZERO {
                current = current.saturating_add(1);
                longest = longest.max(current);
            } else {
                current = 0;
            }
        }
        longest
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_params: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_trades_per_year: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_zero_trade_streak: Option<u32>,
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
            max_params: None,
            min_trades_per_year: None,
            max_zero_trade_streak: None,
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
            || self.max_params.is_some_and(|n| !(1..=200).contains(&n))
            || self
                .min_trades_per_year
                .is_some_and(|r| !r.is_finite() || r <= 0.0 || r > 5000.0)
            || self
                .max_zero_trade_streak
                .is_some_and(|n| !(1..=1000).contains(&n))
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
fn reject_with(reason: &'static str, diagnostics: Value) -> GateResult {
    GateResult {
        passed: false,
        reason,
        diagnostics,
    }
}
fn clean_diagnostics(e: &Evidence, g: &Gates) -> Value {
    let scenarios: Vec<Value> = e
        .scenarios
        .iter()
        .map(|(kind, score)| {
            let mut value = serde_json::to_value(score).unwrap_or(Value::Null);
            if let Some(object) = value.as_object_mut() {
                object.insert("scenario".into(), json!(kind));
            }
            value
        })
        .collect();
    json!({
        "trades": e.trades,
        "min_trades": g.min_trades,
        "trades_per_year": e.trades_per_year(),
        "min_trades_per_year": g.min_trades_per_year,
        "max_zero_trade_streak": e.max_zero_trade_streak(),
        "max_zero_trade_streak_limit": g.max_zero_trade_streak,
        "param_count": e.param_count,
        "max_params": g.max_params,
        "active_sessions": e.active_sessions,
        "min_active_sessions": g.min_active_sessions,
        "drawdown_bps": e.max_drawdown_bps,
        "max_drawdown_bps": g.max_drawdown_bps,
        "failures": e.failures,
        "open_positions": e.open_positions,
        "require_flat": g.require_flat,
        "capital": e.capital,
        "daily_dates": e.daily.len(),
        "scenarios": scenarios,
    })
}
/// Whether a scored Explore gate reason means the candidate cleared [`clean`]
/// (contract, activity, drawdown and normal/stress cost checks). Only clean
/// trials belong in the comparable-Sharpe pool that estimates DSR dispersion.
pub fn is_clean_gate_reason(reason: &str) -> bool {
    !matches!(
        reason,
        "research_gates_invalid"
            | "evaluation_failures"
            | "open_positions"
            | "params_exceeded"
            | "insufficient_activity"
            | "activity_drought"
            | "drawdown_exceeded"
            | "daily_evidence_invalid"
            | "scenario_missing"
            | "scenario_failed"
    )
}

fn clean(e: &Evidence, g: &Gates) -> Result<(), &'static str> {
    g.validate()?;
    if e.failures > 0 {
        return Err("evaluation_failures");
    }
    if g.require_flat && e.open_positions > 0 {
        return Err("open_positions");
    }
    if let Some(max_params) = g.max_params
        && e.param_count.is_some_and(|n| n > max_params)
    {
        return Err("params_exceeded");
    }
    if e.trades < g.min_trades || e.active_sessions < g.min_active_sessions {
        return Err("insufficient_activity");
    }
    if let Some(min_rate) = g.min_trades_per_year
        && e.daily.len() >= 120
        && e.trades_per_year().is_some_and(|rate| rate < min_rate)
    {
        return Err("insufficient_activity");
    }
    if let Some(max_streak) = g.max_zero_trade_streak
        && e.max_zero_trade_streak() > max_streak
    {
        return Err("activity_drought");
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
/// The null Sharpe a trial count and dispersion imply, matching the
/// deflation [`deflated_sharpe`] applies.
fn deflated_null(dispersion: f64, trials: u32) -> Option<f64> {
    if trials < 2 || !dispersion.is_finite() || dispersion <= 0.0 {
        return None;
    }
    let trials = f64::from(trials);
    let gamma = 0.577_215_664_901_532_9;
    Some(
        dispersion
            * ((1.0 - gamma) * quantile(1.0 - 1.0 / trials)
                + gamma * quantile(1.0 - 1.0 / (trials * std::f64::consts::E))),
    )
}

/// The daily Sharpe needed for `min_dsr` given the ledger's trials,
/// dispersion and the candidate's skew, kurtosis and date count.
fn required_sharpe(
    moments: DailyMoments,
    dispersion: f64,
    trials: u32,
    min_dsr: f64,
) -> Option<f64> {
    if !(min_dsr > 0.0 && min_dsr < 1.0) || moments.dates < 2 {
        return None;
    }
    let null = deflated_null(dispersion, trials)?;
    let z = quantile(min_dsr);
    if !z.is_finite() {
        return None;
    }
    let n = (moments.dates - 1) as f64;
    let mut sharpe = null + z / n.sqrt();
    for _ in 0..64 {
        let denominator =
            1.0 - moments.skewness * sharpe + (moments.kurtosis - 1.0) * sharpe * sharpe / 4.0;
        if denominator <= 0.0 || !denominator.is_finite() {
            return None;
        }
        let next = null + z * (denominator / n).sqrt();
        if !next.is_finite() {
            return None;
        }
        if (next - sharpe).abs() <= 1e-12 * (1.0 + next.abs()) {
            return Some(next);
        }
        sharpe = next;
    }
    Some(sharpe)
}
fn comparison_diagnostics(
    e: &Evidence,
    parent: Option<&Evidence>,
    parent_candidate_id: Option<i64>,
    pair: &Comparison,
    risk_adjusted: bool,
) -> Value {
    let parent_net = parent.and_then(|p| pooled(&p.folds).ok().map(|score| score.net_pnl));
    json!({
        "parent_candidate_id": parent_candidate_id,
        "fold_deltas": pair.fold_deltas,
        "wins": pair.wins,
        "total_folds": e.folds.len(),
        "median_delta": pair.median_delta,
        "median_delta_bps": pair.median_delta_bps,
        "pooled_net": pair.pooled_net,
        "worst_date": pair.worst_date,
        "weekly_block_interval_rupees": pair.weekly_block_interval_rupees,
        "candidate_sharpe": e.sharpe(),
        "candidate_drawdown_bps": e.max_drawdown_bps,
        "candidate_net_pnl": pair.pooled_net,
        "parent_sharpe": parent.and_then(Evidence::sharpe),
        "parent_drawdown_bps": parent.map(|p| p.max_drawdown_bps),
        "parent_net_pnl": parent_net,
        "single_fold": e.folds.len() == 1,
        "pareto_risk_adjusted": risk_adjusted,
    })
}
pub fn explore_gate(
    e: &Evidence,
    parent: Option<&Evidence>,
    parent_candidate_id: Option<i64>,
    ledger: &Ledger,
    g: &Gates,
) -> GateResult {
    if let Err(reason) = clean(e, g) {
        return reject_with(reason, clean_diagnostics(e, g));
    }
    let Ok(Some(pair)) = paired(&e.folds, parent.map(|p| p.folds.as_slice()), e.capital) else {
        return reject_with(
            "paired_evidence_unavailable",
            json!({
                "parent_candidate_id": parent_candidate_id,
                "folds": e.folds.len(),
                "parent_folds": parent.map(|p| p.folds.len()),
                "candidate_sharpe": e.sharpe(),
                "candidate_drawdown_bps": e.max_drawdown_bps,
                "parent_sharpe": parent.and_then(Evidence::sharpe),
                "parent_drawdown_bps": parent.map(|p| p.max_drawdown_bps),
            }),
        );
    };
    let single_fold = e.folds.len() == 1;
    let risk_adjusted = single_fold
        && pair.pooled_net > Amount::ZERO
        && parent.is_some_and(|p| e.max_drawdown_bps <= p.max_drawdown_bps)
        && e.sharpe()
            .zip(parent.and_then(Evidence::sharpe))
            .is_some_and(|(candidate, parent)| candidate > parent);
    let improved = if single_fold {
        pair.median_delta > Amount::ZERO || risk_adjusted
    } else {
        pair.pooled_net > Amount::ZERO
            && pair.wins > e.folds.len() / 2
            && pair.median_delta > Amount::ZERO
    };
    let comparison = comparison_diagnostics(e, parent, parent_candidate_id, &pair, risk_adjusted);
    if !improved {
        return reject_with("paired_folds_not_improved", comparison);
    }
    if !ledger.effective_trials.is_finite()
        || ledger.effective_trials < 0.
        || ledger.comparable_sharpes.iter().any(|x| !x.is_finite())
    {
        return reject_with(
            "ledger_invalid",
            json!({
                "lifetime_trials": ledger.lifetime_trials,
                "effective_trials": ledger.effective_trials,
                "comparable_trials": ledger.comparable_sharpes.len(),
                "comparison": comparison,
            }),
        );
    }
    let trials = if ledger.effective_trials > 0. {
        ledger.effective_trials.ceil() as u32
    } else {
        ledger.lifetime_trials
    };
    let moments = e.moments();
    let dsr = deflated_sharpe(moments, &ledger.comparable_sharpes, trials, false);
    let probability = dsr.probability;
    let dispersion = dsr.sharpe_dispersion;
    let comparable_trials = dsr.comparable_trials;
    let threshold = moments.and_then(|moments| {
        dispersion.and_then(|dispersion| required_sharpe(moments, dispersion, trials, g.min_dsr))
    });
    let required = g.min_dsr > 0. && e.daily.len() >= g.min_dates;
    let reason = match probability {
        _ if !required => "passed",
        Some(p) if p.is_finite() && p >= g.min_dsr => "passed",
        Some(p) if p.is_finite() => "dsr_below_threshold",
        _ => "dsr_unavailable",
    };
    let mut diagnostics = json!({
        "dsr": &dsr,
        "required": required,
        "lifetime_trials": ledger.lifetime_trials,
        "wins": pair.wins,
        "min_dsr": g.min_dsr,
        "dsr_probability": probability,
        "required_sharpe": threshold,
        "raw_trials": ledger.lifetime_trials,
        "effective_trials": ledger.effective_trials,
        "comparable_trials": comparable_trials,
        "dispersion": dispersion,
    });
    if let Some(map) = diagnostics.as_object_mut() {
        if let Some(comparison_map) = comparison.as_object() {
            for (key, value) in comparison_map {
                map.insert(key.clone(), value.clone());
            }
        }
        map.insert("comparison".into(), comparison);
    }
    GateResult {
        passed: reason == "passed",
        reason,
        diagnostics,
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
        return reject_with(reason, clean_diagnostics(e, g));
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
