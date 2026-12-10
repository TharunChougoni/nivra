//! Frozen per-sleeve selection policy and walk-forward comparator.
//!
//! Roadmap milestone 4. One deterministic policy governs when a challenger may
//! replace a sleeve's incumbent: at a fixed session boundary, or intraday once
//! the incumbent ran and lost this session:
//! - Filters first: compatible mandate, current hashes, fresh coverage,
//!   complete comparable windows, risk capacity, and conclusive shadow status.
//! - Paired comparison on common dates: minimum common dates, minimum
//!   observations (blocking zero-observation versions), zero strategy
//!   failures, drawdown, worst session, turnover, stressed costs, predeclared
//!   improvement margin + switch cost, and post-switch cooldown.
//! - Tie retains the incumbent. No eligible incumbent stands down to cash
//!   while existing lots keep their exit protection.
use crate::book::SleeveId;
use crate::finance::Amount;
use crate::market::PaperMandate;
use chrono::{Datelike, NaiveDate};
use serde::{Deserialize, Serialize};

const BPS_DENOM: i64 = 10_000;

/// The mandate each sleeve authorizes for new risk.
pub fn sleeve_mandate(sleeve: SleeveId) -> PaperMandate {
    match sleeve {
        SleeveId::CashIntraday | SleeveId::CashSwing => PaperMandate::CashEquity,
        SleeveId::Options => PaperMandate::NiftyOptionLong,
    }
}

/// Frozen numerical thresholds for sleeve strategy selection.
///
/// Fitted on discovery data and frozen before walk-forward comparison. Every
/// selection record binds the policy digest so choices are reproducible after
/// a restart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectionPolicy {
    pub version: u32,
    /// Minimum common sessions required before replacing an incumbent. A
    /// market-archive host compares on the live session alone, so one is the
    /// floor; the margin, switch cost and cooldown stop a noisy one-day winner.
    pub min_common_dates: u32,
    /// Minimum comparable observations (calls with fresh quotes) required.
    pub min_observations: u64,
    /// Required after-cost edge over incumbent, in bps of sleeve capital.
    pub min_improvement_bps: u32,
    /// Predeclared switching cost charged against the challenger's edge, in bps.
    pub switch_cost_bps: u32,
    /// Fee multiplier for stressed-cost check, in bps (15_000 = 1.5x fees).
    pub stressed_cost_multiplier_bps: u32,
    /// Maximum acceptable challenger drawdown, in bps of sleeve capital.
    pub max_drawdown_bps: u32,
    /// Maximum acceptable single-session loss, in bps of sleeve capital.
    pub max_worst_session_loss_bps: u32,
    /// Maximum acceptable turnover as a multiple of sleeve capital.
    pub max_turnover_multiple: u32,
    /// Minimum sessions after a switch before another switch is permitted.
    pub cooldown_sessions: u32,
}

impl SelectionPolicy {
    /// The frozen v2 selection policy.
    pub fn frozen() -> Self {
        Self {
            version: 2,
            min_common_dates: 1,
            min_observations: 5,
            min_improvement_bps: 25,
            switch_cost_bps: 10,
            stressed_cost_multiplier_bps: 15_000,
            max_drawdown_bps: 500,
            max_worst_session_loss_bps: 250,
            max_turnover_multiple: 20,
            cooldown_sessions: 2,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version == 0
            || self.min_common_dates == 0
            || self.min_observations == 0
            || self.stressed_cost_multiplier_bps < BPS_DENOM as u32
            || self.max_drawdown_bps == 0
            || self.max_drawdown_bps > BPS_DENOM as u32
            || self.max_worst_session_loss_bps == 0
            || self.max_worst_session_loss_bps > BPS_DENOM as u32
            || self.max_turnover_multiple == 0
        {
            return Err("selection_policy_invalid");
        }
        Ok(())
    }

    /// Canonical SHA-256 hex digest of this frozen policy.
    pub fn sha256(&self) -> String {
        let bytes = serde_json::to_vec(self).unwrap_or_default();
        crate::hash::sha256_hex(&bytes)
    }

    /// Basis points of `capital`, in exact decimal arithmetic.
    pub fn bps_of(capital: Amount, bps: u32) -> Result<Amount, &'static str> {
        capital
            .checked_mul(Amount::from_integer(i64::from(bps)))
            .and_then(|v| v.checked_div(Amount::from_integer(BPS_DENOM)))
            .map_err(|_| "selection_arithmetic_overflow")
    }

