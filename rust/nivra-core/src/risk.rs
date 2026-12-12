//! Deterministic paper risk policy, exposure and rate admission.
//!
//! Pure contracts and plain state: no clock reads, no I/O and no execution
//! authority. A portfolio persists one [`RiskState`] in the same transaction as
//! its fills and position changes, and the execution gate asks it first.
//!
//! The existing halt authority stays the only hard halt. A daily-loss or
//! marked drawdown breach sets a durable *reducing* latch instead of a second
//! persisted halt flag, so sells and protective exits keep working. Each latch
//! has a scope: the whole book, or one sleeve. A sleeve latch refuses only
//! that sleeve's buys; a book latch refuses every sleeve's. No threshold here
//! may widen the 2 s executable quote limit: a policy can only demand fresher
//! data.
//!
//! The public mode is derived, never stored twice: [`RiskMode::active`] until a
//! breach latches, [`RiskMode::reducing`] while any latch holds, and
//! [`RiskMode::halted`] whenever the halt authority says so.

use crate::book::{RiskScope, SleeveId};
use crate::execution::{ExitIntent, Result};
use crate::finance::Amount;
use crate::market::MAX_FINANCIAL_AGE_MS;
use crate::sleeve::SleeveLimits;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod admit;
mod state;
#[cfg(test)]
mod tests;
mod trail;

pub use admit::{BookView, RiskAction, RiskBook, RiskRefusal};
pub use state::{Coverage, Equity, RiskReport, RiskState, SleeveSessionLoss};
pub use trail::trailed_stop;

pub(crate) const SOURCES: &[&[u8]] = &[
    include_bytes!("risk.rs"),
    include_bytes!("risk/admit.rs"),
    include_bytes!("risk/state.rs"),
    include_bytes!("risk/trail.rs"),
];

/// The exact basis points of `value` that `points` names, never a float.
fn bps(value: Amount, points: Amount) -> Result<Amount> {
    Ok(value
        .checked_mul(points)?
        .checked_mul(Amount::parse("0.0001")?)?)
}

fn whole(points: u32) -> Amount {
    Amount::from_unsigned(u64::from(points))
}

/// Longest order or revision window a policy may name, in milliseconds.
pub const MAX_RATE_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// A committed-action allowance: at most `actions` inside `window_ms`, and
/// only for actions stamped with the state's exchange session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimit {
    pub actions: u32,
    pub window_ms: i64,
}

/// Editable thresholds for the paper risk gate. Exposure limits in basis
/// points are of the book's equity with each old mark valued at the lower of
/// that mark and the entry price; `max_order_rupees` is an absolute per-order
/// cap.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskPolicy {
    /// Required quote age for a trailing stop. Never above the executable
    /// quote limit.
    pub max_quote_age_ms: i64,
    /// Session net loss, basis points of the session baseline.
    pub daily_loss_bps: u32,
    /// Marked drawdown from the high-water mark, basis points.
    pub drawdown_bps: u32,
    /// Each sleeve's own loss and drawdown limits, from the paper config's
    /// `sleeves`. Runtime only: the host attaches them with the policy.
    #[serde(skip)]
    pub sleeves: SleeveLimits,
    /// Largest notional one order may place.
    pub max_order_rupees: Amount,
    /// Largest value one instrument may hold, basis points of book equity.
    pub max_position_bps: u32,
    /// Largest value one concentration group may hold, basis points of equity.
    pub max_group_bps: u32,
    /// Committed buys per bounded window.
    pub buys: RateLimit,
    /// Committed risk-increasing revisions per bounded window.
    pub revisions: RateLimit,
    /// Trailing distance below a fresh bid. `None` keeps stops static.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trail_bps: Option<u32>,
    /// Explicit concentration groups, each a set of instrument keys. Nivra
    /// invents no sector or issuer data; a group exists only when configured.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub groups: BTreeMap<String, BTreeSet<String>>,
    /// Clear a drawdown latch when a new session opens. Off keeps it latched
    /// until a reviewed reset.
    #[serde(default)]
    pub reset_drawdown_on_open: bool,
    /// Allow the reviewed `risk-reset` before the session closes. Off refuses,
    /// so a mid-session reset is always an explicit policy decision.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_reset_while_open: bool,
    /// Allow the reviewed `risk-reset` while the book still holds positions.
    /// Off refuses, so a reset never hides an unresolved holding.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_reset_with_positions: bool,
}

impl RiskPolicy {
    /// The only quote age any threshold may rely on: the policy's own limit,
    /// capped by the executable quote limit. Never wider than that limit.
    pub fn quote_limit_ms(&self) -> i64 {
        self.max_quote_age_ms.clamp(1, MAX_FINANCIAL_AGE_MS)
    }

