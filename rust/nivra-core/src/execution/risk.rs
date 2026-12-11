//! The portfolio's side of the paper risk contract: the book view the policy
//! reads, admission at the execution gate, the session roll and the atomic
//! capital move.
//!
//! The policy is runtime-only and explicit. `risk_policy: None` is the legacy
//! gate with no risk limits: a historical replay that names no policy keeps its
//! declared semantics and a byte-identical book. The durable state lives in
//! `Portfolio::risk`, so the latch, the baselines and the counters commit in the
//! same transaction as the fills and position changes.

use super::{ExitIntent, Portfolio, Quote, Result};
use crate::book::{RiskScope, SleeveId};
use crate::finance::{Amount, Price};
use crate::risk::{
    Coverage, Equity, Revision, RiskAction, RiskBook, RiskMode, RiskPolicy, RiskRefusal,
    RiskReport, RiskState, revision, trailed_stop,
};
use crate::sleeve::Allocation;
use crate::time::ExchangeDate;
use std::collections::BTreeMap;

/// The book's equity as it stands: the ledger side exact and the marked side
/// from each position's last recorded mark, fresh or not. A risk session opens
/// on this, the loss limits measure it and a reviewed reset moves the
/// baselines to it, so an old mark keeps the last loss or gain it showed and
/// a mark going stale is never itself a loss.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BookEquity {
    pub book: Equity,
    pub sleeves: BTreeMap<SleeveId, Equity>,
}

impl Portfolio {
    /// The public paper mode: the existing halt authority first, then the
    /// durable reducing latch.
    pub fn risk_mode(&self) -> RiskMode {
        RiskMode::of(
            self.halted,
            self.risk
                .as_ref()
                .map_or(&[], |state| state.latches.as_slice()),
        )
    }

    /// Attach the runtime risk policy and open its state for `session` from
    /// this book as carried. Re-attaching keeps a state the book already holds.
    pub fn attach_risk(&mut self, policy: RiskPolicy, session: ExchangeDate) -> Result<()> {
        policy.validate()?;
        self.risk_policy = Some(policy);
        self.risk_open(session)
    }

    /// Append a capital allocation and move the risk baselines with it in one
    /// call, so a transfer never reads as profit or loss. A refused move leaves
    /// the book and the ledger untouched.
    pub fn allocate(&mut self, allocation: Allocation) -> Result<()> {
        if allocation.amount <= Amount::ZERO || allocation.reason.is_empty() {
            return Err("invalid_allocation".into());
        }
        let mut next = self.clone();
        if let Some(state) = next.risk.as_mut() {
            state.transfer(allocation.sleeve, allocation.amount)?;
        }
        next.allocations.push(allocation.clone());
        next.cash = next.cash.checked_add(allocation.amount)?;
        next.reconcile()?;
        *self = next;
        Ok(())
    }

    /// Open the risk session for `session` from the book as carried. A fresh
    /// book takes its capital, a carried book its close, and a book that adopts
    /// the policy late takes the book as it stands rather than counting past
    /// P&L as this session's loss.
    pub(crate) fn risk_open(&mut self, session: ExchangeDate) -> Result<()> {
        let Some(policy) = self.risk_policy.clone() else {
            return Ok(());
        };
        if self
            .risk
            .as_ref()
            .is_some_and(|state| state.session == session)
        {
            return Ok(());
        }
        let opening = self.book_equity()?;
        let mut state = match self.risk.take() {
            Some(state) => state,
            // A book that adopts the policy now opens on the book as it stands.
            None => {
                let state = RiskState::adopted(&policy, session, opening.book, &opening.sleeves)?;
                self.risk = Some(state);
                return Ok(());
            }
        };
        let outcome = state.open_session(&policy, session, opening.book, &opening.sleeves);
        self.risk = Some(state);
        outcome
    }