    /// Stressed after-cost net P&L under `stressed_cost_multiplier_bps`.
    pub fn stressed_net(&self, net_pnl: Amount, fees: Amount) -> Result<Amount, &'static str> {
        let extra_bps = self
            .stressed_cost_multiplier_bps
            .saturating_sub(BPS_DENOM as u32);
        let extra_fee = fees
            .checked_mul(Amount::from_integer(i64::from(extra_bps)))
            .and_then(|v| v.checked_div(Amount::from_integer(BPS_DENOM)))
            .map_err(|_| "selection_arithmetic_overflow")?;
        net_pnl
            .checked_sub(extra_fee)
            .map_err(|_| "selection_arithmetic_overflow")
    }

    /// Evaluate whether `challenger` may replace `incumbent` under this policy.
    ///
    /// Returns `Ok(())` when every filter, risk bound, margin, switch-cost,
    /// stressed-cost and cooldown check passes, or a snake_case refusal code.
    pub fn evaluate_switch(
        &self,
        filter: &PolicyFilterInput,
        incumbent: &LegMetrics,
        challenger: &LegMetrics,
    ) -> Result<(), &'static str> {
        self.validate()?;
        if !filter.session_boundary && !filter.incumbent_losing {
            return Err("selection_not_at_session_boundary");
        }
        if filter.challenger_mandate != Some(sleeve_mandate(filter.sleeve)) {
            return Err("selection_mandate_incompatible");
        }
        if !filter.current_hashes {
            return Err("selection_hashes_not_current");
        }
        if !filter.fresh_coverage {
            return Err("selection_coverage_stale");
        }
        if !filter.risk_capacity_ok {
            return Err("selection_risk_capacity_unavailable");
        }
        if let Some(prev) = filter.last_switch_session
            && trading_sessions_between(prev, filter.session) < self.cooldown_sessions
        {
            return Err("selection_cooldown_active");
        }
        if challenger.shadow_inconclusive {
            return Err("selection_shadow_inconclusive");
        }
        if challenger.observations == 0 {
            return Err("selection_zero_observations");
        }
        if challenger.observations < self.min_observations {
            return Err("selection_insufficient_observations");
        }
        if challenger.strategy_failures > 0 || incumbent.strategy_failures > 0 {
            return Err("selection_strategy_failures");
        }
        if challenger.common_dates < self.min_common_dates
            || incumbent.common_dates < self.min_common_dates
        {
            return Err("selection_insufficient_dates");
        }
        if filter.capital <= Amount::ZERO {
            return Err("selection_risk_capacity_unavailable");
        }
        let max_dd = Self::bps_of(filter.capital, self.max_drawdown_bps)?;
        if challenger.worst_drawdown > max_dd {
            return Err("selection_drawdown_exceeded");
        }
        let max_session_loss = Self::bps_of(filter.capital, self.max_worst_session_loss_bps)?;
        let neg_max_session_loss = Amount::ZERO
            .checked_sub(max_session_loss)
            .map_err(|_| "selection_arithmetic_overflow")?;
        if challenger
            .worst_session_pnl
            .is_some_and(|pnl| pnl < neg_max_session_loss)
        {
            return Err("selection_worst_session_exceeded");
        }
        let max_turnover = filter
            .capital
            .checked_mul(Amount::from_integer(i64::from(self.max_turnover_multiple)))
            .map_err(|_| "selection_arithmetic_overflow")?;
        if challenger.turnover > max_turnover {
            return Err("selection_turnover_exceeded");
        }
        let edge = challenger
            .net_pnl
            .checked_sub(incumbent.net_pnl)
            .map_err(|_| "selection_arithmetic_overflow")?;
        if edge <= Amount::ZERO {
            return Err("selection_no_improvement");
        }
        let required_edge = Self::bps_of(
            filter.capital,
            self.min_improvement_bps
                .saturating_add(self.switch_cost_bps),
        )?;
        if edge < required_edge {
            return Err("selection_below_margin_and_switch_cost");
        }
        let incumbent_stressed = self.stressed_net(incumbent.net_pnl, incumbent.fees)?;
        let challenger_stressed = self.stressed_net(challenger.net_pnl, challenger.fees)?;
        // When the incumbent is already losing intraday, a challenger that
        // strictly beats it even under stressed fees may replace it without
        // needing positive absolute net on a red session.
        if challenger_stressed <= incumbent_stressed
            || (!filter.incumbent_losing && challenger_stressed <= Amount::ZERO)
        {
            return Err("selection_failed_stressed_costs");
        }
        Ok(())
    }
}

