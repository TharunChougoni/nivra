//! Exposure and rate admission, and the counters a commit records.
//!
//! Admission is a read-only preview so the planner can reserve sequential
//! actions with the same rules. State changes only when the caller records a
//! committed action: rejected actions change nothing.

use super::state::Equity;
use super::{RiskPolicy, RiskState, bps, whole};
use crate::book::{RiskScope, SleeveId};
use crate::execution::Result;
use crate::finance::{Amount, Price};
use crate::time::Timestamp;
use std::collections::BTreeMap;

/// The book facts one admission reads.
#[derive(Clone, Copy, Debug)]
pub struct BookView<'a> {
    /// Book equity; limits in basis points are of its marked side. A holding
    /// with an old mark counts at the lower of that mark and its entry price.
    pub equity: Equity,
    /// Value of each held position, keyed by instrument key, on the same basis
    /// as `equity`.
    pub held: &'a BTreeMap<String, Amount>,
}

/// The same facts owned, so a portfolio can build them for one admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RiskBook {
    pub equity: Equity,
    pub held: BTreeMap<String, Amount>,
}

impl RiskBook {
    pub fn view(&self) -> BookView<'_> {
        BookView {
            equity: self.equity,
            held: &self.held,
        }
    }
}

/// One action the risk gate admits or refuses.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RiskAction<'a> {
    /// A buy order that opens or adds to a position of `sleeve`.
    Buy {
        sleeve: SleeveId,
        key: &'a str,
        units: u64,
        price: Price,
    },
    /// A revision that raises risk: a wider stop or a later exit. A revision
    /// that places no order names `units: 0`, so only the latch and the
    /// revision rate bound it. It counts as a revision, not a new buy.
    Raise {
        sleeve: SleeveId,
        key: &'a str,
        units: u64,
        price: Price,
    },
    /// A revision that lowers risk, such as a tighter stop. Never throttled.
    Tighten,
    /// A planned, protective or expiry sell. Never refused by risk.
    Exit,
}

/// Why the risk gate refused an action. Every code is snake_case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiskRefusal {
    /// A book-wide reducing latch is set: every sleeve's buys and loosening
    /// wait for review.
    Reducing,
    /// The ordering sleeve's own reducing latch is set; other sleeves still
    /// buy.
    SleeveReducing,
    /// One order's notional is above the configured cap.
    OrderNotional,
    /// The instrument would hold more than its share of the book.
    PositionExposure,
    /// The instrument's concentration group would hold too much.
    GroupExposure,
    /// The committed-buy window is full.
    BuyRate,
    /// The committed risk-increasing revision window is full.
    RevisionRate,
    /// The book has no positive equity to measure exposure against.
    EquityUnavailable,
}

impl RiskRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::Reducing => "risk_reducing",
            Self::SleeveReducing => "sleeve_risk_reducing",
            Self::OrderNotional => "risk_order_notional",
            Self::PositionExposure => "risk_position_exposure",
            Self::GroupExposure => "risk_group_exposure",
            Self::BuyRate => "risk_buy_rate",
            Self::RevisionRate => "risk_revision_rate",
            Self::EquityUnavailable => "risk_equity_unavailable",
        }
    }
}

impl RiskState {
    /// Admit or refuse one action. Sells, protective exits and tighter stops
    /// are always admitted: a loss limit, exposure cap or rate throttle never
    /// blocks a protective path. The caller records an admitted action once it
    /// commits.
    pub fn admit(
        &self,
        policy: &RiskPolicy,
        action: &RiskAction<'_>,
        book: &BookView<'_>,
        now: i64,
    ) -> Result<std::result::Result<(), RiskRefusal>> {
        let (sleeve, key, units, price) = match *action {
            RiskAction::Exit | RiskAction::Tighten => return Ok(Ok(())),
            RiskAction::Buy {
                sleeve,
                key,
                units,
                price,
            }
            | RiskAction::Raise {
                sleeve,
                key,
                units,
                price,
            } => (sleeve, key, units, price),
        };
        if Timestamp::from_epoch_millis(now)?.ist_date() != self.session {
            return Err("risk_session_mismatch".into());
        }
        if let Some(latch) = self.blocking(sleeve) {
            return Ok(Err(match latch.scope {
                RiskScope::Book => RiskRefusal::Reducing,
                RiskScope::Sleeve(_) => RiskRefusal::SleeveReducing,
            }));
        }
        let equity = book.equity.observed();
        if equity <= Amount::ZERO {
            return Ok(Err(RiskRefusal::EquityUnavailable));
        }
        let notional = price.amount().checked_mul(Amount::from_unsigned(units))?;
        // A zero-unit revision places no order, so no notional or exposure cap
        // can bound it: only the latch and the revision rate remain.
        if notional > Amount::ZERO {
            if notional > policy.max_order_rupees {
                return Ok(Err(RiskRefusal::OrderNotional));
            }
            let held = book.held.get(key).copied().unwrap_or(Amount::ZERO);
            if held.checked_add(notional)? > bps(equity, whole(policy.max_position_bps))? {
                return Ok(Err(RiskRefusal::PositionExposure));
            }
            if let Some((_, members)) = policy.group_of(key) {
                let group_value =
                    members
                        .iter()
                        .try_fold(Amount::ZERO, |sum, member| -> Result<Amount> {
                            Ok(sum.checked_add(
                                book.held.get(member).copied().unwrap_or(Amount::ZERO),
                            )?)
                        })?;
                if group_value.checked_add(notional)? > bps(equity, whole(policy.max_group_bps))? {
                    return Ok(Err(RiskRefusal::GroupExposure));
                }
            }
        }
        let (stamps, rate, refusal) = match action {
            RiskAction::Buy { .. } => (&self.buys, policy.buys, RiskRefusal::BuyRate),
            _ => (&self.revisions, policy.revisions, RiskRefusal::RevisionRate),
        };
        if self.counted(stamps, rate.window_ms, now) >= rate.actions as usize {
            return Ok(Err(refusal));
        }
        Ok(Ok(()))
    }

    /// Record one committed action. A multi-level order is one action, so a
    /// caller records once per order. Rejected actions never reach here.
    pub fn record(&mut self, policy: &RiskPolicy, action: &RiskAction<'_>, now: i64) -> Result<()> {
        if Timestamp::from_epoch_millis(now)?.ist_date() != self.session {
            return Err("risk_session_mismatch".into());
        }
        self.prune(policy, now)?;
        match action {
            RiskAction::Buy { .. } => self.buys.push(now),
            RiskAction::Raise { .. } => self.revisions.push(now),
            RiskAction::Tighten | RiskAction::Exit => {}
        }
        Ok(())
    }
}