    /// The book's equity as it stands, both ways, with marks as carried. The
    /// loss limits measure this and a reviewed reset moves the risk baselines
    /// to it.
    pub fn book_equity(&self) -> Result<BookEquity> {
        Ok(BookEquity {
            book: Equity {
                realised: self.cash.checked_add(self.exposure()?)?,
                marked: Some(self.equity()?),
            },
            sleeves: SleeveId::ALL
                .into_iter()
                .map(|sleeve| {
                    Ok((
                        sleeve,
                        Equity {
                            realised: self.sleeve_realised_equity(sleeve)?,
                            marked: Some(self.sleeve_equity(sleeve)?),
                        },
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?,
        })
    }

    /// What `sleeve` may still lose this session before its daily loss latch
    /// fires, on the marks the latch reads. `None` with no risk policy
    /// attached or no session loss limit for the sleeve.
    pub fn sleeve_loss_room(&self, sleeve: SleeveId) -> Result<Option<Amount>> {
        let (Some(policy), Some(state)) = (self.risk_policy.as_ref(), self.risk.as_ref()) else {
            return Ok(None);
        };
        let equity = Equity {
            realised: self.sleeve_realised_equity(sleeve)?,
            marked: Some(self.sleeve_equity(sleeve)?),
        };
        state.sleeve_loss_room(policy, sleeve, equity)
    }

    /// The book view one admission reads. A lot with a fresh mark counts at
    /// that mark; a lot whose mark is older than the policy's quote limit
    /// counts at the lower of its last mark and entry price, so an old gain
    /// never buys more room and an old loss is never hidden. Only the traded
    /// instrument needs a fresh quote, and the execution gate checks that.
    pub(super) fn risk_book(&self, policy: &RiskPolicy, now: i64) -> Result<RiskBook> {
        let limit_ms = policy.quote_limit_ms();
        let mut held = BTreeMap::new();
        let mut value = self.cash;
        for position in self.positions.values() {
            let price = if fresh_mark(position.marked_at, now, limit_ms) {
                position.mark
            } else {
                position.mark.min(position.entry)
            };
            let lot = price
                .amount()
                .checked_mul(Amount::from_unsigned(position.units))?;
            value = value.checked_add(lot)?;
            held.insert(position.instrument.key.clone(), lot);
        }
        Ok(RiskBook {
            equity: Equity {
                realised: self.cash.checked_add(self.exposure()?)?,
                marked: Some(value),
            },
            held,
        })
    }

    /// Admit one action against the attached policy. `None` means no policy is
    /// attached, so the legacy gate applies and no limit is checked — except a
    /// latch the book loaded from an earlier session, which still refuses new
    /// risk until the host re-attaches the policy that owns it.
    pub(super) fn risk_admit(
        &self,
        action: &RiskAction<'_>,
        now: i64,
    ) -> Result<Option<std::result::Result<(), RiskRefusal>>> {
        let Some(policy) = self.risk_policy.as_ref() else {
            let sleeve = match action {
                RiskAction::Buy { sleeve, .. } | RiskAction::Raise { sleeve, .. } => *sleeve,
                RiskAction::Tighten | RiskAction::Exit => return Ok(None),
            };
            return Ok(self
                .risk
                .as_ref()
                .and_then(|state| state.blocking(sleeve))
                .map(|latch| {
                    Err(match latch.scope {
                        RiskScope::Book => RiskRefusal::Reducing,
                        RiskScope::Sleeve(_) => RiskRefusal::SleeveReducing,
                    })
                }));
        };
        let state = self.risk.as_ref().ok_or("risk_state_missing")?;
        let book = self.risk_book(policy, now)?;
        Ok(Some(state.admit(policy, action, &book.view(), now)?))
    }

    /// Record one committed action. One order is one action, however many
    /// price levels it filled, so a caller records once per order.
    pub(super) fn risk_record(&mut self, action: &RiskAction<'_>, now: i64) -> Result<()> {
        if let Some(policy) = self.risk_policy.clone()
            && let Some(state) = self.risk.as_mut()
        {
            state.record(&policy, action, now)?;
        }
        Ok(())
    }

    /// Refresh the durable high-water mark and latch from the book at `now`.
    pub fn risk_evaluate(&mut self, now: i64) -> Result<()> {
        let Some(policy) = self.risk_policy.clone() else {
            return Ok(());
        };
        let BookEquity { book, sleeves } = self.book_equity()?;
        let halted = self.halted;
        let coverage = self.coverage(now, policy.quote_limit_ms());
        let state = self.risk.as_mut().ok_or("risk_state_missing")?;
        let report = state.evaluate(&policy, halted, book, &sleeves, now)?;
        self.risk_report = Some(RiskReport { coverage, ..report });
        Ok(())
    }

    /// Read-only risk report at `now` from `Portfolio::risk_mode()`,
    /// `Portfolio::book_equity()`, and `Coverage`, never mutating state or
    /// fabricating a new latch. Returns `None` when risk is not attached.
    pub fn risk_snapshot(&self, now: i64) -> Result<Option<RiskReport>> {
        let Some(state) = self.risk.as_ref() else {
            return Ok(self.risk_report.clone().map(|report| RiskReport {
                mode: self.risk_mode(),
                ..report
            }));
        };
        let Some(policy) = self.risk_policy.as_ref() else {
            let equity = Equity {
                realised: self.cash.checked_add(self.exposure()?)?,
                marked: self
                    .positions
                    .is_empty()
                    .then(|| self.equity())
                    .transpose()?,
            };
            return Ok(Some(state.report(self.halted, equity)?));
        };
        let report = state.report(self.halted, self.book_equity()?.book)?;
        debug_assert_eq!(report.mode, self.risk_mode());
        Ok(Some(RiskReport {
            coverage: self.coverage(now, policy.quote_limit_ms()),
            ..report
        }))
    }

    /// Ratchet each held stop to the policy's trail from a fresh bid. A stop
    /// only ever moves up, and only inside a valid exit intent.
    pub(super) fn trail_stops(&mut self, now: i64, quotes: &BTreeMap<String, Quote>) -> Result<()> {
        let Some(policy) = self.risk_policy.clone().filter(|p| p.trail_bps.is_some()) else {
            return Ok(());
        };
        for position in self.positions.values_mut() {
            if position.exit_trigger.is_some() {
                continue;
            }
            let tick = position.instrument.tick;
            let quote = quotes.get(&position.instrument.key);
            let Some(intent) = position.exit_intent.as_mut() else {
                continue;
            };
            let Some(stop) = trailed_stop(&policy, intent.stop, quote, now, tick)? else {
                continue;
            };
            let candidate = ExitIntent {
                stop: Some(stop),
                ..intent.clone()
            };
            if candidate.valid_for(tick) {
                intent.stop = Some(stop);
            }
        }
        Ok(())
    }

    /// `Degraded` while any held mark is older than the policy's quote limit.
    fn coverage(&self, now: i64, limit_ms: i64) -> Coverage {
        if self
            .positions
            .values()
            .all(|position| fresh_mark(position.marked_at, now, limit_ms))
        {
            Coverage::Complete
        } else {
            Coverage::Degraded
        }
    }
}

/// A mark inside the allowed age at `now`.
fn fresh_mark(marked_at: i64, now: i64, limit_ms: i64) -> bool {
    now >= marked_at && now - marked_at <= limit_ms
}

/// The action a revision of a held exit intent commits, or `None` when it
/// changes neither a stop nor an exit time and so is not an action at all.
pub(super) fn revision_action<'a>(
    sleeve: SleeveId,
    key: &'a str,
    previous: &ExitIntent,
    merged: &ExitIntent,
    mark: Price,
) -> Option<RiskAction<'a>> {
    match revision(previous, merged) {
        Revision::Raise => Some(RiskAction::Raise {
            sleeve,
            key,
            units: 0,
            price: merged.stop.or(previous.stop).unwrap_or(mark),
        }),
        Revision::Tighten => Some(RiskAction::Tighten),
        Revision::Unchanged => None,
    }
}