/// The visible reason an options sleeve left an accepted version that lost.
pub const OPTIONS_LOSING_FALLBACK: &str = "options_losing_fallback";
/// The visible reason an options sleeve left a fallback for an accepted version.
pub const OPTIONS_ACCEPTED_OVER_FALLBACK: &str = "selection_accepted_over_fallback";

/// What the options sleeve's host rotation reads at one scan. Options have no
/// comparison replays, so no switch here claims a proven winner: an accepted
/// version that lost leaves for the first configured fallback, which only
/// lowers risk and may happen intraday, and a fallback yields to the newest
/// accepted version, which passed acceptance and holdout, only at a session
/// boundary and outside the cooldown.
#[derive(Clone, Debug)]
pub struct OptionsRotation<'a> {
    pub session: NaiveDate,
    /// What runs now, by run id.
    pub running: Option<&'a str>,
    /// `running` is an accepted version, not a configured fallback.
    pub running_accepted: bool,
    /// `running` ran and lost this session.
    pub running_lost: bool,
    /// Accepted options versions that can run now, newest first.
    pub accepted: &'a [String],
    /// Configured options fallbacks, best first, as run ids.
    pub fallbacks: &'a [String],
    pub session_boundary: bool,
    pub risk_capacity_ok: bool,
    pub last_switch_session: Option<NaiveDate>,
}

/// The options sleeve's host decision: `Ok((target, reason))` switches,
/// `Err(reason)` keeps what runs.
pub type OptionsSwitch = Result<(String, &'static str), &'static str>;

impl SelectionPolicy {
    /// The options sleeve's host rotation. See [`OptionsRotation`].
    pub fn options_rotation(&self, input: &OptionsRotation<'_>) -> OptionsSwitch {
        let Some(running) = input.running else {
            return Err("selection_no_incumbent");
        };
        if input.running_accepted {
            if !input.running_lost {
                return Err("selection_incumbent_retained");
            }
            return input
                .fallbacks
                .first()
                .filter(|fallback| fallback.as_str() != running)
                .map(|fallback| (fallback.clone(), OPTIONS_LOSING_FALLBACK))
                .ok_or("selection_no_fallback");
        }
        let Some(target) = input.accepted.first() else {
            return Err("selection_incumbent_retained");
        };
        if !input.session_boundary {
            return Err("selection_not_at_session_boundary");
        }
        if !input.risk_capacity_ok {
            return Err("selection_risk_capacity_unavailable");
        }
        if input.last_switch_session.is_some_and(|prev| {
            trading_sessions_between(prev, input.session) < self.cooldown_sessions
        }) {
            return Err("selection_cooldown_active");
        }
        Ok((target.clone(), OPTIONS_ACCEPTED_OVER_FALLBACK))
    }
}

/// Count weekday trading sessions elapsed strictly after `prev` up to and
/// including `session`, so a weekend does not expire a multi-session cooldown.
fn trading_sessions_between(prev: NaiveDate, session: NaiveDate) -> u32 {
    if session <= prev {
        return 0;
    }
    let mut count = 0_u32;
    let mut cursor = prev;
    while let Some(next) = cursor.succ_opt() {
        if next > session {
            break;
        }
        if next.weekday().number_from_monday() <= 5 {
            count = count.saturating_add(1);
        }
        cursor = next;
    }
    count
}

/// Filter inputs frozen at the decision cutoff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyFilterInput {
    pub sleeve: SleeveId,
    pub challenger_mandate: Option<PaperMandate>,
    pub current_hashes: bool,
    pub fresh_coverage: bool,
    pub risk_capacity_ok: bool,
    pub session: NaiveDate,
    pub session_boundary: bool,
    /// The incumbent ran and lost this session: a comparison that proves a
    /// better challenger may switch the sleeve before the boundary.
    pub incumbent_losing: bool,
    pub last_switch_session: Option<NaiveDate>,
    pub capital: Amount,
}

/// Paired leg metrics extracted from a complete comparison window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegMetrics {
    pub run_id: String,
    pub common_dates: u32,
    pub observations: u64,
    pub net_pnl: Amount,
    pub worst_drawdown: Amount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worst_session_pnl: Option<Amount>,
    pub fees: Amount,
    pub turnover: Amount,
    #[serde(default)]
    pub shadow_inconclusive: bool,
    /// Calls the strategy failed on the compared tape.
    #[serde(default)]
    pub strategy_failures: u64,
}