    /// The concentration group an instrument belongs to, when configured.
    pub fn group_of(&self, key: &str) -> Option<(&str, &BTreeSet<String>)> {
        self.groups
            .iter()
            .find(|(_, members)| members.contains(key))
            .map(|(group, members)| (group.as_str(), members))
    }

    pub fn validate(&self) -> Result<()> {
        if !(1..=MAX_FINANCIAL_AGE_MS).contains(&self.max_quote_age_ms) {
            return Err("risk_quote_limit_widened".into());
        }
        if [self.daily_loss_bps, self.drawdown_bps]
            .into_iter()
            .any(|points| !(1..=10_000).contains(&points))
        {
            return Err("risk_loss_limit_invalid".into());
        }
        if self.max_order_rupees <= Amount::ZERO {
            return Err("risk_order_limit_invalid".into());
        }
        if [self.max_position_bps, self.max_group_bps]
            .into_iter()
            .any(|points| !(1..=10_000).contains(&points))
        {
            return Err("risk_exposure_limit_invalid".into());
        }
        if [self.buys, self.revisions]
            .into_iter()
            .any(|rate| rate.actions == 0 || !(1..=MAX_RATE_WINDOW_MS).contains(&rate.window_ms))
        {
            return Err("risk_rate_limit_invalid".into());
        }
        if self
            .trail_bps
            .is_some_and(|points| !(1..=9_999).contains(&points))
        {
            return Err("risk_trail_limit_invalid".into());
        }
        let mut seen = BTreeSet::new();
        for (group, members) in &self.groups {
            if group.is_empty() || members.is_empty() {
                return Err("risk_group_invalid".into());
            }
            if members.iter().any(String::is_empty) || !seen.is_disjoint(members) {
                // One instrument in two groups makes its cap ambiguous.
                return Err("risk_group_invalid".into());
            }
            seen.extend(members.iter().cloned());
        }
        Ok(())
    }
}

/// The public paper mode, derived from the existing halt authority and the
/// risk latch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskMode {
    /// ACTIVE: no latch and no halt, so every action the execution gate admits
    /// may commit.
    Active,
    /// REDUCING: buys and risk-increasing revisions are refused; planned
    /// sells, protective and expiry exits and tighter stops are admitted.
    Reducing,
    /// HALTED: the existing halt authority owns the book.
    Halted,
}

impl RiskMode {
    pub fn of(halted: bool, latches: &[RiskLatch]) -> Self {
        if halted {
            Self::Halted
        } else if !latches.is_empty() {
            Self::Reducing
        } else {
            Self::Active
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Reducing => "reducing",
            Self::Halted => "halted",
        }
    }

    /// The operator's word for this mode.
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Reducing => "REDUCING",
            Self::Halted => "HALTED",
        }
    }
}

/// Which way an exit revision moves risk. Only [`Revision::Raise`] counts
/// against the revision rate and against the latch; a tighter stop or an
/// earlier exit is never throttled, and a revision that changes neither is not
/// an action at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revision {
    Raise,
    Tighten,
    Unchanged,
}

/// Classify a revision against the exit intent it replaces. A wider (lower)
/// stop or a later exit time raises risk; a higher target does not, because it
/// never delays a protective exit.
pub fn revision(previous: &ExitIntent, merged: &ExitIntent) -> Revision {
    let wider_stop = previous
        .stop
        .zip(merged.stop)
        .is_some_and(|(old, new)| new < old);
    let later_exit = previous
        .time
        .zip(merged.time)
        .is_some_and(|(old, new)| new > old);
    if wider_stop || later_exit {
        return Revision::Raise;
    }
    let tighter_stop = previous
        .stop
        .zip(merged.stop)
        .is_some_and(|(old, new)| new > old);
    let earlier_exit = previous
        .time
        .zip(merged.time)
        .is_some_and(|(old, new)| new < old);
    if tighter_stop || earlier_exit {
        return Revision::Tighten;
    }
    Revision::Unchanged
}

/// Why a durable reducing latch is set. Only refresh states clear a latch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskReason {
    DailyLoss,
    Drawdown,
}

/// A recorded breach that keeps its scope reducing until it lapses or a
/// reviewed reset clears it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RiskLatch {
    pub scope: RiskScope,
    pub reason: RiskReason,
    pub at_ms: i64,
    /// The net loss that breached the limit.
    pub loss: Amount,
    /// The limit it breached, in rupees.
    pub limit: Amount,
}

impl RiskLatch {
    /// Whether this latch refuses a buy by `sleeve`.
    pub fn blocks(&self, sleeve: SleeveId) -> bool {
        match self.scope {
            RiskScope::Book => true,
            RiskScope::Sleeve(own) => own == sleeve,
        }
    }
}