/// One session's point-in-time evidence for the walk-forward comparison.
#[derive(Clone, Debug)]
pub struct WalkForwardSession {
    pub session: NaiveDate,
    pub cutoff_ms: i64,
    pub evidence_cutoff_ms: i64,
    pub incumbent_eligible: bool,
    pub risk_capacity_ok: bool,
    pub challenger_mandate: Option<PaperMandate>,
    pub current_hashes: bool,
    pub fresh_coverage: bool,
    /// Combined cash + derivative exposure observed on this session.
    pub combined_exposure: Amount,
    /// Paired metrics available at `evidence_cutoff_ms` for incumbent & challenger.
    pub incumbent_metrics: LegMetrics,
    pub challenger_metrics: LegMetrics,
    /// Realized next-session P&L for each strategy ID (strictly out-of-sample).
    pub realized_incumbent_pnl: Amount,
    pub realized_challenger_pnl: Amount,
}

/// One reproducible decision entry from the walk-forward journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkForwardEntry {
    pub session: NaiveDate,
    pub cutoff_ms: i64,
    pub active_before: Option<String>,
    pub active_after: Option<String>,
    pub switched: bool,
    pub reason: String,
    pub policy_sha256: String,
}

/// Summary metrics for one walk-forward arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArmSummary {
    pub net_pnl: Amount,
    pub switch_cost_paid: Amount,
    pub switches: u32,
    pub worst_drawdown: Amount,
    pub idle_sessions: u32,
    pub rejected_candidates: u32,
    pub max_combined_exposure: Amount,
}

/// Four-arm walk-forward comparison: frozen selector vs legacy rotation vs
/// fixed incumbent vs cash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkForwardReport {
    pub policy_sha256: String,
    pub frozen_selector: ArmSummary,
    pub legacy_rotation: ArmSummary,
    pub fixed_incumbent: ArmSummary,
    pub cash: ArmSummary,
    pub journal: Vec<WalkForwardEntry>,
}

/// Run the four-arm walk-forward comparison under a frozen `SelectionPolicy`.
///
/// On each session, only evidence with `evidence_cutoff_ms <= cutoff_ms` is
/// exposed. Switch costs are deducted whenever an arm changes its active
/// strategy.
pub fn walk_forward_compare(
    policy: &SelectionPolicy,
    sleeve: SleeveId,
    capital: Amount,
    initial_incumbent: &str,
    sessions: &[WalkForwardSession],
) -> Result<WalkForwardReport, &'static str> {
    policy.validate()?;
    let policy_sha256 = policy.sha256();
    let switch_cost = SelectionPolicy::bps_of(capital, policy.switch_cost_bps)?;

    let mut frozen_active: Option<String> = Some(initial_incumbent.to_owned());
    let mut frozen_last_switch: Option<NaiveDate> = None;
    let mut frozen_arm = ArmAcc::new();

    let mut legacy_active: Option<String> = Some(initial_incumbent.to_owned());
    let mut legacy_arm = ArmAcc::new();

    let mut fixed_arm = ArmAcc::new();
    let mut cash_arm = ArmAcc::new();

    let mut journal = Vec::with_capacity(sessions.len());

    for day in sessions {
        let evidence_available = day.evidence_cutoff_ms <= day.cutoff_ms;

        // 1. Frozen selector arm.
        let before = frozen_active.clone();
        let mut switched = false;
        let reason: String;
        if !day.incumbent_eligible && frozen_active.as_deref() == Some(initial_incumbent) {
            frozen_active = None;
            reason = "selection_incumbent_ineligible".into();
        } else if !evidence_available {
            frozen_arm.rejected_candidates += 1;
            reason = "selection_evidence_after_cutoff".into();
        } else if frozen_active.as_deref() == Some(day.incumbent_metrics.run_id.as_str()) {
            let filter = PolicyFilterInput {
                sleeve,
                challenger_mandate: day.challenger_mandate,
                current_hashes: day.current_hashes,
                fresh_coverage: day.fresh_coverage,
                risk_capacity_ok: day.risk_capacity_ok,
                session: day.session,
                session_boundary: true,
                incumbent_losing: false,
                last_switch_session: frozen_last_switch,
                capital,
            };
            match policy.evaluate_switch(&filter, &day.incumbent_metrics, &day.challenger_metrics) {
                Ok(()) => {
                    frozen_active = Some(day.challenger_metrics.run_id.clone());
                    frozen_last_switch = Some(day.session);
                    switched = true;
                    frozen_arm.record_switch(switch_cost)?;
                    reason = "selection_challenger_ahead".into();
                }
                Err(code) => {
                    frozen_arm.rejected_candidates += 1;
                    reason = code.into();
                }
            }
        } else {
            reason = "selection_incumbent_retained".into();
        }

        let frozen_day_pnl = match frozen_active.as_deref() {
            None => {
                frozen_arm.idle_sessions += 1;
                Amount::ZERO
            }
            Some(id) if id == day.challenger_metrics.run_id => day.realized_challenger_pnl,
            Some(_) => day.realized_incumbent_pnl,
        };
        frozen_arm.record_day(
            frozen_day_pnl,
            if frozen_active.is_some() {
                day.combined_exposure
            } else {
                Amount::ZERO
            },
        )?;
        journal.push(WalkForwardEntry {
            session: day.session,
            cutoff_ms: day.cutoff_ms,
            active_before: before,
            active_after: frozen_active.clone(),
            switched,
            reason,
            policy_sha256: policy_sha256.clone(),
        });

        // 2. Legacy rotation arm: switches whenever challenger net > incumbent
        //    net on available evidence without margin, switch-cost, or cooldown.
        if evidence_available
            && day.challenger_metrics.net_pnl > day.incumbent_metrics.net_pnl
            && legacy_active.as_deref() != Some(day.challenger_metrics.run_id.as_str())
        {
            legacy_active = Some(day.challenger_metrics.run_id.clone());
            legacy_arm.record_switch(switch_cost)?;
        } else if evidence_available
            && day.incumbent_metrics.net_pnl > day.challenger_metrics.net_pnl
            && legacy_active.as_deref() != Some(day.incumbent_metrics.run_id.as_str())
        {
            legacy_active = Some(day.incumbent_metrics.run_id.clone());
            legacy_arm.record_switch(switch_cost)?;
        }
        let legacy_day_pnl = match legacy_active.as_deref() {
            Some(id) if id == day.challenger_metrics.run_id => day.realized_challenger_pnl,
            _ => day.realized_incumbent_pnl,
        };
        legacy_arm.record_day(legacy_day_pnl, day.combined_exposure)?;

        // 3. Fixed incumbent arm.
        fixed_arm.record_day(day.realized_incumbent_pnl, day.combined_exposure)?;

        // 4. Cash arm.
        cash_arm.idle_sessions += 1;
        cash_arm.record_day(Amount::ZERO, Amount::ZERO)?;
    }

    Ok(WalkForwardReport {
        policy_sha256,
        frozen_selector: frozen_arm.finish(),
        legacy_rotation: legacy_arm.finish(),
        fixed_incumbent: fixed_arm.finish(),
        cash: cash_arm.finish(),
        journal,
    })
}

struct ArmAcc {
    net_pnl: Amount,
    peak_pnl: Amount,
    worst_drawdown: Amount,
    switch_cost_paid: Amount,
    switches: u32,
    idle_sessions: u32,
    rejected_candidates: u32,
    max_combined_exposure: Amount,
}

impl ArmAcc {
    fn new() -> Self {
        Self {
            net_pnl: Amount::ZERO,
            peak_pnl: Amount::ZERO,
            worst_drawdown: Amount::ZERO,
            switch_cost_paid: Amount::ZERO,
            switches: 0,
            idle_sessions: 0,
            rejected_candidates: 0,
            max_combined_exposure: Amount::ZERO,
        }
    }

    fn record_switch(&mut self, cost: Amount) -> Result<(), &'static str> {
        self.switches += 1;
        self.switch_cost_paid = self
            .switch_cost_paid
            .checked_add(cost)
            .map_err(|_| "selection_arithmetic_overflow")?;
        self.net_pnl = self
            .net_pnl
            .checked_sub(cost)
            .map_err(|_| "selection_arithmetic_overflow")?;
        Ok(())
    }

    fn record_day(&mut self, pnl: Amount, exposure: Amount) -> Result<(), &'static str> {
        self.net_pnl = self
            .net_pnl
            .checked_add(pnl)
            .map_err(|_| "selection_arithmetic_overflow")?;
        if self.net_pnl > self.peak_pnl {
            self.peak_pnl = self.net_pnl;
        }
        let dd = self
            .peak_pnl
            .checked_sub(self.net_pnl)
            .map_err(|_| "selection_arithmetic_overflow")?;
        if dd > self.worst_drawdown {
            self.worst_drawdown = dd;
        }
        if exposure > self.max_combined_exposure {
            self.max_combined_exposure = exposure;
        }
        Ok(())
    }

    fn finish(self) -> ArmSummary {
        ArmSummary {
            net_pnl: self.net_pnl,
            switch_cost_paid: self.switch_cost_paid,
            switches: self.switches,
            worst_drawdown: self.worst_drawdown,
            idle_sessions: self.idle_sessions,
            rejected_candidates: self.rejected_candidates,
            max_combined_exposure: self.max_combined_exposure,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn filter() -> PolicyFilterInput {
        PolicyFilterInput {
            sleeve: SleeveId::CashIntraday,
            challenger_mandate: Some(PaperMandate::CashEquity),
            current_hashes: true,
            fresh_coverage: true,
            risk_capacity_ok: true,
            session: day("2026-12-05"),
            session_boundary: true,
            incumbent_losing: false,
            last_switch_session: None,
            capital: Amount::from_integer(100_000),
        }
    }

    fn metrics(id: &str, net: i64, fees: i64) -> LegMetrics {
        LegMetrics {
            run_id: id.into(),
            common_dates: 3,
            observations: 12,
            net_pnl: Amount::from_integer(net),
            worst_drawdown: Amount::from_integer(500),
            worst_session_pnl: Some(Amount::from_integer(-200)),
            fees: Amount::from_integer(fees),
            turnover: Amount::from_integer(200_000),
            shadow_inconclusive: false,
            strategy_failures: 0,
        }
    }

    #[test]
    fn frozen_policy_enforces_filters_margin_switch_cost_cooldown_and_intraday_only_on_loss() {
        let policy = SelectionPolicy::frozen();
        assert_eq!(policy.validate(), Ok(()));
        assert_eq!(policy.sha256().len(), 64);

        let inc = metrics("fallback:inc", 100, 20);
        // Edge = 600 - 100 = 500 >= (25 + 10) bps of 100_000 = 350.
        let ch = metrics("accepted:ch", 600, 30);
        assert_eq!(policy.evaluate_switch(&filter(), &inc, &ch), Ok(()));

        // Intra-session is refused while the incumbent holds up, and allowed
        // once it ran and lost this session, on one live session's tape.
        let mut f = filter();
        f.session_boundary = false;
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_not_at_session_boundary")
        );
        f.incumbent_losing = true;
        let one_day = |m: &LegMetrics| LegMetrics {
            common_dates: 1,
            ..m.clone()
        };
        assert_eq!(
            policy.evaluate_switch(&f, &one_day(&inc), &one_day(&ch)),
            Ok(())
        );
        // A leg that failed calls on the compared tape proves nothing.
        let failed = LegMetrics {
            strategy_failures: 1,
            ..ch.clone()
        };
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &failed),
            Err("selection_strategy_failures")
        );
        // Cooldown still holds an intraday switch.
        f.last_switch_session = Some(day("2026-12-04"));
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_cooldown_active")
        );

        // Incompatible mandate is refused.
        let mut f = filter();
        f.challenger_mandate = Some(PaperMandate::NiftyOptionLong);
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_mandate_incompatible")
        );

        // Edited hash, stale coverage, missing risk capacity, cooldown.
        let mut f = filter();
        f.current_hashes = false;
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_hashes_not_current")
        );
        let mut f = filter();
        f.fresh_coverage = false;
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_coverage_stale")
        );
        let mut f = filter();
        f.risk_capacity_ok = false;
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_risk_capacity_unavailable")
        );
        let mut f = filter();
        f.last_switch_session = Some(day("2026-12-04"));
        assert_eq!(
            policy.evaluate_switch(&f, &inc, &ch),
            Err("selection_cooldown_active")
        );

        // Zero observations, inconclusive shadow.
        let mut zero_obs = ch.clone();
        zero_obs.observations = 0;
        assert_eq!(
            policy.evaluate_switch(&filter(), &inc, &zero_obs),
            Err("selection_zero_observations")
        );
        let mut inc_shadow = ch.clone();
        inc_shadow.shadow_inconclusive = true;
        assert_eq!(
            policy.evaluate_switch(&filter(), &inc, &inc_shadow),
            Err("selection_shadow_inconclusive")
        );

        // Tie retains incumbent; small edge below margin + switch cost is refused.
        let tie = metrics("accepted:tie", 100, 20);
        assert_eq!(
            policy.evaluate_switch(&filter(), &inc, &tie),
            Err("selection_no_improvement")
        );
        let small = metrics("accepted:small", 350, 20);
        assert_eq!(
            policy.evaluate_switch(&filter(), &inc, &small),
            Err("selection_below_margin_and_switch_cost")
        );

        // High-fee challenger fails stressed costs even when raw net clears margin.
        let high_fee = metrics("accepted:fees", 500, 1_200);
        assert_eq!(
            policy.evaluate_switch(&filter(), &inc, &high_fee),
            Err("selection_failed_stressed_costs")
        );

        // When an incumbent is losing intraday on a red tape, a strictly less-bad
        // challenger that clears margin + switch cost and beats the incumbent
        // under stressed costs is allowed even if its absolute stressed net is <= 0.
        let mut losing_f = filter();
        losing_f.session_boundary = false;
        losing_f.incumbent_losing = true;
        losing_f.capital = Amount::from_integer(10_000);
        let bleeding = LegMetrics {
            common_dates: 1,
            worst_drawdown: Amount::from_integer(120),
            worst_session_pnl: Some(Amount::from_integer(-120)),
            turnover: Amount::from_integer(20_000),
            ..metrics("fallback:bollinger_reversion", -120, 20)
        };
        let less_bad = LegMetrics {
            common_dates: 1,
            worst_drawdown: Amount::from_integer(75),
            worst_session_pnl: Some(Amount::from_integer(-40)),
            turnover: Amount::from_integer(17_000),
            ..metrics("fallback:vwap_trend", -40, 16)
        };
        assert_eq!(
            policy.evaluate_switch(&losing_f, &bleeding, &less_bad),
            Ok(())
        );
        // At a non-losing session boundary, a negative stressed challenger is still refused.
        let mut boundary_f = losing_f.clone();
        boundary_f.session_boundary = true;
        boundary_f.incumbent_losing = false;
        assert_eq!(
            policy.evaluate_switch(&boundary_f, &bleeding, &less_bad),
            Err("selection_failed_stressed_costs")
        );

        // Options: a losing accepted version leaves for the first fallback
        // intraday; a fallback yields to the newest accepted version only at
        // a boundary, with risk capacity and outside the cooldown.
        let accepted = vec!["a".repeat(64), "b".repeat(64)];
        let fallbacks = vec!["fallback:nifty_option_orb_vwap".to_owned()];
        let options = OptionsRotation {
            session: day("2026-12-07"),
            running: Some(&accepted[0]),
            running_accepted: true,
            running_lost: true,
            accepted: &accepted,
            fallbacks: &fallbacks,
            session_boundary: false,
            risk_capacity_ok: true,
            last_switch_session: None,
        };
        assert_eq!(
            policy.options_rotation(&options),
            Ok((fallbacks[0].clone(), OPTIONS_LOSING_FALLBACK))
        );
        let holding = OptionsRotation {
            running_lost: false,
            ..options.clone()
        };
        assert_eq!(
            policy.options_rotation(&holding),
            Err("selection_incumbent_retained")
        );
        let no_fallback = OptionsRotation {
            fallbacks: &[],
            ..options.clone()
        };
        assert_eq!(
            policy.options_rotation(&no_fallback),
            Err("selection_no_fallback")
        );
        let on_fallback = OptionsRotation {
            running: Some(&fallbacks[0]),
            running_accepted: false,
            ..options.clone()
        };
        assert_eq!(
            policy.options_rotation(&on_fallback),
            Err("selection_not_at_session_boundary")
        );
        let at_boundary = OptionsRotation {
            session_boundary: true,
            ..on_fallback.clone()
        };
        assert_eq!(
            policy.options_rotation(&at_boundary),
            Ok((accepted[0].clone(), OPTIONS_ACCEPTED_OVER_FALLBACK))
        );
        // Friday's losing switch to the fallback holds it through Monday.
        let cooling = OptionsRotation {
            last_switch_session: Some(day("2026-12-04")),
            ..at_boundary.clone()
        };
        assert_eq!(
            policy.options_rotation(&cooling),
            Err("selection_cooldown_active")
        );
        let cooled = OptionsRotation {
            session: day("2026-12-08"),
            ..cooling.clone()
        };
        assert!(policy.options_rotation(&cooled).is_ok());
        let halted = OptionsRotation {
            risk_capacity_ok: false,
            ..at_boundary.clone()
        };
        assert_eq!(
            policy.options_rotation(&halted),
            Err("selection_risk_capacity_unavailable")
        );
        let nothing_accepted = OptionsRotation {
            accepted: &[],
            ..at_boundary
        };
        assert_eq!(
            policy.options_rotation(&nothing_accepted),
            Err("selection_incumbent_retained")
        );
    }

    #[test]
    fn walk_forward_comparison_reproduces_journal_and_beats_noisy_rotation() {
        let policy = SelectionPolicy::frozen();
        let capital = Amount::from_integer(100_000);
        // Day 1: 1-day last-session noise favors challenger by +150 (below margin).
        //        Legacy whipsaws and pays 100 switch cost, then loses on day 1.
        // Day 2: Evidence past cutoff (must be ignored).
        // Day 3: Multi-day clear edge (+600) passes frozen policy; frozen switches once.
        // Day 4: Small blip (+50) favors incumbent; legacy whipsaws back and pays cost.
        let sessions = vec![
            WalkForwardSession {
                session: day("2026-12-01"),
                cutoff_ms: 1000,
                evidence_cutoff_ms: 900,
                incumbent_eligible: true,
                risk_capacity_ok: true,
                challenger_mandate: Some(PaperMandate::CashEquity),
                current_hashes: true,
                fresh_coverage: true,
                combined_exposure: Amount::from_integer(40_000),
                incumbent_metrics: LegMetrics {
                    common_dates: 1,
                    ..metrics("inc", 100, 10)
                },
                challenger_metrics: LegMetrics {
                    common_dates: 1,
                    ..metrics("ch", 250, 10)
                },
                realized_incumbent_pnl: Amount::from_integer(200),
                realized_challenger_pnl: Amount::from_integer(-150),
            },
            WalkForwardSession {
                session: day("2026-12-02"),
                cutoff_ms: 1000,
                evidence_cutoff_ms: 1500, // after cutoff!
                incumbent_eligible: true,
                risk_capacity_ok: true,
                challenger_mandate: Some(PaperMandate::CashEquity),
                current_hashes: true,
                fresh_coverage: true,
                combined_exposure: Amount::from_integer(45_000),
                incumbent_metrics: metrics("inc", 100, 10),
                challenger_metrics: metrics("ch", 900, 10),
                realized_incumbent_pnl: Amount::from_integer(150),
                realized_challenger_pnl: Amount::from_integer(-100),
            },
            WalkForwardSession {
                session: day("2026-12-03"),
                cutoff_ms: 1000,
                evidence_cutoff_ms: 950,
                incumbent_eligible: true,
                risk_capacity_ok: true,
                challenger_mandate: Some(PaperMandate::CashEquity),
                current_hashes: true,
                fresh_coverage: true,
                combined_exposure: Amount::from_integer(55_000),
                incumbent_metrics: metrics("inc", 100, 20),
                challenger_metrics: metrics("ch", 700, 30),
                realized_incumbent_pnl: Amount::from_integer(-100),
                realized_challenger_pnl: Amount::from_integer(500),
            },
            WalkForwardSession {
                session: day("2026-12-04"),
                cutoff_ms: 1000,
                evidence_cutoff_ms: 950,
                incumbent_eligible: true,
                risk_capacity_ok: true,
                challenger_mandate: Some(PaperMandate::CashEquity),
                current_hashes: true,
                fresh_coverage: true,
                combined_exposure: Amount::from_integer(50_000),
                incumbent_metrics: metrics("inc", 200, 20),
                challenger_metrics: metrics("ch", 150, 20),
                realized_incumbent_pnl: Amount::from_integer(-50),
                realized_challenger_pnl: Amount::from_integer(350),
            },
        ];

        let report =
            walk_forward_compare(&policy, SleeveId::CashIntraday, capital, "inc", &sessions)
                .unwrap();
        let replay =
            walk_forward_compare(&policy, SleeveId::CashIntraday, capital, "inc", &sessions)
                .unwrap();
        assert_eq!(report, replay, "walk-forward choices must be deterministic");

        assert_eq!(report.frozen_selector.switches, 1);
        assert_eq!(report.frozen_selector.rejected_candidates, 2);
        assert_eq!(
            report.frozen_selector.max_combined_exposure,
            Amount::from_integer(55_000)
        );
        assert_eq!(report.cash.net_pnl, Amount::ZERO);
        assert_eq!(report.cash.idle_sessions, 4);
        assert!(
            report.frozen_selector.net_pnl > report.legacy_rotation.net_pnl,
            "frozen selector ({}) must beat noisy legacy rotation ({})",
            report.frozen_selector.net_pnl,
            report.legacy_rotation.net_pnl
        );
        assert!(
            report.frozen_selector.net_pnl > report.fixed_incumbent.net_pnl,
            "frozen selector ({}) must beat fixed incumbent ({})",
            report.frozen_selector.net_pnl,
            report.fixed_incumbent.net_pnl
        );
        assert!(report.frozen_selector.net_pnl > report.cash.net_pnl);
        assert_eq!(
            report.journal[0].reason,
            "selection_below_margin_and_switch_cost"
        );
        assert_eq!(report.journal[1].reason, "selection_evidence_after_cutoff");
        assert_eq!(report.journal[2].reason, "selection_challenger_ahead");
        assert!(report.journal[2].switched);
    }
}
